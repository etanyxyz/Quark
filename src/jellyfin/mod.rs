//! Read-only Jellyfin client (PLAN.md Phase 2).
//!
//! Auth: API key or username/password → session token (`/Users/AuthenticateByName`,
//! modern `Authorization: MediaBrowser ...` header — legacy headers are rejected
//! by Jellyfin 12.x). Requests use connection reuse, a timeout+retry policy and
//! a small TTL cache for browse results. GETs, the login POST and playlist
//! writes (create/add/remove/rename/delete) are used; writes invalidate the
//! playlist cache keys so the UI and Jellyfin stay in sync both ways.

pub mod cache;
pub mod models;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bytes::{Bytes, BytesMut};
use reqwest::{Client, Response, StatusCode};
use serde_json::json;
use tokio::sync::Mutex;

use cache::TtlCache;
use models::{Album, Artist, ItemDto, Playlist, PlaylistEntry, QueryResult, Track};

use crate::config::Config;

const APP_NAME: &str = "Quark";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Browse-result cache lifetime / size (PLAN: "small in-memory cache").
const CACHE_TTL: Duration = Duration::from_secs(60);
const CACHE_MAX: usize = 128;
const RETRIES: u32 = 3;

#[derive(Debug, Default)]
struct Auth {
    token: Option<String>,
    user_id: Option<String>,
}

pub struct Jellyfin {
    base: String,
    api: Client,
    files: Client,
    api_key: Option<String>,
    username: Option<String>,
    password: Option<String>,
    configured_user_id: Option<String>,
    device_id: String,
    auth: Mutex<Auth>,
    cache: Mutex<TtlCache<QueryResult>>,
    max_track_bytes: u64,
    /// Tracks larger than this skip the static download (see `source::fetch`).
    pub max_static_bytes: u64,
}

