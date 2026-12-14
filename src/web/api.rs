//! JSON REST handlers (PLAN.md Phase 6 route table).

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::jellyfin::models::Track;
use crate::player::{Command, ConnStatus, PlayState, Presence, RepeatMode, Snapshot};

use super::WebState;

pub(crate) fn err(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": msg.to_string() }))).into_response()
}

fn internal(e: anyhow::Error) -> Response {
    tracing::warn!("api: {e:#}");
    err(StatusCode::BAD_GATEWAY, format!("{e:#}"))
}

pub(crate) fn track_val(t: &Track) -> Value {
    json!({
        "id": t.id,
        "title": t.title,
        "artists": t.artists,
        "artist_ids": t.artist_ids,
        "album": t.album,
        "album_id": t.album_id,
        "duration": t.duration.as_secs_f64(),
        "cover": t.cover_item_id,
        "container": t.container,
        "size_mb": t.size_bytes.map(|s| s as f64 / 1_048_576.0),
    })
}

fn conn_str(c: ConnStatus) -> &'static str {
    match c {
        ConnStatus::Disconnected => "disconnected",
        ConnStatus::Connecting => "connecting",
        ConnStatus::Connected => "connected",
    }
}

fn presence_str(p: Presence) -> &'static str {
    match p {
        Presence::Unknown => "unknown",
        Presence::Empty => "empty",
        Presence::Occupied => "occupied",
    }
}

/// The full state document the UI renders from. Shipped over SSE only when
/// `queue_version` moves (#25).
pub(crate) fn state_json(s: &Snapshot) -> Value {
    json!({
        "state": match s.state {
            PlayState::Stopped => "stopped",
            PlayState::Playing => "playing",
            PlayState::Paused => "paused",
        },
        "position": s.position.as_secs_f64(),
        "current": s.current.as_ref().map(|e| json!({
            "id": e.id,
            "track": track_val(&e.track),
        })),
        "queue": s.queue.iter().map(|e| json!({
            "id": e.id,
            "track": track_val(&e.track),
        })).collect::<Vec<_>>(),
        "shuffle": s.shuffle,
        "repeat": match s.repeat {
            RepeatMode::Off => "off",
            RepeatMode::One => "one",
            RepeatMode::All => "all",
        },
        "volume": s.volume,
        "connection": conn_str(s.connection),
        "presence": presence_str(s.presence),
        "error": s.last_error,
        "whisper": s.whisper,
        "bitrate_kbps": s.bitrate_kbps,
        "queue_version": s.queue_version,
    })
}

/// Per-second SSE tick: the scalars that can change *without* a queue
/// structure change (#25). The UI merges this into the last full document;
/// the queue itself only rides along when `queue_version` moves.
pub(crate) fn tick_json(s: &Snapshot) -> Value {
    json!({
        "queue_version": s.queue_version,
        "position": s.position.as_secs_f64(),
        "connection": conn_str(s.connection),
        "presence": presence_str(s.presence),
    })
}

fn ok_state(st: &WebState) -> Response {
    Json(state_json(&st.player.snapshot())).into_response()
}

async fn cmd(st: &WebState, c: Command) -> Response {
    if st.player.send(c).is_err() {
        return err(StatusCode::GONE, "player actor gone");
    }
    // The actor processes asynchronously; give it a beat so the returned
    // state reflects this command (the UI would catch up via SSE anyway).
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    ok_state(st)
}

// ---------- player ----------

/// Fan-out cap for ids[] in queue/play requests — consistent with the
/// playlist endpoints, so a stale UI cannot fire unbounded parallel
/// Jellyfin lookups (#18).
const MAX_IDS: usize = 1000;
/// Parallel Jellyfin track lookups per fetch_tracks fan-out (#18).
const FETCH_CONCURRENCY: usize = 16;

