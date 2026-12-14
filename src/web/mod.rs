//! Web GUI + JSON API (PLAN.md Phase 6).
//!
//! Axum server with signed-cookie session auth, an SSE state stream, the
//! REST surface from PLAN.md, and a no-build-step htmx UI. Every route except
//! `/login` and `/assets/*` requires a valid session cookie.

mod api;
mod login_codes;
mod pages;

pub use login_codes::CodeStore;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tokio::sync::watch;

use crate::audio::settings::AudioSettings;
use crate::config::Config;
use crate::jellyfin::Jellyfin;
use crate::player::{AudioBackend, PlayerHandle, Snapshot};
use crate::ts::SupervisorHandle;

/// Shared handler state (all cheap clones).
#[derive(Clone)]
pub struct WebState {
    pub password: Arc<String>,
    /// HMAC key material for session cookies; random per process (restart
    /// logs everyone out). Mixed with the password via [`session_key`], so
    /// rotating `WEB_PASSWORD` also invalidates outstanding cookies (#26).
    pub secret: Arc<Vec<u8>>,
    pub player: PlayerHandle,
    pub sup: SupervisorHandle,
    pub backend: AudioBackend,
    /// One-time web login codes (issued by the `!weblogin` chat command).
    pub codes: Arc<CodeStore>,
    /// Base URL users should open (from config).
    pub public_url: String,
    /// "music"/"voice" for the status page.
    pub codec: &'static str,
    /// Live audio output settings (whisper mode + codec quality).
    pub settings: AudioSettings,
    pub jf: Arc<Jellyfin>,
    pub version: &'static str,
}

/// Module-private: only the cookie code uses it (#42).
fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Session lifetime (#26): long enough to stay convenient on a LAN
/// appliance, short enough that a leaked cookie expires on its own.
const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

/// Signing key: the per-process random secret mixed with the configured
/// password, so rotating `WEB_PASSWORD` invalidates outstanding cookies
/// even without a restart (#26).
fn session_key(secret: &[u8], password: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("hmac accepts any key length");
    mac.update(b"quark-session-v2\0");
    mac.update(password);
    mac.finalize().into_bytes().to_vec()
}

fn sign(key: &[u8], expires: u64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(&expires.to_le_bytes()[..]);
    hex::encode(mac.finalize().into_bytes())
}

/// `expiry_unix.hmac_hex` — stateless, so a restart only invalidates via key.
fn make_cookie_value_at(key: &[u8], expires: u64) -> String {
    format!("{expires}.{}", sign(key, expires))
}

fn make_cookie_value(key: &[u8], ttl: Duration) -> String {
    make_cookie_value_at(key, now_epoch() + ttl.as_secs())
}

fn valid_cookie(key: &[u8], value: &str) -> bool {
    let Some((exp_s, sig)) = value.split_once('.') else {
        return false;
    };
    let Ok(expires) = exp_s.parse::<u64>() else {
        return false;
    };
    if expires < now_epoch() {
        return false;
    }
    let Ok(got) = hex::decode(sig) else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(&expires.to_le_bytes()[..]);
    mac.verify_slice(&got).is_ok()
}

/// Set-Cookie attributes. `Secure` only when the deployment is HTTPS
/// (derived from the public URL's scheme): over plain LAN HTTP the flag
/// would make browsers drop the cookie entirely (#26).
fn cookie_attrs(public_url: &str, ttl: Duration) -> String {
    let secure = public_url
        .trim()
        .to_ascii_lowercase()
        .starts_with("https://");
    format!(
        "Path=/; HttpOnly; SameSite=Lax; Max-Age={};{}",
        ttl.as_secs(),
        if secure { "; Secure" } else { "" }
    )
}

fn cookie_of(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .map(str::trim)
        .find_map(|kv| kv.strip_prefix(&format!("{name}=")))
        .map(str::to_owned)
}

async fn auth(State(st): State<WebState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let bypass = path == "/login"
        || path.starts_with("/assets/")
        || path == "/favicon.ico"
        || path == "/healthz";
    let res = if bypass {
        next.run(req).await
    } else {
        let key = session_key(&st.secret, st.password.as_bytes());
        if cookie_of(req.headers(), "quarksession").is_some_and(|c| valid_cookie(&key, &c)) {
            next.run(req).await
        } else if path.starts_with("/api/") || path == "/events" {
            (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "unauthorized" })),
            )
                .into_response()
        } else {
            Redirect::to("/login").into_response()
        }
    };
    // Baseline headers on *every* response, auth failures included (#35).
    // The UI uses only external assets and CSSOM (no inline script/style),
    // so the strict CSP costs nothing.
    let mut res = res;
    let h = res.headers_mut();
    h.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(CSP),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

