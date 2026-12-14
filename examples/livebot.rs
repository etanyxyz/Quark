//! Phase 5 live assembly: Jellyfin fetcher + player actor + audio backend +
//! connection supervisor + presence, driven entirely by `.env` config.
//!
//!   ./target/release/examples/livebot [lifespan_secs]
//!
//! Emits GATE-* log lines the gate script asserts on. In query mode the bot
//! starts disconnected and only connects once a human shows up; in connected
//! mode (PRESENCE_MODE=connected) it stays up and only pauses/resumes.

mod tscommon;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::watch;

use quark::audio::settings::AudioSettings;
use quark::config::{Config, PresenceMode};
use quark::jellyfin::Jellyfin;
use quark::player::{
    AudioBackend, BackendThreads, Command, JellyfinFetcher, PlayState, Player, PlayerHandle,
};
use quark::ts::{SupervisorOpts, WebQuery, spawn_presence, spawn_supervisor};

use tscommon::load_or_create_identity;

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
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();
    dotenvy::dotenv().ok();
    let cfg = Config::from_env()?;
    let lifespan = std::env::args()
        .nth(1)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(90);
    say!("GATE-config {}", cfg.describe());

    // --- tracks for the first-connect autostart ---
    let jf = Arc::new(Jellyfin::connect_retry(&cfg, 5, Duration::from_secs(3)).await?);
    let albums = jf.albums(0, 1, None).await?;
    let album = albums.first().context("no albums")?;
    let mut tracks = jf.album_tracks(&album.id).await?;
    let cap = cfg.max_track_mb * 1_048_576;
    tracks.sort_by_key(|t| t.size_bytes.unwrap_or(u64::MAX));
    let tracks: Vec<_> = tracks
        .into_iter()
        .filter(|t| t.size_bytes.is_none_or(|s| s < cap))
        .take(2)
        .collect();
    anyhow::ensure!(tracks.len() == 2, "need two tracks");
    say!("GATE-tracks {:?} + {:?}", tracks[0].title, tracks[1].title);
    // PREWARM=1: read both originals once so the Jellyfin page cache is hot
    // before the timed gate windows. Cold hi-res FLAC reads (disk-bound,
    // ~70 s per 180 MB track) would otherwise masquerade as pipeline failures.
    if std::env::var("PREWARM").is_ok_and(|v| v == "1") {
        for t in &tracks {
            let t0 = std::time::Instant::now();
            match jf.audio(&t.id).await {
                Ok(b) => say!(
                    "GATE-prewarm {:?} {} MB in {:?}",
                    t.title,
                    b.len() / 1_048_576,
                    t0.elapsed()
                ),
                Err(e) => say!("GATE-prewarm {:?} failed: {e:#}", t.title),
            }
        }
    }

    // --- audio pipeline ---
    // Bounded pacer→supervisor channel (#37): try_send never blocks the
    // pacer; drop-newest under a pathological stall.
    let (ptx, prx) = tokio::sync::mpsc::channel(256);
    let link_up = Arc::new(AtomicBool::new(false));
    let l2 = Arc::clone(&link_up);
    let vol = cfg.default_volume as u32;
    let settings = AudioSettings::new(cfg.audio_whisper, cfg.audio_bitrate_bps / 1000);
    let (backend, threads): (AudioBackend, BackendThreads) =
        AudioBackend::spawn(settings.clone(), vol, move |pkt| {
            // Drop while the link is down; keep the pacer alive.
            if l2.load(Ordering::Relaxed) {
                let _ = ptx.try_send(pkt.to_vec());
            }
            true
        })?;
    let fetcher = Arc::new(JellyfinFetcher {
        jf: Arc::clone(&jf),
    });
    let (player, _ptask): (PlayerHandle, _) =
        Player::spawn(fetcher, backend.clone(), vol, settings.clone());

    // --- presence + supervisor ---
    let (own_tx, own_rx) = watch::channel::<Option<u64>>(None);
    let mut up_rx;
    let mut chat_wq: Option<Arc<WebQuery>> = None;
    let _up_keep; // must stay alive or changed() errors immediately
    match cfg.presence_mode {
        PresenceMode::Query => {
            let url = cfg.ts_query_url.clone().context("TS_QUERY_URL required")?;
            let key = cfg
                .ts_query_api_key
                .clone()
                .context("TS_QUERY_API_KEY required")?;
            let wq = Arc::new(WebQuery::new(&url, &key).with_bot_nick(&cfg.ts_nickname));
            chat_wq = Some(Arc::clone(&wq));
            up_rx = spawn_presence(
                wq,
                Duration::from_secs(cfg.idle_grace_secs),
                // ~5 s cadence (PLAN.md); the TS6 beta WebQuery listener
                // degrades under 1 s polling + connection churn.
                Duration::from_secs(5),
                own_rx,
                match &cfg.ts_channel {
                    quark::config::ChannelTarget::Name(n) => quark::ts::ChannelSel::Name(n.clone()),
                    quark::config::ChannelTarget::Id(i) => quark::ts::ChannelSel::Cid(*i as u64),
                },
            );
            _up_keep = None;
        }
        PresenceMode::Connected => {
            drop(own_rx);
            let (t, r) = watch::channel(true);
            up_rx = r;
            _up_keep = Some(t);
        }
    }
    let identity = load_or_create_identity(
        cfg.ts_identity_path
            .to_str()
            .context("identity path not utf-8")?,
    )?;
    // Chat commands (PLAN Phase 7): the worker holds the player + Jellyfin,
    // the supervisor ferries messages/commands over the live connection.
    // --- Phase 11: web SSO codes + public URL for the description ---
    let codes = std::sync::Arc::new(quark::web::CodeStore::new(Duration::from_secs(300)));
    let web_url = cfg.public_web_url();

    let (chat_ev_tx, chat_ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let (chat_out_tx, chat_out_rx) = tokio::sync::mpsc::unbounded_channel();
    quark::ts::spawn_chat(
        quark::ts::ChatCtx::new(
            player.clone(),
            Arc::clone(&jf),
            chat_wq.clone(),
            Some(std::sync::Arc::clone(&codes)),
            Some(web_url.clone()),
        ),
        chat_ev_rx,
        chat_out_tx.clone(),
    );
    // --- Phase 8: restore persisted state (never autoplays) ---
    let state_path = cfg.state_path.clone();
    match quark::persist::load(&jf, &state_path).await {
        Ok(Some(st)) => {
            tracing::info!(
                "persist: restoring {} track(s), current #{}, pos {:.1}s, was_playing={}",
                st.queue.len(),
                st.current,
                st.position,
                st.was_playing
            );
            quark::persist::apply(&player, st)?;
        }
        Ok(None) => tracing::info!("persist: no saved state to restore"),
        Err(e) => tracing::warn!("persist: load failed: {e:#}"),
    }
    let _persist = quark::persist::spawn_watcher(player.clone(), state_path.clone());

    // --- Phase 9: now-playing in TS (description + avatar) ---
    let avatar_on = std::env::var("TS_AVATAR").map(|v| v != "0").unwrap_or(true);
    quark::ts::nowplaying::spawn(
        player.clone(),
        Arc::clone(&jf),
        chat_wq.clone(),
        cfg.ts_nickname.clone(),
        Some(web_url.clone()),
        avatar_on.then(|| chat_out_tx.clone()),
    );

    let (sup, sup_task) = spawn_supervisor(
        SupervisorOpts {
            host: cfg.ts_host.clone(),
            port: cfg.ts_port,
            nickname: cfg.ts_nickname.clone(),
            identity,
            server_password: cfg.ts_server_password.clone(),
            channel: cfg.ts_channel.clone(),
            channel_password: cfg.ts_channel_password.clone(),
            mode: cfg.presence_mode,
            resume_on_return: cfg.resume_on_return,
            music_codec: cfg.music_codec,
            settings: settings.clone(),
            idle_grace: Duration::from_secs(cfg.idle_grace_secs),
            // Link gate owned by the supervisor (#37); the gate watcher
            // below keeps printing GATE-conn but no longer stores the flag.
            link_up: Arc::clone(&link_up),
        },
        player.clone(),
        backend.clone(),
        prx,
        own_tx,
        Some(quark::ts::conn_chat_wiring(chat_ev_tx, chat_out_rx)),
    );

    // --- gate watcher: presence forwarding + snapshot assertions ---
    let mut state_rx = player.subscribe();
    let started = std::time::Instant::now();
    // SIGTERM (pkill default) also ends the run through the clean path.
    let term = Arc::new(AtomicBool::new(false));
    {
        let t = Arc::clone(&term);
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            if let Ok(mut term) = signal(SignalKind::terminate())
                && let Ok(mut int) = signal(SignalKind::interrupt())
            {
                loop {
                    tokio::select! {
                        _ = term.recv() => {}
                        _ = int.recv() => {}
                    }
                    t.store(true, Ordering::Relaxed);
                }
            }
        });
    }
    let mut prev_conn = quark::player::ConnStatus::Disconnected;
    let mut prev_state = PlayState::Stopped;
    let mut ever_connected = false;
    let mut played = false;
    let mut ticks = 0u32;

    loop {
        if started.elapsed() >= Duration::from_secs(lifespan) || term.load(Ordering::Relaxed) {
            break;
        }
        tokio::select! {
            u = up_rx.changed() => match u {
                Ok(()) => {
                    let want = *up_rx.borrow_and_update();
                    say!("GATE-presence want_up={want} t={:?}", started.elapsed());
                    sup.set_want_up(want);
                }
                Err(_) => break,
            },
            c = state_rx.changed() => {
                if c.is_err() { break }
            }
            _ = tokio::time::sleep(Duration::from_millis(400)) => {}
        }
        ticks += 1;
        let s = player.snapshot();
        if ticks.is_multiple_of(10)
            && s.connection == quark::player::ConnStatus::Connected
            && s.state != PlayState::Stopped
        {
            say!(
                // track= carries the audible track's title so the gate
                // scripts can assert same-track resume across outages
                // (IMP-27); appended after q= so existing pos/state
                // regexes keep matching.
                "GATE-alive state={:?} pos={:?} q={} track={:?} t={:?}",
                s.state,
                s.position,
                s.queue.len(),
                s.current.as_ref().map(|e| e.track.title.clone()),
                started.elapsed()
            );
        }
        if s.connection != prev_conn {
            // Printing/asserting only — the link gate is set by the
            // supervisor at the session boundary (#37).
            say!(
                "GATE-conn {prev_conn:?} -> {:?} t={:?}",
                s.connection,
                started.elapsed()
            );
            if s.connection == quark::player::ConnStatus::Connected {
                ever_connected = true;
                if !played {
                    player.send(Command::Play {
                        tracks: tracks.clone(),
                        start: 0,
                    })?;
                    played = true;
                    say!("GATE-play-sent t={:?}", started.elapsed());
                }
            } else if prev_conn == quark::player::ConnStatus::Connected {
                say!(
                    "GATE-queue-intact len={} current={:?}",
                    s.queue.len(),
                    s.current.as_ref().map(|e| e.track.title.clone())
                );
            }
            prev_conn = s.connection;
        }
        // Connected-mode pause/resume observation: edge-triggered so every
        // pause/resume cycle in a run gets logged, not just the first.
        if ever_connected && s.connection == quark::player::ConnStatus::Connected {
            if s.state == PlayState::Paused && prev_state != PlayState::Paused {
                say!(
                    "GATE-autopaused pos={:?} t={:?}",
                    s.position,
                    started.elapsed()
                );
            }
            if prev_state == PlayState::Paused && s.state == PlayState::Playing {
                say!(
                    "GATE-resumed pos={:?} t={:?}",
                    s.position,
                    started.elapsed()
                );
            }
        }
        prev_state = s.state;
    }

    // --- clean shutdown ---
    say!("GATE-shutdown-requested t={:?}", started.elapsed());
    sup.shutdown();
    let stopped = tokio::time::timeout(Duration::from_secs(10), sup_task)
        .await
        .map(|r| r.is_ok());
    say!("GATE-supervisor-task-done ok={stopped:?}");
    drop(player);
    let stats = threads.shutdown();
    say!(
        "GATE-clean-shutdown packets_sent={} underrun_frames={}",
        stats.sent,
        stats.underrun_frames
    );
    Ok(())
}