/// Extract `ids[]` with required + cap validation.
fn bounded_ids(v: &Value) -> Result<Vec<String>, String> {
    let Some(arr) = v.get("ids").and_then(Value::as_array) else {
        return Err("ids[] required".into());
    };
    let ids: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if ids.is_empty() || ids.len() > MAX_IDS {
        return Err(format!("ids[] must be 1..={MAX_IDS}"));
    }
    Ok(ids)
}

pub(crate) async fn player_action(
    State(st): State<WebState>,
    Path(action): Path<String>,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    // "play" consumes {ids[], start?}; the others take no body.
    if action == "play" {
        let Json(v) = body.unwrap_or(Json(Value::Null));
        let ids = match bounded_ids(&v) {
            Ok(ids) => ids,
            Err(m) => return err(StatusCode::BAD_REQUEST, m),
        };
        let start = v
            .get("start")
            .and_then(Value::as_u64)
            .map(|x| x as usize)
            .unwrap_or(0);
        let tracks = match fetch_tracks(&st, &ids).await {
            Ok(t) => t,
            Err(e) => return internal(e),
        };
        if tracks.is_empty() {
            return err(StatusCode::BAD_REQUEST, "no playable tracks");
        }
        return cmd(&st, Command::Play { tracks, start }).await;
    }
    let c = match action.as_str() {
        "pause" => Command::Pause,
        "resume" => Command::Resume,
        "toggle" => Command::TogglePause,
        "stop" => Command::Stop,
        "next" => Command::Next,
        "prev" => Command::Prev,
        other => return err(StatusCode::NOT_FOUND, format!("unknown action {other}")),
    };
    cmd(&st, c).await
}

#[derive(Deserialize)]
pub(crate) struct SeekBody {
    position_secs: f64,
}

pub(crate) async fn player_seek(
    State(st): State<WebState>,
    Json(body): Json<SeekBody>,
) -> Response {
    if !body.position_secs.is_finite() || body.position_secs < 0.0 {
        return err(StatusCode::BAD_REQUEST, "bad position");
    }
    cmd(
        &st,
        Command::Seek {
            secs: body.position_secs,
        },
    )
    .await
}

#[derive(Deserialize)]
pub(crate) struct VolumeBody {
    volume: u32,
}

pub(crate) async fn player_volume(
    State(st): State<WebState>,
    Json(body): Json<VolumeBody>,
) -> Response {
    if body.volume > 100 {
        return err(StatusCode::BAD_REQUEST, "volume is 0..=100");
    }
    cmd(
        &st,
        Command::Volume {
            percent: body.volume,
        },
    )
    .await
}

#[derive(Deserialize)]
pub(crate) struct ModeBody {
    shuffle: Option<bool>,
    repeat: Option<String>,
}