/// Strict CSP (#35): everything is same-origin; `data:` for images covers
/// future inline art without opening scripts.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
     img-src 'self' data:; connect-src 'self'; manifest-src 'self'; \
     frame-ancestors 'none'; base-uri 'self'; form-action 'self'";

/// Serve the app: bind `cfg.web_bind` and run forever on a spawned task.
// Eight parameters is the honest shape of a wiring function — each one is a
// distinct component; grouping them would only move the tuple around.
#[allow(clippy::too_many_arguments)]
pub async fn spawn(
    cfg: &Config,
    player: PlayerHandle,
    sup: SupervisorHandle,
    jf: Arc<Jellyfin>,
    backend: AudioBackend,
    codes: Arc<CodeStore>,
    public_url: String,
    settings: AudioSettings,
) -> Result<tokio::task::JoinHandle<()>> {
    let mut secret = [0u8; 32];
    use rand::Rng as _;
    rand::rng().fill(&mut secret);
    let st = WebState {
        password: Arc::new(cfg.web_password.clone()),
        secret: Arc::new(secret.to_vec()),
        player,
        sup,
        backend,
        jf,
        codes,
        public_url,
        codec: if cfg.music_codec { "music" } else { "voice" },
        settings,
        version: env!("CARGO_PKG_VERSION"),
    };
    let app = Router::new()
        .route("/", get(pages::index))
        .route("/login", get(login_get).post(login_post))
        .route("/logout", post(logout))
        .route("/assets/{file}", get(pages::asset))
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
        // Unauthenticated liveness for container HEALTHCHECKs (#23).
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/events", get(events))
        .route("/api/status", get(api::status))
        .route("/api/queue", get(api::queue).post(api::queue_add))
        .route("/api/queue/{index}", axum::routing::delete(api::queue_del))
        .route(
            "/api/queue/id/{entry_id}",
            axum::routing::delete(api::queue_del_id),
        )
        .route("/api/queue/move", post(api::queue_move))
        .route("/api/queue/clear", post(api::queue_clear))
        .route("/api/player/{action}", post(api::player_action))
        .route("/api/player/seek", post(api::player_seek))
        .route("/api/player/volume", post(api::player_volume))
        .route("/api/player/mode", post(api::player_mode))
        .route("/api/player/audio", post(api::player_audio))
        .route("/api/bot/{action}", post(api::bot_action))
        .route("/api/library/search", get(api::library_search))
        .route("/api/library/search-all", get(api::library_search_all))
        .route("/api/library/artists/{id}", get(api::library_artist))
        .route("/api/library/albums/{id}", get(api::library_album))
        .route("/api/library/{kind}", get(api::library_list))
        .route("/api/library/{kind}/{id}/tracks", get(api::library_tracks))
        .route("/api/playlists", post(api::playlists_create))
        .route(
            "/api/playlists/{id}",
            axum::routing::delete(api::playlist_delete),
        )
        .route("/api/playlists/{id}/rename", post(api::playlist_rename))
        .route(
            "/api/playlists/{id}/tracks",
            post(api::playlist_add).delete(api::playlist_remove),
        )
        .route("/api/history", get(api::history))
        .route("/api/cover/{id}", get(api::cover))
        .route_layer(middleware::from_fn_with_state(st.clone(), auth))
        .with_state(st);
    let listener = tokio::net::TcpListener::bind(&cfg.web_bind)
        .await
        .with_context(|| format!("bind {}", cfg.web_bind))?;
    tracing::info!("web: listening on http://{}", cfg.web_bind);
    Ok(tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("web: server error: {e}");
        }
    }))
}

fn session_cookie(st: &WebState) -> (axum::http::HeaderName, String) {
    let key = session_key(&st.secret, st.password.as_bytes());
    let value = make_cookie_value(&key, SESSION_TTL);
    (
        header::SET_COOKIE,
        format!(
            "quarksession={value}; {}",
            cookie_attrs(&st.public_url, SESSION_TTL)
        ),
    )
}

async fn login_get(
    State(st): State<WebState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(code) = q.get("code") else {
        return pages::login().await.into_response();
    };
    if st.codes.redeem(code) {
        tracing::info!("web: one-time login code redeemed");
        return ([session_cookie(&st)], Redirect::to("/")).into_response();
    }
    tracing::warn!("web: invalid or expired login code");
    pages::login_failed_msg("that code is invalid or expired").into_response()
}

