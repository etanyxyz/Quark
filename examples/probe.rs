//! Headless probe client: joins the test channel, records voice packets for
//! N seconds, decodes them and verifies non-silence, tone frequency (Goertzel)
//! and inter-packet timing. Exits 0 on PASS, 1 on FAIL.
//!
//! cargo run --release --example probe -- 127.0.0.1:9987 --channel Music --seconds 8 --freq 440

mod tscommon;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::Result;
use audiopus::{Channels, SampleRate};
use tsclientlib::StreamItem;
use tsproto_packets::packets::AudioData;

use tscommon::{Args, StreamExt, load_or_create_identity, wait_init};

const SAMPLE_RATE: f32 = 48_000.0;
const CHANNELS: usize = 2;
const FRAME_SAMPLES: usize = 960;

/// Magnitude of `freq` via the Goertzel algorithm over mono samples.
fn goertzel(samples: &[f32], freq: f32) -> f32 {
    let n = samples.len() as f32;
    let k = (0.5 + n * freq / SAMPLE_RATE).floor();
    let w = 2.0 * std::f32::consts::PI * k / n;
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0f32, 0f32);
    for &x in samples {
        // Resonator state: only (s1, s2) carry across iterations; s0 is the
        // fresh output each step.
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).sqrt() / n
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("info,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn")
        .init();
    let args = Args::parse("ProbeBot")?;
    let id = load_or_create_identity("data/probe-identity.json")?;
    let mut con = tscommon::connect(&args, id)?;
    wait_init(&mut con).await?;

    let mut decoder =
        audiopus::coder::Decoder::new(SampleRate::Hz48000, Channels::Stereo).expect("opus decoder");
    use std::convert::TryFrom;

    let deadline = Instant::now() + Duration::from_secs(args.seconds);
    let mut events = con.events();
    let mut mono: Vec<f32> = Vec::with_capacity(args.seconds as usize * SAMPLE_RATE as usize / 2);
    let mut packet_times: VecDeque<Instant> = VecDeque::new();
    let mut pkt_rms: Vec<f32> = Vec::new();
    let mut pcm = [0f32; FRAME_SAMPLES * CHANNELS];

    while Instant::now() < deadline {
        let timeout = deadline - Instant::now();
        let item = tokio::time::timeout(timeout, events.next()).await;
        match item {
            Err(_elapsed) => break,
            Ok(None) => break,
            Ok(Some(Err(e))) => {
                println!("PROBE FAIL: stream error {e}");
                std::process::exit(1);
            }
            Ok(Some(Ok(StreamItem::Audio(packet)))) => {
                let data = match packet.data().data() {
                    AudioData::S2C { data, .. } | AudioData::S2CWhisper { data, .. } => *data,
                    _ => continue,
                };
                if data.is_empty() {
                    continue;
                }
                let n = match audiopus::packet::Packet::try_from(data) {
                    Ok(pkt) => {
                        let outs =
                            audiopus::MutSignals::try_from(&mut pcm[..]).expect("decode buffer");
                        decoder.decode_float(Some(pkt), outs, false).unwrap_or(0)
                    }
                    Err(e) => {
                        println!("PROBE FAIL: bad opus packet {e}");
                        std::process::exit(1);
                    }
                };
                if n > 0 {
                    let t = Instant::now();
                    packet_times.push_back(t);
                    let pr = {
                        let s: f32 = pcm[..n * CHANNELS].iter().map(|x| x * x).sum();
                        (s / n as f32).sqrt()
                    };
                    pkt_rms.push(pr);
                    for frame in pcm[..n * CHANNELS].chunks(CHANNELS) {
                        mono.push((frame[0] + frame[1]) * 0.5);
                    }
                }
            }
            Ok(Some(_)) => {}
        }
    }

    // Done recording — leave cleanly so the next run is not blocked by clones.
    drop(events);
    let _ = con.disconnect(tsclientlib::DisconnectOptions::new());

    // --- analysis ---
    let peak = mono.iter().fold(0f32, |m, &x| m.max(x.abs()));
    let rms = if mono.is_empty() {
        0.0
    } else {
        (mono.iter().map(|x| x * x).sum::<f32>() / mono.len() as f32).sqrt()
    };

    // Scan +/- 90 Hz around the expected tone in 5 Hz steps.
    let (best_freq, best_mag) = (0..=36)
        .map(|i| args.freq - 90.0 + i as f32 * 5.0)
        .map(|f| (f, goertzel(&mono, f)))
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
        .unwrap();
    let ref_mag = goertzel(&mono, 50.0); // mains-ish control

    // Continuity, judged between received packets only (the connect-to-first-
    // packet pre-roll is not in `packet_times`). Gaps larger than the threshold
    // are counted separately: a scripted pause or prefetch stall silences the
    // sender, which `--max-big-gaps` tolerates explicitly.
    let max_gap_allowed = if args.no_tone { 45.0 } else { 60.0 };
    let times: Vec<std::time::Instant> = packet_times.iter().copied().collect();
    let mut max_gap_ms = 0f64;
    let mut big_gaps = 0usize;
    let mut sum_gap_ms = 0f64;
    let mut small = 0usize;
    let mut worst_gap_ms = 0f64;
    for w in times.windows(2) {
        let g = w[1].duration_since(w[0]).as_secs_f64() * 1000.0;
        worst_gap_ms = worst_gap_ms.max(g);
        if g > max_gap_allowed {
            big_gaps += 1;
        } else {
            sum_gap_ms += g;
            small += 1;
            max_gap_ms = max_gap_ms.max(g);
        }
    }
    let avg_gap_ms = if small > 0 {
        sum_gap_ms / small as f64
    } else {
        0.0
    };

    println!(
        "packets={} samples={} peak={peak:.4} rms={rms:.4} tone={best_freq:.0}Hz mag={best_mag:.4} (ref50Hz={ref_mag:.4}) gap avg={avg_gap_ms:.1}ms max={max_gap_ms:.1}ms big_gaps={big_gaps} worst={worst_gap_ms:.1}ms",
        packet_times.len(),
        mono.len()
    );

    let mut ok = true;
    let min_peak = if args.no_tone { 0.02 } else { 0.01 };
    if peak < min_peak {
        println!("PROBE FAIL: silent (peak {peak:.4})");
        ok = false;
    }
    if !args.no_tone && ((best_freq - args.freq).abs() > 15.0 || best_mag < ref_mag * 1.5) {
        println!(
            "PROBE FAIL: expected {:.0}Hz tone, found {best_freq:.0}Hz mag {best_mag:.4} vs ref {ref_mag:.4}",
            args.freq
        );
        ok = false;
    }
    // Frame-level activity: window RMS is diluted by scripted pauses and
    // pre-roll silence, so judge loud packets instead.
    let active: Vec<f32> = pkt_rms.iter().copied().filter(|r| *r > 0.008).collect();
    let active_median = {
        let mut v = active.clone();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v.get(v.len() / 2).copied().unwrap_or(0.0f32)
    };
    if args.no_tone {
        println!("active={} pkts, median {active_median:.4}", active.len());
        let need_active = args.seconds as usize * 10; // >=25% of the window
        if active.len() < need_active {
            println!(
                "PROBE FAIL: only {} active packets (< {need_active})",
                active.len()
            );
            ok = false;
        } else if active_median < 0.02 {
            println!("PROBE FAIL: music too quiet ({active_median:.4})");
            ok = false;
        }
    }
    let expected_pkts = args.seconds * 40 * 8 / 10; // 50 pkt/s minus 20% slack
    if !args.no_tone && (packet_times.len() as u64) < expected_pkts {
        println!(
            "PROBE FAIL: only {} packets in {}s (< {expected_pkts})",
            packet_times.len(),
            args.seconds
        );
        ok = false;
    }
    if big_gaps > args.max_big_gaps && packet_times.len() > 10 {
        println!(
            "PROBE FAIL: {big_gaps} gaps > {max_gap_allowed:.0}ms (worst {worst_gap_ms:.1}ms), allowed {}",
            args.max_big_gaps
        );
        ok = false;
    }
    if ok {
        println!("PROBE OK");
    } else {
        std::process::exit(1);
    }
    Ok(())
}
