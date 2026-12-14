//! Phase 4 end-to-end: the Player actor playing a real Jellyfin album into
//! the TS6 test server with a scripted command sequence:
//! play → pause → resume → next → enqueue → next → volume/repeat-all.
//!
//!   cargo run --release --example probe  -- 127.0.0.1:9987 --channel Music \
//!       --seconds 55 --no-tone --max-big-gaps 4
//!   cargo run --release --example player -- 127.0.0.1:9987 --channel Music
//!
//! Steps advance on observed effects (snapshot predicates), not fixed times,
//! because the first audible byte depends on a real Jellyfin fetch. Expected
//! silences: the pause step and each manual `next` onto an un-prefetched
//! track; the probe tolerates them via --max-big-gaps.

mod tscommon;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures::prelude::*;
use tsclientlib::DisconnectOptions;
use tsproto_packets::packets::{AudioData, CodecType, OutAudio};

use quark::audio::settings::AudioSettings;
use quark::config::Config;
use quark::jellyfin::Jellyfin;
use quark::player::{
    AudioBackend, BackendThreads, Command, EnqueueMode, JellyfinFetcher, PlayState, Player,
    PlayerHandle, RepeatMode, Snapshot,
};

use tscommon::{Args, load_or_create_identity, wait_init};

// ---- step predicates ------------------------------------------------------

fn audible(s: &Snapshot, _b: &Snapshot) -> bool {
    s.state == PlayState::Playing && s.position > Duration::from_millis(800)
}
fn paused(s: &Snapshot, _b: &Snapshot) -> bool {
    s.state == PlayState::Paused
}
fn resumed(s: &Snapshot, b: &Snapshot) -> bool {
    s.state == PlayState::Playing && s.position > b.position + Duration::from_millis(700)
}
fn switched(s: &Snapshot, b: &Snapshot) -> bool {
    let cur = s.current.as_ref().map(|e| e.id);
    let was = b.current.as_ref().map(|e| e.id);
    cur.is_some() && cur != was && s.position < Duration::from_secs(3)
}
fn queue_grew(s: &Snapshot, b: &Snapshot) -> bool {
    s.queue.len() == b.queue.len() + 1
}
fn vol_repeat(s: &Snapshot, _b: &Snapshot) -> bool {
    s.volume == 90 && s.repeat == RepeatMode::All
}

struct Step {
    name: &'static str,
    cmds: Vec<Command>,
    min: Duration,
    max: Duration,
    done: fn(&Snapshot, &Snapshot) -> bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("info,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn")
        .init();
    let args = Args::parse("PlayerBot")?;
    dotenvy::dotenv().ok();
    let cfg = Config::from_env()?;

    // --- tracks: first album, take up to 3 playable tracks ---
    let jf = Jellyfin::connect(&cfg).await?;
    let albums = jf.albums(0, 1, None).await?;
    let album = albums.first().context("no albums")?;
    let mut tracks = jf.album_tracks(&album.id).await?;
    let cap = cfg.max_track_mb * 1_048_576;
    tracks.sort_by_key(|t| t.size_bytes.unwrap_or(u64::MAX));
    let tracks: Vec<_> = tracks
        .into_iter()
        .filter(|t| t.size_bytes.is_none_or(|s| s < cap) && t.duration.as_secs() > 5)
        .take(3)
        .collect();
    anyhow::ensure!(tracks.len() >= 2, "need >= 2 tracks, got {}", tracks.len());
    for (i, t) in tracks.iter().enumerate() {
        println!("track {}: {:?} [{:?}]", i + 1, t.title, t.duration);
    }

    // --- TeamSpeak connection ---
    let id = load_or_create_identity("data/player-identity.json")?;
    let mut con = tscommon::connect(&args, id)?;
    wait_init(&mut con).await?;

    // --- pipeline: actor + backend (sink -> channel -> main task -> con) ---
    let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let settings = AudioSettings::new(false, 128);
    let (backend, threads): (AudioBackend, BackendThreads) =
        AudioBackend::spawn(settings.clone(), 70, move |pkt| {
            ptx.send(pkt.to_vec()).is_ok()
        })?;
    let fetcher = Arc::new(JellyfinFetcher { jf: Arc::new(jf) });
    let (player, _task): (PlayerHandle, _) = Player::spawn(fetcher, backend.clone(), 70, settings);

