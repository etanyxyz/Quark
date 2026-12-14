//! A dummy "human" client: joins the channel, idles for --seconds, leaves.
//! Used by the Phase 5 presence gate to trigger join/leave transitions.
//!
//! With `--mute` it joins mic-muted; the TS server then delivers no voice to
//! it. Either way it counts incoming voice packets and prints
//! `HUMAN-voicepkts=<n>` every 10 s — the gate asserts muted listeners stay
//! at 0 while audio plays, and audible ones climb.

mod tscommon;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures::prelude::*;
use tsclientlib::{DisconnectOptions, StreamItem};

use tscommon::{Args, connect_retry, wait_init};

/// println! to a redirected file is block-buffered; gate markers must be
/// visible to the polling script the instant they happen.
macro_rules! say {
    ($($t:tt)*) => {{
        use std::io::Write;
        let mut o = std::io::stdout().lock();
        let _ = writeln!(o, $($t)*);
        let _ = o.flush();
    }};
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("warn,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn")
        .init();
    let args = Args::parse("Human")?;
    let mut con = connect_retry(&args, &args.identity, 3).await?;
    wait_init(&mut con).await?;
    say!(
        "HUMAN joined channel \"{}\" (mute={})",
        args.channel,
        args.mute
    );

    let started = std::time::Instant::now();
    let deadline = Duration::from_secs(args.seconds);
    // SIGTERM ends the stay early *cleanly* (protocol disconnect, no ghost).
    let quit = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let q = Arc::clone(&quit);
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            if let Ok(mut s) = signal(SignalKind::terminate()) {
                while s.recv().await.is_some() {
                    q.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });
    }
    let mut voice: u64 = 0;
    let mut report = std::time::Instant::now();
    let mut stream_dead = false;
    while (started.elapsed() < deadline || args.seconds == 0) && !stream_dead {
        if quit.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let rem = if args.seconds == 0 {
            Duration::from_secs(3600)
        } else {
            deadline - started.elapsed()
        };
        let slice = rem.min(Duration::from_millis(500));
        // Scope the events borrow so `con` is free again afterwards.
        let (n, dead) = {
            let events = con.events().take_until(tokio::time::sleep(slice));
            futures::pin_mut!(events);
            let mut n = 0u64;
            let mut dead = false;
            while let Some(ev) = events.next().await {
                match ev {
                    Ok(StreamItem::Audio(_)) => n += 1,
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!("events ended {e}");
                        dead = true;
                        break;
                    }
                }
            }
            (n, dead)
        };
        voice += n;
        stream_dead = dead;
        if report.elapsed() >= Duration::from_secs(10) {
            report = std::time::Instant::now();
            say!("HUMAN-voicepkts={voice} t={:?}", started.elapsed());
        }
    }

    let _ = con.disconnect(DisconnectOptions::new());
    say!("HUMAN voicepkts_total={voice} stream_dead={stream_dead}");
    say!("HUMAN left");
    Ok(())
}
