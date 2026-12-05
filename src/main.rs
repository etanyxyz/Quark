//! TS6 Music Bot — Jellyfin → TeamSpeak 6.
//! Phase 0: config + tracing + runtime bootstrap skeleton.

use anyhow::Result;
use tracing_subscriber::EnvFilter;

use ts6_music_bot::config::Config;

fn main() -> Result<()> {
    init_tracing();

    // Load .env from the current directory or its ancestors.
    if let Err(e) = dotenvy::dotenv() {
        tracing::warn!(".env not loaded: {e}");
    }

    // Small fixed worker count per PLAN.md section 3.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    runtime.block_on(run())
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,ts6_music_bot=debug"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

async fn run() -> Result<()> {
    let cfg = Config::from_env()?;
    tracing::info!("ts6-music-bot starting");
    tracing::info!("config: {}", cfg.describe());

    std::fs::create_dir_all(&cfg.data_dir)?;

    // Phase 1+ will start: TS connection supervisor, Jellyfin client,
    // player actor, web server, presence manager.
    tracing::info!("ready (skeleton)");

    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?
        .recv()
        .await;
    tracing::info!("shutdown signal received");
    Ok(())
}
