//! Audio pipeline benchmark (PLAN.md Phase 3): decode throughput and Opus
//! per-frame encode cost. Runs on the committed test fixtures.
//!
//! cargo run --release --example audiobench

use std::time::Instant;

use anyhow::Result;
use bytes::Bytes;
use ts6_music_bot::audio::encoder::{App, FRAME_STEREO_SAMPLES, OpusEncoder};
use ts6_music_bot::audio::source::{self, EncodedFile};

fn main() -> Result<()> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
    let mut any = false;
    for (name, ext) in [
        ("tone_441_stereo.mp3", "mp3"),
        ("tone_441_stereo.flac", "flac"),
        ("tone_441_stereo.m4a", "m4a"),
        ("tone_441_stereo.ogg", "ogg"),
        ("tone_441_mono.wav", "wav"),
    ] {
        let Ok(bytes) = std::fs::read(format!("{dir}/{name}")) else {
            println!("{name}: missing, skipped");
            continue;
        };
        any = true;
        let f = EncodedFile {
            data: Bytes::from(bytes),
            ext: Some(ext.into()),
            transcoded: false,
        };
        let stop = std::sync::atomic::AtomicBool::new(false);
        let reps = 20;
        let t0 = Instant::now();
        let mut frames = 0usize;
        for _ in 0..reps {
            frames += source::decode_to_emit(&f, 0.0, &stop, |_| {})?.frames;
        }
        let el = t0.elapsed().as_secs_f64();
        let audio_secs = frames as f64 / 48_000.0;
        println!(
            "{name}: decode {:.1} MB/s ({:.0}x realtime), {:.2} µs per 48k-frame",
            f.data.len() as f64 * reps as f64 / el / 1e6,
            audio_secs / el,
            el * 1e6 / frames as f64
        );
    }
    if !any {
        println!("no fixtures found — run scripts/make-fixtures.sh in the sandbox");
        return Ok(());
    }

    // Opus encode cost
    let mut enc = OpusEncoder::new(App::Audio, 128_000)?;
    let pcm = vec![0.25f32; FRAME_STEREO_SAMPLES];
    let n = 10_000;
    let t0 = Instant::now();
    let mut bytes = 0usize;
    for _ in 0..n {
        bytes += enc.encode_frame(&pcm)?.len();
    }
    let el = t0.elapsed();
    println!(
        "opus encode: {:.1} µs/frame, {:.2}x realtime, avg {} B/frame",
        el.as_secs_f64() * 1e6 / n as f64,
        n as f64 * 0.02 / el.as_secs_f64(),
        bytes / n
    );
    Ok(())
}
