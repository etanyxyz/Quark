//! State persistence (PLAN.md Phase 8): queue, cursor, position, volume,
//! modes and "was playing" to `data/state.json`.
//!
//! - Writes are atomic (`state.json.tmp` + rename) and debounced by the
//!   watcher task, plus a forced save on shutdown.
//! - Loading validates tracks against Jellyfin and drops the ones that no
//!   longer exist (with a log line), re-pointing the cursor.
//! - Restoring never starts audio; the player keeps the position and the
//!   first connect/manual play resumes from there.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::jellyfin::Jellyfin;
use crate::jellyfin::models::Track;
use crate::player::{PlayState, PlayerHandle, RepeatMode, Snapshot};

const VERSION: u32 = 1;
/// Minimum interval between debounced writes once something changed.
const DEBOUNCE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedTrack {
    id: String,
    title: String,
    artists: Vec<String>,
    album: Option<String>,
    duration: f64,
    cover: Option<String>,
    container: Option<String>,
    codec: Option<String>,
    size_bytes: Option<u64>,
    normalization_gain: Option<f32>,
    #[serde(default)]
    artist_ids: Vec<String>,
    #[serde(default)]
    album_id: Option<String>,
}

impl From<&Track> for SavedTrack {
    fn from(t: &Track) -> Self {
        Self {
            id: t.id.clone(),
            title: t.title.clone(),
            artists: t.artists.clone(),
            album: t.album.clone(),
            duration: t.duration.as_secs_f64(),
            cover: t.cover_item_id.clone(),
            container: t.container.clone(),
            codec: t.codec.clone(),
            size_bytes: t.size_bytes,
            normalization_gain: t.normalization_gain,
            artist_ids: t.artist_ids.clone(),
            album_id: t.album_id.clone(),
        }
    }
}

impl SavedTrack {
    fn into_track(self) -> Track {
        Track {
            id: self.id,
            title: self.title,
            artists: self.artists,
            artist_ids: self.artist_ids,
            album: self.album,
            album_id: self.album_id,
            duration: Duration::from_secs_f64(self.duration.max(0.0)),
            cover_item_id: self.cover,
            container: self.container,
            codec: self.codec,
            size_bytes: self.size_bytes,
            normalization_gain: self.normalization_gain,
        }
    }
}

/// One recently-played entry (track + unix seconds), newest first.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedHistory {
    pub track: SavedTrack,
    pub at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedState {
    pub version: u32,
    pub saved_at: u64,
    pub queue: Vec<SavedTrack>,
    /// Index into `queue` of the current track.
    pub current: usize,
    pub position: f64,
    pub volume: u32,
    pub shuffle: bool,
    pub repeat: String,
    pub was_playing: bool,
    /// Audio output settings (absent in pre-whisper state files).
    #[serde(default)]
    pub whisper: bool,
    #[serde(default = "default_bitrate_kbps")]
    pub bitrate_kbps: u32,
    /// Recently played, newest first (absent in older state files).
    #[serde(default)]
    pub history: Vec<SavedHistory>,
}

fn default_bitrate_kbps() -> u32 {
    crate::audio::settings::MAX_NORMAL_KBPS
}

fn repeat_str(r: RepeatMode) -> &'static str {
    match r {
        RepeatMode::Off => "off",
        RepeatMode::One => "one",
        RepeatMode::All => "all",
    }
}

pub fn repeat_of(s: &str) -> RepeatMode {
    match s {
        "one" => RepeatMode::One,
        "all" => RepeatMode::All,
        _ => RepeatMode::Off,
    }
}

fn from_snapshot(s: &Snapshot) -> SavedState {
    let cur_index = s
        .current
        .as_ref()
        .and_then(|c| s.queue.iter().position(|e| e.id == c.id))
        .unwrap_or(0);
    SavedState {
        version: VERSION,
        saved_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        queue: s.queue.iter().map(|e| SavedTrack::from(&e.track)).collect(),
        current: cur_index,
        position: s.position.as_secs_f64(),
        volume: s.volume,
        shuffle: s.shuffle,
        repeat: repeat_str(s.repeat).to_string(),
        was_playing: s.state == PlayState::Playing,
        whisper: s.whisper,
        bitrate_kbps: s.bitrate_kbps,
        history: s
            .history
            .iter()
            .map(|h| SavedHistory {
                track: SavedTrack::from(&h.track),
                at: h.at,
            })
            .collect(),
    }
}

