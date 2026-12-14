//! Connection supervisor (PLAN.md Phase 5).
//!
//! Owns the tsclientlib [`Connection`] lifecycle: connect + join home channel
//! when presence says the bot should be up, run the session (forward Opus
//! packets, pump events, watch for shutdown / presence going down), and
//! reconnect with exponential backoff (cap 60 s) on failures. Clean shutdown
//! flushes the audio threads like the Phase 1/3 examples do.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::prelude::*;
use tokio::sync::{mpsc, watch};
use ts_bookkeeping::events::Event;
use tsclientlib::{Connection, DisconnectOptions, Identity, MessageTarget, StreamItem};
use tsproto_packets::packets::{
    AudioData, CodecType, Direction, Flags, OutAudio, OutCommand, PacketType,
};
use tsproto_types::ClientId;

use crate::audio::settings::AudioSettings;
use crate::config::{ChannelTarget, PresenceMode};
use crate::player::{AudioBackend, Command, ConnStatus, PlayerHandle, Presence};
use crate::ts::chat::{ChatEvent, ChatReply};

/// Backoff sequence bounds (PLAN.md: exponential, cap 60 s).
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Floor for retries while the server reports us banned (see `run`).
const BACKOFF_BAN: Duration = Duration::from_secs(20);
/// Occupancy poll rate in connected mode (local data, cheap).
const OCCUPANCY_TICK: Duration = Duration::from_secs(1);

pub struct SupervisorOpts {
    pub host: String,
    pub port: u16,
    pub nickname: String,
    pub identity: Identity,
    pub server_password: Option<String>,
    pub channel: ChannelTarget,
    pub channel_password: Option<String>,
    pub mode: PresenceMode,
    pub resume_on_return: bool,
    /// True: stereo "Opus Music" codec (music bot); false: mono Opus Voice.
    pub music_codec: bool,
    /// Live output settings: whisper mode wraps frames as channel whispers
    /// (TS6 allows 9000-byte whisper packets vs 500 for normal voice).
    pub settings: AudioSettings,
    /// Query mode only: seconds without humans before the bot may disconnect
    /// (presence task decides; the supervisor honours `up` flips).
    pub idle_grace: Duration,
    /// Link-state flag owned by the supervisor (#37): `true` from the moment
    /// the session is live, `false` the moment it ends. The pacer's sink
    /// reads it to gate encoding — set at the source, not polled from a
    /// snapshot loop, so no stale audio can pile up between disconnect and
    /// gate flip.
    pub link_up: Arc<AtomicBool>,
}

/// Chat plumbing handed to the supervisor: inbound commands go in `events`,
/// outbound replies are read from `replies` and sent on the live connection.
pub struct ChatWiring {
    pub events: mpsc::UnboundedSender<ChatEvent>,
    pub replies: mpsc::UnboundedReceiver<ChatReply>,
}

/// Build the supervisor-side chat plumbing from the assembly's channels.
/// Re-exported at [`crate::ts::conn_chat_wiring`] so callers keep the old path.
pub fn conn_chat_wiring(
    events: mpsc::UnboundedSender<ChatEvent>,
    replies: mpsc::UnboundedReceiver<ChatReply>,
) -> ChatWiring {
    ChatWiring { events, replies }
}

/// Handle to steer the supervisor from outside.
#[derive(Clone)]
pub struct SupervisorHandle {
    up: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    /// Manual override from the web GUI: -1 = follow presence, 0 = force down,
    /// 1 = force up. Overrides stay until replaced (or cleared).
    manual: Arc<std::sync::atomic::AtomicI8>,
    /// Generation counter bumped by every intent change (#33). The
    /// supervisor's idle path blocks on a receiver of this instead of
    /// polling; `watch` holds the current value, so a change landing
    /// mid-announce cannot be missed.
    intent: watch::Sender<u64>,
}

