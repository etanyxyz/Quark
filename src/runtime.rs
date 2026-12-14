//! Production assembly — the single copy of the bot's startup/shutdown
//! wiring, shared by `src/main.rs` and `examples/webbot.rs`.
//!
//! [`run_binary`] does the process bootstrap (dotenv, tracing, runtime);
//! [`run`] wires the components (audio pipeline, player actor, presence,
//! TS supervisor, chat, persistence, now-playing, web GUI) and runs until
//! SIGINT/SIGTERM, then saves state and shuts down cleanly.
//!
//! The `WEB-*` println markers below are grepped by the gate scripts —
//! keep them (and their spelling) intact.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

use crate::audio::settings::AudioSettings;
use crate::config::{ChannelTarget, Config, PresenceMode};
use crate::jellyfin::Jellyfin;
use crate::player::{
    AudioBackend, BackendThreads, Command, ConnStatus, JellyfinFetcher, Player, PlayerHandle,
};
use crate::ts::{
    ChannelSel, ChatCtx, SupervisorOpts, WebQuery, conn_chat_wiring, spawn_chat, spawn_presence,
    spawn_supervisor,
};
use crate::web;
use crate::{persist, ts};

/// Process bootstrap: load `.env` **first** so `RUST_LOG` and every config
/// key in it apply (the env filter is built afterwards — #9), initialise
/// tracing, build the fixed-size tokio runtime (PLAN §3: two workers) and
/// run the assembly until a shutdown signal arrives.
pub fn run_binary() -> Result<()> {
    let env = dotenvy::dotenv();
    init_tracing();
    if let Err(e) = &env {
        tracing::warn!(".env not loaded: {e}");
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("building tokio runtime")?;
    runtime.block_on(async {
        let cfg = Config::from_env()?;
        tracing::info!("quark starting");
        tracing::info!("config: {}", cfg.describe());
        std::fs::create_dir_all(&cfg.data_dir)?;
        run(&cfg).await
    })
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

/// Load a persisted TS identity or create + persist a new one. Lives in the
/// lib (not `examples/tscommon`) so the binary assembly has no example deps.
pub fn load_or_create_identity(path: &str) -> Result<tsclientlib::Identity> {
    let p = std::path::Path::new(path);
    if p.exists() {
        let data = std::fs::read_to_string(p)?;
        let id: tsclientlib::Identity =
            serde_json::from_str(&data).with_context(|| format!("bad identity file {path}"))?;
        tracing::info!("identity loaded from {path}");
        Ok(id)
    } else {
        let id = tsclientlib::Identity::create();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(p, serde_json::to_string_pretty(&id)?)
            .with_context(|| format!("cannot write identity file {path}"))?;
        tracing::info!("new identity created and saved to {path}");
        Ok(id)
    }
}

/// Wire every component and run until SIGINT/SIGTERM, then save state and
/// shut down cleanly.
pub async fn run(cfg: &Config) -> Result<()> {
    println!("WEB-config {}", cfg.describe());

    let jf = Arc::new(Jellyfin::connect_retry(cfg, 5, Duration::from_secs(3)).await?);

    // --- audio pipeline ---
    // Bounded pacer→supervisor channel (#37): the sink never blocks the
    // pacer. With the link gate set at the source (supervisor), a backlog
    // is already impossible; the bound is the safety net — under a
    // pathological stall the newest packet is dropped (audio glitch)
    // instead of memory growing without limit.
    let (ptx, prx) = tokio::sync::mpsc::channel(256);
    let link_up = Arc::new(AtomicBool::new(false));
    let l2 = Arc::clone(&link_up);
    let vol = cfg.default_volume as u32;
    // Live audio settings (whisper mode + codec quality), shared by the
    // pacer, supervisor, player actor and web UI; persisted state overrides
    // these at restore time.
    let settings = AudioSettings::new(cfg.audio_whisper, cfg.audio_bitrate_bps / 1000);
    let (backend, _bthreads): (AudioBackend, BackendThreads) =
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
            // Config::from_env already guarantees these in query mode (#8);
            // context() keeps the failure readable if that ever changes.
            let url = cfg
                .ts_query_url
                .clone()
                .context("TS_QUERY_URL required in query mode")?;
            let key = cfg
                .ts_query_api_key
                .clone()
                .context("TS_QUERY_API_KEY required in query mode")?;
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
                    ChannelTarget::Name(n) => ChannelSel::Name(n.clone()),
                    ChannelTarget::Id(i) => ChannelSel::Cid(*i as u64),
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

    // --- web SSO codes + public URL for the description ---
    let codes = Arc::new(web::CodeStore::new(Duration::from_secs(300)));
    let web_url = cfg.public_web_url();

    // --- chat commands ---
    let (chat_ev_tx, chat_ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let (chat_out_tx, chat_out_rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_chat(
        ChatCtx::new(
            player.clone(),
            Arc::clone(&jf),
            chat_wq.clone(),
            Some(Arc::clone(&codes)),
            Some(web_url.clone()),
        ),
        chat_ev_rx,
        chat_out_tx.clone(),
    );

    // --- restore persisted state (never autoplays) ---
    let state_path = cfg.state_path.clone();
    match persist::load(&jf, &state_path).await {
        Ok(Some(st)) => {
            tracing::info!(
                "persist: restoring {} track(s), current #{}, pos {:.1}s, was_playing={}",
                st.queue.len(),
                st.current,
                st.position,
                st.was_playing
            );
            persist::apply(&player, st)?;
        }
        Ok(None) => tracing::info!("persist: no saved state to restore"),
        Err(e) => tracing::warn!("persist: load failed: {e:#}"),
    }
    let _persist = persist::spawn_watcher(player.clone(), state_path.clone());

    // --- now-playing in TS (description + avatar) ---
    let avatar_on = std::env::var("TS_AVATAR").map(|v| v != "0").unwrap_or(true);
    ts::nowplaying::spawn(
        player.clone(),
        Arc::clone(&jf),
        chat_wq.clone(),
        cfg.ts_nickname.clone(),
        Some(web_url.clone()),
        avatar_on.then(|| chat_out_tx.clone()),
    );

    // --- TS connection supervisor ---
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
            // The supervisor owns this flag now (#37): it flips at the
            // session boundary, not from the snapshot poll below.
            link_up: Arc::clone(&link_up),
        },
        player.clone(),
        backend.clone(),
        prx,
        own_tx,
        Some(conn_chat_wiring(chat_ev_tx, chat_out_rx)),
    );

    // --- web GUI/API ---
    let _web = web::spawn(
        cfg,
        player.clone(),
        sup.clone(),
        Arc::clone(&jf),
        backend.clone(),
        Arc::clone(&codes),
        web_url.clone(),
        settings.clone(),
    )
    .await?;
    println!("WEB-listening http://{}", cfg.web_bind);

    // --- lifecycle: SIGTERM/SIGINT -> clean shutdown; presence forwarding ---
    let term = Arc::new(AtomicBool::new(false));
    {
        let t = Arc::clone(&term);
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            if let Ok(mut term_sig) = signal(SignalKind::terminate())
                && let Ok(mut int) = signal(SignalKind::interrupt())
            {
                loop {
                    tokio::select! {
                        _ = term_sig.recv() => {}
                        _ = int.recv() => {}
                    }
                    t.store(true, Ordering::Relaxed);
                }
            }
        });
    }
    let mut prev_conn = ConnStatus::Disconnected;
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
            // Printing only — the link gate itself is set by the
            // supervisor at the session boundary (#37).
            println!("WEB-conn {prev_conn:?} -> {:?}", s.connection);
            prev_conn = s.connection;
        }
    }

    // --- clean shutdown ---
    println!("WEB-shutdown-requested");
    if let Err(e) = persist::save_now(&player, &state_path) {
        tracing::warn!("persist: final save failed: {e:#}");
    }
    // Stop the audio stream first so the queue cannot race the teardown.
    let _ = player.send(Command::Stop);
    let st = player.snapshot();
    println!("WEB-final-state {:?}", st.state);
    sup.shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(10), sup_task).await;
    println!("WEB-supervisor-done");
    drop(player);
    println!("WEB-clean-shutdown");
    Ok(())
}
