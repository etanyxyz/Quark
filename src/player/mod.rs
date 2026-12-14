//! Player actor (PLAN.md Phase 4).
//!
//! One task owns all playback state. It takes [`Command`]s over an mpsc
//! channel, publishes [`Snapshot`]s on a watch channel, schedules jobs on the
//! [`AudioBackend`] and prefetches upcoming tracks through a pluggable
//! [`Fetcher`] so the actor logic is testable without a Jellyfin server.

pub mod backend;
pub mod queue;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{mpsc, watch};

use crate::audio::settings::AudioSettings;
use crate::audio::source::EncodedFile;
use crate::jellyfin::models::Track;

pub use backend::{AudioBackend, BackendThreads, PlayJob, Progress};
pub use queue::{EnqueueMode, EntryId, PlayQueue, QueueEntry, RepeatMode};

/// Fetch this many seconds before the track ends (PLAN prefetch rule).
const PREFETCH_SECS: f64 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    Stopped,
    Playing,
    Paused,
}

/// Filled in by the Phase 5 connection supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
}

/// Filled in by the Phase 5 presence manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Presence {
    #[default]
    Unknown,
    Empty,
    Occupied,
}

/// One recently-played track (unix seconds), newest first.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryEntry {
    pub track: Track,
    pub at: u64,
}

/// Cap of the recently-played ring (persisted + shown in the UI).
pub const HISTORY_MAX: usize = 50;

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub state: PlayState,
    pub current: Option<QueueEntry>,
    pub position: Duration,
    /// Queue in playback order, including the current track.
    pub queue: Vec<QueueEntry>,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub volume: u32,
    pub connection: ConnStatus,
    pub presence: Presence,
    /// Last recoverable error (Jellyfin fetch/decode failure etc.) for the GUI.
    pub last_error: Option<String>,
    /// Whisper-mode sending (bypasses TS6's 500-byte normal-voice cap).
    pub whisper: bool,
    /// Opus codec quality in kbps (live setting).
    pub bitrate_kbps: u32,
    /// Recently played, newest first.
    pub history: Vec<HistoryEntry>,
    /// Bumped whenever `publish()` detects a structural change (state,
    /// current entry, queue ids/order, modes, volume, audio settings,
    /// history, error). The SSE layer ships the full queue document only
    /// when this moves; position-only updates ride as small tick docs
    /// (#25).
    pub queue_version: u64,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            state: PlayState::Stopped,
            current: None,
            position: Duration::ZERO,
            queue: Vec::new(),
            shuffle: false,
            repeat: RepeatMode::Off,
            volume: 60,
            connection: ConnStatus::Disconnected,
            presence: Presence::Unknown,
            last_error: None,
            whisper: false,
            bitrate_kbps: crate::audio::settings::MAX_NORMAL_KBPS,
            history: Vec::new(),
            queue_version: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Command {
    /// Replace the queue and start at index `start`.
    Play {
        tracks: Vec<Track>,
        start: usize,
    },
    Pause,
    Resume,
    TogglePause,
    /// Silence now; keeps the queue and modes.
    Stop,
    Next,
    Prev,
    Seek {
        secs: f64,
    },
    Volume {
        percent: u32,
    },
    Shuffle {
        on: bool,
    },
    Repeat {
        mode: RepeatMode,
    },
    /// Live audio output settings (web UI): whisper mode + codec quality.
    /// `None` fields keep their current value; safety clamps apply.
    AudioSettings {
        whisper: Option<bool>,
        bitrate_kbps: Option<u32>,
    },
    Enqueue {
        tracks: Vec<Track>,
        mode: EnqueueMode,
    },
    Remove {
        id: EntryId,
    },
    Move {
        id: EntryId,
        to: usize,
    },
    Jump {
        pos: usize,
    },
    /// Drop the whole queue and stop.
    Clear,
    /// Presence-driven pause (PLAN Phase 5): distinguished from a manual
    /// pause so `resume_on_return` can undo it.
    AutoPause,
    /// After a reconnect: replay the current entry from cached bytes and
    /// undo an idle pause.
    ResyncAfterReturn,
    /// Phase 5 integration points.
    SetConnection(ConnStatus),
    SetPresence(Presence),
    /// Phase 8: replace the queue with a persisted one. Never starts audio;
    /// `was_playing` decides whether the next connect resumes at `position`.
    Restore {
        tracks: Vec<Track>,
        index: usize,
        position: f64,
        volume: u32,
        shuffle: bool,
        repeat: RepeatMode,
        was_playing: bool,
        whisper: bool,
        bitrate_kbps: u32,
        history: Vec<HistoryEntry>,
    },
}

/// Track-bytes provider: Jellyfin in production, canned in tests.
pub trait Fetcher: Send + Sync {
    fn fetch(&self, track: Track)
    -> Pin<Box<dyn Future<Output = Result<EncodedFile>> + Send + '_>>;
}

#[derive(Clone)]
pub struct PlayerHandle {
    tx: mpsc::UnboundedSender<ActorMsg>,
    state: watch::Receiver<Snapshot>,
}

impl PlayerHandle {
    pub fn send(&self, cmd: Command) -> Result<()> {
        self.tx
            .send(ActorMsg::Cmd(cmd))
            .map_err(|_| anyhow::anyhow!("player actor gone"))
    }

    pub fn snapshot(&self) -> Snapshot {
        self.state.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Snapshot> {
        self.state.clone()
    }
}

enum ActorMsg {
    Cmd(Command),
    Fetched {
        id: EntryId,
        result: Result<EncodedFile>,
    },
    /// Prefetch fired but nothing could be played (all broken).
    AdvanceAfterFailure(EntryId),
}

pub struct Player;

impl Player {
    pub fn spawn(
        fetcher: Arc<dyn Fetcher>,
        backend: AudioBackend,
        volume: u32,
        settings: AudioSettings,
    ) -> (PlayerHandle, tokio::task::JoinHandle<()>) {
        Self::spawn_with(
            fetcher,
            backend,
            volume,
            settings,
            Duration::from_millis(200),
        )
    }

