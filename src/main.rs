//! Quark — Jellyfin → TeamSpeak 6.
//!
//! Thin binary entry point: the bootstrap (dotenv, tracing, runtime) and
//! the full component assembly live in [`quark::runtime`], shared with the
//! `webbot` example and the gate scripts.

use anyhow::Result;

fn main() -> Result<()> {
    // `quark check-config`: validate the environment and print what would
    // be used — no network, no runtime, non-zero exit on any config error
    // (#36).
    if std::env::args().nth(1).as_deref() == Some("check-config") {
        dotenvy::dotenv().ok();
        let cfg = quark::config::Config::from_env()?;
        println!("{}", cfg.describe());
        return Ok(());
    }
    quark::runtime::run_binary()
}
