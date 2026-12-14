//! Quark — Jellyfin → TeamSpeak 6.
//!
//! Thin binary entry point: the bootstrap (dotenv, tracing, runtime) and
//! the full component assembly live in [`quark::runtime`], shared with the
//! `webbot` example and the gate scripts.

use anyhow::Result;

fn main() -> Result<()> {
    quark::runtime::run_binary()
}
