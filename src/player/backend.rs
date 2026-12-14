//! Playback backend driving the Phase 3 pipeline (PLAN.md Phase 4).
//!
//! A manager thread owns job scheduling; at most one decode thread is ever
//! active, so the PCM ring keeps its single-producer invariant. The actor
//! talks to the manager through a channel; progress is derived from the
//! ring's lock-free delivered-frame counter. The small mutex only carries
//! job bookkeeping — off the audio hot path.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

#[cfg(test)]
use bytes::Bytes;

use crate::audio::encoder::{App, OpusEncoder};
use crate::audio::pacer::{self, PacerControls};
use crate::audio::ring::PcmRing;
use crate::audio::settings::AudioSettings;
use crate::audio::source::{self, EncodedFile};
use crate::player::queue::EntryId;

/// One unit of work for the audio pipeline.
#[derive(Clone)]
pub struct PlayJob {
    pub entry_id: EntryId,
    pub file: EncodedFile,
    /// Start offset within the stream (seek / restart).
    pub start_secs: f64,
    /// Track length, for position clamping.
    pub duration_secs: f64,
}

#[derive(Clone)]
struct QueuedJob {
    entry_id: EntryId,
    file: EncodedFile,
    start_secs: f64,
    duration_secs: f64,
    /// Decode thread has been spawned for this job.
    started: bool,
    /// `delivered_frames` at which this job's first sample is popped.
    /// Set when the decode starts (chained jobs inherit the previous job's
    /// write boundary, which is exactly their playback start).
    frames_at_start: Option<usize>,
    /// 48k frames produced (set when the decode thread retires).
    frames_written: Option<usize>,
    /// Decode was interrupted (skip / seek / stop).
    aborted: bool,
}