impl SupervisorHandle {
    /// Presence engine: ask the bot to be connected (query mode).
    pub fn set_want_up(&self, v: bool) {
        self.up.store(v, Ordering::SeqCst);
        self.bump_intent();
    }

    /// Web override: `Some(true)` stay up, `Some(false)` stay down,
    /// `None` hand control back to presence.
    pub fn set_override(&self, v: Option<bool>) {
        let code = match v {
            None => -1,
            Some(false) => 0,
            Some(true) => 1,
        };
        self.manual.store(code, Ordering::SeqCst);
        self.bump_intent();
    }

    /// Wake anyone blocked in [`SupervisorHandle::intent_rx`]. Bumping the
    /// generation (rather than sending the intent itself) keeps every wake
    /// distinct even when the value did not change.
    fn bump_intent(&self) {
        let g = *self.intent.borrow();
        let _ = self.intent.send(g.wrapping_add(1));
    }

    /// Subscribe to intent changes (#33): one receiver per waiting task.
    pub fn intent_rx(&self) -> watch::Receiver<u64> {
        self.intent.subscribe()
    }

    pub fn override_state(&self) -> Option<bool> {
        match self.manual.load(Ordering::SeqCst) {
            -1 => None,
            0 => Some(false),
            _ => Some(true),
        }
    }

    /// Effective up/down intent (override wins over presence).
    pub fn want_up(&self) -> bool {
        match self.override_state() {
            Some(v) => v,
            None => self.up.load(Ordering::SeqCst),
        }
    }

    /// Request a clean exit (the session tears down, then the task returns).
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.up.store(false, Ordering::SeqCst);
        self.set_override(Some(false));
    }
    pub fn shutdown_requested(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }
}

/// Spawn the supervisor. `audio_rx` carries Opus packets from the pacer sink
/// (bounded — the sink never blocks; see the assembly's `try_send`);
/// the `own_dbid` sender reports the bot's client database id to the presence
/// poller so it can exclude itself.
pub fn spawn_supervisor(
    opts: SupervisorOpts,
    player: PlayerHandle,
    backend: AudioBackend,
    mut audio_rx: mpsc::Receiver<Vec<u8>>,
    own_dbid_tx: watch::Sender<Option<u64>>,
    chat: Option<ChatWiring>,
) -> (SupervisorHandle, tokio::task::JoinHandle<()>) {
    let handle = SupervisorHandle {
        up: Arc::new(AtomicBool::new(opts.mode == PresenceMode::Connected)),
        shutdown: Arc::new(AtomicBool::new(false)),
        manual: Arc::new(std::sync::atomic::AtomicI8::new(-1)),
        intent: watch::channel(0).0,
    };
    let ctl = handle.clone();
    let task = tokio::spawn(async move {
        run(opts, ctl, player, backend, &mut audio_rx, own_dbid_tx, chat).await;
    });
    (handle, task)
}

/// Count humans in the same channel as the bot, using local bookkeeping.
fn humans_in_channel(con: &Connection) -> u64 {
    let Ok(state) = con.get_state() else {
        return 0;
    };
    let Some(mine) = state.clients.get(&state.own_client) else {
        return 0;
    };
    let chan = mine.channel;
    state
        .clients
        .values()
        .filter(|c| {
            c.channel == chan
                && c.client_type == tsclientlib::ClientType::Normal
                && c.id != state.own_client
        })
        .count() as u64
}

/// What ended a connection attempt — the input to the backoff ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkEnd {
    /// Presence said "no humans": idle, no retry pressure.
    WantedDown,
    /// The link *was* up but dropped — see [`advance_backoff`].
    Lost,
    /// The connect attempt itself failed: escalate.
    Failed,
    /// Server flood protection answered: slow down to the ban floor.
    Banned,
}

