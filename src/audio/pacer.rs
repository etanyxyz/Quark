//! The 20 ms sender tick (PLAN.md Phase 3).
//!
//! Runs on a dedicated thread against an absolute-time schedule so drift
//! never accumulates. Each tick pops one 960-frame stereo slice from the PCM
//! ring, applies the volume curve `(v/100)²` with a per-frame linear ramp
//! (click-free, reacts within 20 ms), Opus-encodes, and hands the packet to a
//! caller-provided sink. Underruns send a silent frame to keep the timeline
//! honest (and are counted in the stats).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::audio::encoder::{CHANNELS, FRAME_STEREO_SAMPLES, OpusEncoder};
use crate::audio::ring::PcmRing;
use crate::audio::settings::AudioSettings;

const TICK_MS: u64 = 20;

/// Shared controls for a running pacer. Cheap to clone.
#[derive(Clone)]
pub struct PacerControls {
    volume: Arc<AtomicU32>, // percent * 100 (10_000 = 100%)
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// Live counters (also returned via PacerStats at shutdown).
    sent: Arc<std::sync::atomic::AtomicU64>,
    underruns: Arc<std::sync::atomic::AtomicU64>,
    bytes: Arc<std::sync::atomic::AtomicU64>,
    /// Drain handshake (#12): the manager bumps `drain_req`; the pacer
    /// thread — the ring's only consumer — services it and advances
    /// `drain_ack`. A manager-side `ring.drain()` used to race the
    /// concurrent `pop()` and could leak stale samples after seek/stop.
    drain_req: Arc<AtomicU64>,
    drain_ack: Arc<AtomicU64>,
}

impl PacerControls {
    pub fn new(volume_percent: u32) -> Self {
        Self {
            volume: Arc::new(AtomicU32::new(volume_percent * 100)),
            paused: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            sent: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            underruns: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            bytes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            drain_req: Arc::new(AtomicU64::new(0)),
            drain_ack: Arc::new(AtomicU64::new(0)),
        }
    }

    /// (frames_sent, underrun_frames, payload_bytes) — live view.
    pub fn live_stats(&self) -> (u64, u64, u64) {
        (
            self.sent.load(Ordering::Relaxed),
            self.underruns.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        )
    }

    /// `percent` is 0..=100 (values above 100 are allowed as pre-boost).
    pub fn set_volume(&self, percent: u32) {
        self.volume.store(percent * 100, Ordering::Relaxed);
    }