impl QueuedJob {
    fn end_frame(&self) -> Option<usize> {
        match (self.frames_at_start, self.frames_written) {
            (Some(s), Some(w)) => Some(s + w),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Shared {
    /// Job deque: ordered "what to send next". The actor's `chained` set is
    /// its mirror — the invariants are documented at
    /// [`crate::player::Actor::chained`] (#43):
    /// - `Msg::Chain` appends; `Msg::Replace` clears *everything* (that
    ///   total wipe is exactly why the actor clears its set in
    ///   `replace_with` — BUG-02); `Msg::Drop` removes one id; `Msg::Flush`
    ///   clears.
    /// - Jobs are retired (front popped / `aborted`) by the pacer as audio
    ///   becomes audible or a Replace supersedes them; the actor removes
    ///   the matching id from its set at the same transitions.
    jobs: VecDeque<QueuedJob>,
    paused: bool,
    /// Decode failures waiting for the player actor to surface them (#6):
    /// without this a broken track was skipped with no log and no
    /// `last_error` for the GUI.
    decode_errors: Vec<(EntryId, String)>,
}

/// What a decode thread returns: stats plus a fatal-error message when
/// decoding failed. The track is skipped either way; the message is what
/// makes the skip diagnosable.
struct DecodeOutcome {
    stats: source::DecodeStats,
    error: Option<String>,
}

enum Msg {
    /// Drop everything queued/playing, start this job now.
    Replace(PlayJob),
    /// Append for seamless (gapless) follow-on playback.
    Chain(PlayJob),
    /// Remove a job that has not started playing yet.
    Drop(EntryId),
    /// Silence now: interrupt decode, drain ring, clear jobs.
    Flush,
    Shutdown,
}

/// Polled by the actor: what audio is currently being delivered.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Progress {
    /// Entry whose audio is playing right now (`None` = silence/preroll).
    pub entry_id: Option<EntryId>,
    /// Position within that entry, from popped-frame count (pause-safe).
    pub position: Duration,
    /// Every queued job fully played and nothing pending.
    pub finished: bool,
}

/// Handle for the player actor; cloneable.
#[derive(Clone)]
pub struct AudioBackend {
    tx: Sender<Msg>,
    ring: Arc<PcmRing>,
    controls: PacerControls,
    shared: Arc<Mutex<Shared>>,
}

impl AudioBackend {
    /// Live (frames_sent, underrun_frames, bytes) from the pacer.
    pub fn stats(&self) -> (u64, u64, u64) {
        self.controls.live_stats()
    }

    /// Decode failures reported by the manager thread since the last call
    /// (entry id + message); the actor surfaces them as `last_error` (#6).
    pub fn take_decode_errors(&self) -> Vec<(EntryId, String)> {
        let mut s = self.shared.lock().unwrap();
        std::mem::take(&mut s.decode_errors)
    }

    /// Spawns the pacer (Opus packets to `sink`; returning false aborts it,
    /// e.g. the TS connection died) and the job manager. `settings` carries
    /// the initial bitrate and live codec-quality changes.
    pub fn spawn(
        settings: AudioSettings,
        initial_volume: u32,
        sink: impl FnMut(&[u8]) -> bool + Send + 'static,
    ) -> anyhow::Result<(AudioBackend, BackendThreads)> {
        let ring = Arc::new(PcmRing::standard());
        let controls = PacerControls::new(initial_volume);
        let enc = OpusEncoder::new(App::Audio, settings.bitrate_kbps() * 1000)?;
        let pacer_h = pacer::spawn(Arc::clone(&ring), controls.clone(), enc, settings, sink);

        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = std::sync::mpsc::channel::<Msg>();
        let manager = std::thread::Builder::new()
            .name("audio-manager".into())
            .spawn({
                let ring = Arc::clone(&ring);
                let shared = Arc::clone(&shared);
                let controls = controls.clone();
                move || manager_loop(rx, ring, shared, controls)
            })
            .expect("spawn audio manager");

        Ok((
            AudioBackend {
                tx: tx.clone(),
                ring,
                controls: controls.clone(),
                shared,
            },
            BackendThreads {
                tx: Some(tx),
                pacer: Some(pacer_h),
                manager: Some(manager),
                controls,
            },
        ))
    }

    pub fn set_volume(&self, percent: u32) {
        self.controls.set_volume(percent);
    }

    pub fn volume(&self) -> u32 {
        self.controls.volume()
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.lock().unwrap().paused = paused;
        self.controls.set_paused(paused);
    }

    pub fn play(&self, job: PlayJob) {
        self.send(Msg::Replace(job));
    }

    pub fn chain(&self, job: PlayJob) {
        self.send(Msg::Chain(job));
    }

    pub fn drop_job(&self, entry_id: EntryId) {
        self.send(Msg::Drop(entry_id));
    }

    pub fn flush(&self) {
        self.send(Msg::Flush);
    }

    /// Send a control message; a dead manager thread would otherwise swallow
    /// commands silently (#38).
    fn send(&self, msg: Msg) {
        if let Err(e) = self.tx.send(msg) {
            tracing::error!("backend: audio manager gone, command dropped: {e}");
        }
    }

    /// Which entry is audible, where in it, and whether playback ran dry.
    pub fn progress(&self) -> Progress {
        let delivered = self.ring.delivered_frames();
        let shared = self.shared.lock().unwrap();
        let finished = shared
            .jobs
            .iter()
            .all(|j| !j.aborted && j.end_frame().is_some_and(|e| delivered >= e));
        let active = shared
            .jobs
            .iter()
            .rfind(|j| !j.aborted && j.frames_at_start.is_some_and(|s| s <= delivered))
            .cloned();
        match active {
            Some(j) => {
                let s = j.frames_at_start.unwrap() as f64;
                let pos = j.start_secs + (delivered as f64 - s).max(0.0) / 48_000.0;
                Progress {
                    entry_id: Some(j.entry_id),
                    position: Duration::from_secs_f64(pos.min(j.duration_secs)),
                    finished,
                }
            }
            None => Progress {
                entry_id: None,
                position: Duration::ZERO,
                finished,
            },
        }
    }
}

/// Joins the spawned threads on shutdown.
pub struct BackendThreads {
    tx: Option<Sender<Msg>>,
    pacer: Option<JoinHandle<pacer::PacerStats>>,
    manager: Option<JoinHandle<()>>,
    controls: PacerControls,
}

impl BackendThreads {
    pub fn shutdown(mut self) -> pacer::PacerStats {
        if let Some(t) = self.tx.take() {
            let _ = t.send(Msg::Shutdown);
        }
        // The pacer only exits when told; otherwise join() hangs forever.
        self.controls.stop();
        if let Some(m) = self.manager.take() {
            let _ = m.join();
        }
        self.pacer
            .take()
            .map(|h| h.join().unwrap_or_default())
            .unwrap_or_default()
    }
}

type Active = (EntryId, Arc<AtomicBool>, JoinHandle<DecodeOutcome>);

fn start_decode(job: &QueuedJob, ring: &Arc<PcmRing>) -> Active {
    let flag = Arc::new(AtomicBool::new(false));
    let f2 = Arc::clone(&flag);
    let r2 = Arc::clone(ring);
    let file = job.file.clone();
    let start = job.start_secs;
    let handle = std::thread::Builder::new()
        .name("audio-decode".into())
        .spawn(
            move || match source::decode_to_ring(&file, start, &r2, &f2) {
                Ok(stats) => DecodeOutcome { stats, error: None },
                Err(e) => DecodeOutcome {
                    stats: source::DecodeStats::default(),
                    error: Some(format!("{e:#}")),
                },
            },
        )
        .expect("spawn decoder thread");
    (job.entry_id, flag, handle)
}

fn interrupt(active: &mut Option<Active>) {
    if let Some((_, stop, handle)) = active.take() {
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }
}

fn queued(job: PlayJob, started: bool, frames_at_start: Option<usize>) -> QueuedJob {
    QueuedJob {
        entry_id: job.entry_id,
        file: job.file,
        start_secs: job.start_secs,
        duration_secs: job.duration_secs,
        started,
        frames_at_start,
        frames_written: None,
        aborted: false,
    }
}

fn manager_loop(
    rx: Receiver<Msg>,
    ring: Arc<PcmRing>,
    shared: Arc<Mutex<Shared>>,
    controls: PacerControls,
) {
    let mut active: Option<Active> = None;

    macro_rules! handle {
        ($msg:expr) => {
            handle_msg($msg, &mut active, &ring, &shared, &controls)
        };
    }

    loop {
        // ---- control messages first ----
        let mut quit = false;
        while let Ok(msg) = rx.try_recv() {
            quit |= handle!(msg);
        }
        if quit {
            break;
        }

        // ---- retire a finished decode, then start the next chained job ----
        let mut retired: Option<(EntryId, usize, bool, Option<String>)> = None;
        if let Some((_, _, h)) = &active
            && h.is_finished()
        {
            let (id, stop, h) = active.take().unwrap();
            let _ = stop;
            retired = Some(match h.join() {
                Ok(outcome) => {
                    if let Some(e) = &outcome.error {
                        tracing::error!("decode failed for entry {id}: {e}");
                    }
                    (
                        id,
                        outcome.stats.frames,
                        outcome.stats.aborted,
                        outcome.error,
                    )
                }
                Err(e) => {
                    // std thread join errors are `Box<dyn Any + Send>`:
                    // recover the panic payload for a readable message.
                    let payload = e
                        .downcast::<String>()
                        .map(|s| *s)
                        .or_else(|e| e.downcast::<&str>().map(|s| (*s).to_string()))
                        .unwrap_or_else(|_| "unknown panic payload".to_string());
                    tracing::error!("decode thread for entry {id} panicked: {payload}");
                    (
                        id,
                        0,
                        true,
                        Some(format!("decode thread panicked: {payload}")),
                    )
                }
            });
        }
        if let Some((id, written, aborted, err)) = retired {
            let mut to_start: Option<QueuedJob> = None;
            {
                let mut s = shared.lock().unwrap();
                if let Some(e) = &err {
                    s.decode_errors.push((id, e.clone()));
                }
                let mut boundary = None;
                if let Some(j) = s.jobs.iter_mut().find(|j| j.entry_id == id) {
                    j.frames_written = Some(written);
                    j.aborted = aborted;
                    if !aborted {
                        boundary = j.frames_at_start.map(|a| a + written);
                    }
                }
                if aborted {
                    s.jobs.clear();
                } else {
                    // Prune jobs fully played, keeping at least the just-
                    // finished one so progress() can still attribute audio.
                    while s.jobs.len() > 1 {
                        let done = s
                            .jobs
                            .front()
                            .and_then(|f| f.end_frame())
                            .is_some_and(|e| e <= ring.delivered_frames());
                        if done && s.jobs.front().is_some_and(|f| f.entry_id != id) {
                            s.jobs.pop_front();
                        } else {
                            break;
                        }
                    }
                    if let Some(next) = s.jobs.iter_mut().find(|j| !j.started && !j.aborted) {
                        next.started = true;
                        next.frames_at_start =
                            Some(boundary.unwrap_or_else(|| ring.delivered_frames()));
                        to_start = Some(next.clone());
                    }
                }
            }
            if let Some(qj) = to_start {
                active = Some(start_decode(&qj, &ring));
            }
        }

        // ---- idle: a chained job may have arrived while nothing played ----
        if active.is_none() {
            let qj = {
                let mut s = shared.lock().unwrap();
                s.jobs
                    .iter_mut()
                    .find(|j| !j.started && !j.aborted)
                    .map(|j| {
                        j.started = true;
                        if j.frames_at_start.is_none() {
                            j.frames_at_start = Some(ring.delivered_frames());
                        }
                        j.clone()
                    })
            };
            if let Some(j) = qj {
                active = Some(start_decode(&j, &ring));
            }
        }

        // ---- block when truly idle, else poll ----
        if active.is_none() && shared.lock().unwrap().jobs.iter().all(|j| j.started) {
            match rx.recv() {
                Ok(msg) => {
                    if handle!(msg) {
                        break;
                    }
                }
                Err(_) => break,
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    interrupt(&mut active);
}

fn handle_msg(
    msg: Msg,
    active: &mut Option<Active>,
    ring: &Arc<PcmRing>,
    shared: &Mutex<Shared>,
    controls: &PacerControls,
) -> bool {
    match msg {
        Msg::Shutdown => true,
        Msg::Replace(job) => {
            interrupt(active);
            // Publish the job *before* the drain handshake: while the
            // manager waits for the pacer's ack, an empty job list would
            // read as `finished` to the actor's run-dry check, which
            // stops playback mid-switch. The decode itself only starts
            // after the ack, so the drain still cannot race the
            // concurrent pop nor leak stale samples (#12).
            let qj = queued(job, true, Some(ring.delivered_frames()));
            shared.lock().unwrap().jobs = VecDeque::from([qj.clone()]);
            controls.drain();
            // Re-anchor the start to the post-drain delivered count: the
            // pacer may have popped stale samples while the ack was in
            // flight, and position accounting must start from zero.
            let base = ring.delivered_frames();
            {
                let mut s = shared.lock().unwrap();
                if let Some(j) = s.jobs.iter_mut().find(|j| j.entry_id == qj.entry_id) {
                    j.frames_at_start = Some(base);
                }
            }
            *active = Some(start_decode(&qj, ring));
            false
        }
        Msg::Chain(job) => {
            let mut s = shared.lock().unwrap();
            let idle = active.is_none()
                && s.jobs
                    .iter()
                    .all(|j| j.frames_written.is_some() || j.aborted);
            let qj = queued(
                job,
                false,
                if idle {
                    Some(ring.delivered_frames())
                } else {
                    None
                },
            );
            s.jobs.push_back(qj);
            false
        }
        Msg::Drop(id) => {
            let mut s = shared.lock().unwrap();
            if let Some(pos) = s.jobs.iter().position(|j| j.entry_id == id && !j.started) {
                s.jobs.remove(pos);
            }
            false
        }
        Msg::Flush => {
            interrupt(active);
            controls.drain();
            shared.lock().unwrap().jobs.clear();
            false
        }
    }
}

#[cfg(test)]
pub(crate) fn tone_wav_file(secs: f64) -> EncodedFile {
    // 16-bit mono PCM WAV 440 Hz tone through the real decode path.
    let rate = 48_000u32;
    let frames = (rate as f64 * secs) as usize;
    let mut pcm: Vec<u8> = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let s = (2f64 * std::f64::consts::PI * 440.0 * i as f64 / rate as f64).sin();
        pcm.extend_from_slice(&((s * 20_000.0) as i16).to_le_bytes());
    }
    let mut data: Vec<u8> = Vec::new();
    data.extend_from_slice(b"RIFF");
    data.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    data.extend_from_slice(b"WAVEfmt ");
    data.extend_from_slice(&16u32.to_le_bytes());
    data.extend_from_slice(&[1, 0, 1, 0]);
    data.extend_from_slice(&rate.to_le_bytes());
    data.extend_from_slice(&(rate * 2).to_le_bytes());
    data.extend_from_slice(&[2, 0, 16, 0]);
    data.extend_from_slice(b"data");
    data.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    data.extend_from_slice(&pcm);
    EncodedFile {
        data: Bytes::from(data),
        ext: Some("wav".into()),
        transcoded: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav_job(id: EntryId, secs: f64) -> PlayJob {
        let f = tone_wav_file(secs);
        PlayJob {
            entry_id: id,
            file: f,
            start_secs: 0.0,
            duration_secs: secs,
        }
    }

    fn backend() -> (AudioBackend, BackendThreads, Arc<Mutex<u32>>) {
        let count = Arc::new(Mutex::new(0u32));
        let c2 = Arc::clone(&count);
        let (b, t) = AudioBackend::spawn(AudioSettings::new(false, 128), 100, move |_pkt| {
            *c2.lock().unwrap() += 1;
            true
        })
        .unwrap();
        (b, t, count)
    }

    #[test]
    fn play_reports_position_and_finish() {
        let (b, t, _c) = backend();
        b.play(wav_job(1, 0.2));
        // Give the pipeline ~0.3 s of real playback.
        std::thread::sleep(Duration::from_millis(320));
        let p = b.progress();
        assert_eq!(p.entry_id, Some(1));
        assert!(p.position.as_millis() >= 50, "pos {:?}", p.position);
        std::thread::sleep(Duration::from_millis(300));
        let p = b.progress();
        assert!(p.finished, "progress {p:?}");
        assert!(p.position.as_millis() >= 190);
        t.shutdown();
    }

    #[test]
    fn chain_is_gapless_and_boundaries_hold() {
        let (b, t, _c) = backend();
        let a = wav_job(10, 0.15);
        let c = wav_job(11, 0.15);
        b.play(a);
        b.chain(c); // appended while playing -> starts right after A
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(b.progress().entry_id, Some(10));
        std::thread::sleep(Duration::from_millis(350));
        // B may still be draining; once finished, position reached its end.
        let mut last = b.progress();
        for _ in 0..40 {
            if last.finished {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            last = b.progress();
        }
        assert!(last.finished, "progress {last:?}");
        t.shutdown();
    }

    #[test]
    fn replace_interrupts_and_resets_position() {
        let (b, t, _c) = backend();
        b.play(wav_job(20, 3.0));
        std::thread::sleep(Duration::from_millis(250));
        let before = b.progress().position;
        assert!(before.as_millis() > 50);
        b.play(wav_job(21, 1.0)); // skip: Replace
        std::thread::sleep(Duration::from_millis(200));
        let p = b.progress();
        assert_eq!(p.entry_id, Some(21));
        assert!(p.position < before, "{p:?} vs {before:?}");
        b.flush();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(b.progress().entry_id, None);
        assert!(b.progress().finished);
        t.shutdown();
    }

    #[test]
    fn drop_only_removes_unstarted() {
        let (b, t, _c) = backend();
        b.play(wav_job(30, 1.0));
        b.chain(wav_job(31, 0.1));
        b.drop_job(31);
        std::thread::sleep(Duration::from_millis(120));
        b.drop_job(30); // started: must be ignored
        let p = b.progress();
        assert_eq!(p.entry_id, Some(30));
        t.shutdown();
    }

    #[test]
    fn paused_position_freezes() {
        let (b, t, _c) = backend();
        b.play(wav_job(40, 2.0));
        std::thread::sleep(Duration::from_millis(150));
        b.set_paused(true);
        let at_pause = b.progress().position;
        std::thread::sleep(Duration::from_millis(300));
        // At most one in-flight frame may still pop after the pause flag.
        let after = b.progress().position;
        let drift = after.abs_diff(at_pause);
        assert!(drift <= Duration::from_millis(25), "paused drift {drift:?}");
        b.set_paused(false);
        std::thread::sleep(Duration::from_millis(250));
        assert!(b.progress().position > at_pause);
        t.shutdown();
    }

    #[test]
    fn sink_receives_frames_while_playing() {
        let (b, t, count) = backend();
        b.play(wav_job(50, 0.5));
        std::thread::sleep(Duration::from_millis(450));
        let n = *count.lock().unwrap();
        // 0.45 s ≈ 22 ticks; assert the pacer actually ran.
        assert!(n > 10 && n < 60, "packets {n}");
        t.shutdown();
    }
}