/// Pure backoff ladder (#27: extracted from `run` so the reset semantics of
/// #3 are unit-testable). Returns `(sleep before the next attempt, backoff
/// state after it)`.
///
/// `Lost` resets to the minimum: the server was alive moments ago, so retry
/// promptly — resetting here also un-ratchets the ladder after every
/// successful run; without it, connected mode walked up to the 60 s cap on
/// transient blips and never came back down (#3).
fn advance_backoff(cur: Duration, end: LinkEnd) -> (Duration, Duration) {
    match end {
        LinkEnd::WantedDown => (Duration::ZERO, BACKOFF_MIN),
        LinkEnd::Lost => (BACKOFF_MIN, BACKOFF_MIN),
        LinkEnd::Failed => (cur, (cur * 2).min(BACKOFF_MAX)),
        LinkEnd::Banned => {
            let slept = cur.max(BACKOFF_BAN);
            (slept, (slept * 2).min(BACKOFF_MAX))
        }
    }
}

async fn run(
    opts: SupervisorOpts,
    ctl: SupervisorHandle,
    player: PlayerHandle,
    backend: AudioBackend,
    audio_rx: &mut mpsc::Receiver<Vec<u8>>,
    own_dbid_tx: watch::Sender<Option<u64>>,
    mut chat: Option<ChatWiring>,
) {
    let mut backoff = BACKOFF_MIN;
    // #33: one receiver for the idle wait; the handle keeps the sender
    // alive for the whole task, so `changed()` only errs if the handle is
    // dropped from every owner.
    let mut intent_rx = ctl.intent_rx();
    // #33: the down state is announced on the *edge* only — presence flips
    // a few times a day, not at the poll rate.
    let mut down_announced = false;
    loop {
        if ctl.shutdown_requested() {
            tracing::info!("supervisor: shutdown");
            let _ = player.send(Command::SetConnection(ConnStatus::Disconnected));
            return;
        }
        // Query mode: wait until presence says humans are here.
        if opts.mode == PresenceMode::Query {
            if ctl.want_up() {
                let _ = player.send(Command::SetPresence(Presence::Occupied));
                down_announced = false;
            } else {
                if !down_announced {
                    let _ = player.send(Command::SetPresence(Presence::Empty));
                    let _ = player.send(Command::SetConnection(ConnStatus::Disconnected));
                    down_announced = true;
                }
                // Block until the intent changes (presence flip, web
                // override, shutdown — all bump the watch generation). The
                // effective want is re-read fresh after every wake; a flip
                // that lands while announcing above is already reflected in
                // the watch value, so no wakeup can be missed.
                if intent_rx.changed().await.is_err() {
                    tracing::info!("supervisor: handle dropped, exiting");
                    return;
                }
                continue;
            }
        }
        let _ = player.send(Command::SetConnection(ConnStatus::Connecting));
        match session(
            &opts,
            &ctl,
            &player,
            &backend,
            audio_rx,
            &own_dbid_tx,
            chat.as_mut(),
        )
        .await
        {
            Ok(end) => {
                // Link is over: gate the pacer at the source, before any
                // backoff sleep (#37).
                opts.link_up.store(false, Ordering::Relaxed);
                let end = match end {
                    SessionEnd::Gone => {
                        tracing::info!("supervisor: player gone, exiting");
                        let _ = player.send(Command::SetConnection(ConnStatus::Disconnected));
                        return;
                    }
                    SessionEnd::WantedDown => LinkEnd::WantedDown,
                    SessionEnd::Lost => LinkEnd::Lost,
                    SessionEnd::Failed => LinkEnd::Failed,
                };
                let (slept, next) = advance_backoff(backoff, end);
                if end == LinkEnd::Lost {
                    tracing::warn!("supervisor: link lost, retry in {slept:?}");
                }
                if !slept.is_zero() {
                    tokio::time::sleep(slept).await;
                }
                backoff = next;
            }
            Err(e) => {
                // A flood-protection ban lengthens with aggressive reconnects:
                // start slow until it clears, then resume normal escalation.
                let banned = e.to_string().contains("Banned");
                let (slept, next) = advance_backoff(
                    backoff,
                    if banned {
                        LinkEnd::Banned
                    } else {
                        LinkEnd::Failed
                    },
                );
                tracing::warn!(
                    "supervisor: connect failed ({e:#}), retry in {slept:?}{}",
                    if banned {
                        " (banned — slowing retries)"
                    } else {
                        ""
                    }
                );
                if !slept.is_zero() {
                    tokio::time::sleep(slept).await;
                }
                backoff = next;
            }
        }
    }
}

