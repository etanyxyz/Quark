//! TS chat commands (PLAN.md Phase 7).
//!
//! Commands arrive as channel/private text messages from the bookkeeping
//! stream; the supervisor forwards them here, and this module parses,
//! dispatches against the same [`PlayerHandle`] as the web API, and answers
//! with concise, rate-limited chat replies. A poke is forwarded as
//! `!weblogin` (private reply with the one-time login link).
//!
//! Pure parsing/formatting lives in this file with unit tests; the spawned
//! task (`spawn_chat`) does the async work (Jellyfin search, player commands).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc;

use crate::jellyfin::Jellyfin;
use crate::jellyfin::models::Track;
use crate::player::{Command, ConnStatus, PlayState, PlayerHandle, RepeatMode, Snapshot};
use crate::ts::presence::WebQuery;

/// Minimum spacing between outbound chat messages (server flood protection).
const SEND_GAP: Duration = Duration::from_millis(1200);
/// TS caps text messages around 1 KiB; stay well below it.
const MAX_REPLY_CHARS: usize = 400;

/// One command-bearing message taken off the wire.
#[derive(Debug, Clone)]
pub struct ChatEvent {
    /// Client id of the sender (replies go here for private commands).
    pub invoker_id: u16,
    pub invoker_name: String,
    /// Private message (reply privately) vs channel message (reply publicly).
    pub private: bool,
    pub text: String,
}

/// What the dispatcher wants sent (or done) on the live connection.
#[derive(Debug, Clone, PartialEq)]
pub enum ChatReply {
    /// Send `text` privately to `to`, or to the channel when `None`.
    Say { to: Option<u16>, text: String },
    /// Move the bot to the channel of the given client. `channel` is the
    /// resolved destination (WebQuery lookup, since the bot's own bookkeeping
    /// misses clients that connected before it); None falls back to local
    /// bookkeeping in the supervisor.
    Summon {
        client_id: u16,
        channel: Option<u64>,
    },
    /// Phase 9: upload an avatar (resized cover art) and flag it. `hash` is
    /// the md5 hex of `bytes`, which the server expects in `client_flag_avatar`.
    Avatar { bytes: Vec<u8>, hash: String },
}

