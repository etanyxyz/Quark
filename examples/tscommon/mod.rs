//! Shared helpers for the headless TS test clients (tone sender, probe).
//! Not part of the bot binary — only compiled for `cargo run --example ...`.
//!
//! It is a toolkit: different examples use different subsets, and each
//! example compiles this module on its own, so items unused by one example
//! are used by another. dead_code fires per compilation unit — hence the
//! module-wide allow (the `examples/README.md` maps example → gate usage).
#![allow(dead_code)]

use std::path::Path;

use anyhow::{Context, Result};
use tsclientlib::{Connection, Identity};

/// Minimal arg parsing: `example <address> [--opt value]...`
#[derive(Clone)]
pub struct Args {
    pub address: String,
    pub channel: String,
    pub nick: String,
    pub identity: String,
    pub seconds: u64,
    pub freq: f32,
    /// Skip the tone-frequency assertion (for music, not test tones).
    pub no_tone: bool,
    /// Tolerate this many inter-packet gaps over the continuity threshold
    /// (scripted pauses / prefetch stalls in the player gate).
    pub max_big_gaps: usize,
    /// Free-text track search (play example).
    pub query: Option<String>,
    /// Join as a mic-muted client (server delivers no voice to it).
    pub mute: bool,
    /// Scripted chat steps (repeatable `--say`), executed by examples/chatter.
    pub say: Vec<String>,
    /// Wait until this nickname is present before running the script.
    pub wait_bot: Option<String>,
    /// Synthetic-source sample rate (pitchtest).
    pub rate: u32,
    /// Encoder bitrate for synthetic senders (pitchtest).
    pub bitrate: u32,
    /// Seek offset before playback (pitchtest).
    pub start: f64,
    /// CBR instead of VBR (bitratesweep).
    pub vbr: bool,
    /// "music" (OpusMusic, default) or "voice" (OpusVoice) (bitratesweep).
    pub codec: String,
    /// Send as channel-whisper to this channel id (bitratesweep).
    pub whisper: Option<u64>,
    /// Server password (falls back to TS_SERVER_PASSWORD env).
    pub password: Option<String>,
}

impl Args {
    pub fn parse(default_nick: &str) -> Result<Self> {
        let mut argv = std::env::args().skip(1);
        let address = argv
            .next()
            .context("usage: <address:port> [--channel Music] [--seconds 10] [--identity data/x.json] [--nick N] [--freq 440] [--no-tone] [--query term]")?;
        let mut out = Self {
            address,
            channel: "Music".into(),
            nick: default_nick.into(),
            identity: "data/spike-identity.json".into(),
            seconds: 10,
            freq: 440.0,
            no_tone: false,
            max_big_gaps: 0,
            query: None,
            mute: false,
            say: Vec::new(),
            wait_bot: None,
            rate: 48_000,
            bitrate: 128_000,
            start: 0.0,
            vbr: true,
            codec: "music".into(),
            whisper: None,
            password: None,
        };
        while let Some(k) = argv.next() {
            let mut v = || {
                argv.next()
                    .with_context(|| format!("missing value for {k}"))
            };
            match k.as_str() {
                "--channel" => out.channel = v()?,
                "--nick" => out.nick = v()?,
                "--identity" => out.identity = v()?,
                "--seconds" => out.seconds = v()?.parse()?,
                "--freq" => out.freq = v()?.parse()?,
                "--query" => out.query = Some(v()?),
                "--no-tone" => out.no_tone = true,
                "--max-big-gaps" => out.max_big_gaps = v()?.parse()?,
                "--mute" => out.mute = true,
                "--say" => out.say.push(v()?),
                "--wait-bot" => out.wait_bot = Some(v()?),
                "--rate" => out.rate = v()?.parse()?,
                "--bitrate" => out.bitrate = v()?.parse()?,
                "--start" => out.start = v()?.parse()?,
                "--vbr" => out.vbr = true,
                "--cbr" => out.vbr = false,
                "--codec" => out.codec = v()?,
                "--whisper" => out.whisper = Some(v()?.parse()?),
                "--password" => out.password = Some(v()?),
                other => anyhow::bail!("unknown option {other}"),
            }
        }
        Ok(out)
    }
}

/// Load a persisted identity or create + persist a new one.
pub fn load_or_create_identity(path: &str) -> Result<Identity> {
    let p = Path::new(path);
    if p.exists() {
        let data = std::fs::read_to_string(p)?;
        let id: Identity =
            serde_json::from_str(&data).with_context(|| format!("bad identity file {path}"))?;
        tracing::info!("identity loaded from {path}");
        Ok(id)
    } else {
        let id = Identity::create();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(p, serde_json::to_string_pretty(&id)?)
            .with_context(|| format!("cannot write identity file {path}"))?;
        tracing::info!("new identity created and saved to {path}");
        Ok(id)
    }
}

/// Connect (incl. join request) synchronously; call [`wait_init`] afterwards.
pub fn connect(args: &Args, id: Identity) -> Result<Connection> {
    let mut b = Connection::build(args.address.as_str())
        .name(args.nick.clone())
        .identity(id)
        .channel(args.channel.clone())
        .input_muted(args.mute);
    let pw = args
        .password
        .clone()
        .or_else(|| std::env::var("TS_SERVER_PASSWORD").ok());
    if let Some(p) = pw {
        b = b.password(p);
    }
    Ok(b.connect()?)
}

/// Like [`connect`] but re-reads the identity from `id_path` and retries a few
/// times when the server reports `ClientTooManyClonesConnected` (a previous run
/// whose connection has not timed out on the server yet).
pub async fn connect_retry(args: &Args, id_path: &str, tries: u32) -> Result<Connection> {
    let mut last: Option<anyhow::Error> = None;
    for _ in 0..tries {
        let id = load_or_create_identity(id_path)?;
        match connect(args, id) {
            Ok(con) => return Ok(con),
            Err(e) => {
                if e.to_string().contains("TooManyClones") {
                    tracing::warn!("previous connection still lingering, retrying in 3s");
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    last = Some(e);
                } else {
                    return Err(e);
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("connect failed after clone retries")))
}

/// Wait until the initial state (first BookEvents after login) has arrived.
pub async fn wait_init(con: &mut Connection) -> Result<()> {
    con.events()
        .next()
        .await
        .context("connection stream closed before init")?
        .context("connect failed")?;
    let state = con.get_state()?;
    tracing::info!(
        "connected to \"{}\" ({} channels known)",
        state.server.name,
        state.channels.len()
    );
    Ok(())
}

/// Re-export for terse examples.
pub use futures::StreamExt;