impl Jellyfin {
    /// Build the client and authenticate once (fail fast at startup).
    /// Connect, retrying a few times: a Jellyfin that is down at boot is a
    /// common failure (nas still starting, container restarting).
    pub async fn connect_retry(
        cfg: &Config,
        attempts: u32,
        delay: std::time::Duration,
    ) -> Result<Self> {
        let mut last: Option<anyhow::Error> = None;
        for i in 0..attempts.max(1) {
            match Self::connect(cfg).await {
                Ok(jf) => return Ok(jf),
                Err(e) => {
                    tracing::warn!(
                        "jellyfin: connect attempt {}/{} failed: {e:#}",
                        i + 1,
                        attempts
                    );
                    last = Some(e);
                    if i + 1 < attempts {
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("jellyfin unreachable")))
    }

    pub async fn connect(cfg: &Config) -> Result<Self> {
        let http = |timeout: Option<Duration>| {
            let mut b = Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .pool_idle_timeout(Duration::from_secs(90))
                .user_agent(format!("{APP_NAME}/{APP_VERSION}"));
            if let Some(t) = timeout {
                b = b.timeout(t);
            }
            b.build().context("building http client")
        };
        let this = Self {
            base: cfg.jellyfin_url.clone(),
            api: http(Some(Duration::from_secs(15)))?,
            // File/image downloads: no total deadline, only connect timeout,
            // bounded by `max_track_bytes` while streaming instead.
            files: http(None)?,
            api_key: cfg.jellyfin_api_key.clone(),
            username: cfg.jellyfin_username.clone(),
            password: cfg.jellyfin_password.clone(),
            configured_user_id: cfg.jellyfin_user_id.clone(),
            device_id: device_id(&cfg.data_dir)?,
            auth: Mutex::new(Auth::default()),
            cache: Mutex::new(TtlCache::new(CACHE_TTL, CACHE_MAX)),
            max_track_bytes: cfg.max_track_mb.saturating_mul(1024 * 1024).max(1),
            max_static_bytes: cfg.max_static_mb.saturating_mul(1024 * 1024).max(1),
        };
        this.authenticate().await?;
        Ok(this)
    }

    pub async fn user_id(&self) -> Option<String> {
        self.auth.lock().await.user_id.clone()
    }

    fn auth_header(&self, token: Option<&str>) -> String {
        let mut h = format!(
            "MediaBrowser Client=\"{APP_NAME}\", Device=\"Linux\", DeviceId=\"{}\", Version=\"{APP_VERSION}\"",
            self.device_id
        );
        if let Some(t) = token {
            h.push_str(&format!(", Token=\"{t}\""));
        }
        h
    }

    /// Login (or set the API key). Safe to call again on token expiry.
    async fn authenticate(&self) -> Result<()> {
        let mut auth = self.auth.lock().await;
        if let Some(key) = &self.api_key {
            auth.token = Some(key.clone());
            auth.user_id = Some(
                self.configured_user_id
                    .clone()
                    .context("JELLYFIN_USER_ID must be set when using an API key")?,
            );
            return Ok(());
        }
        let (user, pass) = self
            .username
            .as_ref()
            .zip(self.password.as_ref())
            .context("no jellyfin credentials configured")?;
        let resp = self
            .api
            .post(format!("{}/Users/AuthenticateByName", self.base))
            .header(reqwest::header::AUTHORIZATION, self.auth_header(None))
            .json(&json!({ "Username": user, "Pw": pass }))
            .send()
            .await
            .context("jellyfin login request failed")?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            bail!("jellyfin login rejected (check JELLYFIN_USERNAME/JELLYFIN_PASSWORD)");
        }
        if !status.is_success() {
            bail!("jellyfin login failed: HTTP {status}");
        }
        let v: serde_json::Value = resp.json().await.context("jellyfin login body")?;
        auth.token = Some(
            v.get("AccessToken")
                .and_then(|t| t.as_str())
                .context("login response has no AccessToken")?
                .to_owned(),
        );
        auth.user_id = Some(
            v.pointer("/User/Id")
                .and_then(|i| i.as_str())
                .context("login response has no User.Id")?
                .to_owned(),
        );
        tracing::info!("jellyfin authenticated (user id loaded)");
        Ok(())
    }

    /// One GET with retry/backoff and a single re-auth on 401.
    async fn get(&self, path: &str, query: &[(&str, String)], files: bool) -> Result<Response> {
        let url = format!("{}{}", self.base, path);
        let client = if files { &self.files } else { &self.api };
        let mut reauthed = false;
        let mut delay = Duration::from_millis(300);
        let mut last_err = String::new();
        for attempt in 0..RETRIES {
            let token = self.auth.lock().await.token.clone();
            let resp = client
                .get(&url)
                .header(
                    reqwest::header::AUTHORIZATION,
                    self.auth_header(token.as_deref()),
                )
                .query(query)
                .send()
                .await;
            match resp {
                Err(e) => {
                    last_err = format!("request error: {e}");
                    tracing::warn!("jellyfin {path}: {last_err} (attempt {})", attempt + 1);
                }
                Ok(resp) => {
                    let status = resp.status();
                    if status == StatusCode::UNAUTHORIZED && !reauthed {
                        reauthed = true;
                        tracing::info!("jellyfin token expired, re-authenticating");
                        self.authenticate().await?;
                        continue;
                    }
                    if status.is_server_error() {
                        last_err = format!("HTTP {status}");
                        tracing::warn!("jellyfin {path}: {last_err} (attempt {})", attempt + 1);
                    } else {
                        return Ok(resp);
                    }
                }
            }
            if attempt + 1 < RETRIES {
                tokio::time::sleep(delay).await;
                delay *= 3;
            }
        }
        Err(anyhow!(
            "jellyfin GET {path} failed after {RETRIES} attempts: {last_err}"
        ))
    }

    async fn get_json(&self, path: &str, query: &[(&str, String)]) -> Result<serde_json::Value> {
        let resp = self.get(path, query, false).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "jellyfin GET {path} -> HTTP {status}: {}",
                truncate(&body, 200)
            );
        }
        resp.json()
            .await
            .with_context(|| format!("parsing jellyfin response for {path}"))
    }

    /// GET a browse listing, through the TTL cache.
    async fn query(
        &self,
        cache_key: String,
        path: &str,
        q: Vec<(&str, String)>,
    ) -> Result<QueryResult> {
        if let Some(v) = self.cache.lock().await.get(&cache_key) {
            return Ok(v);
        }
        let v = self.get_json(path, &q).await?;
        let res: QueryResult = serde_json::from_value(v).context("decoding jellyfin item list")?;
        self.cache.lock().await.insert(cache_key, res.clone());
        Ok(res)
    }

    async fn item(&self, id: &str) -> Result<ItemDto> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let v = self
            .get_json(
                &format!("/Users/{uid}/Items/{id}"),
                &[(
                    "Fields",
                    "MediaSources,PrimaryImageAspectRatio,ArtistItems".into(),
                )],
            )
            .await?;
        serde_json::from_value(v).context("decoding jellyfin item")
    }

    // ---------- endpoints ----------

    pub async fn albums(&self, start: u32, limit: u32, search: Option<&str>) -> Result<Vec<Album>> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let mut q = vec![
            ("IncludeItemTypes", "MusicAlbum".into()),
            ("Recursive", "true".into()),
            ("SortBy", "SortName".into()),
            ("SortOrder", "Ascending".into()),
            ("Fields", "ItemCounts,PrimaryImageAspectRatio".into()),
            ("StartIndex", start.to_string()),
            ("Limit", limit.to_string()),
        ];
        if let Some(s) = search.filter(|s| !s.trim().is_empty()) {
            q.push(("SearchTerm", s.to_owned()));
        }
        let key = format!("albums:{uid}:{start}:{limit}:{}", search.unwrap_or(""));
        let res = self.query(key, &format!("/Users/{uid}/Items"), q).await?;
        Ok(res.items_only(Album::from_dto))
    }

    pub async fn artists(
        &self,
        start: u32,
        limit: u32,
        search: Option<&str>,
    ) -> Result<Vec<Artist>> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let mut q = vec![
            ("userId", uid.clone()),
            ("IncludeItemTypes", "MusicArtist".into()),
            ("Recursive", "true".into()),
            ("SortBy", "SortName".into()),
            ("SortOrder", "Ascending".into()),
            ("Fields", "PrimaryImageAspectRatio".into()),
            ("StartIndex", start.to_string()),
            ("Limit", limit.to_string()),
        ];
        if let Some(s) = search.filter(|s| !s.trim().is_empty()) {
            q.push(("SearchTerm", s.to_owned()));
        }
        let key = format!("artists:{uid}:{start}:{limit}:{}", search.unwrap_or(""));
        let res = self.query(key, &format!("/Users/{uid}/Items"), q).await?;
        Ok(res.items_only(Artist::from_dto))
    }

    pub async fn playlists(&self, start: u32, limit: u32) -> Result<Vec<Playlist>> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        // Jellyfin 12 does not serve /Users/{uid}/Playlists; the generic item
        // query is the supported form.
        let q = vec![
            ("IncludeItemTypes", "Playlist".into()),
            ("Recursive", "true".into()),
            ("SortBy", "SortName".into()),
            ("Fields", "ItemCounts".into()),
            ("StartIndex", start.to_string()),
            ("Limit", limit.to_string()),
        ];
        let key = format!("playlists:{uid}:{start}:{limit}");
        let res = self.query(key, &format!("/Users/{uid}/Items"), q).await?;
        Ok(res.items_only(Playlist::from_dto))
    }

    /// One album's metadata (year, song count, cover).
    pub async fn album(&self, album_id: &str) -> Result<crate::jellyfin::models::Album> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let q = vec![
            ("userId", uid.clone()),
            ("Fields", "ItemCounts,PrimaryImageAspectRatio".into()),
        ];
        let v = self.get_json(&format!("/Items/{album_id}"), &q).await?;
        let dto: crate::jellyfin::models::ItemDto = serde_json::from_value(v)?;
        Ok(crate::jellyfin::models::Album::from_dto(&dto))
    }

    /// One artist's metadata (name, image).
    pub async fn artist(&self, artist_id: &str) -> Result<crate::jellyfin::models::Artist> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let q = vec![("userId", uid)];
        let v = self.get_json(&format!("/Items/{artist_id}"), &q).await?;
        let dto: crate::jellyfin::models::ItemDto = serde_json::from_value(v)?;
        Ok(crate::jellyfin::models::Artist::from_dto(&dto))
    }

    /// Albums where this artist is the album artist.
    pub async fn artist_albums(
        &self,
        artist_id: &str,
    ) -> Result<Vec<crate::jellyfin::models::Album>> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let q = vec![
            ("userId", uid.clone()),
            ("IncludeItemTypes", "MusicAlbum".into()),
            ("Recursive", "true".into()),
            ("AlbumArtistIds", artist_id.to_owned()),
            ("SortBy", "ProductionYear,SortName".into()),
            ("SortOrder", "Ascending".into()),
            ("Limit", "200".into()),
            ("Fields", "ItemCounts,PrimaryImageAspectRatio".into()),
        ];
        let key = format!("artist_albums:{artist_id}:{uid}");
        let res = self.query(key, &format!("/Users/{uid}/Items"), q).await?;
        Ok(res.items_only(crate::jellyfin::models::Album::from_dto))
    }

    /// An artist's most played tracks.
    pub async fn artist_tracks(&self, artist_id: &str, limit: u32) -> Result<Vec<Track>> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let q = vec![
            ("userId", uid.clone()),
            ("IncludeItemTypes", "Audio".into()),
            ("Recursive", "true".into()),
            ("ArtistIds", artist_id.to_owned()),
            ("SortBy", "PlayCount,SortName".into()),
            ("SortOrder", "Descending".into()),
            ("Limit", limit.to_string()),
            (
                "Fields",
                "MediaSources,PrimaryImageAspectRatio,ArtistItems".into(),
            ),
        ];
        let key = format!("artist_tracks:{artist_id}:{limit}:{uid}");
        let res = self.query(key, &format!("/Users/{uid}/Items"), q).await?;
        Ok(res.items_only(Track::from_dto))
    }

    pub async fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let q = vec![
            ("ParentId", album_id.to_owned()),
            ("IncludeItemTypes", "Audio".into()),
            ("Recursive", "true".into()),
            ("SortBy", "ParentIndexNumber,IndexNumber,SortName".into()),
            ("SortOrder", "Ascending".into()),
            ("Limit", "1000".into()),
            (
                "Fields",
                "MediaSources,PrimaryImageAspectRatio,ArtistItems".into(),
            ),
        ];
        let key = format!("albumtracks:{uid}:{album_id}");
        let res = self.query(key, &format!("/Users/{uid}/Items"), q).await?;
        Ok(res.items_only(Track::from_dto))
    }

    pub async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>> {
        Ok(self
            .playlist_entries(playlist_id)
            .await?
            .into_iter()
            .map(|e| e.track)
            .collect())
    }

    /// Playlist contents with per-entry ids (needed to remove single tracks).
    pub async fn playlist_entries(&self, playlist_id: &str) -> Result<Vec<PlaylistEntry>> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let q = vec![
            ("userId", uid.clone()),
            (
                "Fields",
                "MediaSources,PrimaryImageAspectRatio,ArtistItems".into(),
            ),
        ];
        let key = format!("pltracks:{playlist_id}:{uid}");
        let res = self
            .query(key, &format!("/Playlists/{playlist_id}/Items"), q)
            .await?;
        Ok(res
            .items
            .iter()
            .map(|dto| PlaylistEntry {
                track: Track::from_dto(dto),
                entry_id: dto
                    .playlist_item_id
                    .clone()
                    .unwrap_or_else(|| dto.id.clone()),
            })
            .collect())
    }

    // ---------- playlist writes (UI <-> Jellyfin two-way sync) ----------

    /// One write request (POST/DELETE) with a single re-auth on 401.
    async fn write(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let url = format!("{}{}", self.base, path);
        let mut reauthed = false;
        loop {
            let token = self.auth.lock().await.token.clone();
            let mut req = self
                .api
                .request(method.clone(), &url)
                .header(
                    reqwest::header::AUTHORIZATION,
                    self.auth_header(token.as_deref()),
                )
                .query(query);
            if let Some(b) = &body {
                req = req.json(b);
            }
            let resp = req.send().await.context("jellyfin write request")?;
            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED && !reauthed {
                reauthed = true;
                tracing::info!("jellyfin token expired, re-authenticating");
                self.authenticate().await?;
                continue;
            }
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                bail!(
                    "jellyfin {method} {path} -> HTTP {status}: {}",
                    truncate(&body, 200)
                );
            }
            let text = resp.text().await.unwrap_or_default();
            return Ok(if text.trim().is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_str(&text).context("parsing jellyfin write response")?
            });
        }
    }

    /// Drop cached playlist listings/contents after a mutation so the UI
    /// sees its own write (and Jellyfin-side edits) immediately.
    pub async fn invalidate_playlists(&self) {
        let mut c = self.cache.lock().await;
        c.remove_prefix("playlists:");
        c.remove_prefix("pltracks:");
    }

    /// Create a playlist in Jellyfin (optionally seeded with track ids).
    pub async fn create_playlist(&self, name: &str, ids: &[String]) -> Result<String> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let body = serde_json::json!({
            "Name": name, "Ids": ids, "UserId": uid,
            "MediaType": "Audio", "IsPublic": false,
        });
        let v = self
            .write(reqwest::Method::POST, "/Playlists", &[], Some(body))
            .await?;
        let id = v
            .pointer("/Id")
            .and_then(|i| i.as_str())
            .context("playlist create response has no Id")?
            .to_owned();
        self.invalidate_playlists().await;
        Ok(id)
    }

    /// Items per `/Playlists/{id}/Items` request. Jellyfin takes the ids as
    /// a query string: 1000 at once is ~37 KB of URL, brushing server/proxy
    /// length limits (#39).
    const PLAYLIST_CHUNK: usize = 200;

    pub async fn playlist_add(&self, playlist_id: &str, ids: &[String]) -> Result<()> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let chunks: Vec<&[String]> = ids.chunks(Self::PLAYLIST_CHUNK).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let q = vec![("userId", uid.clone()), ("ids", chunk.join(","))];
            self.write(
                reqwest::Method::POST,
                &format!("/Playlists/{playlist_id}/Items"),
                &q,
                None,
            )
            .await
            .with_context(|| format!("playlist_add chunk {}/{}", i + 1, chunks.len()))?;
        }
        self.invalidate_playlists().await;
        Ok(())
    }

    /// Remove entries. `entry_ids` are `PlaylistItemId`s from playlist_entries
    /// (Jellyfin 10.9+ removes by entry id, not media item id). Chunked like
    /// [`playlist_add`](Self::playlist_add) (#39).
    pub async fn playlist_remove(&self, playlist_id: &str, entry_ids: &[String]) -> Result<()> {
        let chunks: Vec<&[String]> = entry_ids.chunks(Self::PLAYLIST_CHUNK).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let q = vec![("entryIds", chunk.join(","))];
            self.write(
                reqwest::Method::DELETE,
                &format!("/Playlists/{playlist_id}/Items"),
                &q,
                None,
            )
            .await
            .with_context(|| format!("playlist_remove chunk {}/{}", i + 1, chunks.len()))?;
        }
        self.invalidate_playlists().await;
        Ok(())
    }

    pub async fn playlist_rename(&self, playlist_id: &str, name: &str) -> Result<()> {
        let body = serde_json::json!({ "Name": name });
        self.write(
            reqwest::Method::POST,
            &format!("/Playlists/{playlist_id}"),
            &[],
            Some(body),
        )
        .await?;
        self.invalidate_playlists().await;
        Ok(())
    }

    pub async fn playlist_delete(&self, playlist_id: &str) -> Result<()> {
        self.write(
            reqwest::Method::DELETE,
            &format!("/Items/{playlist_id}"),
            &[],
            None,
        )
        .await?;
        self.invalidate_playlists().await;
        Ok(())
    }

    pub async fn search(&self, term: &str, start: u32, limit: u32) -> Result<Vec<Track>> {
        let uid = self.user_id().await.context("jellyfin not authenticated")?;
        let q = vec![
            ("SearchTerm", term.to_owned()),
            ("IncludeItemTypes", "Audio".into()),
            ("Recursive", "true".into()),
            ("StartIndex", start.to_string()),
            ("Limit", limit.to_string()),
            (
                "Fields",
                "MediaSources,PrimaryImageAspectRatio,ArtistItems".into(),
            ),
        ];
        let key = format!("search:{uid}:{term}:{start}:{limit}");
        let res = self.query(key, &format!("/Users/{uid}/Items"), q).await?;
        Ok(res.items_only(Track::from_dto))
    }

    pub async fn track(&self, id: &str) -> Result<Track> {
        Ok(Track::from_dto(&self.item(id).await?))
    }

    /// Cover art in the given size; `None` when the item has no Primary image.
    pub async fn cover(&self, item_id: &str, max_width: u32) -> Result<Option<Bytes>> {
        let resp = self
            .get(
                &format!("/Items/{item_id}/Images/Primary"),
                &[
                    ("maxWidth", max_width.to_string()),
                    ("quality", "85".into()),
                ],
                true,
            )
            .await?;
        match resp.status() {
            StatusCode::OK => Ok(Some(read_capped(resp, 8 * 1024 * 1024).await?)),
            StatusCode::NOT_FOUND => Ok(None),
            s => bail!("jellyfin cover {item_id} -> HTTP {s}"),
        }
    }

    /// Full audio bytes of a track (`/Audio/{id}/stream?static=true`), capped.
    pub async fn audio(&self, track_id: &str) -> Result<Bytes> {
        let resp = self
            .get(
                &format!("/Audio/{track_id}/stream"),
                &[
                    ("static", "true".into()),
                    ("deviceId", self.device_id.clone()),
                ],
                true,
            )
            .await?;
        let status = resp.status();
        if status != StatusCode::OK {
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "jellyfin audio {track_id} -> HTTP {status}: {}",
                truncate(&body, 200)
            );
        }
        if let Some(len) = resp.content_length()
            && len > self.max_track_bytes
        {
            bail!("track {track_id} is {len} bytes, over the configured limit");
        }
        read_capped(resp, self.max_track_bytes).await
    }

    /// Server-side transcode to `container` (e.g. "mp3") via
    /// `/Audio/{id}/universal`, capped like [`audio`]. Used as fallback for
    /// codecs symphonia cannot decode or files over the size cap.
    ///
    /// `audio_codec` is passed explicitly: Jellyfin 12 requires it, and it
    /// does not always equal the container name (e.g. ogg → vorbis) —
    /// deriving one from the other silently produced wrong requests (#14).
    pub async fn transcode(
        &self,
        track_id: &str,
        container: &str,
        audio_codec: &str,
        max_bitrate_bps: u32,
    ) -> Result<Bytes> {
        let resp = self
            .get(
                &format!("/Audio/{track_id}/universal"),
                &[
                    ("container", container.to_owned()),
                    ("audioCodec", audio_codec.to_owned()),
                    ("maxStreamingBitrate", max_bitrate_bps.to_string()),
                    ("deviceId", self.device_id.clone()),
                ],
                true,
            )
            .await?;
        let status = resp.status();
        if status != StatusCode::OK {
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "jellyfin transcode {track_id} -> HTTP {status}: {}",
                truncate(&body, 200)
            );
        }
        read_capped(resp, self.max_track_bytes).await
    }

    /// Reachability probe that needs no auth (used by skippable tests).
    pub async fn ping(base: &str) -> Result<bool> {
        let ok = Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?
            .get(format!("{base}/System/Info/Public"))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false);
        Ok(ok)
    }

    /// Public escape hatch used by probes/GUI experiments: any GET as JSON.
    pub async fn raw_json(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<serde_json::Value> {
        self.get_json(path, query).await
    }
}

