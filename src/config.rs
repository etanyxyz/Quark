//! Configuration loaded from the environment / `.env` file.
//!
//! Names follow PLAN.md section 7 (Phase 0 "Config keys").
//! Secret values are never logged; use [`Config::describe`] for startup output.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

/// Presence handling mode (PLAN.md Phase 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PresenceMode {
    /// Poll WebQuery `clientlist`; connect/disconnect with the server's human count.
    Query,
    /// Always stay connected; only pause/resume based on channel occupancy.
    Connected,
}

#[derive(Debug, Clone)]
pub struct Config {
    // Jellyfin
    pub jellyfin_url: String,
    pub jellyfin_api_key: Option<String>,
    pub jellyfin_username: Option<String>,
    pub jellyfin_password: Option<String>,
    pub jellyfin_user_id: Option<String>,

    // TeamSpeak
    pub ts_host: String,
    pub ts_port: u16,
    pub ts_server_password: Option<String>,
    /// Home channel, by numeric id or by name.
    pub ts_channel: ChannelTarget,
    pub ts_channel_password: Option<String>,
    pub ts_nickname: String,
    pub ts_identity_path: PathBuf,
    pub ts_query_url: Option<String>,
    pub ts_query_api_key: Option<String>,

    // Web GUI
    pub web_bind: String,
    pub web_password: String,
    /// Phase 8 persistence file (queue/position/volume/modes).
    pub state_path: std::path::PathBuf,
    /// Public base URL of the web UI (deprecated: see `public_web_url`).
    pub web_public_url: Option<String>,

    // Behaviour
    pub idle_grace_secs: u64,
    pub resume_on_return: bool,
    pub default_volume: u8,
    pub max_track_mb: u64,
    /// Tracks above this skip the static download and are transcoded instead
    /// (0/unset = always prefer static; set lower when the server transcodes
    /// faster than it streams big originals).
    pub max_static_mb: u64,
    /// Opus encoder bitrate for the outgoing voice stream.
    pub audio_bitrate_bps: u32,
    /// Stereo music codec (TS "Opus Music") instead of mono Opus Voice.
    pub music_codec: bool,
    /// Send as channel whispers: bypasses TS6's 500-byte normal-voice cap
    /// and unlocks bitrates up to 510 kbps on stock servers.
    pub audio_whisper: bool,
    pub presence_mode: PresenceMode,

