//! Pipeline bench on a real Jellyfin track: fetch time + full-decode
//! throughput (must exceed 1.0x realtime for the pacer to stay fed).
//!
//!   ./target/release/examples/pipebench <track_id>

use std::sync::atomic::AtomicBool;
use std::time::Instant;

use anyhow::Result;
use quark::audio::source;
use quark::config::Config;
use quark::jellyfin::Jellyfin;

#[tokio::main]
async fn main() -> Result<()> {
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();
    dotenvy::dotenv().ok();
    let cfg = Config::from_env()?;
    let id = std::env::args()
        .nth(1)
        .expect("usage: pipebench <track_id>");
    let jf = Jellyfin::connect(&cfg).await?;
    let track = jf.track(&id).await?;
    println!(
        "BENCH track={:?} size_mb={:?}",
        track.title,
        track.size_bytes.map(|s| s / 1_048_576)
    );

    let t = Instant::now();
    let file = source::fetch(&jf, &track).await?;
    let fetch_secs = t.elapsed().as_secs_f64();
    println!(
        "BENCH fetched {} MB in {fetch_secs:.1}s",
        file.data.len() / 1_048_576
    );

    let stop = AtomicBool::new(false);
    let t = Instant::now();
    let stats =
        tokio::task::spawn_blocking(move || source::decode_to_emit(&file, 0.0, &stop, |_chunk| {}))
            .await??;
    let d = t.elapsed().as_secs_f64();
    let audio_s = stats.frames as f64 / 48_000.0;
    println!(
        "BENCH decode {:.1}s audio in {d:.1}s wall = {:#.1}x realtime, packets={} errors={} aborted={}",
        audio_s,
        audio_s / d,
        stats.packets,
        stats.decode_errors,
        stats.aborted
    );
    Ok(())
}