/// Read a response body into memory, refusing anything over `cap` bytes.
async fn read_capped(mut resp: Response, cap: u64) -> Result<Bytes> {
    // BytesMut accumulates without the extra Vec→Bytes hand-off; freeze()
    // reuses the buffer in the common case (#30).
    let mut buf = BytesMut::new();
    while let Some(chunk) = resp.chunk().await.context("streaming body")? {
        if buf.len() as u64 + chunk.len() as u64 > cap {
            bail!("download exceeds size cap of {cap} bytes");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.freeze())
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_owned()
    } else {
        format!("{}…", &s[..n])
    }
}

static DEVICE_FALLBACK: AtomicU64 = AtomicU64::new(0);

/// Stable device id persisted in the data dir (Jellyfin sessions key on it).
fn device_id(data_dir: &std::path::Path) -> Result<String> {
    let path = data_dir.join("jellyfin-device-id");
    if let Ok(s) = std::fs::read_to_string(&path)
        && s.len() >= 8
    {
        return Ok(s.trim().to_owned());
    }
    let mut raw = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut raw).is_err() {
            raw = [0u8; 16];
        }
    }
    if raw.iter().all(|b| *b == 0) {
        let seed = DEVICE_FALLBACK.fetch_add(1, Ordering::Relaxed)
            ^ std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x9e3779b97f4a7c15);
        raw[..8].copy_from_slice(&seed.to_le_bytes());
    }
    let id: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    // Surface persistence failures: an unwritable data dir would silently
    // mint a new device id on every start (Jellyfin session clutter) (#38).
    if let Err(e) = std::fs::create_dir_all(data_dir) {
        tracing::warn!("device-id: cannot create {data_dir:?}: {e}");
    }
    if let Err(e) = std::fs::write(&path, &id) {
        tracing::warn!(
            "device-id: cannot write {path:?}: {e} — Jellyfin will see a new \
             device every start until this is fixed"
        );
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_header_shape() {
        let jf = Jellyfin {
            base: String::new(),
            api: Client::new(),
            files: Client::new(),
            api_key: None,
            username: None,
            password: None,
            configured_user_id: None,
            device_id: "deadbeef".into(),
            auth: Mutex::new(Auth::default()),
            cache: Mutex::new(TtlCache::new(CACHE_TTL, CACHE_MAX)),
            max_track_bytes: 1,
            max_static_bytes: u64::MAX,
        };
        let h = jf.auth_header(Some("tok"));
        assert!(h.starts_with("MediaBrowser "));
        assert!(h.contains("DeviceId=\"deadbeef\""));
        assert!(h.contains(", Token=\"tok\""));
        assert!(!jf.auth_header(None).contains("Token"));
    }

    #[test]
    fn truncate_long_bodies() {
        assert_eq!(truncate("short", 10), "short");
        assert!(truncate(&"x".repeat(300), 200).ends_with('…'));
    }
}