/// Atomic write: temp file in the same directory, then rename.
pub fn write_atomic(path: &Path, state: &SavedState) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(state).context("serialize state")?;
    std::fs::write(&tmp, data).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("rename {}", path.display()))?;
    Ok(())
}

/// Snapshot the player and save immediately (shutdown path).
pub fn save_now(player: &PlayerHandle, path: &Path) -> Result<()> {
    let snap = player.snapshot();
    write_atomic(path, &from_snapshot(&snap))
}

/// Load and validate. Tracks that no longer exist in Jellyfin are dropped;
/// the cursor follows. Returns None when there is no state file.
pub async fn load(jf: &Jellyfin, path: &Path) -> Result<Option<SavedState>> {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let mut st: SavedState = match serde_json::from_slice(&data) {
        Ok(st) => st,
        Err(e) => {
            // Corrupted file: keep it for inspection and start clean.
            let backup = path.with_extension(format!(
                "json.corrupt-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            ));
            tracing::warn!(
                "persist: {} is corrupted ({e}); moving to {} and starting clean",
                path.display(),
                backup.display()
            );
            std::fs::rename(path, &backup).ok();
            return Ok(None);
        }
    };
    if st.version != VERSION {
        tracing::warn!("persist: unknown state version {}; ignoring", st.version);
        return Ok(None);
    }
    let current_id = st.queue.get(st.current).map(|t| t.id.clone());

    // Validate against Jellyfin with bounded parallelism, preserving the
    // saved order: 200 sequential round-trips used to gate the cold start
    // (#31). buffer_unordered yields results in input order, so the
    // current-index remap below stays correct.
    let futs = std::mem::take(&mut st.queue).into_iter().map(|t| {
        let id = t.id.clone();
        let title = t.title.clone();
        async move {
            let res = jf.track(&id).await;
            (id, title, res)
        }
    });
    let resolved: Vec<_> = stream::iter(futs).buffer_unordered(8).collect().await;
    let mut kept = Vec::with_capacity(resolved.len());
    let mut missing = 0usize;
    for (id, title, res) in resolved {
        match res {
            Ok(fresh) => {
                // Trust Jellyfin's current metadata (titles/artists change).
                kept.push(SavedTrack::from(&fresh));
            }
            Err(_) => {
                tracing::warn!("persist: dropping track {id} {title:?} (gone from Jellyfin)");
                missing += 1;
            }
        }
    }
    if missing > 0 {
        st.current = match current_id {
            Some(id) => kept.iter().position(|t| t.id == id).unwrap_or(0),
            None => 0,
        };
    }
    st.queue = kept;
    if st.queue.is_empty() {
        tracing::info!("persist: saved queue is empty after validation; nothing to restore");
        return Ok(None);
    }
    if st.current >= st.queue.len() {
        st.current = st.queue.len() - 1;
    }
    Ok(Some(st))
}

/// Background saver: watches the player snapshot (position moves included)
/// and writes at most once per [`DEBOUNCE`] while something changes.
pub fn spawn_watcher(player: PlayerHandle, path: PathBuf) -> tokio::task::JoinHandle<()> {
    spawn_watcher_debounced(player, path, DEBOUNCE)
}

fn spawn_watcher_debounced(
    player: PlayerHandle,
    path: PathBuf,
    debounce: Duration,
) -> tokio::task::JoinHandle<()> {
    let mut rx: watch::Receiver<Snapshot> = player.subscribe();
    tokio::spawn(async move {
        let mut dirty = false;
        // An empty queue is only persisted once a non-empty one has been
        // seen (#7): that distinguishes "the user cleared the queue" (must
        // reach disk, or a restart resurrects the old one) from the startup
        // snapshot before a restore lands (must never clobber a good file).
        // Seeding from the current value covers a restore that was applied
        // before this watcher subscribed.
        let mut established = !rx.borrow().queue.is_empty();
        let mut last_write = std::time::Instant::now() - debounce;
        loop {
            tokio::select! {
                r = rx.changed() => {
                    if r.is_err() {
                        return;
                    }
                    // borrow in a scope so the !Send guard never crosses await
                    if !rx.borrow_and_update().queue.is_empty() {
                        established = true;
                    }
                    dirty = true;
                }
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            if dirty && last_write.elapsed() >= debounce {
                let snap = player.snapshot();
                if !snap.queue.is_empty() {
                    established = true;
                }
                if established && let Err(e) = write_atomic(&path, &from_snapshot(&snap)) {
                    tracing::warn!("persist: save failed: {e:#}");
                }
                dirty = false;
                last_write = std::time::Instant::now();
            }
        }
    })
}

/// Convenience: turn a [`SavedState`] into the restore command payload.
pub fn restore_parts(st: SavedState) -> (Vec<Track>, usize, f64, u32, bool, RepeatMode, bool) {
    let tracks = st.queue.into_iter().map(SavedTrack::into_track).collect();
    (
        tracks,
        st.current,
        st.position,
        st.volume,
        st.shuffle,
        repeat_of(&st.repeat),
        st.was_playing,
    )
}

/// Used by the assembly at startup: apply a loaded state to the player.
pub fn apply(player: &PlayerHandle, mut st: SavedState) -> Result<()> {
    let (whisper, bitrate_kbps) = (st.whisper, st.bitrate_kbps);
    let history = std::mem::take(&mut st.history)
        .into_iter()
        .map(|h| crate::player::HistoryEntry {
            track: h.track.into_track(),
            at: h.at,
        })
        .collect();
    let (tracks, index, position, volume, shuffle, repeat, was_playing) = restore_parts(st);
    player.send(crate::player::Command::Restore {
        tracks,
        index,
        position,
        volume,
        shuffle,
        repeat,
        was_playing,
        whisper,
        bitrate_kbps,
        history,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::{ConnStatus, Presence, QueueEntry};

    fn track(id: &str, title: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: vec!["A".into()],
            artist_ids: vec![],
            album: Some("B".into()),
            album_id: None,
            duration: Duration::from_secs(200),
            cover_item_id: None,
            normalization_gain: None,
            container: None,
            codec: None,
            size_bytes: None,
        }
    }

    #[test]
    fn snapshot_to_state_and_back() {
        let s = Snapshot {
            state: PlayState::Playing,
            current: Some(QueueEntry {
                id: 2,
                track: track("x", "X"),
            }),
            position: Duration::from_secs_f64(61.5),
            queue: vec![
                QueueEntry {
                    id: 1,
                    track: track("a", "A"),
                },
                QueueEntry {
                    id: 2,
                    track: track("x", "X"),
                },
            ],
            shuffle: true,
            repeat: RepeatMode::One,
            volume: 42,
            connection: ConnStatus::Connected,
            presence: Presence::Occupied,
            last_error: None,
            whisper: true,
            bitrate_kbps: 256,
            history: vec![],
            queue_version: 0,
        };
        let st = from_snapshot(&s);
        assert_eq!(st.current, 1);
        assert_eq!(st.position, 61.5);
        assert_eq!(st.queue.len(), 2);
        assert!(st.was_playing);
        assert_eq!(st.repeat, "one");
        assert!(st.whisper);
        assert_eq!(st.bitrate_kbps, 256);

        let (tracks, index, pos, vol, sh, rep, playing) = restore_parts(st.clone());
        assert_eq!(
            (tracks.len(), index, vol, sh, rep, playing),
            (2, 1, 42, true, RepeatMode::One, true)
        );
        assert_eq!(pos, 61.5);

        // JSON round-trip keeps everything.
        let json = serde_json::to_string(&st).unwrap();
        let back: SavedState = serde_json::from_str(&json).unwrap();
        assert_eq!(back.position, 61.5);
        assert_eq!(back.queue[1].title, "X");
        assert_eq!(back.saved_at, st.saved_at);
    }

    #[test]
    fn atomic_write_creates_parent_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("ts6p-{}", std::process::id()));
        let path = dir.join("sub").join("state.json");
        let st = SavedState {
            version: VERSION,
            saved_at: 7,
            queue: vec![SavedTrack::from(&track("a", "A"))],
            current: 0,
            position: 12.0,
            volume: 30,
            shuffle: false,
            repeat: "off".into(),
            was_playing: false,
            whisper: false,
            bitrate_kbps: 128,
            history: vec![SavedHistory {
                track: SavedTrack::from(&track("h", "H")),
                at: 42,
            }],
        };
        write_atomic(&path, &st).unwrap();
        let raw: SavedState = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw.position, 12.0);
        assert_eq!(raw.history.len(), 1);
        assert_eq!(raw.history[0].track.id, "h");
        assert_eq!(raw.history[0].at, 42);
        assert!(
            !path.with_extension("json.tmp").exists(),
            "tmp must be renamed away"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pre_whisper_state_files_load_with_defaults() {
        // A state.json written before audio settings existed must still load.
        let old = r#"{
            "version": 1, "saved_at": 7,
            "queue": [{"id":"a","title":"A","artists":["X"],"album":null,
                       "duration":10.0,"cover":null,"container":null,
                       "codec":null,"size_bytes":null,"normalization_gain":null}],
            "current": 0, "position": 1.0, "volume": 30,
            "shuffle": false, "repeat": "off", "was_playing": true
        }"#;
        let st: SavedState = serde_json::from_str(old).unwrap();
        assert!(!st.whisper);
        assert_eq!(st.bitrate_kbps, 128);
        assert!(st.was_playing);
    }

    #[test]
    fn repeat_strings_map_both_ways() {
        for (r, s) in [
            (RepeatMode::Off, "off"),
            (RepeatMode::One, "one"),
            (RepeatMode::All, "all"),
        ] {
            assert_eq!(repeat_str(r), s);
            assert_eq!(repeat_of(s), r);
        }
    }

    /// Minimal fetcher: real (tiny) WAV bytes through the real decode path.
    struct NoFetch;
    impl crate::player::Fetcher for NoFetch {
        fn fetch(
            &self,
            track: Track,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<crate::audio::source::EncodedFile>>
                    + Send
                    + '_,
            >,
        > {
            let secs = track.duration.as_secs_f64();
            Box::pin(async move { Ok(crate::player::backend::tone_wav_file(secs)) })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn watcher_persists_cleared_queue() {
        // #7: a queue the user cleared must reach disk — otherwise a restart
        // resurrects the old one. Uses a short debounce so the test stays fast.
        let dir = std::env::temp_dir().join(format!("quark-persist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let old = SavedState {
            version: VERSION,
            saved_at: 0,
            queue: vec![SavedTrack::from(&track("old", "Old"))],
            current: 0,
            position: 1.0,
            volume: 30,
            shuffle: false,
            repeat: "off".into(),
            was_playing: false,
            whisper: false,
            bitrate_kbps: 128,
            history: vec![],
        };
        write_atomic(&path, &old).unwrap();

        let settings = crate::audio::settings::AudioSettings::new(false, 128);
        let (backend, threads) =
            crate::player::AudioBackend::spawn(settings.clone(), 50, |_| true).unwrap();
        let (player, _ptask) =
            crate::player::Player::spawn(std::sync::Arc::new(NoFetch), backend, 50, settings);
        let _watcher =
            spawn_watcher_debounced(player.clone(), path.clone(), Duration::from_millis(100));

        let t = Track {
            id: "a".into(),
            title: "A".into(),
            artists: vec![],
            artist_ids: vec![],
            album: None,
            album_id: None,
            duration: Duration::from_secs_f64(0.2),
            cover_item_id: None,
            normalization_gain: None,
            container: Some("wav".into()),
            codec: None,
            size_bytes: None,
        };
        player
            .send(crate::player::Command::Play {
                tracks: vec![t],
                start: 0,
            })
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while player.snapshot().queue.is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !player.snapshot().queue.is_empty(),
            "queue never became non-empty"
        );

        player.send(crate::player::Command::Clear).unwrap();
        let mut persisted_empty = false;
        while tokio::time::Instant::now() < deadline {
            let empty = std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<SavedState>(&raw).ok())
                .is_some_and(|st| st.queue.is_empty());
            if empty {
                persisted_empty = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(persisted_empty, "cleared (empty) queue was not persisted");
        threads.shutdown();
        std::fs::remove_dir_all(&dir).ok();
    }
}
