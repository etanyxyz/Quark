//! Pitch/rate check for the bot's audio pipeline, end to end:
//! synth WAV tone -> symphonia decode -> resample -> 20 ms Opus pacer ->
//! TeamSpeak -> (probe client measures the tone).
//!
//!   cargo run --release --example pitchtest -- 127.0.0.1:9987 --channel GateQ7 \
//!        --seconds 10 --rate 44100 --freq 440
//!
//! Pair with `probe --freq 440`: the measured tone must be the emitted tone for
//! every source rate (48000/44100/96000). Any deviation = resample ratio bug.

mod tscommon;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use futures::prelude::*;
use tsproto_packets::packets::{AudioData, CodecType, OutAudio};

use quark::audio::encoder::{App, OpusEncoder};
use quark::audio::pacer::{self, PacerControls};
use quark::audio::ring::PcmRing;
use quark::audio::source::{self, EncodedFile};

use tscommon::{Args, load_or_create_identity, wait_init};

struct Opts {
    rate: u32,
    freq: f64,
    bitrate: u32,
    start: f64,
    music: bool,
}

/// 16-bit mono PCM WAV containing a sine at `freq` sampled at `rate`.
fn tone_wav(rate: u32, secs: f64, freq: f64) -> Vec<u8> {
    let frames = (rate as f64 * secs) as usize;
    let data_len = frames * 2;
    let mut v = Vec::with_capacity(44 + data_len);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes()); // PCM
    v.extend_from_slice(&1u16.to_le_bytes()); // mono
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * 2).to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(data_len as u32).to_le_bytes());
    for i in 0..frames {
        let s = (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin();
        v.extend_from_slice(&((s * 0.6 * i16::MAX as f64) as i16).to_le_bytes());
    }
    v
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("warn,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn")
        .init();
    let args = Args::parse("PitchBot")?;
    let o = Opts {
        rate: args.rate,
        freq: args.freq as f64,
        bitrate: args.bitrate,
        start: args.start,
        music: args.say.iter().any(|v| v == "music") || args.query.as_deref() == Some("music"),
    };
    println!(
        "pitchtest: {} Hz tone, source rate {} Hz, {} kbps",
        o.freq,
        o.rate,
        o.bitrate / 1000
    );
    println!("codec: {}", if o.music { "music(5)" } else { "voice(4)" });

    let wav = tone_wav(o.rate, args.seconds as f64 + 3.0 + o.start, o.freq);
    let file = EncodedFile {
        data: wav.into(),
        ext: Some("wav".into()),
        transcoded: false,
    };

    let id = load_or_create_identity(&args.identity)?;
    let mut con = tscommon::connect(&args, id)?;
    wait_init(&mut con).await?;

    let ring = Arc::new(PcmRing::standard());
    let controls = PacerControls::new(100);
    let dec_stop = Arc::new(AtomicBool::new(false));
    let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let enc = OpusEncoder::new(App::Audio, o.bitrate)?;
    // whisper=true keeps the requested test bitrate unclamped (the pacer only
    // reads the bitrate; the whisper flag itself is unused by this example).
    let settings = quark::audio::settings::AudioSettings::new(true, o.bitrate / 1000);
    let pacer_h = pacer::spawn(
        Arc::clone(&ring),
        controls.clone(),
        enc,
        settings,
        move |pkt| ptx.send(pkt.to_vec()).is_ok(),
    );
    let rc = Arc::clone(&ring);
    let dstop = Arc::clone(&dec_stop);
    let decoder_h =
        std::thread::spawn(
            move || match source::decode_to_ring(&file, o.start, &rc, &dstop) {
                Ok(s) => {
                    println!("decoded {} frames", s.frames);
                    s.frames
                }
                Err(e) => {
                    println!("DECODE FAIL: {e}");
                    0
                }
            },
        );

    let started = std::time::Instant::now();
    let deadline = Duration::from_secs(args.seconds);
    let mut sent = 0u64;
    loop {
        let events = con
            .events()
            .try_for_each(|_e| future::ready(Ok::<(), tsclientlib::Error>(())));
        tokio::select! {
            p = prx.recv() => match p {
                Some(bytes) => {
                    let pkt = OutAudio::new(&AudioData::C2S {
                        id: 0,
                        codec: if o.music {
                            CodecType::OpusMusic
                        } else {
                            CodecType::OpusVoice
                        },
                        data: &bytes,
                    });
                    con.send_audio(pkt)?;
                    sent += 1;
                }
                None => break,
            },
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(started + deadline)) => break,
            r = events => { tracing::warn!("event stream closed: {r:?}"); break }
        }
    }
    controls.stop();
    dec_stop.store(true, Ordering::Relaxed);
    let stats = pacer_h.join().expect("pacer");
    let frames = decoder_h.join().unwrap_or(0);
    println!(
        "PITCHTEST DONE rate={} sent={sent} decoded_frames={frames} underruns={}",
        o.rate, stats.underrun_frames
    );
    let _ = con.disconnect(tsclientlib::DisconnectOptions::new());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    Ok(())
}