async fn login_post(
    State(st): State<WebState>,
    headers: HeaderMap,
    body: String,
) -> Result<Response, StatusCode> {
    // Accept either a form post or raw JSON; pull the password field.
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let field = |name: &str| -> Option<String> {
        if is_json {
            let v: serde_json::Value = serde_json::from_str(&body).ok()?;
            v.get(name)?.as_str().map(str::to_owned)
        } else {
            form_field(&body, name)
        }
    };
    // One-time code from `!weblogin` takes precedence over the password.
    if let Some(code) = field("code").filter(|c| !c.trim().is_empty()) {
        if st.codes.redeem(&code) {
            return Ok(([session_cookie(&st)], Redirect::to("/")).into_response());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        return Ok(pages::login_failed_msg("that code is invalid or expired"));
    }
    let Some(given) = field("password") else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let ok: bool = ConstantTimeEq::ct_eq(given.as_bytes(), st.password.as_bytes()).into();
    if !ok {
        // Small delay makes brute force on a LAN box unpleasant.
        tokio::time::sleep(Duration::from_millis(500)).await;
        return Ok(pages::login_failed());
    }
    Ok(([session_cookie(&st)], Redirect::to("/")).into_response())
}

/// Minimal urlencoded form field lookup (no extra dependency).
pub(crate) fn form_field(body: &str, key: &str) -> Option<String> {
    body.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let Ok(b) = u8::from_str_radix(
                    std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"),
                    16,
                ) {
                    out.push(b);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn logout(State(st): State<WebState>) -> Response {
    let _ = st;
    (
        [(
            header::SET_COOKIE,
            "quarksession=; Path=/; HttpOnly; Max-Age=0",
        )],
        Redirect::to("/login"),
    )
        .into_response()
}

/// SSE stream: full snapshot JSON, pushed every second while it changes.
async fn events(State(st): State<WebState>) -> Response {
    use axum::response::sse::{Event, KeepAlive, Sse};

    let mut rx: watch::Receiver<Snapshot> = st.player.subscribe();
    let stream = async_stream::stream! {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last = String::new();
        let mut last_ver: Option<u64> = None;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                r = rx.changed() => if r.is_err() { break },
            }
            // The full document (queue included) rides only when
            // queue_version moves; everything in between is a small tick
            // doc — position alone used to re-serialize the whole queue
            // every second (#25).
            let text = {
                let s = rx.borrow_and_update();
                let mut payload = if last_ver != Some(s.queue_version) {
                    last_ver = Some(s.queue_version);
                    api::state_json(&s)
                } else {
                    api::tick_json(&s)
                };
                // Presence engine state lives in the supervisor, not the
                // snapshot: merge it so the UI's override label tracks
                // reality (both doc kinds — it can change between
                // structural moves).
                payload["override"] = serde_json::json!(match st.sup.override_state() {
                    None => "auto",
                    Some(true) => "connected",
                    Some(false) => "disconnected",
                });
                payload.to_string()
            };
            // Position alone does not mark the watch dirty, so compare here:
            if text != last {
                last = text.clone();
                yield Ok::<_, std::convert::Infallible>(
                    Event::default().event("state").data(text),
                );
            }
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_key_binds_the_password() {
        let k1 = session_key(b"secret", b"pw-one");
        let k2 = session_key(b"secret", b"pw-two");
        assert_ne!(k1, k2, "rotating the password must change the key (#26)");
        let v = make_cookie_value(&k1, Duration::from_secs(3600));
        assert!(valid_cookie(&k1, &v));
        assert!(
            !valid_cookie(&k2, &v),
            "a pw-one cookie must fail under pw-two"
        );
        let k3 = session_key(b"other-secret", b"pw-one");
        assert!(
            !valid_cookie(&k3, &v),
            "a different process secret must fail too"
        );
    }

    #[test]
    fn cookie_expiry_and_tamper() {
        let k = session_key(b"secret", b"pw");
        let expired = make_cookie_value_at(&k, now_epoch().saturating_sub(10));
        assert!(!valid_cookie(&k, &expired));
        let v = make_cookie_value(&k, Duration::from_secs(3600));
        let (exp, _) = v.split_once('.').unwrap();
        assert!(
            !valid_cookie(&k, &format!("{exp}.deadbeef")),
            "tampered signature must fail"
        );
        assert!(!valid_cookie(&k, "garbage"));
        assert!(!valid_cookie(&k, "123"));
        assert!(!valid_cookie(&k, "not-a-number.deadbeef"));
    }

    #[test]
    fn secure_flag_only_under_https() {
        let attrs = cookie_attrs("https://quark.lan:8443", Duration::from_secs(60));
        assert!(attrs.contains("; Secure"), "{attrs}");
        assert!(attrs.contains("Max-Age=60"));
        let plain = cookie_attrs("http://192.168.1.5:8080", Duration::from_secs(60));
        assert!(!plain.contains("Secure"), "{plain}");
        assert!(plain.contains("HttpOnly"));
        assert!(plain.contains("SameSite=Lax"));
    }

    #[test]
    fn session_ttl_is_one_week() {
        assert_eq!(SESSION_TTL, Duration::from_secs(7 * 24 * 3600));
    }
}
