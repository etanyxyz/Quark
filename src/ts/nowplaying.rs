//! Phase 9: now-playing info in TS (PLAN.md).
//!
//! - Baseline: "♪ Artist – Title" in the bot's client description through
//!   WebQuery `clientedit` (works on TS6 beta; needs query access).
//! - Cover art: the resized album cover is uploaded as the bot's avatar and
//!   flagged with its md5 (`client_flag_avatar`); the session performs the
//!   file transfer and the `clientupdate`.
//!
//! Updates happen on track change (plus once when the link comes up) and are
//! rate limited so flood protection is never triggered.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::jellyfin::Jellyfin;
use crate::player::{ConnStatus, PlayerHandle, Snapshot};
use crate::ts::chat::ChatReply;
use crate::ts::presence::WebQuery;

/// Minimum spacing between description/avatar updates.
const RATE_LIMIT: Duration = Duration::from_secs(6);
/// Avatar edge in pixels (small enough for TS, big enough to recognise).
const AVATAR_PX: u32 = 256;

fn description_for(s: &Snapshot, web_url: Option<&str>) -> String {
    match &s.current {
        Some(e) => {
            let artists = e.track.artists.join(", ");
            let text = if artists.is_empty() {
                format!("♪ {}", e.track.title)
            } else {
                format!("♪ {artists} – {}", e.track.title)
            };
            let mut text = text;
            if let Some(url) = web_url {
                text.push_str(" · ");
                text.push_str(url);
            }
            text.chars().take(200).collect()
        }
        None => web_url.map(|u| u.to_string()).unwrap_or_default(),
    }
}

/// md5 hex of the avatar bytes — the value the server expects in
/// `client_flag_avatar`.
pub fn avatar_hash(bytes: &[u8]) -> String {
    use md5::Digest as _;
    hex::encode(md5::Md5::digest(bytes))
}

pub struct NowPlaying {
    jf: Arc<Jellyfin>,
    wq: Option<Arc<WebQuery>>,
    nick: String,
    web_url: Option<String>,
    reply_tx: Option<mpsc::UnboundedSender<ChatReply>>,
    last_track: Option<String>,
    last_cover: Option<String>,
    last_update: Option<Instant>,
    last_conn: ConnStatus,
    /// An update leg failed: the next publish retries even though nothing
    /// changed (#41). Retries stay rate-limited, so flood protection holds.
    retry_pending: bool,
}

impl NowPlaying {
    pub fn new(
        jf: Arc<Jellyfin>,
        wq: Option<Arc<WebQuery>>,
        nick: String,
        web_url: Option<String>,
        reply_tx: Option<mpsc::UnboundedSender<ChatReply>>,
    ) -> Self {
        Self {
            jf,
            wq,
            nick,
            web_url,
            reply_tx,
            last_track: None,
            last_cover: None,
            last_update: None,
            last_conn: ConnStatus::Disconnected,
            retry_pending: false,
        }
    }

    async fn publish(&mut self, s: &Snapshot) {
        if s.connection != ConnStatus::Connected {
            self.last_conn = s.connection;
            return;
        }
        // A fresh link loses the description and usually the avatar flag:
        // republish everything once when we (re)connect.
        if self.last_conn != ConnStatus::Connected {
            self.last_track = None;
            self.last_cover = None;
        }
        self.last_conn = s.connection;
        let track_key = s.current.as_ref().map(|e| e.track.id.clone());
        let cover = s
            .current
            .as_ref()
            .and_then(|e| e.track.cover_item_id.clone());
        let track_changed = track_key != self.last_track;
        let cover_changed = cover.is_some() && cover != self.last_cover;
        if !track_changed && !cover_changed && !self.retry_pending {
            return;
        }
        if let Some(t) = self.last_update
            && t.elapsed() < RATE_LIMIT
        {
            // Rate-limited: a failed attempt keeps `retry_pending` set, so
            // the retry fires as soon as the window opens (#41).
            return;
        }
        tracing::debug!(
            "nowplaying: publishing (track={track_key:?} cover={cover:?} changed={track_changed}/{cover_changed} retry={})",
            self.retry_pending
        );
        self.last_update = Some(Instant::now());
        self.last_track = track_key;
        self.retry_pending = false;

        // Baseline: description through WebQuery.
        if let Some(wq) = &self.wq {
            let text = description_for(s, self.web_url.as_deref());
            match wq.client_by_nick(&self.nick).await {
                Ok(Some(clid)) => match wq.set_description(clid, &text).await {
                    Ok(()) => tracing::info!("nowplaying: description -> {text:?}"),
                    Err(e) => {
                        tracing::warn!("nowplaying: description update failed: {e:#}");
                        self.retry_pending = true;
                    }
                },
                Ok(None) => tracing::debug!("nowplaying: bot row not found for description"),
                Err(e) => {
                    tracing::warn!("nowplaying: client lookup failed: {e:#}");
                    self.retry_pending = true;
                }
            }
        }

        // Cover art: upload as avatar.
        if cover_changed
            && let Some(tx) = &self.reply_tx
            && let Some(item) = cover
        {
            match self.jf.cover(&item, AVATAR_PX).await {
                Ok(Some(bytes)) => {
                    let hash = avatar_hash(&bytes);
                    tracing::info!(
                        "nowplaying: avatar upload {} bytes (md5 {hash})",
                        bytes.len()
                    );
                    if tx
                        .send(ChatReply::Avatar {
                            bytes: bytes.to_vec(),
                            hash,
                        })
                        .is_err()
                    {
                        tracing::warn!("nowplaying: avatar channel closed");
                        self.retry_pending = true;
                    } else {
                        self.last_cover = Some(item);
                    }
                }
                Ok(None) => tracing::debug!("nowplaying: no cover for {item}"),
                Err(e) => {
                    tracing::warn!("nowplaying: cover fetch failed: {e:#}");
                    self.retry_pending = true;
                }
            }
        }
    }
}

/// Background task: follows the player and publishes now-playing metadata.
pub fn spawn(
    player: PlayerHandle,
    jf: Arc<Jellyfin>,
    wq: Option<Arc<WebQuery>>,
    nick: String,
    web_url: Option<String>,
    reply_tx: Option<mpsc::UnboundedSender<ChatReply>>,
) -> tokio::task::JoinHandle<()> {
    tracing::info!(
        "nowplaying: task up (description={}, avatar={})",
        wq.is_some(),
        reply_tx.is_some()
    );
    let mut np = NowPlaying::new(jf, wq, nick, web_url, reply_tx);
    let mut rx = player.subscribe();
    tokio::spawn(async move {
        loop {
            // Publish whatever the current snapshot says; then wait for the
            // next change (track/connection changes are what matter).
            let s = {
                let guard = rx.borrow_and_update();
                guard.clone()
            };
            np.publish(&s).await;
            if rx.changed().await.is_err() {
                return;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_hash_matches_known_value() {
        assert_eq!(avatar_hash(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    }
}
