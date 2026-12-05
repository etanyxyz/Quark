//! Headless tone sender: joins the test server and transmits an Opus-encoded
//! sine wave with absolute-time pacing (the same tick model the bot's sender
//! will use). Usage:
//!
//! cargo run --release --example tone -- 127.0.0.1:9987 --channel Music --seconds 10 --freq 440

mod tscommon;

use std::time::{Duration, Instant};

use anyhow::Result;
use audiopus::{Application, Channels, SampleRate};
use futures::prelude::*;
use tsproto_packets::packets::{AudioData, CodecType, OutAudio};

use tscommon::{Args, StreamExt, load_or_create_identity, wait_init};

const FRAME_MS: u64 = 20;
const SAMPLE_RATE: usize = 48_000;
const FRAME_SAMPLES: usize = SAMPLE_RATE / 1000 * 20; // 960 per channel
const CHANNELS: usize = 2;
const MAX_OPUS: usize = 1275;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("info,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn")
        .init();
    let args = Args::parse("ToneBot")?;
    let id = load_or_create_identity(&args.identity)?;
    let mut con = tscommon::connect(&args, id)?;
    wait_init(&mut con).await?;

    let mut encoder = audiopus::coder::Encoder::new(
        SampleRate::Hz48000,
        Channels::Stereo,
        Application::Audio,
    )
    .expect("opus encoder");

    let total_frames = (args.seconds * 1000 / FRAME_MS) as usize;

    // Producer task: generate + encode on an absolute-time schedule and push
    // packets into a channel (mirrors the bot's sender/pacer design).
    let (tx, mut rx) = tokio::sync::mpsc::channel::<tsproto_packets::packets::OutPacket>(8);
    let (freq, seconds) = (args.freq, args.seconds);
    tokio::spawn(async move {
        let mut enc = audiopus::coder::Encoder::new(
            SampleRate::Hz48000,
            Channels::Stereo,
            Application::Audio,
        )
        .expect("opus encoder");
        let mut pcm = [0f32; FRAME_SAMPLES * CHANNELS];
        let mut out = [0u8; MAX_OPUS * 2 + 8];
        let start = Instant::now();
        let mut sample_pos = 0usize;
        for frame in 0..(seconds * 1000 / FRAME_MS) as usize {
            let due = start + Duration::from_millis(FRAME_MS * frame as u64);
            let now = Instant::now();
            if due > now {
                tokio::time::sleep(due - now).await;
            }
            for (i, s) in pcm.iter_mut().enumerate() {
                let t = (sample_pos + i / CHANNELS) as f32 / SAMPLE_RATE as f32;
                let fade = (t * 100.0).min(1.0);
                *s = fade * 0.3 * (2.0 * std::f32::consts::PI * freq * t).sin();
            }
            sample_pos += FRAME_SAMPLES;
            match enc.encode_float(&pcm, &mut out) {
                Ok(n) => {
                    let packet = OutAudio::new(&AudioData::C2S {
                        id: 0,
                        codec: CodecType::OpusVoice,
                        data: &out[..n],
                    });
                    if tx.send(packet.into()).await.is_err() {
                        break;
                    }
                }
                Err(e) => tracing::error!("encode: {e}"),
            }
        }
        // End-of-audio marker.
        let last = OutAudio::new(&AudioData::C2S {
            id: 0,
            codec: CodecType::OpusVoice,
            data: &[],
        });
        let _ = tx.send(last.into()).await;
    });

    // Consumer loop: drain events, forward packets (pattern from the audio
    // example: select! owns the &mut borrow only inside its arms).
    let mut sent = 0usize;
    let start = Instant::now();
    loop {
        let events = con.events().try_for_each(|_e| future::ready(Ok(())));
        tokio::select! {
            p = rx.recv() => {
                match p {
                    Some(packet) => {
                        con.send_audio(packet)?;
                        sent += 1;
                        if sent > total_frames {
                            break;
                        }
                    }
                    None => break,
                }
            }
            _ = events => {
                tracing::warn!("event stream closed");
                break;
            }
        }
    }

    println!(
        "TONE DONE sent={sent} frames over {:.1?}",
        start.elapsed()
    );
    con.disconnect(tsclientlib::DisconnectOptions::new())?;
    let _ = con.events().next().await; // let the disconnect flush
    Ok(())
}
