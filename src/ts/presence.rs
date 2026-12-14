//! Presence handling (PLAN.md Phase 5).
//!
//! Two modes:
//! - [`PresenceMode::Query`]: poll the TS6 WebQuery `clientlist` endpoint;
//!   connect when humans appear, disconnect after they have been gone for the
//!   whole grace period.
//! - [`PresenceMode::Connected`]: stay connected always; occupancy of the home
//!   channel (read from the local bookkeeping state) only pauses/resumes.
//!
//! [`PresenceMachine`] is the pure decision logic (unit-testable); the task
//! glue (`spawn_presence`) wires WebQuery polling to it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use serde_json::Value;
use tokio::sync::watch;

use crate::config::PresenceMode;

/// What the presence machine decided to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceEvent {
    /// Humans arrived (query mode): supervisor should connect.
    GoUp,
    /// Humans gone for the whole grace period (query mode): disconnect.
    GoDown,
    /// Channel occupancy changed (connected mode): pause/resume signal.
    Occupied(bool),
}

/// Pure state machine: feed it human counts, it emits edge events.
///
/// In [`PresenceMode::Connected`] the link is always up, so `GoUp` is emitted
/// once at start and `GoDown` never; occupancy events come from the caller.
#[derive(Debug)]
pub struct PresenceMachine {
    pub mode: PresenceMode,
    grace: Duration,
    up: bool,
    empty_since: Option<Instant>,
    /// Debounce for occupancy edges (connected mode).
    occupied: bool,
}

impl PresenceMachine {
    pub fn new(mode: PresenceMode, grace: Duration) -> Self {
        Self {
            mode,
            grace,
            // Connected mode is up by definition; query mode starts idle.
            up: mode == PresenceMode::Connected,
            empty_since: None,
            occupied: false,
        }
    }

    /// Feed a human count sampled at `now`. Returns what to do, if anything.
    pub fn on_count(&mut self, humans: u64, now: Instant) -> Option<PresenceEvent> {
        if humans > 0 {
            self.empty_since = None;
            if !self.up {
                self.up = true;
                return Some(PresenceEvent::GoUp);
            }
            None
        } else {
            let since = *self.empty_since.get_or_insert(now);
            if self.up && now.duration_since(since) >= self.grace {
                self.up = false;
                return Some(PresenceEvent::GoDown);
            }
            None
        }
    }

    /// Connected-mode occupancy edge from the local channel view.
    pub fn on_occupancy(&mut self, occupied: bool) -> Option<PresenceEvent> {
        if occupied != self.occupied {
            self.occupied = occupied;
            Some(PresenceEvent::Occupied(occupied))
        } else {
            None
        }
    }

    pub fn up(&self) -> bool {
        self.up
    }
}

/// TS6 WebQuery client (`x-api-key` header, JSON answers).
///
/// Answers look like `{"body": [ {...rows...} ], "status": {"code": 0}}` and
/// every value arrives as a JSON *string* (e.g. `client_type: "0"`).
#[derive(Clone)]
pub struct WebQuery {
    http: reqwest::Client,
    base: String,
    api_key: String,
    /// v-server selector path segment (sid or voice port), e.g. "1".
    server: String,
    /// Bot's own nickname: its row (or a lingering post-disconnect ghost)
    /// must never count as an audience member.
    bot_nick: Option<String>,
}

/// Which channels' occupancy matters for presence.
#[derive(Clone, Debug)]
pub enum ChannelSel {
    /// Channel by name, resolved once via `channellist` (re-resolved if it
    /// disappears).
    Name(String),
    /// Channel by id.
    Cid(u64),
}

impl WebQuery {
    pub fn new(base_url: &str, api_key: &str) -> Self {
        Self {
            // No keep-alive: after a server restart the pooled socket lingers
            // and reqwest reuses it into an error loop. `pool_max_idle(0)`
            // makes every query a fresh connection.
            http: reqwest::Client::builder()
                .pool_max_idle_per_host(0)
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .build()
                .expect("static reqwest config is valid"),
            base: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            server: "1".into(),
            bot_nick: None,
        }
    }

    pub fn with_server(mut self, server: &str) -> Self {
        self.server = server.to_string();
        self
    }

    /// Exclude rows with this nickname from human counts (the bot itself,
    /// including ghosts that linger briefly after its disconnects).
    pub fn with_bot_nick(mut self, nick: &str) -> Self {
        self.bot_nick = Some(nick.to_string());
        self
    }