pub(crate) async fn player_mode(
    State(st): State<WebState>,
    Json(body): Json<ModeBody>,
) -> Response {
    if let Some(on) = body.shuffle
        && let Err(e) = st.player.send(Command::Shuffle { on })
    {
        return internal(e);
    }
    if let Some(r) = body.repeat.as_deref() {
        let mode = match r {
            "off" => RepeatMode::Off,
            "one" => RepeatMode::One,
            "all" => RepeatMode::All,
            other => return err(StatusCode::BAD_REQUEST, format!("unknown repeat {other}")),
        };
        if let Err(e) = st.player.send(Command::Repeat { mode }) {
            return internal(e);
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    ok_state(&st)
}

#[derive(Deserialize)]
pub(crate) struct AudioBody {
    whisper: Option<bool>,
    bitrate_kbps: Option<u32>,
}

/// Live audio output settings: whisper mode + codec quality (kbps).
/// Safety clamps apply in the player: whisper off caps the bitrate at 128.
pub(crate) async fn player_audio(
    State(st): State<WebState>,
    Json(body): Json<AudioBody>,
) -> Response {
    if let Some(b) = body.bitrate_kbps
        && !(crate::audio::settings::MIN_KBPS..=crate::audio::settings::MAX_WHISPER_KBPS)
            .contains(&b)
    {
        return err(StatusCode::BAD_REQUEST, "bitrate_kbps is 6..=510");
    }
    cmd(
        &st,
        Command::AudioSettings {
            whisper: body.whisper,
            bitrate_kbps: body.bitrate_kbps,
        },
    )
    .await
}

// ---------- queue ----------

pub(crate) async fn queue(State(st): State<WebState>) -> Response {
    ok_state(&st)
}

pub(crate) async fn queue_add(
    State(st): State<WebState>,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(v) = body.unwrap_or_else(|_| Json(json!({})));
    let ids = match bounded_ids(&v) {
        Ok(ids) => ids,
        Err(m) => return err(StatusCode::BAD_REQUEST, m),
    };
    let where_ = v.get("where").and_then(Value::as_str).unwrap_or("end");
    let tracks = match fetch_tracks(&st, &ids).await {
        Ok(t) => t,
        Err(e) => return internal(e),
    };
    if tracks.is_empty() {
        return err(StatusCode::BAD_REQUEST, "no valid tracks");
    }
    let p = match where_ {
        "end" => crate::player::EnqueueMode::End,
        "next" => crate::player::EnqueueMode::Next,
        "now" => crate::player::EnqueueMode::Now,
        other => return err(StatusCode::BAD_REQUEST, format!("unknown where {other}")),
    };
    cmd(&st, Command::Enqueue { tracks, mode: p }).await
}

/// Delete by queue index — kept as a fallback for stale clients. The UI
/// uses the id route below: an index resolved from a snapshot can already
/// be stale by the time the command lands (#20).
pub(crate) async fn queue_del(State(st): State<WebState>, Path(index): Path<usize>) -> Response {
    let s = st.player.snapshot();
    let Some(entry) = s.queue.get(index) else {
        return err(StatusCode::NOT_FOUND, "no such queue index");
    };
    let id = entry.id;
    cmd(&st, Command::Remove { id }).await
}

/// Delete by queue entry id — authoritative, no snapshot race (#20).
pub(crate) async fn queue_del_id(State(st): State<WebState>, Path(id): Path<u64>) -> Response {
    cmd(&st, Command::Remove { id }).await
}

#[derive(Deserialize)]
pub(crate) struct MoveBody {
    /// Index fallback for stale clients; `id` wins when present (#20).
    #[serde(default)]
    from: Option<usize>,
    to: usize,
    /// Queue entry id from the UI's current snapshot — authoritative.
    #[serde(default)]
    id: Option<u64>,
}

pub(crate) async fn queue_move(State(st): State<WebState>, Json(body): Json<MoveBody>) -> Response {
    let id = match body.id {
        Some(id) => id,
        None => {
            let Some(from) = body.from else {
                return err(StatusCode::BAD_REQUEST, "id or from required");
            };
            let s = st.player.snapshot();
            let Some(entry) = s.queue.get(from) else {
                return err(StatusCode::NOT_FOUND, "no such from index");
            };
            entry.id
        }
    };
    cmd(&st, Command::Move { id, to: body.to }).await
}

pub(crate) async fn queue_clear(State(st): State<WebState>) -> Response {
    cmd(&st, Command::Clear).await
}

// ---------- library ----------

#[derive(Deserialize)]
pub(crate) struct PageQ {
    #[serde(default)]
    page: Option<u32>,
    /// Items per page; the UI fetches whole libraries in one request
    /// (small libraries: single scrollable screen + client-side A-Z jump).
    #[serde(default)]
    limit: Option<u32>,
}

pub(crate) async fn library_list(
    State(st): State<WebState>,
    Path(kind): Path<String>,
    Query(q): Query<PageQ>,
) -> Response {
    let limit = q.limit.unwrap_or(30).clamp(1, 10_000);
    let start = q.page.unwrap_or(0).saturating_sub(1) * limit;
    let out: Result<Value, anyhow::Error> = match kind.as_str() {
        "artists" => {
            let rows = st.jf.artists(start, limit, None).await;
            rows.map(|r| {
                json!({ "items": r.into_iter().map(|a| json!({
                "id": a.id, "name": a.name, "cover": a.cover_item_id
            })).collect::<Vec<_>>() })
            })
        }
        "albums" => {
            let rows = st.jf.albums(start, limit, None).await;
            rows.map(
                |r| json!({ "items": r.into_iter().map(|a| album_val(&a)).collect::<Vec<_>>() }),
            )
        }
        "playlists" => {
            let rows = st.jf.playlists(start, limit).await;
            rows.map(|r| json!({ "items": r.into_iter().map(|p| json!({"id": p.id, "name": p.name, "count": p.item_count})).collect::<Vec<_>>() }))
        }
        other => {
            return err(
                StatusCode::NOT_FOUND,
                format!("unknown library kind {other}"),
            );
        }
    };
    match out {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(e),
    }
}

fn album_val(a: &crate::jellyfin::models::Album) -> Value {
    json!({
        "id": a.id,
        "title": a.title,
        "artists": a.artists,
        "cover": a.cover_item_id,
        "count": a.track_count,
        "year": a.year,
    })
}

#[derive(Deserialize)]
pub(crate) struct SearchQ {
    q: String,
}

pub(crate) async fn library_search(
    State(st): State<WebState>,
    Query(q): Query<SearchQ>,
) -> Response {
    match st.jf.search(&q.q, 0, 50).await {
        Ok(tracks) => Json(json!({
            "items": tracks.iter().map(track_val).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(e) => internal(e),
    }
}

/// Artist page: metadata + albums + top tracks.
pub(crate) async fn library_artist(State(st): State<WebState>, Path(id): Path<String>) -> Response {
    let artist = st.jf.artist(&id).await;
    let albums = st.jf.artist_albums(&id).await;
    let tracks = st.jf.artist_tracks(&id, 20).await;
    match (artist, albums, tracks) {
        (Ok(a), Ok(albums), Ok(tracks)) => Json(json!({
            "artist": { "id": a.id, "name": a.name, "cover": a.cover_item_id },
            "albums": albums.iter().map(album_val).collect::<Vec<_>>(),
            "tracks": tracks.iter().map(track_val).collect::<Vec<_>>(),
        }))
        .into_response(),
        (a, b, c) => {
            let e = a
                .err()
                .or(b.err())
                .or(c.err())
                .unwrap_or_else(|| anyhow::anyhow!("artist load"));
            internal(e)
        }
    }
}

/// Album page: metadata (year/count/cover) + tracks.
pub(crate) async fn library_album(State(st): State<WebState>, Path(id): Path<String>) -> Response {
    let album = st.jf.album(&id).await;
    let tracks = st.jf.album_tracks(&id).await;
    match (album, tracks) {
        (Ok(a), Ok(tracks)) => {
            let total: f64 = tracks.iter().map(|t| t.duration.as_secs_f64()).sum();
            Json(json!({
                "album": {
                    "id": a.id, "title": a.title, "artists": a.artists,
                    "cover": a.cover_item_id, "year": a.year,
                    "count": a.track_count.unwrap_or(tracks.len() as u64),
                    "duration": total,
                },
                "tracks": tracks.iter().map(track_val).collect::<Vec<_>>(),
            }))
            .into_response()
        }
        (a, t) => {
            let e = a
                .err()
                .or(t.err())
                .unwrap_or_else(|| anyhow::anyhow!("album load"));
            internal(e)
        }
    }
}

/// Grouped search across artists, albums and tracks.
pub(crate) async fn library_search_all(
    State(st): State<WebState>,
    Query(q): Query<SearchQ>,
) -> Response {
    let term = q.q.trim();
    if term.is_empty() {
        return Json(json!({ "artists": [], "albums": [], "tracks": [] })).into_response();
    }
    let artists = st.jf.artists(0, 12, Some(term)).await;
    let albums = st.jf.albums(0, 24, Some(term)).await;
    let tracks = st.jf.search(term, 0, 50).await;
    match (artists, albums, tracks) {
        (Ok(artists), Ok(albums), Ok(tracks)) => Json(json!({
            "artists": artists.iter().map(|a| json!({
                "id": a.id, "name": a.name, "cover": a.cover_item_id
            })).collect::<Vec<_>>(),
            "albums": albums.iter().map(album_val).collect::<Vec<_>>(),
            "tracks": tracks.iter().map(track_val).collect::<Vec<_>>(),
        }))
        .into_response(),
        (a, b, c) => {
            let e = a
                .err()
                .or(b.err())
                .or(c.err())
                .unwrap_or_else(|| anyhow::anyhow!("search"));
            internal(e)
        }
    }
}

pub(crate) async fn library_tracks(
    State(st): State<WebState>,
    Path((kind, id)): Path<(String, String)>,
) -> Response {
    match kind.as_str() {
        "albums" => match st.jf.album_tracks(&id).await {
            Ok(tracks) => Json(json!({
                "items": tracks.iter().map(track_val).collect::<Vec<_>>()
            }))
            .into_response(),
            Err(e) => internal(e),
        },
        "playlists" => match st.jf.playlist_entries(&id).await {
            Ok(entries) => Json(json!({
                "items": entries.iter().map(|e| {
                    let mut v = track_val(&e.track);
                    v["entry_id"] = json!(e.entry_id);
                    v
                }).collect::<Vec<_>>()
            }))
            .into_response(),
            Err(e) => internal(e),
        },
        other => err(StatusCode::NOT_FOUND, format!("no tracks for {other}")),
    }
}

// ---------- playlists: writes go straight to Jellyfin (two-way sync) ----------

#[derive(Deserialize)]
pub(crate) struct PlaylistCreate {
    name: String,
    #[serde(default)]
    ids: Vec<String>,
}

pub(crate) async fn playlists_create(
    State(st): State<WebState>,
    Json(body): Json<PlaylistCreate>,
) -> Response {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 200 {
        return err(StatusCode::BAD_REQUEST, "name must be 1..=200 characters");
    }
    if body.ids.len() > MAX_IDS {
        return err(StatusCode::BAD_REQUEST, "too many ids");
    }
    match st.jf.create_playlist(name, &body.ids).await {
        Ok(id) => (StatusCode::CREATED, Json(json!({ "id": id, "name": name }))).into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
pub(crate) struct IdsBody {
    ids: Vec<String>,
}

pub(crate) async fn playlist_add(
    State(st): State<WebState>,
    Path(id): Path<String>,
    Json(body): Json<IdsBody>,
) -> Response {
    if body.ids.is_empty() || body.ids.len() > MAX_IDS {
        return err(
            StatusCode::BAD_REQUEST,
            format!("ids[] must be 1..={MAX_IDS}"),
        );
    }
    match st.jf.playlist_add(&id, &body.ids).await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
pub(crate) struct EntryIdsBody {
    entry_ids: Vec<String>,
}

pub(crate) async fn playlist_remove(
    State(st): State<WebState>,
    Path(id): Path<String>,
    Json(body): Json<EntryIdsBody>,
) -> Response {
    if body.entry_ids.is_empty() || body.entry_ids.len() > MAX_IDS {
        return err(
            StatusCode::BAD_REQUEST,
            format!("entry_ids[] must be 1..={MAX_IDS}"),
        );
    }
    match st.jf.playlist_remove(&id, &body.entry_ids).await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
pub(crate) struct RenameBody {
    name: String,
}

pub(crate) async fn playlist_rename(
    State(st): State<WebState>,
    Path(id): Path<String>,
    Json(body): Json<RenameBody>,
) -> Response {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 200 {
        return err(StatusCode::BAD_REQUEST, "name must be 1..=200 characters");
    }
    match st.jf.playlist_rename(&id, name).await {
        Ok(()) => Json(json!({ "ok": true, "name": name })).into_response(),
        Err(e) => internal(e),
    }
}

pub(crate) async fn playlist_delete(
    State(st): State<WebState>,
    Path(id): Path<String>,
) -> Response {
    match st.jf.playlist_delete(&id).await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => internal(e),
    }
}

// ---------- recently played ----------

pub(crate) async fn history(State(st): State<WebState>) -> Response {
    let s = st.player.snapshot();
    Json(json!({
        "items": s.history.iter().map(|h| json!({
            "track": track_val(&h.track),
            "at": h.at,
        })).collect::<Vec<_>>()
    }))
    .into_response()
}

pub(crate) async fn cover(State(st): State<WebState>, Path(id): Path<String>) -> Response {
    match st.jf.cover(&id, 400).await {
        Ok(Some(bytes)) => {
            let ctype = if bytes.starts_with(b"RIFF") {
                "image/webp"
            } else if bytes.starts_with(b"\x89PNG") {
                "image/png"
            } else {
                "image/jpeg"
            };
            (
                [
                    (header::CONTENT_TYPE, ctype),
                    (header::CACHE_CONTROL, "public, max-age=86400"),
                ],
                bytes.to_vec(),
            )
                .into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => internal(e),
    }
}

// ---------- status + bot override ----------

pub(crate) async fn status(State(st): State<WebState>) -> Response {
    let s = st.player.snapshot();
    let mut v = state_json(&s);
    v["version"] = json!(st.version);
    let (sent, underruns, bytes) = st.backend.stats();
    let (whisper, kbps) = st.settings.snapshot();
    v["audio"] = json!({
        "frames_sent": sent,
        "underrun_frames": underruns,
        "bytes_sent": bytes,
        "codec": st.codec,
        "bitrate_kbps": kbps,
        "whisper": whisper,
    });
    v["web_url"] = json!(st.public_url);
    v["override"] = json!(match st.sup.override_state() {
        None => "auto",
        Some(true) => "connected",
        Some(false) => "disconnected",
    });
    Json(v).into_response()
}

pub(crate) async fn bot_action(State(st): State<WebState>, Path(action): Path<String>) -> Response {
    match action.as_str() {
        "connect" => st.sup.set_override(Some(true)),
        "disconnect" => st.sup.set_override(Some(false)),
        "auto" => st.sup.set_override(None),
        other => return err(StatusCode::NOT_FOUND, format!("unknown bot action {other}")),
    }
    status(State(st)).await
}

/// Resolve Jellyfin ids to tracks, keeping input order; missing ones are
/// skipped (a stale UI must not fail the whole request).
async fn fetch_tracks(st: &WebState, ids: &[String]) -> anyhow::Result<Vec<Track>> {
    // Collected into a Vec first: a lazy map iterator of async blocks trips
    // rustc's "FnOnce is not general enough" HRTB error once it flows into
    // axum's Handler bounds through these handlers (#18 work).
    let futs: Vec<_> = ids
        .iter()
        .map(|id| {
            let jf = std::sync::Arc::clone(&st.jf);
            let id = id.clone();
            async move { jf.track(&id).await.ok() }
        })
        .collect();
    // Bounded parallelism (#18); buffer_unordered yields in input order,
    // so "keep input order, skip missing ids" still holds.
    let resolved = stream::iter(futs)
        .buffer_unordered(FETCH_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    Ok(resolved.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_ids_caps_fan_out() {
        assert!(bounded_ids(&json!({})).is_err(), "missing ids[]");
        assert!(bounded_ids(&json!({ "ids": "a" })).is_err(), "not an array");
        assert!(bounded_ids(&json!({ "ids": [] })).is_err(), "empty");
        // Non-string entries are filtered out, order kept.
        let ok = json!({ "ids": ["a", 5, null, "b"] });
        assert_eq!(
            bounded_ids(&ok).unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
        let at_cap: Vec<String> = (0..MAX_IDS).map(|i| i.to_string()).collect();
        assert_eq!(
            bounded_ids(&json!({ "ids": at_cap })).unwrap().len(),
            MAX_IDS
        );
        let over: Vec<String> = (0..=MAX_IDS).map(|i| i.to_string()).collect();
        assert!(bounded_ids(&json!({ "ids": over })).is_err(), "over cap");
    }
}