/// Execute one chat reply on the live connection.
fn send_chat(
    con: &mut Connection,
    reply: &ChatReply,
    pending_uploads: &mut std::collections::HashMap<u16, (Vec<u8>, String)>,
) -> Result<()> {
    match reply {
        ChatReply::Say { to, text } => {
            crate::ts::chat::send_text(con, text, *to)?;
        }
        ChatReply::Avatar { bytes, hash } => {
            // Avatars live at the server root channel ("/avatar").
            let handle = con.upload_file(
                tsclientlib::ChannelId(0),
                "/avatar",
                None,
                bytes.len() as u64,
                true,
                false,
            )?;
            pending_uploads.insert(handle.0, (bytes.clone(), hash.clone()));
        }
        ChatReply::Summon { client_id, channel } => {
            // WebQuery-resolved channel wins; bookkeeping is the fallback and
            // only knows clients that joined after us.
            let own = con.get_state()?.own_client.0;
            let cid = match channel {
                Some(c) => *c,
                None => {
                    let st = con.get_state()?;
                    let Some(invoker) = st.clients.get(&ClientId(*client_id)) else {
                        anyhow::bail!("summon: invoker {client_id} unknown (no query mode?)");
                    };
                    invoker.channel.0
                }
            };
            let mut cmd = OutCommand::new(
                Direction::C2S,
                Flags::empty(),
                PacketType::Command,
                "clientmove",
            );
            cmd.write_arg("clid", &own);
            cmd.write_arg("cid", &cid);
            con.get_tsproto_client_mut()?
                .send_packet(cmd.into_packet())?;
        }
    }
    Ok(())
}

/// Mark an uploaded avatar as current (`client_flag_avatar = md5 hex`).
fn send_avatar_hash(con: &mut Connection, hash: &str) -> Result<()> {
    let cmd = ts_bookkeeping::messages::c2s::OutClientUpdateMessage::new(&mut std::iter::once(
        ts_bookkeeping::messages::c2s::OutClientUpdatePart {
            name: None,
            input_muted: None,
            output_muted: None,
            is_away: None,
            away_message: None,
            input_hardware_enabled: None,
            output_hardware_enabled: None,
            is_channel_commander: None,
            avatar_hash: Some(std::borrow::Cow::Borrowed(hash)),
            phonetic_name: None,
            talk_power_request: None,
            talk_power_request_message: None,
            is_recording: None,
            badges: None,
        },
    ));
    con.get_tsproto_client_mut()?
        .send_packet(cmd.into_packet())?;
    Ok(())
}

enum SessionEnd {
    /// Presence (or shutdown) took us down on purpose.
    WantedDown,
    /// Handshake/join failed.
    Failed,
    /// Was up, then the link died.
    Lost,
    /// The player is gone (all handles dropped): stop the supervisor.
    /// Kept even though no production assembly drops every `PlayerHandle`:
    /// if the pacer's sender ever drops, this is the clean-exit path
    /// (documented instead of deleted — see #42).
    Gone,
}

/// Own database id from local bookkeeping; `None` until the client row lands
/// in the map (it can lag the first event).
fn own_client_dbid(con: &Connection) -> Option<u64> {
    con.get_state()
        .ok()
        .and_then(|s| s.clients.get(&s.own_client).map(|c| c.database_id.0))
}