    pub fn volume(&self) -> u32 {
        self.volume.load(Ordering::Relaxed) / 100
    }

    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Ask the pacer thread to drop everything queued (seek / stop), and
    /// wait until it has (#12). The drain runs *on the consumer thread*,
    /// so it cannot race a `pop()`; the wait is bounded — if the pacer is
    /// gone, the caller proceeds anyway.
    pub fn drain(&self) {
        let req = self.drain_req.fetch_add(1, Ordering::SeqCst) + 1;
        let deadline = Instant::now() + Duration::from_millis(500);
        while self.drain_ack.load(Ordering::Acquire) < req {
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Service a pending drain request *on the pacer thread* — the ring's only
/// consumer — and acknowledge it (#12).
fn service_drain(ring: &PcmRing, controls: &PacerControls) {
    let req = controls.drain_req.load(Ordering::Acquire);
    if req != controls.drain_ack.load(Ordering::Acquire) {
        ring.drain();
        controls.drain_ack.store(req, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PacerStats {
    pub sent: u64,
    pub underrun_frames: u64,
    pub max_lateness_ms: u64,
}

/// Square-law volume curve: `percent` (0..100+) -> linear gain.
pub fn gain_curve(percent: u32) -> f32 {
    let v = percent as f32 / 100.0;
    (v * v).min(4.0)
}

/// One tick's worth of per-sample ramping; returns the new sustained gain.
/// Exposed (pub) for unit testing the click-free behaviour directly.
pub fn ramp_apply(frame: &mut [f32], from: f32, to: f32) -> f32 {
    let n = frame.len() / CHANNELS; // per-sample interpolation over the frame
    for (i, s) in frame.iter_mut().enumerate() {
        let t = i as f32 / (n * CHANNELS) as f32;
        *s *= from + (to - from) * t;
    }
    to
}

/// Blocking pacer loop; run on its own thread. `sink` gets encoded Opus
/// payloads and returns false to abort (e.g. the TS connection died).
/// `settings` supplies the live bitrate (codec quality) — changes apply on
/// the next tick without restarting the stream.
pub fn run(
    ring: &PcmRing,
    controls: &PacerControls,
    enc: &mut OpusEncoder,
    settings: &AudioSettings,
    mut sink: impl FnMut(&[u8]) -> bool,
) -> PacerStats {
    let mut stats = PacerStats::default();
    let mut pcm = [0f32; FRAME_STEREO_SAMPLES];
    // Prefill: give the decoder thread a moment so the first frames are real
    // audio rather than counted silence (capped, so a silent start still
    // paces correctly). Drain requests are serviced here too — otherwise a
    // Replace arriving during prefill would block on the ack for the full
    // prefill window (#12).
    let prefill_deadline = Instant::now() + Duration::from_millis(200);
    while ring.len() < pcm.len() && Instant::now() < prefill_deadline && !controls.stopped() {
        service_drain(ring, controls);
        std::thread::sleep(Duration::from_millis(2));
    }
    let start_wall = Instant::now();
    let mut due = start_wall;
    let mut gain = gain_curve(controls.volume());
    let mut last_send: Option<Instant> = None;

    while !controls.stopped() {
        let now = Instant::now();
        if controls.is_paused() {
            // Drain requests are still serviced while parked — a seek or
            // stop during a pause must not leave stale samples behind (#12).
            service_drain(ring, controls);
            // Keep the schedule anchored to wall-clock while paused so that
            // resume does not fire a burst of overdue frames.
            due = now + Duration::from_millis(TICK_MS);
            // Parked: wake rarely, resume latency stays well under a frame.
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        if due > now {
            std::thread::sleep(due - now);
        } else {
            // Late by more than one frame: re-anchor (we missed the window).
            let late = now.duration_since(due);
            if late > Duration::from_millis(TICK_MS * 3) {
                due = now;
            }
        }

        // A drain request lands between ticks; service it right before the
        // pop so no stale sample is sent after a seek/stop (#12).
        service_drain(ring, controls);

        let popped = ring.pop(&mut pcm);
        if popped < pcm.len() {
            for s in &mut pcm[popped..] {
                *s = 0.0;
            }
            if popped > 0 || stats.sent > 0 {
                stats.underrun_frames += 1;
                controls.underruns.fetch_add(1, Ordering::Relaxed);
            }
        }
        let target = gain_curve(controls.volume());
        if (target - gain).abs() > f32::EPSILON {
            gain = ramp_apply(&mut pcm, gain, target);
        } else if gain != 1.0 {
            for s in pcm.iter_mut() {
                *s *= gain;
            }
        }

        // Live codec-quality changes (web UI / restore): re-target the encoder
        // only when the setting actually moved.
        let want_bps = settings.bitrate_kbps() * 1000;
        if want_bps != enc.bitrate()
            && let Err(e) = enc.set_bitrate(want_bps)
        {
            tracing::warn!("pacer: bitrate change to {want_bps} failed: {e}");
        }

        controls.sent.fetch_add(1, Ordering::Relaxed);
        match enc.encode_frame(&pcm) {
            Ok(pkt) => {
                controls
                    .bytes
                    .fetch_add(pkt.len() as u64, Ordering::Relaxed);
                let at = Instant::now();
                if let Some(prev) = last_send {
                    let ms = at.duration_since(prev).as_millis() as u64;
                    stats.max_lateness_ms = stats.max_lateness_ms.max(ms.saturating_sub(TICK_MS));
                }
                last_send = Some(at);
                if !sink(pkt) {
                    break;
                }
                stats.sent += 1;
            }
            Err(e) => {
                tracing::error!("pacer encode failed, stopping: {e}");
                break;
            }
        }

        due += Duration::from_millis(TICK_MS);
        // If encoding+send overran the tick, the re-anchor check at the top
        // of the next iteration absorbs it; no action needed here.
    }
    stats
}

/// Convenience: run the pacer on a named thread, returning a JoinHandle.
pub fn spawn(
    ring: Arc<PcmRing>,
    controls: PacerControls,
    mut enc: OpusEncoder,
    settings: AudioSettings,
    sink: impl FnMut(&[u8]) -> bool + Send + 'static,
) -> std::thread::JoinHandle<PacerStats> {
    std::thread::Builder::new()
        .name("audio-pacer".into())
        .spawn(move || run(&ring, &controls, &mut enc, &settings, sink))
        .expect("spawn pacer thread")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_curve_square_law() {
        assert_eq!(gain_curve(100), 1.0);
        assert_eq!(gain_curve(0), 0.0);
        assert!((gain_curve(50) - 0.25).abs() < 1e-6);
        assert!((gain_curve(10) - 0.01).abs() < 1e-6);
    }

    #[test]
    fn ramp_is_monotonic_and_ends_at_target() {
        let mut f = [1.0f32; FRAME_STEREO_SAMPLES];
        let end = ramp_apply(&mut f, 0.0, 1.0);
        assert_eq!(end, 1.0);
        assert!(f[0] < 0.01);
        assert!(f[100] > f[0]);
        assert!(f[1500] > f[800]);
        assert!(f[FRAME_STEREO_SAMPLES - 1] > 0.99);
    }

    #[test]
    fn pacer_keeps_20ms_cadence() {
        let ring = Arc::new(PcmRing::standard());
        let controls = PacerControls::new(80);

        // Producer: steady 440 Hz tone until pacer stops.
        let rc = Arc::clone(&ring);
        let ctl = controls.clone();
        let prod = std::thread::spawn(move || {
            let mut buf = vec![0f32; FRAME_STEREO_SAMPLES];
            let mut i = 0usize;
            while !ctl.stopped() {
                for s in buf.iter_mut() {
                    let t = i as f32 / 48_000.0;
                    *s = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                    i += 1;
                }
                let mut off = 0;
                while off < buf.len() && !ctl.stopped() {
                    let n = rc.push(&buf[off..]);
                    if n == 0 {
                        std::thread::sleep(Duration::from_millis(5));
                        off = buf.len(); // ring full: tone continues next round
                    } else {
                        off += n;
                    }
                }
            }
        });

        let times = Arc::new(std::sync::Mutex::new(Vec::<Instant>::new()));
        let sink_times = Arc::clone(&times);
        let enc = OpusEncoder::new(crate::audio::encoder::App::Audio, 96_000).unwrap();
        let settings = AudioSettings::new(false, 96);
        let handle = spawn(
            Arc::clone(&ring),
            controls.clone(),
            enc,
            settings,
            move |_| {
                sink_times.lock().unwrap().push(Instant::now());
                true
            },
        );

        std::thread::sleep(Duration::from_millis(700));
        controls.stop();
        let stats = handle.join().unwrap();
        prod.join().unwrap();

        let ts = times.lock().unwrap();
        assert!(ts.len() > 25, "only {} frames in 700ms", ts.len());
        let gaps: Vec<u64> = ts
            .windows(2)
            .map(|w| w[1].duration_since(w[0]).as_millis() as u64)
            .collect();
        let avg = gaps.iter().sum::<u64>() as f64 / gaps.len() as f64;
        let max = *gaps.iter().max().unwrap();
        drop(ts);
        println!(
            "pacer: {} frames, avg gap {avg:.1}ms, max {max}ms, underruns {}",
            stats.sent, stats.underrun_frames
        );
        assert!((18.0..=22.0).contains(&avg), "avg gap {avg:.1}ms off 20ms");
        assert!(max < 45, "max gap {max}ms too big");
        assert_eq!(
            stats.underrun_frames, 0,
            "underruns with steady producer: {}",
            stats.underrun_frames
        );
    }

    #[test]
    fn underrun_sends_silence_and_counts() {
        let ring = Arc::new(PcmRing::standard());
        let controls = PacerControls::new(100);
        let ctl = controls.clone();
        let ctl2 = controls.clone();
        let enc = OpusEncoder::new(crate::audio::encoder::App::Audio, 0).unwrap();
        let settings = AudioSettings::new(false, 128);
        let h = spawn(ring, controls, enc, settings, move |_| !ctl.stopped());
        std::thread::sleep(Duration::from_millis(500));
        ctl2.stop();
        let stats = h.join().unwrap();
        assert!(stats.sent >= 10, "paced too few frames: {}", stats.sent);
        assert!(
            stats.underrun_frames >= 10,
            "empty ring must count underruns"
        );
    }

    #[test]
    fn live_bitrate_change_grows_frames() {
        // Noise is expensive to encode, so VBR frame sizes track the target.
        let ring = Arc::new(PcmRing::standard());
        let controls = PacerControls::new(100);
        let settings = AudioSettings::new(true, 64);
        let rc = Arc::clone(&ring);
        let ctl = controls.clone();
        let prod = std::thread::spawn(move || {
            let mut buf = vec![0f32; FRAME_STEREO_SAMPLES];
            let mut rng: u32 = 0x2545_F491;
            while !ctl.stopped() {
                for s in buf.iter_mut() {
                    rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                    *s = 0.3 * ((rng >> 9) as f32 / (1u32 << 23) as f32 - 1.0);
                }
                let mut off = 0;
                while off < buf.len() && !ctl.stopped() {
                    let n = rc.push(&buf[off..]);
                    if n == 0 {
                        std::thread::sleep(Duration::from_millis(5));
                        off = buf.len();
                    } else {
                        off += n;
                    }
                }
            }
        });
        let sizes = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
        let sink_sizes = Arc::clone(&sizes);
        let enc = OpusEncoder::new(crate::audio::encoder::App::Audio, 64_000).unwrap();
        let h = spawn(
            Arc::clone(&ring),
            controls.clone(),
            enc,
            settings.clone(),
            move |pkt| {
                sink_sizes.lock().unwrap().push(pkt.len());
                true
            },
        );
        std::thread::sleep(Duration::from_millis(400));
        settings.configure(None, Some(384)); // live quality bump
        std::thread::sleep(Duration::from_millis(400));
        controls.stop();
        let stats = h.join().unwrap();
        prod.join().unwrap();
        let sizes = sizes.lock().unwrap();
        assert!(stats.sent > 25, "too few frames: {}", stats.sent);
        let mid = sizes.len() / 2;
        let avg = |v: &[usize]| v.iter().sum::<usize>() as f64 / v.len().max(1) as f64;
        let before = avg(&sizes[..mid.max(1)]);
        let after = avg(&sizes[mid..]);
        println!("live bitrate: before {before:.0} B, after {after:.0} B");
        assert!(
            after > before * 1.8,
            "frame sizes did not grow: {before:.0} -> {after:.0}"
        );
    }

    #[test]
    fn drain_is_acked_and_clears_the_ring() {
        // #12: drains run on the pacer thread (the ring's only consumer)
        // and the requester waits for the acknowledgement — a manager-side
        // drain used to race the concurrent pop and could leak stale audio.
        let ring = Arc::new(PcmRing::standard());
        let controls = PacerControls::new(80);
        let enc = OpusEncoder::new(crate::audio::encoder::App::Audio, 96_000).unwrap();
        let settings = AudioSettings::new(false, 96);
        let h = spawn(Arc::clone(&ring), controls.clone(), enc, settings, |_| true);
        // Push ~10 frames; the pacer consumes ~1 per 20 ms tick, so several
        // remain when the drain lands.
        let rc = Arc::clone(&ring);
        let prod = std::thread::spawn(move || {
            let buf = vec![0.25f32; FRAME_STEREO_SAMPLES * 10];
            let mut off = 0;
            while off < buf.len() {
                let n = rc.push(&buf[off..]);
                if n == 0 {
                    std::thread::sleep(Duration::from_millis(2));
                } else {
                    off += n;
                }
            }
        });
        std::thread::sleep(Duration::from_millis(60));
        controls.drain();
        assert_eq!(ring.len(), 0, "ring must be empty after an acked drain");
        controls.stop();
        prod.join().unwrap();
        h.join().unwrap();
    }
}