    // --- script ---
    let script = [
        Step {
            name: "play",
            cmds: vec![Command::Play {
                tracks: tracks.clone(),
                start: 0,
            }],
            min: Duration::from_secs(2),
            max: Duration::from_secs(30),
            done: audible,
        },
        Step {
            name: "pause",
            cmds: vec![Command::Pause],
            min: Duration::from_millis(800),
            max: Duration::from_secs(6),
            done: paused,
        },
        Step {
            name: "resume",
            cmds: vec![Command::Resume],
            min: Duration::from_millis(500),
            max: Duration::from_secs(10),
            done: resumed,
        },
        Step {
            name: "next",
            cmds: vec![Command::Next],
            min: Duration::from_secs(1),
            max: Duration::from_secs(30),
            done: switched,
        },
        Step {
            name: "enqueue-next",
            cmds: vec![Command::Enqueue {
                tracks: vec![tracks.last().unwrap().clone()],
                mode: EnqueueMode::Next,
            }],
            min: Duration::from_millis(300),
            max: Duration::from_secs(5),
            done: queue_grew,
        },
        Step {
            name: "next-again",
            cmds: vec![Command::Next],
            min: Duration::from_secs(1),
            max: Duration::from_secs(30),
            done: switched,
        },
        Step {
            name: "volume+repeat-all",
            cmds: vec![
                Command::Volume { percent: 90 },
                Command::Repeat {
                    mode: RepeatMode::All,
                },
            ],
            min: Duration::from_millis(300),
            max: Duration::from_secs(5),
            done: vol_repeat,
        },
    ];
    // Keep streaming until this wall-clock deadline so the probe's full
    // window is covered even after the script finishes.
    let keep_until = Duration::from_secs(48);

    let mut step_idx = 0usize;
    let mut cmds_sent = false;
    let mut step_start = tokio::time::Instant::now();
    let mut base = player.snapshot();
    let mut failures: Vec<&str> = Vec::new();
    let mut sent = 0u64;
    let mut last_pos = Duration::ZERO;
    let mut pos_moved = 0u32;

    let script_start = tokio::time::Instant::now();
    let mut drive = tokio::time::interval(Duration::from_millis(50));
    drive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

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
            r = events => { tracing::warn!("events closed: {r:?}"); break 'outer; }
            _ = drive.tick() => {
                if step_idx < script.len() {
                    let st = &script[step_idx];
                    if !cmds_sent {
                        for c in &st.cmds {
                            player.send(c.clone())?;
                        }
                        cmds_sent = true;
                    }
                    let s = player.snapshot();
                    let el = step_start.elapsed();
                    if (el >= st.min && (st.done)(&s, &base)) || el >= st.max {
                        let ok = (st.done)(&s, &base);
                        println!(
                            "script {} {}: state={:?} current={:?} pos={:?} vol={} q={}",
                            st.name,
                            if ok { "ok" } else { "TIMEOUT" },
                            s.state,
                            s.current.as_ref().map(|e| e.track.title.clone()),
                            s.position,
                            s.volume,
                            s.queue.len(),
                        );
                        if !ok {
                            failures.push(st.name);
                        }
                        step_idx += 1;
                        cmds_sent = false;
                        step_start = tokio::time::Instant::now();
                        base = s;
                    }
                } else if script_start.elapsed() >= keep_until {
                    break 'outer;
                }
                let s = player.snapshot();
                if s.state == PlayState::Playing && s.position > last_pos {
                    pos_moved += 1;
                }
                last_pos = s.position;
            }
        }
    }

    let s = player.snapshot();
    println!(
        "script done: failures={failures:?} state={:?} current={:?} position_moved_samples={pos_moved} packets={sent}",
        s.state,
        s.current.as_ref().map(|e| e.track.title.clone()),
    );
    let _ = con.disconnect(DisconnectOptions::new());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    drop(player);
    let stats = threads.shutdown();
    println!("PLAYER DONE (underrun_frames={})", stats.underrun_frames);
    if !failures.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}
