//! Thin wrapper around the production assembly ([`quark::runtime`]).
//!
//! Kept so the gate scripts and `cargo run --example webbot` keep working;
//! the real implementation lives in the lib and is also what
//! `cargo build --release --bin quark` produces. Unlike livebot there is no
//! autostart: the queue is driven through the web API.

use anyhow::Result;

fn main() -> Result<()> {
    quark::runtime::run_binary()
}