    // Paths
    pub data_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelTarget {
    Id(i64),
    Name(String),
}

impl Config {
    /// Load from the process environment (a `.env` file should already be
    /// applied via [`dotenvy::dotenv`] by the caller).
    pub fn from_env() -> Result<Self> {
        let jellyfin_url = required("JELLYFIN_URL")?.trim_end_matches('/').to_string();

        let jellyfin_api_key = optional("JELLYFIN_API_KEY");
        let jellyfin_username = optional("JELLYFIN_USERNAME");
        let jellyfin_password = optional("JELLYFIN_PASSWORD");
        if jellyfin_api_key.is_none() && jellyfin_username.is_none() {
            anyhow::bail!(
                "either JELLYFIN_API_KEY or JELLYFIN_USERNAME + JELLYFIN_PASSWORD must be set"
            );
        }

        let ts_host = optional("TS_HOST").unwrap_or_else(|| "127.0.0.1".into());
        let ts_port = parse_or("TS_PORT", 9987)?;
        let ts_channel = match optional("TS_CHANNEL") {
            Some(ref v) if !v.is_empty() => channel_target_of(v)?,
            _ => ChannelTarget::Name("Music".into()),
        };
        let ts_nickname = optional("TS_NICKNAME").unwrap_or_else(|| "Quark".into());
        let data_dir = PathBuf::from(optional("DATA_DIR").unwrap_or_else(|| "data".into()));
        // Identity and state live under DATA_DIR unless explicitly
        // overridden: they used to hardcode "data/" regardless of DATA_DIR,
        // so inside the container (WORKDIR /data) state landed in
        // /data/data/… while the README promised ./data (#17).
        let ts_identity_path = match optional("TS_IDENTITY_PATH") {
            Some(p) => PathBuf::from(p),
            None => data_dir.join("identity.json"),
        };
        let ts_query_url = optional("TS_QUERY_URL").filter(|s| !s.is_empty());
        let ts_query_api_key = optional("TS_QUERY_API_KEY").filter(|s| !s.is_empty());

        let web_bind = optional("WEB_BIND").unwrap_or_else(|| "0.0.0.0:8080".into());
        let web_password = required("WEB_PASSWORD").context("WEB_PASSWORD is required")?;
        let state_path = match optional("STATE_PATH") {
            Some(p) => PathBuf::from(p),
            None => data_dir.join("state.json"),
        };
        let web_public_url = optional("WEB_PUBLIC_URL");

        let idle_grace_secs = parse_or("IDLE_GRACE_SECS", 60)?;
        let resume_on_return = parse_bool_or("RESUME_ON_RETURN", true)?;
        let default_volume = {
            let v = parse_or::<u32>("DEFAULT_VOLUME", 30)?;
            v.clamp(0, 100) as u8
        };
        let max_track_mb = parse_or("MAX_TRACK_MB", 200)?;
        // Effectively off by default: static download only loses to transcode
        // on servers with slow disk but fast ffmpeg; operators opt in via env.
        let max_static_mb = parse_or("MAX_STATIC_MB", 2048)?;
        let audio_bitrate_bps: u32 = {
            let kbps: u32 = parse_or("AUDIO_BITRATE_KBPS", 128)?;
            kbps.clamp(6, 510) * 1000
        };
        // Stereo "Opus Music" (codec 5) is the better default for a music bot
        // and works on the TS6 beta at <=128 kbps (verified end-to-end).
        // `AUDIO_CODEC=voice` falls back to mono Opus Voice.
        let music_codec = optional("AUDIO_CODEC")
            .map(|v| !v.eq_ignore_ascii_case("voice"))
            .unwrap_or(true);
        // Whisper mode (research/REPORT.md): TS6 allows 9000-byte whisper
        // packets vs 500 for normal voice — the route to >128 kbps on stock
        // servers. Off by default; also switchable live in the web UI.
        let audio_whisper = parse_bool_or("AUDIO_WHISPER", false)?;
        let presence_mode = match optional("PRESENCE_MODE").as_deref() {
            Some("connected") => PresenceMode::Connected,
            _ => PresenceMode::Query,
        };
        // Query mode lives or dies by WebQuery (presence polling, !summon,
        // now-playing description): fail fast here with a clear message
        // instead of panicking deep in the assembly (#8).
        if presence_mode == PresenceMode::Query
            && (ts_query_url.is_none() || ts_query_api_key.is_none())
        {
            anyhow::bail!(
                "PRESENCE_MODE=query requires TS_QUERY_URL and TS_QUERY_API_KEY \
                 (TeamSpeak WebQuery endpoint + API key)"
            );
        }

        Ok(Self {
            jellyfin_url,
            jellyfin_api_key,
            jellyfin_username,
            jellyfin_password,
            jellyfin_user_id: optional("JELLYFIN_USER_ID").filter(|s| !s.is_empty()),
            ts_host,
            ts_port,
            ts_server_password: optional("TS_SERVER_PASSWORD").filter(|s| !s.is_empty()),
            ts_channel,
            ts_channel_password: optional("TS_CHANNEL_PASSWORD").filter(|s| !s.is_empty()),
            ts_nickname,
            ts_identity_path,
            ts_query_url,
            ts_query_api_key,
            web_bind,
            web_password,
            state_path,
            web_public_url,
            idle_grace_secs,
            resume_on_return,
            default_volume,
            max_track_mb,
            max_static_mb,
            audio_bitrate_bps,
            music_codec,
            audio_whisper,
            presence_mode,
            data_dir,
        })
    }

    /// Base URL users should open: `WEB_PUBLIC_URL` when set, else derived
    /// from `WEB_BIND` using this machine's primary IPv4 address.
    pub fn public_web_url(&self) -> String {
        if let Some(u) = self
            .web_public_url
            .as_deref()
            .filter(|u| !u.trim().is_empty())
        {
            return u.trim_end_matches('/').to_string();
        }
        let (host, port) = match self.web_bind.rsplit_once(':') {
            Some((h, p)) => (h.trim_matches(['[', ']']), p),
            None => (self.web_bind.as_str(), "8080"),
        };
        let host = if host.is_empty() || host == "0.0.0.0" || host == "::" {
            local_ipv4()
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "127.0.0.1".into())
        } else {
            host.to_string()
        };
        format!("http://{host}:{port}")
    }

    /// Log-safe one-line summary (secrets masked, only presence/length shown).
    pub fn describe(&self) -> String {
        let chan = match &self.ts_channel {
            ChannelTarget::Id(i) => format!("channel#{i}"),
            ChannelTarget::Name(n) => format!("channel \"{n}\""),
        };
        format!(
            "jellyfin={} auth={} | ts={}:{} {chan} nick=\"{}\" query={} | web={} | \
             grace={}s resume={} vol={} cap={}MB presence={:?} audio={}kbps/{} whisper={}",
            self.jellyfin_url,
            auth_kind(
                self.jellyfin_api_key.as_deref(),
                self.jellyfin_username.as_deref()
            ),
            self.ts_host,
            self.ts_port,
            self.ts_nickname,
            yes_no(self.ts_query_url.is_some()),
            self.web_bind,
            self.idle_grace_secs,
            self.resume_on_return,
            self.default_volume,
            self.max_track_mb,
            self.presence_mode,
            self.audio_bitrate_bps / 1000,
            if self.music_codec { "music" } else { "voice" },
            yes_no(self.audio_whisper),
        )
    }
}

