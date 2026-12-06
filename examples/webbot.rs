//! Phase 6 assembly: the full bot (pipeline + supervisor + presence) with the
//! web GUI/API attached. Runs until SIGTERM.
//!
//!   ./target/release/examples/webbot
//!
//! Unlike livebot there is no autostart: the queue is driven through the web
//! API, which is exactly what the Phase 6 gate exercises.

mod tscommon;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::watch;

use quark::audio::settings::AudioSettings;
use quark::config::{Config, PresenceMode};
use quark::jellyfin::Jellyfin;
use quark::player::{AudioBackend, BackendThreads, Command, JellyfinFetcher, Player, PlayerHandle};
use quark::ts::{SupervisorOpts, WebQuery, spawn_presence, spawn_supervisor};
use quark::web;

use tscommon::load_or_create_identity;

#[tokio::main]
async fn main() -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        "info,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn".into()
    });
    tracing_subscriber::fmt().with_env_filter(filter).init();
    dotenvy::dotenv().ok();
    let cfg = Config::from_env()?;
    println!("WEB-config {}", cfg.describe());

    let jf = Arc::new(Jellyfin::connect_retry(&cfg, 5, Duration::from_secs(3)).await?);

    // audio pipeline
    let (ptx, prx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let link_up = Arc::new(AtomicBool::new(false));
    let l2 = Arc::clone(&link_up);
    let vol = cfg.default_volume as u32;
    // Live audio settings (whisper mode + codec quality), shared by the
    // pacer, supervisor, player actor and web UI; persisted state overrides
    // these at restore time.
    let settings = AudioSettings::new(cfg.audio_whisper, cfg.audio_bitrate_bps / 1000);
    let (backend, _bthreads): (AudioBackend, BackendThreads) =
        AudioBackend::spawn(settings.clone(), vol, move |pkt| {
            if l2.load(Ordering::Relaxed) {
                let _ = ptx.send(pkt.to_vec());
            }
            true
        })?;
    let fetcher = Arc::new(JellyfinFetcher { jf: Arc::clone(&jf) });
    let (player, _ptask): (PlayerHandle, _) =
        Player::spawn(fetcher, backend.clone(), vol, settings.clone());

    // presence + supervisor
    let (own_tx, own_rx) = watch::channel::<Option<u64>>(None);
    let mut up_rx;
    let mut chat_wq: Option<Arc<WebQuery>> = None;
    let _up_keep;
    match cfg.presence_mode {
        PresenceMode::Query => {
            let url = cfg.ts_query_url.clone().expect("TS_QUERY_URL");
            let key = cfg.ts_query_api_key.clone().expect("TS_QUERY_API_KEY");
            let wq = Arc::new(WebQuery::new(&url, &key).with_bot_nick(&cfg.ts_nickname));
            chat_wq = Some(Arc::clone(&wq));
            up_rx = spawn_presence(
                wq,
                Duration::from_secs(cfg.idle_grace_secs),
                Duration::from_secs(5),
                own_rx,
                match &cfg.ts_channel {
                    quark::config::ChannelTarget::Name(n) => {
                        quark::ts::ChannelSel::Name(n.clone())
                    }
                    quark::config::ChannelTarget::Id(i) => {
                        quark::ts::ChannelSel::Cid(*i as u64)
                    }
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
        cfg.ts_identity_path.to_str().expect("identity path not utf-8"),
    )?;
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
                st.queue.len(), st.current, st.position, st.was_playing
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
        },
        player.clone(),
        backend.clone(),
        prx,
        own_tx,
        Some(quark::ts::conn_chat_wiring(chat_ev_tx, chat_out_rx)),
    );

    // web GUI/API
    let _web = web::spawn(
        &cfg,
        player.clone(),
        sup.clone(),
        Arc::clone(&jf),
        backend.clone(),
        std::sync::Arc::clone(&codes),
        web_url.clone(),
        settings.clone(),
    )
    .await?;
    println!("WEB-listening http://{}", cfg.web_bind);

    // lifecycle: SIGTERM -> clean shutdown; periodic alive marker.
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
    loop {
        if term.load(Ordering::Relaxed) {
            break;
        }
        tokio::select! {
            u = up_rx.changed() => match u {
                Ok(()) => sup.set_want_up(*up_rx.borrow_and_update()),
                Err(_) => break,
            },
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
        let s = player.snapshot();
        if s.connection != prev_conn {
            link_up.store(
                s.connection == quark::player::ConnStatus::Connected,
                Ordering::Relaxed,
            );
            println!("WEB-conn {prev_conn:?} -> {:?}", s.connection);
            prev_conn = s.connection;
        }
    }

    println!("WEB-shutdown-requested");
    if let Err(e) = quark::persist::save_now(&player, &state_path) {
        tracing::warn!("persist: final save failed: {e:#}");
    }
    // Stop the audio stream first so the queue cannot race the teardown.
    let _ = player.send(Command::Stop);
    let st = player.snapshot();
    println!("WEB-final-state {:?}", st.state);
    let _ = player.subscribe();
    sup.shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(10), sup_task).await;
    println!("WEB-supervisor-done");
    drop(player);
    println!("WEB-clean-shutdown");
    Ok(())
}