async fn session(
    opts: &SupervisorOpts,
    ctl: &SupervisorHandle,
    player: &PlayerHandle,
    backend: &AudioBackend,
    audio_rx: &mut mpsc::Receiver<Vec<u8>>,
    own_dbid_tx: &watch::Sender<Option<u64>>,
    chat: Option<&mut ChatWiring>,
) -> Result<SessionEnd> {
    // Split the wiring into disjoint field borrows so the select arms below
    // can use both the event sink and the reply stream.
    let (chat_tx, mut chat_rx) = match chat {
        Some(w) => (Some(&w.events), Some(&mut w.replies)),
        None => (None, None),
    };
    let addr = format!("{}:{}", opts.host, opts.port);
    let mut builder = Connection::build(addr.as_str())
        .name(opts.nickname.clone())
        .identity(opts.identity.clone());
    if let Some(p) = &opts.server_password {
        builder = builder.password(p.clone());
    }
    match &opts.channel {
        ChannelTarget::Name(n) => builder = builder.channel(n.clone()),
        ChannelTarget::Id(i) => builder = builder.channel_id(tsclientlib::ChannelId(*i as u64)),
    }
    if let Some(p) = &opts.channel_password {
        builder = builder.channel_password(p.clone());
    }
    let mut con = builder.connect()?;

    // Initial state must arrive before we treat the link as live.
    let got_first = {
        let mut es = con.events();
        es.next().await
    };
    match got_first {
        Some(Ok(_)) => {}
        _ => {
            let _ = con.disconnect(DisconnectOptions::new());
            return Ok(SessionEnd::Failed);
        }
    }
    // The own-client row only materialises while events are pumped, so do not
    // blind-wait here; the session loop's poll arm sends it as soon as known.
    let own = own_client_dbid(&con);
    let _ = own_dbid_tx.send(own);
    tracing::info!("supervisor: connected to {addr} (own dbid {own:?})");
    // Link state at the source (#37): the pacer's sink sees the flip the
    // moment the session is live — no snapshot poll in between.
    opts.link_up.store(true, Ordering::Relaxed);
    let _ = player.send(Command::SetConnection(ConnStatus::Connected));
    if opts.resume_on_return {
        let _ = player.send(Command::ResyncAfterReturn);
    }
    // Drop anything buffered while the link was down.
    while audio_rx.try_recv().is_ok() {}
    let own_client = con.get_state().ok().map(|st| st.own_client);
    // Phase 9: avatar uploads in flight (handle -> bytes + md5).
    let mut pending_uploads: std::collections::HashMap<u16, (Vec<u8>, String)> =
        std::collections::HashMap::new();
    let (upload_done_tx, mut upload_done_rx) = mpsc::unbounded_channel::<String>();

    let mut occ = tokio::time::interval(OCCUPANCY_TICK);
    occ.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Long-lived interval: a fresh 200 ms sleep per iteration would be reset
    // by the 20 ms audio arm and starve the shutdown check (Phase 4 lesson).
    let mut poll = tokio::time::interval(Duration::from_millis(200));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut empty_since: Option<Instant> = None;
    let mut auto_paused = false;
    // Whisper target: the bot's current channel (follows !summon moves).
    // Refreshed on the poll tick; until known, whisper frames fall back to
    // normal voice so the stream never stalls.
    let mut whisper_cid: Option<u64> = None;

    let end: SessionEnd = loop {
        // Same shape as examples/play.rs: the stream future owns the only
        // borrow of `con`; select! drops it before other arms run, which is
        // what makes `con.send_audio` in those arms borrow-check.
        let next_ev = async { con.events().next().await };
        let chat_on = chat_rx.is_some();
        let chat_recv = async {
            match chat_rx.as_mut() {
                Some(rx) => rx.recv().await,
                None => None,
            }
        };
        tokio::select! {
            ev = next_ev => match ev {
                Some(Ok(StreamItem::BookEvents(events))) => {
                    // Bookkeeping already normalises text messages into
                    // `Event::Message` with a resolved target.
                    if let Some(tx) = chat_tx {
                        for e in events {
                            if let Event::Message { target, invoker, message } = e {
                                if Some(invoker.id) == own_client {
                                    continue; // our own message
                                }
                                // A poke is a shortcut for !weblogin: reply
                                // privately with the one-time login link.
                                let (text, private) = match target {
                                    MessageTarget::Poke(_) => ("!weblogin".to_string(), true),
                                    MessageTarget::Client(_) => (message, true),
                                    _ => (message, false),
                                };
                                let _ = tx.send(ChatEvent {
                                    invoker_id: invoker.id.0,
                                    invoker_name: invoker.name,
                                    private,
                                    text,
                                });
                            }
                        }
                    }
                }
                Some(Ok(StreamItem::FileUpload(h, res))) => {
                    if let Some((bytes, hash)) = pending_uploads.remove(&h.0) {
                        let tx = upload_done_tx.clone();
                        tokio::spawn(async move {
                            use tokio::io::AsyncWriteExt;
                            let mut stream = res.stream;
                            if let Err(e) = stream.write_all(&bytes).await {
                                tracing::warn!("supervisor: avatar write failed: {e}");
                                return;
                            }
                            let _ = stream.flush().await;
                            let _ = stream.shutdown().await;
                            let _ = tx.send(hash);
                        });
                    }
                }
                Some(Ok(StreamItem::FiletransferFailed(h, e))) => {
                    pending_uploads.remove(&h.0);
                    tracing::warn!("supervisor: file transfer failed: {e}");
                }
                Some(Ok(StreamItem::MessageEvent(
                    tsclientlib::InMessage::CommandError(e),
                ))) => {
                    tracing::warn!("supervisor: ts command error: {e:?}");
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    tracing::warn!("supervisor: event stream ended: {e}");
                    break SessionEnd::Lost;
                }
                None => {
                    tracing::warn!("supervisor: event stream closed");
                    break SessionEnd::Lost;
                }
            },
            reply = chat_recv, if chat_on => match reply {
                Some(r) => {
                    match &r {
                        ChatReply::Avatar { bytes, .. } => {
                            tracing::debug!("supervisor: avatar upload ({} bytes)", bytes.len());
                        }
                        other => tracing::debug!("supervisor: chat reply -> {other:?}"),
                    }
                    if let Err(e) = send_chat(&mut con, &r, &mut pending_uploads) {
                        tracing::warn!("supervisor: chat send failed: {e:#}");
                    }
                }
                None => chat_rx = None, // chat task gone
            },
            hash = upload_done_rx.recv() => {
                if let Some(hash) = hash
                    && let Err(e) = send_avatar_hash(&mut con, &hash)
                {
                    tracing::warn!("supervisor: avatar flag failed: {e:#}");
                }
            },
            pkt = audio_rx.recv() => match pkt {
                Some(bytes) => {
                    let codec = if opts.music_codec {
                        CodecType::OpusMusic
                    } else {
                        CodecType::OpusVoice
                    };
                    // Whisper mode: channel-targeted whisper packets bypass
                    // TS6's 500-byte normal-voice cap (9000-byte allowance),
                    // unlocking bitrates up to the Opus maximum of 510 kbps.
                    let out = match (opts.settings.whisper(), whisper_cid) {
                        (true, Some(cid)) => OutAudio::new(&AudioData::C2SWhisper {
                            id: 0,
                            codec,
                            channels: vec![cid],
                            clients: vec![],
                            data: &bytes,
                        }),
                        _ => OutAudio::new(&AudioData::C2S {
                            id: 0,
                            codec,
                            data: &bytes,
                        }),
                    };
                    if con.send_audio(out).is_err() {
                        break SessionEnd::Lost;
                    }
                }
                None => break SessionEnd::Gone, // player gone
            },
            _ = occ.tick(), if opts.mode == PresenceMode::Connected => {
                let humans = humans_in_channel(&con);
                if humans > 0 {
                    empty_since = None;
                    let _ = player.send(Command::SetPresence(Presence::Occupied));
                    if auto_paused {
                        auto_paused = false;
                        let _ = player.send(Command::Resume);
                    }
                } else {
                    let since = *empty_since.get_or_insert_with(Instant::now);
                    let _ = player.send(Command::SetPresence(Presence::Empty));
                    if !auto_paused && since.elapsed() >= opts.idle_grace {
                        auto_paused = true;
                        let _ = player.send(Command::AutoPause);
                    }
                }
            }
            _ = poll.tick() => {
                // Keep the presence poller's self-exclusion fresh and track
                // the bot's current channel for whisper targeting. One
                // get_state serves both (the own-client row may appear only
                // after connect).
                if let Ok(st) = con.get_state() {
                    if let Some(d) = st.clients.get(&st.own_client).map(|c| c.database_id.0)
                        && *own_dbid_tx.borrow() != Some(d) {
                            let _ = own_dbid_tx.send(Some(d));
                        }
                    whisper_cid = st.clients.get(&st.own_client).map(|c| c.channel.0);
                }
                if ctl.shutdown_requested() { break SessionEnd::WantedDown; }
                if opts.mode == PresenceMode::Query && !ctl.want_up() {
                    // Humans gone (grace already applied by presence task).
                    break SessionEnd::WantedDown;
                }
            }
        }
    };

    let _ = player.send(Command::SetConnection(ConnStatus::Disconnected));
    let _ = player.send(Command::SetPresence(Presence::Unknown));
    // Keep playback intact across the outage: pause, do NOT flush. Flushing
    // cleared the job list, which the actor read as "track finished" — it
    // then burned the whole queue into the void while disconnected and
    // restarted the reached track from zero on return (#1, #10). With jobs
    // preserved, `ResyncAfterReturn` resumes in place at the frozen position.
    if !matches!(end, SessionEnd::Gone) {
        let _ = player.send(Command::AutoPause);
    }
    // Keep publishing the dbid even after disconnect: the persistent identity
    // reuses the same client_database_id, so the presence poller must still
    // exclude the bot's lingering ghost row (self-reconnect loop otherwise).
    let _ = con.disconnect(DisconnectOptions::new());
    if matches!(end, SessionEnd::Gone) {
        backend.flush();
    }
    // Phase 1 rule: let the server process the disconnect before reconnects.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(d: Duration) -> u64 {
        d.as_secs()
    }

    #[test]
    fn backoff_escalates_and_caps() {
        let mut b = BACKOFF_MIN;
        let mut slept = Vec::new();
        for _ in 0..8 {
            let (s, n) = advance_backoff(b, LinkEnd::Failed);
            slept.push(secs(s));
            b = n;
        }
        assert_eq!(slept, vec![1, 2, 4, 8, 16, 32, 60, 60]);
    }

    #[test]
    fn backoff_resets_after_link_loss_and_idle() {
        // #3 / IMP-26: a session that *was* connected must not leave the
        // ladder ratcheted high — the next failure retries promptly.
        let (s, n) = advance_backoff(Duration::from_secs(60), LinkEnd::Lost);
        assert_eq!((secs(s), secs(n)), (1, 1));
        // Idle (no humans): no sleep at all, ladder reset for next time.
        let (s, n) = advance_backoff(Duration::from_secs(60), LinkEnd::WantedDown);
        assert_eq!(secs(s), 0);
        assert_eq!(secs(n), 1);
    }

    #[test]
    fn backoff_ban_floors_and_escalates_from_there() {
        let (s, n) = advance_backoff(BACKOFF_MIN, LinkEnd::Banned);
        assert_eq!((secs(s), secs(n)), (20, 40));
        // Already past the floor: escalate normally from the current value.
        let (s, n) = advance_backoff(Duration::from_secs(30), LinkEnd::Banned);
        assert_eq!((secs(s), secs(n)), (30, 60));
    }
}