/// Parsed command (after the leading `!`).
#[derive(Debug, PartialEq)]
pub enum Cmd<'a> {
    Play(&'a str),
    Search(&'a str),
    Queue,
    Next,
    Prev,
    Pause,
    Resume,
    Stop,
    NowPlaying,
    Vol(Option<u32>),
    Shuffle(Option<bool>),
    Repeat(Option<&'a str>),
    Clear,
    Summon,
    WebLogin,
    Help,
}

/// Parse a chat message. Returns `None` unless it starts with a command
/// prefix (`!`).
pub fn parse(text: &str) -> Option<Cmd<'_>> {
    let t = text.trim();
    let body = t.strip_prefix('!')?;
    let mut it = body.split_whitespace();
    let head = it.next()?.to_ascii_lowercase();
    let arg = it.next();
    let rest_len: usize = body.len() - head.len();
    let rest = &body[body.len() - rest_len..].trim_start();
    Some(match head.as_str() {
        "play" | "p" => Cmd::Play(rest),
        "search" | "find" | "s" => Cmd::Search(rest),
        "queue" | "q" => Cmd::Queue,
        "next" | "skip" | "n" => Cmd::Next,
        "prev" | "previous" | "back" | "b" => Cmd::Prev,
        "pause" | "pa" => Cmd::Pause,
        "resume" | "r" => Cmd::Resume,
        "stop" => Cmd::Stop,
        "np" | "now" | "nowplaying" => Cmd::NowPlaying,
        "vol" | "volume" | "v" => Cmd::Vol(arg.and_then(|a| a.parse().ok())),
        "shuffle" | "sh" => match arg.map(str::to_ascii_lowercase).as_deref() {
            Some("on") => Cmd::Shuffle(Some(true)),
            Some("off") => Cmd::Shuffle(Some(false)),
            _ => Cmd::Shuffle(None),
        },
        "repeat" | "rep" => Cmd::Repeat(arg),
        "clear" => Cmd::Clear,
        "summon" | "come" => Cmd::Summon,
        "weblogin" | "login" => Cmd::WebLogin,
        "help" | "h" | "commands" => Cmd::Help,
        _ => return None,
    })
}

const HELP: &str = "!play <q|n> !search <q> !queue !next !prev !pause !resume !stop \
!np !vol [0-100] !shuffle [on|off] !repeat [off|one|all] !clear !summon !weblogin !help \
(poke me = !weblogin)";

fn fmt_dur(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn truncate(s: &str) -> String {
    if s.chars().count() <= MAX_REPLY_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(MAX_REPLY_CHARS - 1).collect();
    out.push('…');
    out
}

/// `!np` line.
pub fn now_playing(s: &Snapshot) -> String {
    let Some(cur) = &s.current else {
        return "Nothing playing.".into();
    };
    let icon = match s.state {
        PlayState::Playing => "▶",
        PlayState::Paused => "❚❚",
        PlayState::Stopped => "■",
    };
    format!(
        "{icon} {} — {} [{}/{}] vol {} shuffle {} repeat {} | ts {}",
        cur.track.title,
        cur.track.artists.join(", "),
        fmt_dur(s.position.as_secs_f64()),
        fmt_dur(cur.track.duration.as_secs_f64()),
        s.volume,
        if s.shuffle { "on" } else { "off" },
        match s.repeat {
            RepeatMode::Off => "off",
            RepeatMode::One => "one",
            RepeatMode::All => "all",
        },
        match s.connection {
            ConnStatus::Connected => "up",
            ConnStatus::Connecting => "…",
            ConnStatus::Disconnected => "down",
        }
    )
}

/// `!queue` line: the next few entries.
pub fn queue_line(s: &Snapshot, max: usize) -> String {
    if s.queue.is_empty() {
        return "Queue is empty.".into();
    }
    let cur = s.current.as_ref().map(|e| e.id);
    let mut parts = Vec::new();
    let mut n = 0;
    for e in &s.queue {
        if Some(e.id) == cur {
            continue;
        }
        n += 1;
        if n > max {
            break;
        }
        parts.push(format!(
            "{n}) {} — {} ({})",
            e.track.title,
            e.track.artists.join(", "),
            fmt_dur(e.track.duration.as_secs_f64())
        ));
    }
    // Count entries whose id differs from the current one: subtracting
    // `cur.is_some()` was an off-by-one when the current entry isn't in
    // the queue at all (pending switch) (#41).
    let total = s.queue.iter().filter(|e| Some(e.id) != cur).count();
    if parts.is_empty() {
        format!("Nothing queued after the current track ({total} total).")
    } else {
        format!(
            "Next: {} [+{} more]",
            parts.join(" | "),
            total.saturating_sub(parts.len())
        )
    }
}

/// Search-result cache size per client (also caps memory).
const SEARCH_KEEP: usize = 5;
/// Upper bound on distinct clients kept in the search cache; clids are
/// recycled by the server, so dropping an arbitrary entry is enough (#19).
const SEARCH_CLIENTS: usize = 64;

pub struct ChatCtx {
    pub player: PlayerHandle,
    pub jf: Arc<Jellyfin>,
    /// Query access (query mode): used to resolve `!summon` targets.
    pub wq: Option<Arc<WebQuery>>,
    /// One-time web login codes (Phase 11 SSO).
    pub codes: Option<Arc<crate::web::CodeStore>>,
    /// Public web UI base URL.
    pub web_url: Option<String>,
    /// Last `!search` results per invoker client id.
    searches: HashMap<u16, Vec<Track>>,
}

impl ChatCtx {
    pub fn new(
        player: PlayerHandle,
        jf: Arc<Jellyfin>,
        wq: Option<Arc<WebQuery>>,
        codes: Option<Arc<crate::web::CodeStore>>,
        web_url: Option<String>,
    ) -> Self {
        Self {
            player,
            jf,
            wq,
            codes,
            web_url,
            searches: HashMap::new(),
        }
    }

    fn reply(text: impl Into<String>, ev: &ChatEvent) -> ChatReply {
        ChatReply::Say {
            to: ev.private.then_some(ev.invoker_id),
            text: truncate(&text.into()),
        }
    }

    /// Resolve `arg` to tracks for `!play`: either a cached search index or a
    /// fresh search where the first hit is used.
    async fn resolve_play(&mut self, ev: &ChatEvent, arg: &str) -> Result<Vec<Track>> {
        if let Ok(n) = arg.parse::<usize>() {
            let Some(tracks) = self.searches.get(&ev.invoker_id) else {
                anyhow::bail!("no search results yet — use !search first");
            };
            let Some(t) = tracks.get(n.saturating_sub(1)) else {
                anyhow::bail!("no result #{n} (last search had {})", tracks.len());
            };
            return Ok(vec![t.clone()]);
        }
        if arg.is_empty() {
            anyhow::bail!("usage: !play <query|n>");
        }
        let mut hits = self.jf.search(arg, 0, 3).await?;
        if hits.is_empty() {
            anyhow::bail!("nothing found for {arg:?}");
        }
        // Music bot: queue the whole album when the top hit is unambiguous?
        // Keep it predictable: play the top hit alone.
        let top = hits.remove(0);
        Ok(vec![top])
    }

    pub async fn dispatch(&mut self, ev: &ChatEvent) -> Vec<ChatReply> {
        let Some(cmd) = parse(&ev.text) else {
            return Vec::new();
        };
        let s = self.player.snapshot();
        match cmd {
            Cmd::Help => vec![Self::reply(HELP, ev)],
            Cmd::NowPlaying => vec![Self::reply(now_playing(&s), ev)],
            Cmd::Queue => vec![Self::reply(queue_line(&s, 5), ev)],
            Cmd::Pause => match self.player.send(Command::Pause) {
                Ok(()) => vec![Self::reply("Paused.", ev)],
                Err(e) => vec![Self::reply(format!("error: {e}"), ev)],
            },
            Cmd::Resume => match self.player.send(Command::Resume) {
                Ok(()) => vec![Self::reply("Resumed.", ev)],
                Err(e) => vec![Self::reply(format!("error: {e}"), ev)],
            },
            Cmd::Stop => match self.player.send(Command::Stop) {
                Ok(()) => vec![Self::reply("Stopped.", ev)],
                Err(e) => vec![Self::reply(format!("error: {e}"), ev)],
            },
            Cmd::Next => match self.player.send(Command::Next) {
                Ok(()) => vec![Self::reply("Skipping.", ev)],
                Err(e) => vec![Self::reply(format!("error: {e}"), ev)],
            },
            Cmd::Prev => match self.player.send(Command::Prev) {
                Ok(()) => vec![Self::reply("Back one.", ev)],
                Err(e) => vec![Self::reply(format!("error: {e}"), ev)],
            },
            Cmd::Clear => match self.player.send(Command::Clear) {
                Ok(()) => vec![Self::reply("Queue cleared.", ev)],
                Err(e) => vec![Self::reply(format!("error: {e}"), ev)],
            },
            Cmd::WebLogin => {
                // Always private: the code must not land in channel chat.
                let text = match (&self.codes, &self.web_url) {
                    (Some(codes), Some(url)) => format!(
                        "Web login (5 min, one use): {url}/login?code={}",
                        codes.issue()
                    ),
                    _ => "web login is not configured on this bot".to_string(),
                };
                vec![ChatReply::Say {
                    to: Some(ev.invoker_id),
                    text: truncate(&text),
                }]
            }
            Cmd::Summon => {
                let channel = match &self.wq {
                    Some(wq) => wq.client_channel(ev.invoker_id).await.ok().flatten(),
                    None => None,
                };
                // Only promise the move when WebQuery resolved the target
                // channel. Without a resolution the supervisor falls back
                // to its local bookkeeping — which only knows clients that
                // joined after the bot — and may fail; say so instead of
                // claiming a move that may never happen (#11).
                let reply = match channel {
                    Some(_) => Self::reply("coming to you", ev),
                    None => Self::reply(
                        "couldn't resolve your channel — attempting a local move (WebQuery makes !summon reliable)",
                        ev,
                    ),
                };
                vec![
                    ChatReply::Summon {
                        client_id: ev.invoker_id,
                        channel,
                    },
                    reply,
                ]
            }
            Cmd::Vol(arg) => {
                let Some(v) = arg else {
                    return vec![Self::reply(format!("volume is {}", s.volume), ev)];
                };
                let v = v.min(100);
                match self.player.send(Command::Volume { percent: v }) {
                    Ok(()) => vec![Self::reply(format!("vol {v}"), ev)],
                    Err(e) => vec![Self::reply(format!("error: {e}"), ev)],
                }
            }
            Cmd::Shuffle(arg) => {
                let on = arg.unwrap_or(!s.shuffle);
                match self.player.send(Command::Shuffle { on }) {
                    Ok(()) => vec![Self::reply(
                        format!("shuffle {}", if on { "on" } else { "off" }),
                        ev,
                    )],
                    Err(e) => vec![Self::reply(format!("error: {e}"), ev)],
                }
            }
            Cmd::Repeat(arg) => {
                let Some(a) = arg else {
                    let cur = match s.repeat {
                        RepeatMode::Off => "off",
                        RepeatMode::One => "one",
                        RepeatMode::All => "all",
                    };
                    return vec![Self::reply(format!("repeat {cur}"), ev)];
                };
                let mode = match a.to_ascii_lowercase().as_str() {
                    "off" => RepeatMode::Off,
                    "one" | "1" => RepeatMode::One,
                    "all" => RepeatMode::All,
                    other => {
                        return vec![Self::reply(format!("unknown repeat {other:?}"), ev)];
                    }
                };
                match self.player.send(Command::Repeat { mode }) {
                    Ok(()) => vec![Self::reply(
                        format!(
                            "repeat {}",
                            match mode {
                                RepeatMode::Off => "off",
                                RepeatMode::One => "one",
                                RepeatMode::All => "all",
                            }
                        ),
                        ev,
                    )],
                    Err(e) => vec![Self::reply(format!("error: {e}"), ev)],
                }
            }
            Cmd::Search(q) => {
                if q.is_empty() {
                    return vec![Self::reply("usage: !search <query>", ev)];
                }
                match self.jf.search(q, 0, SEARCH_KEEP as u32).await {
                    Ok(tracks) if tracks.is_empty() => {
                        vec![Self::reply(format!("no results for {q:?}"), ev)]
                    }
                    Ok(tracks) => {
                        let lines: Vec<String> = tracks
                            .iter()
                            .enumerate()
                            .map(|(i, t)| {
                                format!(
                                    "{}) {} — {} ({})",
                                    i + 1,
                                    t.title,
                                    t.artists.join(", "),
                                    fmt_dur(t.duration.as_secs_f64())
                                )
                            })
                            .collect();
                        if self.searches.len() >= SEARCH_CLIENTS
                            && !self.searches.contains_key(&ev.invoker_id)
                        {
                            // Bound memory (#19).
                            if let Some(k) = self.searches.keys().next().copied() {
                                self.searches.remove(&k);
                            }
                        }
                        self.searches.insert(ev.invoker_id, tracks);
                        vec![Self::reply(
                            format!("{} — !play <n>", lines.join(" | ")),
                            ev,
                        )]
                    }
                    Err(e) => vec![Self::reply(format!("search failed: {e:#}"), ev)],
                }
            }
            Cmd::Play(arg) => match self.resolve_play(ev, arg).await {
                Ok(tracks) => {
                    let title = format!("{} — {}", tracks[0].title, tracks[0].artists.join(", "));
                    match self.player.send(Command::Play { tracks, start: 0 }) {
                        Ok(()) => vec![Self::reply(format!("▶ {title}"), ev)],
                        Err(e) => vec![Self::reply(format!("error: {e}"), ev)],
                    }
                }
                Err(e) => vec![Self::reply(format!("{e:#}"), ev)],
            },
        }
    }
}

/// Send one text message on a live connection: `to = None` posts to the
/// channel, `Some(client)` sends a private message.
pub fn send_text(con: &mut tsclientlib::Connection, text: &str, to: Option<u16>) -> Result<()> {
    use ts_bookkeeping::messages::c2s;
    use tsproto_types::{ClientId, TextMessageTargetMode};
    let target = match to {
        Some(_) => TextMessageTargetMode::Client,
        None => TextMessageTargetMode::Channel,
    };
    let cmd =
        c2s::OutSendTextMessageMessage::new(&mut std::iter::once(c2s::OutSendTextMessagePart {
            target,
            target_client_id: to.map(ClientId),
            message: text.into(),
        }));
    con.get_tsproto_client_mut()?
        .send_packet(cmd.into_packet())?;
    Ok(())
}

/// Chat worker: consumes events, dispatches, and emits replies through
/// `out` with flood-safe spacing.
pub fn spawn_chat(
    mut ctx: ChatCtx,
    mut events: mpsc::UnboundedReceiver<ChatEvent>,
    out: mpsc::UnboundedSender<ChatReply>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_sent = Instant::now() - SEND_GAP;
        while let Some(ev) = events.recv().await {
            tracing::debug!("chat from {}: {:?}", ev.invoker_name, ev.text);
            let replies = ctx.dispatch(&ev).await;
            for r in replies {
                let wait = SEND_GAP.saturating_sub(last_sent.elapsed());
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                if out.send(r).is_err() {
                    return;
                }
                last_sent = Instant::now();
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::QueueEntry;
    use std::time::Duration as StdDuration;

    #[test]
    fn parses_all_commands() {
        assert_eq!(
            parse("!play raining again"),
            Some(Cmd::Play("raining again"))
        );
        assert_eq!(parse("!P 42"), Some(Cmd::Play("42")));
        assert_eq!(
            parse("  !search  pet sounds "),
            Some(Cmd::Search("pet sounds"))
        );
        assert_eq!(parse("!queue"), Some(Cmd::Queue));
        assert_eq!(parse("!q"), Some(Cmd::Queue));
        assert_eq!(parse("!next"), Some(Cmd::Next));
        assert_eq!(parse("!skip"), Some(Cmd::Next));
        assert_eq!(parse("!prev"), Some(Cmd::Prev));
        assert_eq!(parse("!pause"), Some(Cmd::Pause));
        assert_eq!(parse("!resume"), Some(Cmd::Resume));
        assert_eq!(parse("!stop"), Some(Cmd::Stop));
        assert_eq!(parse("!np"), Some(Cmd::NowPlaying));
        assert_eq!(parse("!vol"), Some(Cmd::Vol(None)));
        assert_eq!(parse("!vol 55"), Some(Cmd::Vol(Some(55))));
        assert_eq!(parse("!vol x"), Some(Cmd::Vol(None)));
        assert_eq!(parse("!shuffle"), Some(Cmd::Shuffle(None)));
        assert_eq!(parse("!shuffle on"), Some(Cmd::Shuffle(Some(true))));
        assert_eq!(parse("!repeat all"), Some(Cmd::Repeat(Some("all"))));
        assert_eq!(parse("!clear"), Some(Cmd::Clear));
        assert_eq!(parse("!summon"), Some(Cmd::Summon));
        assert_eq!(parse("!help"), Some(Cmd::Help));
        // Non commands and bare words are ignored.
        assert_eq!(parse("hello there"), None);
        assert_eq!(parse("!"), None);
        assert_eq!(parse("!unknowncmd"), None);
    }

    #[test]
    fn formats_now_playing_and_queue() {
        let track = |id: u64, title: &str| Track {
            id: format!("id{id}"),
            title: title.into(),
            artists: vec!["Band".into()],
            artist_ids: vec![],
            album: Some("Album".into()),
            album_id: None,
            duration: StdDuration::from_secs(263),
            cover_item_id: None,
            normalization_gain: None,
            container: None,
            codec: None,
            size_bytes: None,
        };
        let mut s = Snapshot {
            state: PlayState::Playing,
            current: Some(QueueEntry {
                id: 1,
                track: track(1, "First"),
            }),
            position: StdDuration::from_secs(65),
            queue: vec![
                QueueEntry {
                    id: 1,
                    track: track(1, "First"),
                },
                QueueEntry {
                    id: 2,
                    track: track(2, "Second"),
                },
            ],
            volume: 42,
            shuffle: true,
            repeat: RepeatMode::One,
            connection: ConnStatus::Connected,
            presence: crate::player::Presence::Occupied,
            last_error: None,
            ..Default::default()
        };
        let np = now_playing(&s);
        assert!(np.starts_with("▶ First — Band [1:05/4:23]"), "np: {np}");
        assert!(np.contains("vol 42"));
        assert!(np.contains("repeat one"));
        assert!(np.contains("ts up"));
        let q = queue_line(&s, 5);
        assert!(q.contains("1) Second — Band (4:23)"), "q: {q}");

        // Pending switch: the current entry isn't in the queue — the total
        // must count actual entries, not `len - is_some()` (#41). With
        // max=1 the [+N more] tail exposes the old off-by-one (0 vs 1).
        s.current = Some(QueueEntry {
            id: 99,
            track: track(99, "Pending"),
        });
        s.queue = vec![
            QueueEntry {
                id: 2,
                track: track(2, "Second"),
            },
            QueueEntry {
                id: 3,
                track: track(3, "Third"),
            },
        ];
        let q = queue_line(&s, 1);
        assert!(
            q.contains("1) Second") && q.contains("[+1 more]"),
            "pending-switch total: {q}"
        );

        s.current = None;
        s.queue.clear();
        assert_eq!(now_playing(&s), "Nothing playing.");
        assert_eq!(queue_line(&s, 5), "Queue is empty.");
    }

    #[test]
    fn truncation_respects_limit() {
        let long = "x".repeat(MAX_REPLY_CHARS + 50);
        let t = truncate(&long);
        assert_eq!(t.chars().count(), MAX_REPLY_CHARS);
        assert!(t.ends_with('…'));
    }

    #[test]
    fn fmt_dur_covers_hours() {
        assert_eq!(fmt_dur(65.0), "1:05");
        assert_eq!(fmt_dur(263.0), "4:23");
        assert_eq!(fmt_dur(3723.4), "1:02:03");
        assert_eq!(fmt_dur(-5.0), "0:00");
    }
}