    fn spawn_with(
        fetcher: Arc<dyn Fetcher>,
        backend: AudioBackend,
        volume: u32,
        settings: AudioSettings,
        poll: Duration,
    ) -> (PlayerHandle, tokio::task::JoinHandle<()>) {
        let (ct, cr) = mpsc::unbounded_channel::<ActorMsg>();
        let (whisper, bitrate_kbps) = settings.snapshot();
        let (st, sr) = watch::channel(Snapshot {
            volume,
            whisper,
            bitrate_kbps,
            ..Default::default()
        });
        let mut actor = Actor {
            queue: PlayQueue::new(0x9E37_79B9_7F4A_7C15),
            backend,
            fetcher,
            settings,
            tx: ct.clone(),
            prefetched: HashMap::new(),
            fetching: HashSet::new(),
            chained: HashSet::new(),
            current_file: None,
            pending_play: None,
            state: PlayState::Stopped,
            auto_paused: false,
            resume_at: None,
            last_error: None,
            history: Vec::new(),
            queue_version: 0,
            out: st,
            rx: cr,
        };
        let handle = PlayerHandle { tx: ct, state: sr };
        let task = tokio::spawn(async move { actor.run(poll).await });
        (handle, task)
    }
}

/// Restored-but-not-started playback (Phase 8).
#[derive(Debug, Clone, Copy)]
struct ResumeAt {
    position: Duration,
    wanted: bool,
}

struct Actor {
    queue: PlayQueue,
    backend: AudioBackend,
    fetcher: Arc<dyn Fetcher>,
    /// Shared with the pacer (bitrate) and supervisor (whisper wrapping).
    settings: AudioSettings,
    tx: mpsc::UnboundedSender<ActorMsg>,
    prefetched: HashMap<EntryId, Arc<EncodedFile>>,
    fetching: HashSet<EntryId>,
    /// Sent to the backend but not yet audible.
    ///
    /// **Chained invariant (#43):** every id in `chained` has a matching
    /// job in the backend's deque, and the backend's queued-but-inaudible
    /// jobs are exactly this set — the two representations must never
    /// diverge, or the run-out guard (`chained.is_empty()`, L788-ish)
    /// stalls playback (that asymmetry is what BUG-02 exploited).
    /// Maintained solely by the actor:
    /// - `Chain` inserts on send; the retire path removes when the job
    ///   becomes audible or is dropped.
    /// - `Replace` (`replace_with`) clears the set *before* the new job is
    ///   visible, because the backend's Replace aborts every queued job.
    /// - `Stop`/`Drop` clear/remove their ids in lockstep with the flush.
    chained: HashSet<EntryId>,
    /// File behind the audible track (seek/restart without refetch).
    current_file: Option<(EntryId, Arc<EncodedFile>)>,
    /// (entry, seek) waiting for its fetch to land.
    pending_play: Option<(EntryId, f64)>,
    /// Structure-change counter mirrored into [`Snapshot::queue_version`]
    /// (#25).
    queue_version: u64,
    state: PlayState,
    /// Paused by the presence engine (idle), not by a user.
    auto_paused: bool,
    /// Phase 8: restored position, no backend job yet.
    resume_at: Option<ResumeAt>,
    /// Phase 10: last recoverable error, surfaced in the GUI.
    last_error: Option<String>,
    /// Recently played ring, newest first (persisted via SavedState).
    history: Vec<HistoryEntry>,
    out: watch::Sender<Snapshot>,
    rx: mpsc::UnboundedReceiver<ActorMsg>,
}

impl Actor {
    async fn run(&mut self, poll: Duration) {
        let mut tick = tokio::time::interval(poll);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                m = self.rx.recv() => match m {
                    Some(ActorMsg::Cmd(c)) => self.on_command(c).await,
                    Some(ActorMsg::Fetched { id, result }) => self.on_fetched(id, result),
                    Some(ActorMsg::AdvanceAfterFailure(id)) => self.on_advance_after_failure(id),
                    None => break, // every handle dropped
                },
                _ = tick.tick() => self.on_tick(),
            }
        }
        self.backend.flush();
    }

    // ---- commands ----

    async fn on_command(&mut self, cmd: Command) {
        match cmd {
            Command::Play { tracks, start } => {
                self.resume_at = None;
                self.queue.clear();
                self.prefetched.clear();
                self.chained.clear();
                self.queue.push_end(tracks);
                self.state = PlayState::Playing;
                self.backend.set_paused(false);
                let pos = start.min(self.queue.len().saturating_sub(1));
                if let Some(id) = self.queue.jump(pos) {
                    self.start_entry(id, 0.0);
                }
            }
            Command::Pause => {
                if self.state == PlayState::Playing {
                    self.state = PlayState::Paused;
                    self.backend.set_paused(true);
                    self.auto_paused = false;
                }
            }
            Command::Resume => {
                if let Some(r) = self.resume_at.take() {
                    // Restored queue: starting means loading the current
                    // track at the saved position.
                    if let Some(e) = self.queue.current() {
                        let id = e.id;
                        self.state = PlayState::Playing;
                        self.backend.set_paused(false);
                        self.start_entry(id, r.position.as_secs_f64());
                    }
                } else if self.state == PlayState::Paused {
                    self.state = PlayState::Playing;
                    self.backend.set_paused(false);
                    self.auto_paused = false;
                }
            }
            Command::TogglePause => {
                if self.state == PlayState::Paused {
                    self.state = PlayState::Playing;
                    self.backend.set_paused(false);
                    self.auto_paused = false;
                } else if self.state == PlayState::Playing {
                    self.state = PlayState::Paused;
                    self.backend.set_paused(true);
                    self.auto_paused = false;
                }
            }
            Command::AutoPause => {
                if self.state == PlayState::Playing {
                    self.state = PlayState::Paused;
                    self.backend.set_paused(true);
                    self.auto_paused = true;
                }
            }
            Command::ResyncAfterReturn => {
                // Phase 8: a restored queue resumes at its saved position
                // when the saved state was "playing".
                if let Some(r) = self.resume_at {
                    if r.wanted
                        && let Some(e) = self.queue.current()
                    {
                        // Restored while playing: resume at the saved point.
                        self.resume_at = None;
                        let id = e.id;
                        self.state = PlayState::Playing;
                        self.backend.set_paused(false);
                        self.start_entry(id, r.position.as_secs_f64());
                    }
                    // wanted=false: it was paused when saved — keep the
                    // restored pause (and resume_at, which also guards the
                    // empty-job "finished" tick).
                    self.auto_paused = false;
                } else if (self.state == PlayState::Playing
                    || (self.state == PlayState::Paused && self.auto_paused))
                    && let Some(e) = self.queue.current()
                {
                    let id = e.id;
                    // Resume in place when the backend still holds this
                    // entry's job — an outage pauses without flushing
                    // (#1/#10), so the position survives. Only a job we
                    // cannot find (flushed/retired) replays from zero.
                    let p = self.backend.progress();
                    let live = p.entry_id == Some(id) && !p.finished;
                    self.state = PlayState::Playing;
                    self.backend.set_paused(false);
                    if !live {
                        self.start_entry(id, 0.0);
                    }
                }
            }
            Command::Stop => {
                self.resume_at = None;
                self.stop_now()
            }
            Command::Next => {
                self.resume_at = None;
                match self.queue.advance_manual() {
                    Some(id) => {
                        self.state = PlayState::Playing;
                        self.backend.set_paused(false);
                        self.start_entry(id, 0.0);
                    }
                    None => self.stop_now(),
                }
            }
            Command::Prev => {
                // Like most players: restart the current track when we are
                // well into it, otherwise step back.
                self.resume_at = None;
                let pos = self.backend.progress().position;
                let id = if pos > Duration::from_secs(3) {
                    self.queue.current().map(|e| e.id)
                } else {
                    self.queue.back()
                };
                if let Some(id) = id {
                    self.state = PlayState::Playing;
                    self.backend.set_paused(false);
                    self.start_entry(id, 0.0);
                }
            }
            Command::Seek { secs } => {
                if let Some(r) = &mut self.resume_at {
                    let dur = self
                        .queue
                        .current()
                        .map_or(0.0, |e| e.track.duration.as_secs_f64());
                    r.position = Duration::from_secs_f64(secs.clamp(0.0, dur));
                    self.resume_at = Some(*r);
                    return;
                }
                if let (Some(cur), Some((fid, file))) = (
                    self.queue.current().map(|e| e.id),
                    self.current_file.clone(),
                ) && fid == cur
                {
                    let dur = self
                        .queue
                        .current()
                        .map_or(0.0, |e| e.track.duration.as_secs_f64());
                    let clamped = secs.clamp(0.0, dur);
                    self.replace_with(cur, &file, clamped);
                    // Seek while paused keeps the pause: most players just
                    // move the position (#41). progress() re-anchors via
                    // start_secs and the parked pacer holds the new
                    // position's samples.
                    if self.state == PlayState::Playing {
                        self.backend.set_paused(false);
                    } else if self.state == PlayState::Paused {
                        self.backend.set_paused(true);
                    }
                }
            }
            Command::Volume { percent } => self.backend.set_volume(percent.min(100)),
            Command::Shuffle { on } => self.queue.set_shuffle(on),
            Command::Repeat { mode } => self.queue.set_repeat(mode),
            Command::AudioSettings {
                whisper,
                bitrate_kbps,
            } => {
                let (w, b) = self.settings.configure(whisper, bitrate_kbps);
                tracing::info!("player: audio settings -> whisper={w} bitrate={b}kbps");
            }
            Command::Enqueue { tracks, mode } => {
                let ids = match mode {
                    EnqueueMode::End => self.queue.push_end(tracks),
                    EnqueueMode::Next => self.queue.insert_next(tracks),
                    EnqueueMode::Now => tracks
                        .into_iter()
                        .next()
                        .map(|t| vec![self.queue.play_now(t)])
                        .unwrap_or_default(),
                };
                if ids.is_empty() {
                    return;
                }
                // Enqueueing while nothing is audible starts playback.
                let idle = self.state == PlayState::Stopped;
                match mode {
                    EnqueueMode::Now => {
                        self.state = PlayState::Playing;
                        self.backend.set_paused(false);
                        self.start_entry(ids[0], 0.0);
                    }
                    _ if idle => {
                        let first = self.queue.current().map_or(ids[0], |e| e.id);
                        self.state = PlayState::Playing;
                        self.backend.set_paused(false);
                        self.start_entry(first, 0.0);
                    }
                    _ => {}
                }
            }
            Command::Remove { id } => {
                self.backend.drop_job(id);
                self.prefetched.remove(&id);
                self.chained.remove(&id);
                let is_current = self.queue.current().is_some_and(|e| e.id == id);
                let (was_current, next) = self.queue.remove(id);
                if is_current && was_current {
                    match next {
                        Some(nid) => {
                            self.state = PlayState::Playing;
                            self.start_entry(nid, 0.0);
                        }
                        None => self.stop_now(),
                    }
                }
            }
            Command::Move { id, to } => {
                self.queue.reposition(id, to);
            }
            Command::Jump { pos } => {
                if let Some(id) = self.queue.jump(pos) {
                    self.state = PlayState::Playing;
                    self.backend.set_paused(false);
                    self.start_entry(id, 0.0);
                }
            }
            Command::Clear => {
                self.queue.clear();
                self.prefetched.clear();
                self.stop_now();
            }
            Command::Restore {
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
            } => {
                self.stop_now();
                let cur = self.queue.restore(tracks, index, shuffle, repeat);
                self.backend.set_volume(volume.min(100));
                self.settings.configure(Some(whisper), Some(bitrate_kbps));
                self.history = history;
                self.history.truncate(HISTORY_MAX);
                if cur.is_some() {
                    // Restored: visible as paused at the saved position; no
                    // audio until a connect/manual resume asks for it.
                    // Clamp to the track length: a stale saved position
                    // (metadata shrank since) would otherwise seek past
                    // EOF and skip the track instantly (#21).
                    let dur = self
                        .queue
                        .current()
                        .map_or(0.0, |e| e.track.duration.as_secs_f64());
                    let pos = position.max(0.0);
                    let pos = if dur > 0.0 { pos.min(dur) } else { pos };
                    self.state = PlayState::Paused;
                    self.backend.set_paused(true);
                    self.resume_at = Some(ResumeAt {
                        position: Duration::from_secs_f64(pos),
                        wanted: was_playing,
                    });
                }
            }
            Command::SetConnection(c) => self.out.send_modify(|s| s.connection = c),
            Command::SetPresence(p) => self.out.send_modify(|s| s.presence = p),
        }
        self.publish();
    }

    fn stop_now(&mut self) {
        self.state = PlayState::Stopped;
        self.backend.flush();
        // Phase 10: an idle pacer would keep encoding silence at 50 fps
        // (~2% of a core); park it until playback starts again.
        self.backend.set_paused(true);
        self.chained.clear();
        self.pending_play = None;
        self.current_file = None;
        self.auto_paused = false;
    }

    /// Play queue entry `id`: from cache when possible, else fetch first.
    fn start_entry(&mut self, id: EntryId, seek: f64) {
        tracing::debug!("player: start entry {id} seek={seek:.1}s");
        self.chained.remove(&id);
        self.pending_play = Some((id, seek));
        if let Some(file) = self.prefetched.get(&id).cloned() {
            self.replace_with(id, &file, seek);
        } else {
            self.start_fetch(id);
        }
    }

    fn replace_with(&mut self, id: EntryId, file: &Arc<EncodedFile>, seek: f64) {
        let dur = self.entry_duration(id);
        tracing::info!("player: replace -> entry {id} dur={dur:.1}s seek={seek:.1}s");
        self.backend.play(PlayJob {
            entry_id: id,
            file: (**file).clone(),
            start_secs: seek,
            duration_secs: dur,
        });
        // Replace discards *every* queued backend job, so no chained id can
        // remain valid: a stale id keeps the run-out guard
        // (`chained.is_empty()`) false forever and stalls playback (#2).
        self.chained.clear();
        self.current_file = Some((id, Arc::clone(file)));
        self.pending_play = None;
        // Recently-played ring: one entry per track start, consecutive
        // restarts of the same track collapsed.
        if let Some(entry) = self.find_entry(id) {
            let same = self
                .history
                .first()
                .map(|h| h.track.id == entry.track.id)
                .unwrap_or(false);
            if !same {
                let at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                self.history.insert(
                    0,
                    HistoryEntry {
                        track: entry.track,
                        at,
                    },
                );
                self.history.truncate(HISTORY_MAX);
            }
        }
    }

    fn start_fetch(&mut self, id: EntryId) {
        if self.fetching.contains(&id) || self.prefetched.contains_key(&id) {
            return;
        }
        let Some(entry) = self.find_entry(id) else {
            return;
        };
        // Duplicate queue entries (repeat loops, re-enqueues) share one
        // source buffer: alias the cached Arc instead of downloading again.
        let track_id = entry.track.id.clone();
        if let Some(shared) = self
            .prefetched
            .iter()
            .find(|(eid, _)| self.find_entry(**eid).map(|e| e.track.id == track_id) == Some(true))
            .map(|(_, f)| std::sync::Arc::clone(f))
        {
            tracing::debug!("player: entry {id} shares cached bytes of {track_id}");
            self.prefetched.insert(id, shared);
            return;
        }
        self.fetching.insert(id);
        tracing::debug!("player: fetching entry {id}");
        let fetcher = Arc::clone(&self.fetcher);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = fetcher.fetch(entry.track).await;
            let _ = tx.send(ActorMsg::Fetched { id, result });
        });
    }

    fn on_fetched(&mut self, id: EntryId, result: Result<EncodedFile>) {
        self.fetching.remove(&id);
        match result {
            Ok(file) => {
                tracing::debug!(
                    "player: fetched entry {id} ({} MB, transcoded={})",
                    file.data.len() / 1_048_576,
                    file.transcoded
                );
                self.last_error = None;
                let file = Arc::new(file);
                self.prefetched.insert(id, Arc::clone(&file));
                if self.pending_play.is_some_and(|(p, _)| p == id)
                    && self.queue.current().is_some_and(|e| e.id == id)
                {
                    let seek = self.pending_play.map_or(0.0, |(_, s)| s);
                    self.replace_with(id, &file, seek);
                }
            }
            Err(e) => {
                tracing::warn!("fetch for queue entry {id} failed: {e}");
                let title = self
                    .find_entry(id)
                    .map(|q| q.track.title)
                    .unwrap_or_default();
                self.last_error = Some(format!("fetch failed for {title:?}: {e:#}"));
                self.prefetched.remove(&id);
                if self.pending_play.is_some_and(|(p, _)| p == id) {
                    self.pending_play = None;
                    self.current_file = None;
                    let _ = self.tx.send(ActorMsg::AdvanceAfterFailure(id));
                }
            }
        }
        self.publish();
    }

    fn on_advance_after_failure(&mut self, failed: EntryId) {
        if self.queue.current().is_some_and(|e| e.id == failed) {
            match self.queue.advance_manual() {
                Some(id) => {
                    self.state = PlayState::Playing;
                    self.start_entry(id, 0.0);
                }
                // stop_now: park the pacer and clear stale state (#5).
                None => self.stop_now(),
            }
        }
        self.publish();
    }

    // ---- background polling ----

    fn on_tick(&mut self) {
        // Surface decode failures reported by the backend (#6) — including
        // when idle: the failure may have just ended the queue.
        let mut surfaced = false;
        for (id, msg) in self.backend.take_decode_errors() {
            let title = self
                .find_entry(id)
                .map(|e| e.track.title.clone())
                .unwrap_or_default();
            let text = if title.is_empty() {
                format!("decode failed: {msg}")
            } else {
                format!("skipped {title:?}: {msg}")
            };
            tracing::warn!("player: {text}");
            self.last_error = Some(text);
            surfaced = true;
        }
        if self.state == PlayState::Stopped {
            if surfaced {
                self.publish();
            }
            return;
        }
        let p = self.backend.progress();

        // Follow the backend across a gapless hand-off: only to entries we
        // chained (an explicit Replace keeps the cursor authoritative).
        if let Some(audible) = p.entry_id
            && self.chained.contains(&audible)
            && self.queue.current().is_none_or(|e| e.id != audible)
            && self.queue.jump_to_id(audible)
        {
            // Invariant #43: it was in the set (checked above), so the
            // removal must succeed. NB: the mutation must live *outside*
            // the debug_assert — release builds elide the whole expression
            // (this exact mistake stalled the gapless test).
            let removed = self.chained.remove(&audible);
            debug_assert!(removed, "retired id not chained");
        }

        // Phase 10: bound the source-byte cache. Whole files are buffered
        // (a hi-res FLAC is ~190 MB), so keep only the current and the next
        // entry; stale prefetches are pure memory growth.
        let cur_id = self.queue.current().map(|e| e.id);
        let next_id = self.upcoming();
        self.prefetched
            .retain(|id, _| Some(*id) == cur_id || Some(*id) == next_id);

        // Gapless repeat (#40): Repeat::One keeps *two* live jobs of the
        // current file so the hand-off at run-out is a seamless backend
        // chain instead of the Replace restart (an audible ~100-300 ms
        // gap). Driven by `pending_jobs`, not the `chained` set: several
        // jobs share one entry_id here, and the set's retire-removal
        // deliberately skips the audible current entry. Repeat::All on a
        // single-entry queue degenerates to the same case (peek_next wraps
        // onto the current entry) and gets the same treatment — chaining
        // it through the set instead could wedge the run-out guard.
        let cur_id = self.queue.current().map(|e| e.id);
        let self_repeat = match self.queue.repeat() {
            RepeatMode::One => true,
            RepeatMode::All => cur_id.is_some() && self.queue.peek_next() == cur_id,
            RepeatMode::Off => false,
        };
        // Set when this tick queued a repeat job: `p` was sampled before
        // the chain landed, so its `finished` is stale — the run-out
        // guard below must not fire on it (#40).
        let mut repeat_chained = false;
        if self_repeat
            && self.pending_play.is_none()
            // The file must already be loaded: before the first
            // replace_with there is nothing to re-chain.
            && let Some((fid, file)) = &self.current_file
            && Some(*fid) == cur_id
            && p.pending_jobs < 2
        {
            tracing::debug!(
                "player: repeat chain entry {fid} (pending={})",
                p.pending_jobs
            );
            self.backend.chain(PlayJob {
                entry_id: *fid,
                file: (**file).clone(),
                start_secs: 0.0,
                duration_secs: self.entry_duration(*fid),
            });
            repeat_chained = true;
        } else if let Some(next_id) = self.upcoming() {
            // Prefetch + chain the upcoming entry. Chained audio starts
            // exactly when the running decode retires — the gapless
            // hand-off point.
            if !self.prefetched.contains_key(&next_id) {
                if self.remaining_secs(&p) < PREFETCH_SECS {
                    self.start_fetch(next_id);
                }
            } else if !self.chained.contains(&next_id)
                && let Some(file) = self.prefetched.get(&next_id).cloned()
            {
                tracing::debug!("player: chain entry {next_id}");
                self.backend.chain(PlayJob {
                    entry_id: next_id,
                    file: (*file).clone(),
                    start_secs: 0.0,
                    duration_secs: self.entry_duration(next_id),
                });
                // Invariant #43: an id is never re-chained while still
                // chained (the guard above) — insert must be a true insert.
                // NB: outside the debug_assert (release elides its expr).
                let inserted = self.chained.insert(next_id);
                debug_assert!(inserted, "id re-chained while chained");
            }
        }

        // Ran dry: only meaningful when no switch is already in flight and
        // nothing is chained (otherwise `finished` would be false).
        // `finished` is true for an empty job list — that is the RESTORED
        // (not yet started) state, not an ended track. Same for a restored
        // pause: there is no job to finish.
        if self.resume_at.is_none()
            && !repeat_chained
            && p.finished
            && self.pending_play.is_none()
            && self.chained.is_empty()
        {
            match self.queue.advance_on_finish() {
                Some(id) => {
                    tracing::info!("player: current entry ran dry, auto-advance -> {id}");
                    self.state = PlayState::Playing;
                    self.start_entry(id, 0.0);
                }
                None => {
                    tracing::info!("player: queue exhausted, stopping");
                    // stop_now parks the pacer too — a bare flush left it
                    // encoding/sending silence at 50 fps forever (#5).
                    self.stop_now();
                }
            }
        }

        self.publish();
    }

    fn upcoming(&self) -> Option<EntryId> {
        if self.pending_play.is_some() {
            return None; // a track switch is already in flight
        }
        // Repeat::One restarts via the run-out path (cached file), no chain.
        match self.queue.repeat() {
            RepeatMode::One => None,
            _ => self.queue.peek_next(),
        }
    }

    fn remaining_secs(&self, p: &Progress) -> f64 {
        let dur = self
            .queue
            .current()
            .map_or(0.0, |e| e.track.duration.as_secs_f64());
        (dur - p.position.as_secs_f64()).max(0.0)
    }

    fn entry_duration(&self, id: EntryId) -> f64 {
        self.find_entry(id)
            .map_or(0.0, |e| e.track.duration.as_secs_f64())
    }

    fn find_entry(&self, id: EntryId) -> Option<QueueEntry> {
        // Direct map lookup — used to rebuild the *whole* ordered vec (with
        // full Track clones) for every single lookup (#24).
        self.queue.entry(id).cloned()
    }

    /// Publish when anything observable changed, or the position moved > 0.25 s.
    fn publish(&mut self) {
        let p = self.backend.progress();
        let restored = self.resume_at.map(|r| r.position);
        let (whisper, bitrate_kbps) = self.settings.snapshot();
        // While a track switch is still fetching, keep showing the entry that
        // is actually audible: queue.current() has already moved on, and
        // publishing it would run title/cover/position ahead of the audio
        // (the "now playing desync"). With nothing audible yet, show the
        // pending target so first-play doesn't flash "Nothing playing".
        let current = if self.pending_play.is_some() {
            self.current_file
                .as_ref()
                .and_then(|(id, _)| self.find_entry(*id))
                .or_else(|| self.queue.current().cloned())
        } else {
            self.queue.current().cloned()
        };
        let cur = self.out.borrow();
        // Position must belong to the published entry: right after a switch
        // the backend can still report the retiring job for a tick or two.
        let position = restored.unwrap_or_else(|| {
            if p.entry_id == current.as_ref().map(|e| e.id) {
                p.position
            } else {
                Duration::ZERO
            }
        });
        let structural = cur.state != self.state
            || cur.current.as_ref().map(|e| e.id) != current.as_ref().map(|e| e.id)
            || cur.shuffle != self.queue.shuffle()
            || cur.repeat != self.queue.repeat()
            || cur.volume != self.backend.volume()
            || cur.whisper != whisper
            || cur.bitrate_kbps != bitrate_kbps
            || cur.last_error != self.last_error
            || cur.history.len() != self.history.len()
            || cur.history.first().map(|h| (&h.track.id, h.at))
                != self.history.first().map(|h| (&h.track.id, h.at))
            || cur.queue.len() != self.queue.len()
            || cur.queue.iter().map(|e| e.id).ne(self.queue.ids_in_order());
        if structural {
            // Bump so the SSE layer can ship the full queue document only
            // on structural moves; position-only updates ride as ticks (#25).
            self.queue_version += 1;
        }
        let pos_moved = {
            let diff = position.max(cur.position) - position.min(cur.position);
            diff >= Duration::from_millis(250) || structural
        };
        if !pos_moved {
            return;
        }
        let snap = Snapshot {
            state: self.state,
            current,
            position,
            queue: self.queue.ordered(),
            shuffle: self.queue.shuffle(),
            repeat: self.queue.repeat(),
            volume: self.backend.volume(),
            connection: cur.connection,
            presence: cur.presence,
            last_error: self.last_error.clone(),
            whisper,
            bitrate_kbps,
            history: self.history.clone(),
            queue_version: self.queue_version,
        };
        drop(cur);
        let _ = self.out.send(snap);
    }
}

