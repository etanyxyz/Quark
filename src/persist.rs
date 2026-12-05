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
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::jellyfin::Jellyfin;
use crate::jellyfin::models::Track;
use crate::player::{PlayerHandle, PlayState, RepeatMode, Snapshot};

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
        }
    }
}

impl SavedTrack {
    fn into_track(self) -> Track {
        Track {
            id: self.id,
            title: self.title,
            artists: self.artists,
            album: self.album,
            duration: Duration::from_secs_f64(self.duration.max(0.0)),
            cover_item_id: self.cover,
            container: self.container,
            codec: self.codec,
            size_bytes: self.size_bytes,
            normalization_gain: self.normalization_gain,
        }
    }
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

    let mut kept = Vec::with_capacity(st.queue.len());
    let mut missing = 0usize;
    for t in std::mem::take(&mut st.queue) {
        match jf.track(&t.id).await {
            Ok(fresh) => {
                // Trust Jellyfin's current metadata (titles/artists change).
                kept.push(SavedTrack::from(&fresh));
            }
            Err(_) => {
                tracing::warn!("persist: dropping track {} {:?} (gone from Jellyfin)", t.id, t.title);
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
    let mut rx: watch::Receiver<Snapshot> = player.subscribe();
    tokio::spawn(async move {
        let mut dirty = false;
        let mut last_write = std::time::Instant::now() - DEBOUNCE;
        loop {
            tokio::select! {
                r = rx.changed() => {
                    if r.is_err() {
                        return;
                    }
                    // borrow in a scope so the !Send guard never crosses await
                    let changed = {
                        let _now = rx.borrow_and_update();
                        true
                    };
                    if changed {
                        dirty = true;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            if dirty && last_write.elapsed() >= DEBOUNCE {
                let snap = player.snapshot();
                // Do not persist an empty queue over a good file at startup.
                if !snap.queue.is_empty() {
                    if let Err(e) = write_atomic(&path, &from_snapshot(&snap)) {
                        tracing::warn!("persist: save failed: {e:#}");
                    }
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
pub fn apply(player: &PlayerHandle, st: SavedState) -> Result<()> {
    let (tracks, index, position, volume, shuffle, repeat, was_playing) = restore_parts(st);
    player.send(crate::player::Command::Restore {
        tracks,
        index,
        position,
        volume,
        shuffle,
        repeat,
        was_playing,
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
            album: Some("B".into()),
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
            current: Some(QueueEntry { id: 2, track: track("x", "X") }),
            position: Duration::from_secs_f64(61.5),
            queue: vec![
                QueueEntry { id: 1, track: track("a", "A") },
                QueueEntry { id: 2, track: track("x", "X") },
            ],
            shuffle: true,
            repeat: RepeatMode::One,
            volume: 42,
            connection: ConnStatus::Connected,
            presence: Presence::Occupied,
            last_error: None,
        };
        let st = from_snapshot(&s);
        assert_eq!(st.current, 1);
        assert_eq!(st.position, 61.5);
        assert_eq!(st.queue.len(), 2);
        assert!(st.was_playing);
        assert_eq!(st.repeat, "one");

        let (tracks, index, pos, vol, sh, rep, playing) = restore_parts(st.clone());
        assert_eq!((tracks.len(), index, vol, sh, rep, playing), (2, 1, 42, true, RepeatMode::One, true));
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
        };
        write_atomic(&path, &st).unwrap();
        let raw: SavedState = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw.position, 12.0);
        assert!(!path.with_extension("json.tmp").exists(), "tmp must be renamed away");
        std::fs::remove_dir_all(&dir).ok();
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
}