/// Primary outbound IPv4 (no packets are sent; the kernel picks the route).
pub fn local_ipv4() -> Option<std::net::IpAddr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:9").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    (!ip.is_loopback()).then_some(ip)
}

fn auth_kind(key: Option<&str>, user: Option<&str>) -> &'static str {
    match (key, user) {
        (Some(_), _) => "api-key",
        (None, Some(_)) => "user/pass",
        (None, None) => "none",
    }
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn required(key: &str) -> Result<String> {
    let v = std::env::var(key).with_context(|| format!("required config {key} is not set"))?;
    if v.trim().is_empty() {
        anyhow::bail!("required config {key} is empty");
    }
    Ok(v)
}

/// `TS_CHANNEL`: numeric (non-negative) → id, anything else → name. A
/// negative id would wrap to a huge u64 in the join request and fail
/// obscurely, so it is rejected here (#16).
fn channel_target_of(v: &str) -> Result<ChannelTarget> {
    match v.parse::<i64>() {
        Ok(id) if id >= 0 => Ok(ChannelTarget::Id(id)),
        Ok(_) => anyhow::bail!("TS_CHANNEL={v:?}: channel ids must not be negative"),
        Err(_) => Ok(ChannelTarget::Name(v.to_owned())),
    }
}

fn optional(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn parse_or<T: std::str::FromStr>(key: &str, default: T) -> Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match optional(key) {
        Some(v) => v
            .trim()
            .parse::<T>()
            .with_context(|| format!("config {key}={v:?} is not a valid number")),
        None => Ok(default),
    }
}

fn parse_bool_or(key: &str, default: bool) -> Result<bool> {
    parse_bool(optional(key).as_deref(), key, default)
}

fn parse_bool(raw: Option<&str>, key: &str, default: bool) -> Result<bool> {
    match raw {
        Some(v) => match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            other => anyhow::bail!("config {key}={other:?} is not a boolean"),
        },
        None => Ok(default),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bool_parsing_variants() {
        assert!(!parse_bool(Some("no"), "X", true).unwrap());
        assert!(!parse_bool(Some("0"), "X", true).unwrap());
        assert!(parse_bool(Some("YES"), "X", false).unwrap());
        assert!(parse_bool(Some("true"), "X", false).unwrap());
        assert!(parse_bool(None, "X", true).unwrap());
        assert!(!parse_bool(None, "X", false).unwrap());
        assert!(parse_bool(Some("maybe"), "X", true).is_err());
    }

    #[test]
    fn channel_target_parses_id_and_name() {
        assert_eq!(
            "123".parse::<i64>().map(ChannelTarget::Id).unwrap(),
            ChannelTarget::Id(123)
        );
        assert!("Music".parse::<i64>().is_err());
    }

    #[test]
    fn channel_target_rejects_negative_ids() {
        assert_eq!(channel_target_of("42").unwrap(), ChannelTarget::Id(42));
        assert_eq!(
            channel_target_of("Music").unwrap(),
            ChannelTarget::Name("Music".into())
        );
        assert!(
            channel_target_of("-1").is_err(),
            "negative id must fail fast"
        );
    }

    #[test]
    fn identity_and_state_default_under_data_dir() {
        // from_env reads the process environment; no other test in this
        // binary reads env, so setting it here is safe (2024 edition:
        // set_var is `unsafe` because env is process-global).
        unsafe {
            std::env::set_var("JELLYFIN_URL", "http://jf.test");
            std::env::set_var("JELLYFIN_API_KEY", "test-key");
            std::env::set_var("WEB_PASSWORD", "test-password");
            std::env::set_var("TS_QUERY_URL", "http://wq.test");
            std::env::set_var("TS_QUERY_API_KEY", "test-query-key");
            std::env::set_var("DATA_DIR", "/srv/quark-test-data");
            std::env::remove_var("TS_IDENTITY_PATH");
            std::env::remove_var("STATE_PATH");
        }
        let c = Config::from_env().unwrap();
        assert_eq!(c.data_dir, PathBuf::from("/srv/quark-test-data"));
        assert_eq!(
            c.ts_identity_path,
            PathBuf::from("/srv/quark-test-data/identity.json")
        );
        assert_eq!(
            c.state_path,
            PathBuf::from("/srv/quark-test-data/state.json")
        );
    }
}
