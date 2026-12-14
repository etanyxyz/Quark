//! End-to-end Phase 3 demo: fetch a REAL Jellyfin track, decode it through
//! the bot's audio pipeline and stream it into the test TeamSpeak server.
//! Pair with the probe client (run the probe first):
//!
//!   cargo run --release --example probe  -- 127.0.0.1:9987 --channel Music --seconds 12 --no-tone &
//!   cargo run --release --example play   -- 127.0.0.1:9987 --channel Music --seconds 10 --query "Crazy"
//!
//! Flags: --query <term> pick by search, --gapless play two tracks back to
//! back, --start <secs> seek before playing, --volume 0..100.

mod tscommon;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use futures::prelude::*;
use tsproto_packets::packets::{AudioData, CodecType, OutAudio};

use quark::audio::encoder::OpusEncoder;
use quark::audio::pacer::{self, PacerControls};
use quark::audio::ring::PcmRing;
use quark::audio::source::{self, EncodedFile};
use quark::config::Config;
use quark::jellyfin::Jellyfin;
use quark::jellyfin::models::Track;

use tscommon::{Args, load_or_create_identity, wait_init};

struct Play {
    query: Option<String>,
    gapless: bool,
    start: f64,
    volume: u32,
}

fn play_args() -> Play {
    let mut p = Play {
        query: None,
        gapless: false,
        start: 0.0,
        volume: 60,
    };
    let mut argv = std::env::args().skip(1);
    while let Some(k) = argv.next() {
        match k.as_str() {
            "--query" => p.query = argv.next(),
            "--start" => p.start = argv.next().and_then(|v| v.parse().ok()).unwrap_or(0.0),
            "--volume" => p.volume = argv.next().and_then(|v| v.parse().ok()).unwrap_or(60),
            "--gapless" => p.gapless = true,
            _ => {}
        }
    }
    p
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("info,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn")
        .init();
    let args = Args::parse("PlayBot")?;
    let pa = play_args();
    dotenvy::dotenv().ok();
    let cfg = Config::from_env()?;

    // --- pick + fetch tracks (prefetch happens implicitly: we buffer fully) ---
    let jf = Jellyfin::connect(&cfg).await?;
    let mut candidates: Vec<Track> = if let Some(q) = &pa.query {
        jf.search(q, 0, 10).await?
    } else {
        let albums = jf.albums(0, 1, None).await?;
        let a = albums.first().context("no albums")?;
        jf.album_tracks(&a.id).await?
    };
    let cap = cfg.max_track_mb * 1_048_576;
    candidates.sort_by_key(|t| t.size_bytes.unwrap_or(u64::MAX));
    let want = if pa.gapless { 2 } else { 1 };
    let picks: Vec<Track> = candidates
        .into_iter()
        .filter(|t| t.size_bytes.is_none_or(|s| s < cap) && t.duration.as_secs() > 5)
        .take(want)
        .collect();
    anyhow::ensure!(!picks.is_empty(), "no playable track found");
    for t in &picks {
        println!(
            "pick: {:?} by {:?} {:?} {:?}",
            t.title, t.artists, t.duration, t.container
        );
    }
    let files: Vec<EncodedFile> =
        futures::future::try_join_all(picks.iter().map(|t| source::fetch(&jf, t))).await?;
    for f in &files {
        println!(
            "fetched {} MB{}",
            f.data.len() / 1_048_576,
            if f.transcoded { " (transcoded)" } else { "" }
        );
    }

    // --- TeamSpeak connection ---
    let id = load_or_create_identity("data/play-identity.json")?;
    let mut con = tscommon::connect(&args, id)?;
    wait_init(&mut con).await?;

    // --- pipeline ---
    let ring = Arc::new(PcmRing::standard());
    let controls = PacerControls::new(pa.volume);
    let dec_stop = Arc::new(AtomicBool::new(false));

    // packets -> main task -> connection
    let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let enc = OpusEncoder::new(quark::audio::encoder::App::Audio, 128_000)?;
    let settings = quark::audio::settings::AudioSettings::new(false, 128);
    let pacer_h = pacer::spawn(
        Arc::clone(&ring),
        controls.clone(),
        enc,
        settings,
        move |pkt| ptx.send(pkt.to_vec()).is_ok(),
    );

    // decoder thread: fill the ring back-to-back (gapless) until all done
    let rc = Arc::clone(&ring);
    let dstop = Arc::clone(&dec_stop);
    let decoder_h = std::thread::spawn(move || {
        let mut total = 0usize;
        for f in &files {
            if dstop.load(Ordering::Relaxed) {
                break;
            }
            match source::decode_to_ring(f, 0.0, &rc, &dstop) {
                Ok(s) => {
                    total += s.frames;
                    println!(
                        "decoded {} frames{} in {:?}",
                        s.frames,
                        if s.aborted { " (aborted)" } else { "" },
                        "pipeline"
                    );
                }
                Err(e) => println!("DECODE FAIL: {e}"),
            }
            if dstop.load(Ordering::Relaxed) {
                break;
            }
        }
        total
    });

    // main loop: forward packets, pump events, honour --seconds and --start
    if pa.start > 0.0 {
        println!(
            "NOTE: --start {start} applies to the demo seek below",
            start = pa.start
        );
    }
    let started = std::time::Instant::now();
    let deadline = Duration::from_secs(args.seconds);
    let mut sent = 0u64;
    'outer: loop {
        let events = con
            .events()
            .try_for_each(|_e| future::ready(Ok::<(), tsclientlib::Error>(())));
        tokio::select! {
            p = prx.recv() => {
                match p {
                    Some(bytes) => {
                        let pkt = OutAudio::new(&AudioData::C2S {
                            id: 0,
                            codec: CodecType::OpusVoice,
                            data: &bytes,
                        });
                        con.send_audio(pkt)?;
                        sent += 1;
                    }
                    None => break 'outer,
                }
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(started + deadline)) => {
                break 'outer;
            }
            r = events => {
                tracing::warn!("event stream closed: {r:?}");
                break 'outer;
            }
        }
    }

    // end marker + shutdown
    let last = OutAudio::new(&AudioData::C2S {
        id: 0,
        codec: CodecType::OpusVoice,
        data: &[],
    });
    let _ = con.send_audio(last);
    controls.stop();
    dec_stop.store(true, Ordering::Relaxed);
    let stats = pacer_h.join().expect("pacer thread");
    let frames = decoder_h.join().unwrap_or(0);
    println!(
        "PLAY DONE sent={sent} decoded_frames={frames} underruns={} max_late={}ms",
        stats.underrun_frames, stats.max_lateness_ms
    );
    let _ = con.disconnect(tsclientlib::DisconnectOptions::new());
    tokio::time::sleep(Duration::from_millis(1100)).await; // let it flush (Phase 1 rule)
    Ok(())
}