    async fn command(&self, cmd: &str) -> Result<Vec<Value>> {
        let url = format!("{}/{}/{}", self.base, self.server, cmd);
        let resp = self
            .http
            .get(&url)
            .header("x-api-key", &self.api_key)
            .send()
            .await
            .with_context(|| format!("webquery {cmd} request failed"))?;
        let code = resp.status();
        let body: Value = resp
            .json()
            .await
            .with_context(|| format!("webquery {cmd} returned non-JSON (HTTP {code})"))?;
        if body
            .get("status")
            .and_then(|s| s.get("code"))
            .and_then(|c| c.as_i64())
            .unwrap_or(-1)
            != 0
        {
            anyhow::bail!("webquery {cmd} error: {}", str_of(&body, "status"));
        }
        Ok(body
            .get("body")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// Pure row predicate: type-0 client, not the bot (nick or dbid), and
    /// (when set) sitting in `cid`.
    fn row_is_human(&self, row: &Value, exclude_dbids: &[u64], cid: Option<u64>) -> bool {
        num_of(row, "client_type") == Some(0)
            && self
                .bot_nick
                .as_deref()
                .is_none_or(|n| str_of(row, "client_nickname") != n)
            && !exclude_dbids.contains(&num_of(row, "client_database_id").unwrap_or(u64::MAX))
            && cid.is_none_or(|c| num_of(row, "cid") == Some(c))
    }

    /// Connection id of the client with this nickname (first match).
    pub async fn client_by_nick(&self, nick: &str) -> Result<Option<u16>> {
        Ok(self
            .command("clientlist")
            .await?
            .iter()
            .find(|r| str_of(r, "client_nickname") == nick)
            .and_then(|r| num_of(r, "clid"))
            .map(|c| c as u16))
    }

    /// Set a client's description (needs query access; Phase 9 baseline).
    pub async fn set_description(&self, clid: u16, text: &str) -> Result<()> {
        self.command(&format!(
            "clientedit?clid={clid}&client_description={}",
            percent_encode(text)
        ))
        .await
        .map(|_| ())
    }

    /// Channel id of the client with this connection id (voice `clid`).
    pub async fn client_channel(&self, clid: u16) -> Result<Option<u64>> {
        Ok(self
            .command("clientlist")
            .await?
            .iter()
            .find(|r| num_of(r, "clid") == Some(clid as u64))
            .and_then(|r| num_of(r, "cid")))
    }

    /// Resolve a channel name to its id (v-server 1).
    pub async fn channel_cid(&self, name: &str) -> Result<u64> {
        self.command("channellist")
            .await?
            .iter()
            .find(|r| str_of(r, "channel_name") == name)
            .and_then(|r| num_of(r, "cid"))
            .with_context(|| format!("channel {name:?} not found"))
    }

    /// Count humans who can actually *hear*: human rows (see below), plus
    /// an optional channel restriction, whose `clientinfo` says the mic is
    /// not muted. A mic-muted listener cannot hear anything, so "everyone
    /// muted" means the channel is effectively silent (PLAN: stop streaming
    /// to an empty/silent channel).
    ///
    /// A `clientinfo` fetch failure errors the whole poll: the presence
    /// machine must not be fed a guess, it simply retries on the next tick
    /// (a transient HTTP blip must never fake a GoUp).
    pub async fn audible_human_count(
        &self,
        exclude_dbids: &[u64],
        cid: Option<u64>,
    ) -> Result<u64> {
        let rows = self
            .command("clientlist")
            .await?
            .into_iter()
            .filter(|c| self.row_is_human(c, exclude_dbids, cid))
            .collect::<Vec<_>>();
        // Pipeline the per-client clientinfo calls, up to 8 in flight (#32:
        // one clientlist + N serial clientinfo round-trips per poll was
        // chatty on busier servers). The fail-the-poll semantics are kept:
        // any leg's error fails the whole count (never guess), a client
        // that left between the two calls (empty body) simply doesn't
        // count.
        // Collected into a Vec first: a lazy Map over slice::Iter trips
        // the "Iterator is not general enough" HRTB error once the stream
        // is pinned inside the spawned task.
        let futs: Vec<_> = rows
            .iter()
            .map(|r| {
                let clid = num_of(r, "clid")
                    .or_else(|| num_of(r, "client_id"))
                    .unwrap_or(0);
                async move {
                    let info = self
                        .command(&format!("clientinfo?clid={clid}"))
                        .await
                        .with_context(|| format!("clientinfo clid={clid}"));
                    (r, clid, info)
                }
            })
            .collect();
        let mut n = 0u64;
        let mut first_err: Option<anyhow::Error> = None;
        let mut pipelined = std::pin::pin!(stream::iter(futs).buffer_unordered(8));
        while let Some((r, clid, info)) = pipelined.next().await {
            match info {
                Ok(info) => {
                    // Empty body = the client left between the two calls:
                    // not here.
                    let muted = info
                        .first()
                        .is_some_and(|v| num_of(v, "client_input_muted") == Some(1));
                    tracing::debug!(
                        "presence row: clid={clid} muted={muted} nick={:?}",
                        str_of(r, "client_nickname")
                    );
                    if !muted && !info.is_empty() {
                        n += 1;
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(n)
    }
}

/// Minimal percent-encoding for query values (RFC 3986 unreserved set).
pub(crate) fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

/// `client_*` fields may come as numbers or numeric strings.
fn num_of(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(|x| match x {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    })
}

fn str_of<'a>(v: &'a Value, key: &str) -> std::borrow::Cow<'a, str> {
    match v.get(key) {
        Some(Value::String(s)) => std::borrow::Cow::Borrowed(s),
        Some(other) => std::borrow::Cow::Owned(other.to_string()),
        None => std::borrow::Cow::Borrowed("<missing>"),
    }
}

/// Poll loop for query mode: pushes the current GoUp/GoDown decision into a
/// watch channel the supervisor subscribes to. Errors retry at the poll rate.
pub fn spawn_presence(
    wq: Arc<WebQuery>,
    grace: Duration,
    poll: Duration,
    exclude: watch::Receiver<Option<u64>>,
    channel: ChannelSel,
) -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut mach = PresenceMachine::new(PresenceMode::Query, grace);
        let mut tick = tokio::time::interval(poll);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut cid_cache: Option<u64> = match &channel {
            ChannelSel::Cid(c) => Some(*c),
            ChannelSel::Name(_) => None,
        };
        loop {
            tick.tick().await;
            // Name selection: resolve once, re-resolve if it ever misses.
            if let ChannelSel::Name(n) = &channel
                && cid_cache.is_none()
            {
                match wq.channel_cid(n).await {
                    Ok(c) => cid_cache = Some(c),
                    Err(e) => tracing::warn!("presence: {e:#}"),
                }
            }
            let cid = cid_cache;
            // Copy out of the watch before awaiting (the guard is !Send).
            let excl: Vec<u64> = exclude.borrow().map(|d| vec![d]).unwrap_or_default();
            match wq.audible_human_count(&excl, cid).await {
                Ok(humans) => {
                    tracing::debug!(
                        "presence poll: humans={humans} excl={excl:?} up={}",
                        mach.up()
                    );
                    if let Some(ev) = mach.on_count(humans, Instant::now()) {
                        tracing::info!("presence: {ev:?} (humans={humans})");
                        let _ = tx.send(matches!(ev, PresenceEvent::GoUp));
                    }
                }
                Err(e) => tracing::warn!("presence poll failed: {e:#}"),
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_mode_up_on_arrival_down_after_grace() {
        let t0 = Instant::now();
        let mut m = PresenceMachine::new(PresenceMode::Query, Duration::from_secs(60));
        assert!(!m.up());
        assert_eq!(m.on_count(0, t0), None); // nobody: stays down
        assert_eq!(
            m.on_count(2, t0 + Duration::from_secs(1)),
            Some(PresenceEvent::GoUp)
        );
        assert_eq!(m.on_count(1, t0 + Duration::from_secs(5)), None); // no re-fire
        assert_eq!(m.on_count(0, t0 + Duration::from_secs(10)), None); // grace starts
        assert_eq!(m.on_count(0, t0 + Duration::from_secs(69)), None); // grace not over
        assert_eq!(
            m.on_count(0, t0 + Duration::from_secs(71)),
            Some(PresenceEvent::GoDown)
        );
        assert!(!m.up());
    }

    #[test]
    fn arrival_during_grace_resets_timer() {
        let t0 = Instant::now();
        let mut m = PresenceMachine::new(PresenceMode::Query, Duration::from_secs(10));
        m.on_count(1, t0);
        assert_eq!(m.on_count(0, t0 + Duration::from_secs(4)), None);
        assert_eq!(m.on_count(1, t0 + Duration::from_secs(8)), None); // visitor returns
        assert_eq!(m.on_count(0, t0 + Duration::from_secs(12)), None);
        // 10 s of *continuous* emptiness from t=12 is needed.
        assert_eq!(m.on_count(0, t0 + Duration::from_secs(21)), None);
        assert_eq!(
            m.on_count(0, t0 + Duration::from_secs(23)),
            Some(PresenceEvent::GoDown)
        );
    }

    #[test]
    fn connected_mode_starts_up_and_never_goes_down() {
        let t0 = Instant::now();
        let mut m = PresenceMachine::new(PresenceMode::Connected, Duration::from_secs(5));
        assert!(m.up());
        assert_eq!(m.on_count(0, t0 + Duration::from_secs(100)), None);
    }

    #[test]
    fn occupancy_edges_debounce() {
        let mut m = PresenceMachine::new(PresenceMode::Connected, Duration::from_secs(1));
        assert_eq!(m.on_occupancy(true), Some(PresenceEvent::Occupied(true)));
        assert_eq!(m.on_occupancy(true), None);
        assert_eq!(m.on_occupancy(false), Some(PresenceEvent::Occupied(false)));
        assert_eq!(m.on_occupancy(false), None);
    }

    #[test]
    fn webquery_parses_stringly_rows_and_excludes() {
        let row = |clid: &str, ctype: &str, dbid: &str| -> Value {
            serde_json::json!({
                "client_id": clid, "client_type": ctype, "client_database_id": dbid,
                "client_nickname": "x",
            })
        };
        let rows = [
            row("1", "0", "2"), // human
            row("2", "0", "3"), // human (bot)
            row("3", "1", "0"), // server query client
            row("4", "0", "5"), // human
        ];
        let humans = rows
            .iter()
            .filter(|c| num_of(c, "client_type") == Some(0))
            .filter(|c| ![3u64].contains(&num_of(c, "client_database_id").unwrap()))
            .count();
        assert_eq!(humans, 2);
    }

    #[test]
    fn mute_flags_parse_stringly_and_audibility_follows() {
        // WebQuery returns every value as a string; 1 means mic muted.
        let muted = serde_json::json!({ "client_input_muted": "1" });
        let open = serde_json::json!({ "client_input_muted": "0" });
        let numeric = serde_json::json!({ "client_input_muted": 0 });
        assert_eq!(num_of(&muted, "client_input_muted"), Some(1));
        assert_eq!(num_of(&open, "client_input_muted"), Some(0));
        assert_eq!(num_of(&numeric, "client_input_muted"), Some(0));
        // Same predicate audible_human_count uses per clientinfo row:
        let audible = |v: &Value| num_of(v, "client_input_muted") != Some(1) && !v.is_null();
        assert!(!audible(&muted));
        assert!(audible(&open));
        // A row without the field (unexpected shape) is treated as unmuted.
        assert!(audible(&serde_json::json!({})));
    }

    #[test]
    fn row_filter_excludes_bot_nick_and_other_channels() {
        let wq = WebQuery::new("http://127.0.0.1:10080", "k").with_bot_nick("Quark");
        let row = |nick: &str, ctype: &str, cid: &str, dbid: &str| -> Value {
            serde_json::json!({
                "client_nickname": nick, "client_type": ctype,
                "cid": cid, "client_database_id": dbid, "clid": dbid,
            })
        };
        let excl = [42u64];
        // Human in channel 2: counts when channel unrestricted or == 2.
        let hum = row("Hum1", "0", "2", "7");
        assert!(wq.row_is_human(&hum, &excl, None));
        assert!(wq.row_is_human(&hum, &excl, Some(2)));
        // Other channel excluded (the outsider problem).
        assert!(!wq.row_is_human(&row("etany", "0", "1", "9"), &excl, Some(2)));
        // Bot by nick, and by dbid even under a ghost's stale name.
        assert!(!wq.row_is_human(&row("Quark", "0", "2", "42"), &excl, Some(2)));
        assert!(!wq.row_is_human(&row("TimeToBeMean", "0", "2", "42"), &excl, Some(2)));
        // Query clients never count.
        assert!(!wq.row_is_human(&row("serveradmin", "1", "2", "1"), &excl, Some(2)));
    }
}