/// Production [`Fetcher`]: Jellyfin bytes via the Phase 3 source pipeline.
pub struct JellyfinFetcher {
    pub jf: std::sync::Arc<crate::jellyfin::Jellyfin>,
}

impl Fetcher for JellyfinFetcher {
    fn fetch(
        &self,
        track: Track,
    ) -> Pin<Box<dyn Future<Output = Result<EncodedFile>> + Send + '_>> {
        Box::pin(async move { crate::audio::source::fetch(&self.jf, &track).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use crate::player::backend::tone_wav_file;

    struct TestFetcher;
    impl Fetcher for TestFetcher {
        fn fetch(
            &self,
            track: Track,
        ) -> Pin<Box<dyn Future<Output = Result<EncodedFile>> + Send + '_>> {
            let secs = track.duration.as_secs_f64();
            Box::pin(async move { Ok(tone_wav_file(secs)) })
        }
    }

    fn ttrack(n: u32, secs: f64) -> Track {
        Track {
            id: format!("t{n}"),
            title: format!("T{n}"),
            artists: vec!["A".into()],
            artist_ids: vec![],
            album: None,
            album_id: None,
            duration: Duration::from_secs_f64(secs),
            cover_item_id: None,
            normalization_gain: None,
            container: Some("wav".into()),
            codec: None,
            size_bytes: None,
        }
    }

    struct Ctx {
        h: PlayerHandle,
        _b: AudioBackend,
        t: BackendThreads,
    }

    fn ctx() -> Ctx {
        let settings = AudioSettings::new(false, 128);
        let (b, t) = AudioBackend::spawn(settings.clone(), 100, |_| true).unwrap();
        let (h, _task) = Player::spawn_with(
            Arc::new(TestFetcher),
            b.clone(),
            100,
            settings,
            Duration::from_millis(50),
        );
        Ctx { h, _b: b, t }
    }

    async fn wait_for<F: Fn(&Snapshot) -> bool>(h: &PlayerHandle, ms: u64, f: F) -> Snapshot {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            let s = h.snapshot();
            if f(&s) || Instant::now() >= deadline {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queue_version_tracks_structure_not_position() {
        // #25: the SSE layer ships the full queue document only when
        // queue_version moves — position-only publishes must not bump it.
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 2.0)],
            start: 0,
        })
        .unwrap();
        let s = wait_for(&c.h, 2000, |s| {
            s.state == PlayState::Playing && s.current.as_ref().map(|e| e.id) == Some(1)
        })
        .await;
        let v = s.queue_version;
        assert!(v > 0, "starting playback is a structural change");
        // Let the position advance across several publish thresholds: the
        // version must not move.
        tokio::time::sleep(Duration::from_millis(700)).await;
        let s2 = c.h.snapshot();
        assert!(s2.position > s.position, "position advanced");
        assert_eq!(
            s2.queue_version, v,
            "position-only ticks must not bump queue_version"
        );
        // Enqueueing is structural.
        c.h.send(Command::Enqueue {
            tracks: vec![ttrack(2, 2.0)],
            mode: crate::player::EnqueueMode::End,
        })
        .unwrap();
        let s3 = wait_for(&c.h, 2000, |s| s.queue.len() == 2).await;
        assert!(s3.queue_version > v, "enqueue must bump queue_version");
        c.h.send(Command::Stop).unwrap();
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_track_queue_runs_to_stop_gaplessly() {
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 0.25), ttrack(2, 0.25)],
            start: 0,
        })
        .unwrap();
        wait_for(&c.h, 2000, |s| {
            s.state == PlayState::Playing && s.current.as_ref().map(|e| e.id) == Some(1)
        })
        .await;
        let s = wait_for(&c.h, 3000, |s| {
            s.state == PlayState::Stopped && !s.queue.is_empty()
        })
        .await;
        assert_eq!(s.state, PlayState::Stopped);
        assert_eq!(s.queue.len(), 2);
        assert_eq!(s.current.map(|e| e.id), Some(2));
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn next_keeps_showing_audible_track_while_fetching() {
        // Regression: the snapshot used to publish queue.current() as soon as
        // Next moved the cursor, so title/cover/position ran ahead of the
        // audio while the new file was still downloading (UI desync).
        struct SlowSecondFetcher;
        impl Fetcher for SlowSecondFetcher {
            fn fetch(
                &self,
                track: Track,
            ) -> Pin<Box<dyn Future<Output = Result<EncodedFile>> + Send + '_>> {
                let secs = track.duration.as_secs_f64();
                let slow = track.id == "t2";
                Box::pin(async move {
                    if slow {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    Ok(tone_wav_file(secs))
                })
            }
        }
        let settings = AudioSettings::new(false, 128);
        let (b, t) = AudioBackend::spawn(settings.clone(), 100, |_| true).unwrap();
        let (h, _task) = Player::spawn_with(
            Arc::new(SlowSecondFetcher),
            b.clone(),
            100,
            settings,
            Duration::from_millis(50),
        );
        // 60 s tracks: beyond PREFETCH_SECS, so entry 2 is not prefetched
        // before Next and the slow fetch is actually in flight.
        h.send(Command::Play {
            tracks: vec![ttrack(1, 60.0), ttrack(2, 60.0)],
            start: 0,
        })
        .unwrap();
        wait_for(&h, 2000, |s| {
            s.state == PlayState::Playing
                && s.current.as_ref().map(|e| e.id) == Some(1)
                && s.position > Duration::from_millis(150)
        })
        .await;
        h.send(Command::Next).unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let s = h.snapshot();
        assert_eq!(
            s.current.as_ref().map(|e| e.track.title.as_str()),
            Some("T1"),
            "now playing must stay on the audible track while the next fetches"
        );
        let s = wait_for(&h, 3000, |s| s.current.as_ref().map(|e| e.id) == Some(2)).await;
        assert_eq!(s.current.map(|e| e.track.title), Some("T2".into()));
        h.send(Command::Stop).unwrap();
        t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pause_freezes_position_resume_continues() {
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 2.0)],
            start: 0,
        })
        .unwrap();
        wait_for(&c.h, 1000, |s| {
            s.state == PlayState::Playing && s.position > Duration::from_millis(150)
        })
        .await;
        c.h.send(Command::Pause).unwrap();
        let s1 = wait_for(&c.h, 300, |s| s.state == PlayState::Paused).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let s2 = c.h.snapshot();
        assert!(
            (s2.position - s1.position) < Duration::from_millis(120),
            "position moved while paused: {:?} -> {:?}",
            s1.position,
            s2.position
        );
        c.h.send(Command::Resume).unwrap();
        let s3 = wait_for(&c.h, 1000, |s| {
            s.position > s1.position + Duration::from_millis(150)
        })
        .await;
        assert_eq!(s3.state, PlayState::Playing);
        c.h.send(Command::Stop).unwrap();
        let s4 = wait_for(&c.h, 500, |s| s.state == PlayState::Stopped).await;
        assert_eq!(s4.queue.len(), 1);
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn seek_while_paused_keeps_pause() {
        // #41: seeking while paused must move the position without
        // resuming playback.
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 2.0)],
            start: 0,
        })
        .unwrap();
        wait_for(&c.h, 1000, |s| s.state == PlayState::Playing).await;
        c.h.send(Command::Pause).unwrap();
        wait_for(&c.h, 300, |s| s.state == PlayState::Paused).await;
        c.h.send(Command::Seek { secs: 0.5 }).unwrap();
        // Give the Replace + re-anchor a beat to land, then confirm the
        // pause held and the position jumped to the seek target.
        let s = wait_for(&c.h, 500, |s| {
            s.position >= Duration::from_millis(450) && s.position < Duration::from_millis(900)
        })
        .await;
        assert_eq!(s.state, PlayState::Paused, "seek must not resume playback");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let s2 = c.h.snapshot();
        assert!(
            (s2.position - s.position) < Duration::from_millis(120),
            "position moved while paused after seek: {:?} -> {:?}",
            s.position,
            s2.position
        );
        c.h.send(Command::Resume).unwrap();
        let s3 = wait_for(&c.h, 1000, |s| s.state == PlayState::Playing).await;
        assert!(s3.position >= Duration::from_millis(500));
        c.h.send(Command::Stop).unwrap();
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeat_one_chains_seamlessly_without_stall() {
        // #40: Repeat::One must chain a second job of the same file —
        // the run-out hand-off may not fall through to the Replace
        // restart (which drains the ring: an audible gap + underrun
        // silence-fill at every repeat).
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 0.4)],
            start: 0,
        })
        .unwrap();
        c.h.send(Command::Repeat {
            mode: RepeatMode::One,
        })
        .unwrap();
        wait_for(&c.h, 1000, |s| s.state == PlayState::Playing).await;
        // Warm-up preroll may legitimately underrun; measure from here,
        // across two 0.4 s track boundaries.
        let u0 = c._b.stats().1;
        let mut saw_wrap = false;
        let mut last = c.h.snapshot().position;
        let deadline = Instant::now() + Duration::from_millis(1400);
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let s = c.h.snapshot();
            assert_eq!(s.state, PlayState::Playing, "repeat stalled playback");
            assert_eq!(s.current.as_ref().map(|e| e.id), Some(1));
            if s.position < last {
                saw_wrap = true; // 0.4 -> 0: the repeat fired
            }
            last = s.position;
        }
        assert!(saw_wrap, "track never repeated");
        let underruns = c._b.stats().1 - u0;
        // The old restart path drains the ring at every boundary: ~1-3
        // underrun events (960-frame silence fills) per repeat. A
        // seamless chain keeps the ring fed: allow a few stray frames.
        assert!(
            underruns < 100,
            "repeat hand-off underran {underruns} frames (audible gap)"
        );
        c.h.send(Command::Stop).unwrap();
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeat_all_single_entry_keeps_playing() {
        // Repeat::All on a one-track queue: peek_next wraps onto the
        // current entry. That must take the seamless repeat path (#40),
        // not the `chained`-set chain (whose retire-removal skips the
        // audible current entry — wedging the run-out guard for good).
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 0.3)],
            start: 0,
        })
        .unwrap();
        c.h.send(Command::Repeat {
            mode: RepeatMode::All,
        })
        .unwrap();
        wait_for(&c.h, 1000, |s| s.state == PlayState::Playing).await;
        let mut last = c.h.snapshot().position;
        let mut wraps = 0;
        let deadline = Instant::now() + Duration::from_millis(1200);
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let s = c.h.snapshot();
            assert_eq!(s.state, PlayState::Playing, "All+single stalled");
            assert_eq!(s.current.as_ref().map(|e| e.id), Some(1));
            if s.position < last {
                wraps += 1;
            }
            last = s.position;
        }
        assert!(
            wraps >= 1,
            "single-entry Repeat::All stalled (wraps={wraps})"
        );
        c.h.send(Command::Stop).unwrap();
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn next_prev_navigation() {
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 5.0), ttrack(2, 5.0), ttrack(3, 5.0)],
            start: 0,
        })
        .unwrap();
        wait_for(&c.h, 800, |s| s.current.as_ref().map(|e| e.id) == Some(1)).await;
        c.h.send(Command::Next).unwrap();
        let s = wait_for(&c.h, 800, |s| s.current.as_ref().map(|e| e.id) == Some(2)).await;
        assert_eq!(s.state, PlayState::Playing);
        c.h.send(Command::Next).unwrap();
        wait_for(&c.h, 800, |s| s.current.as_ref().map(|e| e.id) == Some(3)).await;
        // Within 3 s of track 3 -> back() steps to 2 (history).
        c.h.send(Command::Prev).unwrap();
        let s = wait_for(&c.h, 800, |s| s.current.as_ref().map(|e| e.id) == Some(2)).await;
        assert!(
            s.position < Duration::from_millis(400),
            "prev restarts: {:?}",
            s.position
        );
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn enqueue_modes_and_jump() {
        let c = ctx();
        // Enqueue into a stopped player starts playback.
        c.h.send(Command::Enqueue {
            tracks: vec![ttrack(1, 3.0)],
            mode: EnqueueMode::End,
        })
        .unwrap();
        let s = wait_for(&c.h, 800, |s| s.current.as_ref().map(|e| e.id) == Some(1)).await;
        assert_eq!(s.state, PlayState::Playing);
        c.h.send(Command::Enqueue {
            tracks: vec![ttrack(2, 3.0), ttrack(3, 3.0)],
            mode: EnqueueMode::Next,
        })
        .unwrap();
        let s = wait_for(&c.h, 800, |s| s.queue.len() == 3).await;
        assert_eq!(
            s.queue.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        c.h.send(Command::Enqueue {
            tracks: vec![ttrack(9, 3.0)],
            mode: EnqueueMode::Now,
        })
        .unwrap();
        let s = wait_for(&c.h, 800, |s| s.current.as_ref().map(|e| e.id) == Some(4)).await;
        assert_eq!(
            s.queue.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![4, 1, 2, 3]
        );
        c.h.send(Command::Jump { pos: 2 }).unwrap();
        let s = wait_for(&c.h, 800, |s| s.current.as_ref().map(|e| e.id) == Some(2)).await;
        assert_eq!(s.state, PlayState::Playing);
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remove_current_and_last() {
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 5.0), ttrack(2, 5.0)],
            start: 0,
        })
        .unwrap();
        wait_for(&c.h, 600, |s| s.current.as_ref().map(|e| e.id) == Some(1)).await;
        // Remove a queued (not current) entry.
        c.h.send(Command::Remove { id: 2 }).unwrap();
        let s = wait_for(&c.h, 400, |s| s.queue.len() == 1).await;
        assert_eq!(s.current.as_ref().map(|e| e.id), Some(1));
        // Remove current: queue exhausted -> stopped.
        c.h.send(Command::Remove { id: 1 }).unwrap();
        let s = wait_for(&c.h, 800, |s| s.state == PlayState::Stopped).await;
        assert!(s.queue.is_empty());
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeat_one_keeps_first_track() {
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 0.25), ttrack(2, 0.25)],
            start: 0,
        })
        .unwrap();
        c.h.send(Command::Repeat {
            mode: RepeatMode::One,
        })
        .unwrap();
        // After >3 track lengths the current is *still* entry 1.
        tokio::time::sleep(Duration::from_millis(900)).await;
        let s = c.h.snapshot();
        assert_eq!(s.current.as_ref().map(|e| e.id), Some(1));
        assert_eq!(s.state, PlayState::Playing);
        assert_eq!(s.repeat, RepeatMode::One);
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeat_all_wraps() {
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 0.25), ttrack(2, 0.25)],
            start: 0,
        })
        .unwrap();
        c.h.send(Command::Repeat {
            mode: RepeatMode::All,
        })
        .unwrap();
        // ~2.5 track lengths later: wrapped past the end at least once.
        let s = wait_for(&c.h, 2500, |s| {
            s.current.as_ref().map(|e| e.id) == Some(1) && s.position < Duration::from_millis(200)
        })
        .await;
        assert_eq!(s.current.as_ref().map(|e| e.id), Some(1));
        assert_eq!(s.state, PlayState::Playing);
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn autopause_and_resync_after_return() {
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 5.0), ttrack(2, 5.0)],
            start: 0,
        })
        .unwrap();
        wait_for(&c.h, 1000, |s| {
            s.state == PlayState::Playing && s.position > Duration::from_millis(200)
        })
        .await;
        // Idle pause, then the link returns: auto-resume + restart current.
        c.h.send(Command::AutoPause).unwrap();
        let s = wait_for(&c.h, 500, |s| s.state == PlayState::Paused).await;
        assert_eq!(s.state, PlayState::Paused);
        c.h.send(Command::ResyncAfterReturn).unwrap();
        let s = wait_for(&c.h, 1500, |s| {
            s.state == PlayState::Playing && s.position < Duration::from_millis(1500)
        })
        .await;
        assert_eq!(s.state, PlayState::Playing);
        assert_eq!(s.current.as_ref().map(|e| e.id), Some(1));
        // A manual pause must survive a return as a pause.
        c.h.send(Command::Pause).unwrap();
        wait_for(&c.h, 600, |s| s.state == PlayState::Paused).await;
        c.h.send(Command::ResyncAfterReturn).unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let s = c.h.snapshot();
        assert_eq!(
            s.state,
            PlayState::Paused,
            "manual pause survives reconnect"
        );
        assert_eq!(s.current.as_ref().map(|e| e.id), Some(1), "queue intact");
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn autopause_ignored_when_stopped() {
        let c = ctx();
        c.h.send(Command::AutoPause).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let s = c.h.snapshot();
        assert_eq!(s.state, PlayState::Stopped);
        c.h.send(Command::ResyncAfterReturn).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(c.h.snapshot().state, PlayState::Stopped);
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shuffle_and_volume_and_clear() {
        let c = ctx();
        c.h.send(Command::Play {
            tracks: (1..=6).map(|i| ttrack(i, 5.0)).collect(),
            start: 0,
        })
        .unwrap();
        wait_for(&c.h, 600, |s| s.current.is_some()).await;
        c.h.send(Command::Shuffle { on: true }).unwrap();
        let s = wait_for(&c.h, 500, |s| s.shuffle).await;
        assert!(s.shuffle);
        let mut sorted: Vec<_> = s.queue.iter().map(|e| e.id).collect();
        sorted.sort();
        assert_eq!(sorted, (1..=6).collect::<Vec<_>>());
        assert_eq!(s.current.as_ref().map(|e| e.id), Some(1)); // still audible
        c.h.send(Command::Volume { percent: 42 }).unwrap();
        let s = wait_for(&c.h, 500, |s| s.volume == 42).await;
        assert_eq!(s.volume, 42);
        c.h.send(Command::Clear).unwrap();
        let s = wait_for(&c.h, 500, |s| {
            s.state == PlayState::Stopped && s.queue.is_empty()
        })
        .await;
        assert_eq!(s.state, PlayState::Stopped);
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn audio_settings_command_updates_snapshot_with_clamps() {
        let c = ctx();
        // Whisper off: high bitrate requests clamp to the safe normal cap.
        c.h.send(Command::AudioSettings {
            whisper: Some(false),
            bitrate_kbps: Some(510),
        })
        .unwrap();
        let s = wait_for(&c.h, 500, |s| s.bitrate_kbps == 128).await;
        assert!(!s.whisper);
        assert_eq!(s.bitrate_kbps, 128);
        // Whisper on unlocks the full range.
        c.h.send(Command::AudioSettings {
            whisper: Some(true),
            bitrate_kbps: Some(384),
        })
        .unwrap();
        let s = wait_for(&c.h, 500, |s| s.whisper && s.bitrate_kbps == 384).await;
        assert_eq!(s.bitrate_kbps, 384);
        // Partial update keeps the other field.
        c.h.send(Command::AudioSettings {
            whisper: None,
            bitrate_kbps: Some(510),
        })
        .unwrap();
        let s = wait_for(&c.h, 500, |s| s.bitrate_kbps == 510).await;
        assert!(s.whisper);
        // Turning whisper off caps the live bitrate.
        c.h.send(Command::AudioSettings {
            whisper: Some(false),
            bitrate_kbps: None,
        })
        .unwrap();
        let s = wait_for(&c.h, 500, |s| !s.whisper).await;
        assert_eq!(s.bitrate_kbps, 128);
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restore_carries_audio_settings() {
        let c = ctx();
        c.h.send(Command::Restore {
            tracks: vec![ttrack(1, 5.0)],
            index: 0,
            position: 2.0,
            volume: 55,
            shuffle: false,
            repeat: RepeatMode::Off,
            was_playing: true,
            whisper: true,
            bitrate_kbps: 256,
            history: vec![],
        })
        .unwrap();
        let s = wait_for(&c.h, 600, |s| s.whisper && s.bitrate_kbps == 256).await;
        assert_eq!(s.state, PlayState::Paused); // restored, never autoplays
        assert_eq!(s.volume, 55);
        assert_eq!(s.queue.len(), 1);
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn outage_pauses_and_resumes_in_place() {
        // #1/#10: an outage pauses without flushing; the resync must
        // continue at the frozen position instead of restarting from zero.
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 5.0)],
            start: 0,
        })
        .unwrap();
        wait_for(&c.h, 1500, |s| {
            s.state == PlayState::Playing && s.position > Duration::from_millis(300)
        })
        .await;
        c.h.send(Command::AutoPause).unwrap();
        let s = wait_for(&c.h, 500, |s| s.state == PlayState::Paused).await;
        let at_pause = s.position;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let frozen = c.h.snapshot();
        assert!(
            (frozen.position - at_pause) < Duration::from_millis(120),
            "position moved during outage pause: {at_pause:?} -> {:?}",
            frozen.position
        );
        c.h.send(Command::ResyncAfterReturn).unwrap();
        let s3 = wait_for(&c.h, 1500, |s| {
            s.state == PlayState::Playing && s.position > at_pause
        })
        .await;
        assert_eq!(s3.current.as_ref().map(|e| e.id), Some(1));
        assert!(
            s3.position >= at_pause,
            "resync restarted from zero: {:?} < {at_pause:?}",
            s3.position
        );
        c.h.send(Command::Stop).unwrap();
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn seek_during_chain_window_does_not_stall() {
        // #2: a Replace inside the chain window discards the queued job;
        // the stale `chained` id used to block auto-advance forever.
        struct SlowFetcher;
        impl Fetcher for SlowFetcher {
            fn fetch(
                &self,
                track: Track,
            ) -> Pin<Box<dyn Future<Output = Result<EncodedFile>> + Send + '_>> {
                let secs = track.duration.as_secs_f64();
                Box::pin(async move {
                    if track.id == "t2" {
                        // Land after the seek below so the chain has fired.
                        tokio::time::sleep(Duration::from_millis(350)).await;
                    }
                    Ok(tone_wav_file(secs))
                })
            }
        }
        let settings = AudioSettings::new(false, 128);
        let (b, t) = AudioBackend::spawn(settings.clone(), 100, |_| true).unwrap();
        let (h, _task) = Player::spawn_with(
            Arc::new(SlowFetcher),
            b.clone(),
            100,
            settings,
            Duration::from_millis(50),
        );
        h.send(Command::Play {
            tracks: vec![ttrack(1, 1.2), ttrack(2, 1.2)],
            start: 0,
        })
        .unwrap();
        // t1 starts ~immediately; t2's fetch lands ~350 ms later and is
        // chained on a following tick. Seek at ~800 ms: inside the chain
        // window, before t1 runs out (1.2 s).
        tokio::time::sleep(Duration::from_millis(800)).await;
        h.send(Command::Seek { secs: 0.2 }).unwrap();
        // Without the fix the queue stalls here (stale chained={2} blocks
        // the run-out guard). With it, t1 runs out ~1 s after the seek and
        // t2 (already prefetched) takes over.
        let s = wait_for(&h, 4000, |s| s.current.as_ref().map(|e| e.id) == Some(2)).await;
        assert_eq!(
            s.current.as_ref().map(|e| e.id),
            Some(2),
            "queue stalled after a seek inside the chain window"
        );
        h.send(Command::Stop).unwrap();
        t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn exhaustion_parks_the_pacer() {
        // #5: the natural run-out path must park the pacer like stop_now.
        let c = ctx();
        c.h.send(Command::Play {
            tracks: vec![ttrack(1, 0.25)],
            start: 0,
        })
        .unwrap();
        // Wait for actual playback first: the *initial* snapshot is also
        // Stopped, so testing for it straight away would race the start.
        wait_for(&c.h, 1500, |s| {
            s.state == PlayState::Playing && s.position > Duration::from_millis(50)
        })
        .await;
        wait_for(&c.h, 2500, |s| s.state == PlayState::Stopped).await;
        tokio::time::sleep(Duration::from_millis(150)).await; // park takes effect
        let (sent1, _, _) = c._b.stats();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (sent2, _, _) = c._b.stats();
        assert_eq!(
            sent1, sent2,
            "pacer still running after exhaustion: {sent1} -> {sent2}"
        );
        c.t.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn decode_failure_surfaces_as_last_error() {
        // #6: bytes the decoder cannot open must surface as last_error —
        // not vanish silently while the track is skipped.
        struct GarbageFetcher;
        impl Fetcher for GarbageFetcher {
            fn fetch(
                &self,
                _track: Track,
            ) -> Pin<Box<dyn Future<Output = Result<EncodedFile>> + Send + '_>> {
                Box::pin(async move {
                    Ok(EncodedFile {
                        data: bytes::Bytes::from_static(b"this is not a media file"),
                        ext: None,
                        transcoded: false,
                    })
                })
            }
        }
        let settings = AudioSettings::new(false, 128);
        let (b, t) = AudioBackend::spawn(settings.clone(), 100, |_| true).unwrap();
        let (h, _task) = Player::spawn_with(
            Arc::new(GarbageFetcher),
            b.clone(),
            100,
            settings,
            Duration::from_millis(50),
        );
        h.send(Command::Play {
            tracks: vec![ttrack(1, 2.0)],
            start: 0,
        })
        .unwrap();
        let s = wait_for(&h, 3000, |s| s.last_error.is_some()).await;
        let err = s.last_error.clone().unwrap();
        assert!(
            err.contains("skipped") && err.contains("T1"),
            "unexpected error text: {err}"
        );
        // The failed track must not stall the queue: it is skipped and the
        // (now exhausted) queue stops cleanly.
        let s2 = wait_for(&h, 3000, |s| s.state == PlayState::Stopped).await;
        assert_eq!(s2.state, PlayState::Stopped);
        assert!(s2.last_error.is_some(), "error must survive the skip");
        h.send(Command::Stop).unwrap();
        t.shutdown();
    }
}
