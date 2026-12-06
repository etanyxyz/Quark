//! Bitrate sweep probe (codec-limit investigation): sends Opus frames at an
//! exact target bitrate (pass --cbr so every frame is bitrate/50 bytes) from
//! one client and counts what a second client in the same channel actually
//! receives. Reports loss and frame-size statistics so a server-side
//! packet-size threshold can be pinpointed.
//!
//! cargo run --release --example bitratesweep -- 127.0.0.1:9987 \
//!     --bitrate 192000 --seconds 10 --cbr [--codec voice]

mod tscommon;

use std::time::{Duration, Instant};

use anyhow::Result;
use audiopus::{Application, Bitrate, Channels, SampleRate};
use futures::prelude::*;
use tsclientlib::StreamItem;
use tsproto_packets::packets::{AudioData, CodecType, OutAudio};

use tscommon::{Args, StreamExt, wait_init};

const FRAME_MS: u64 = 20;
const SAMPLE_RATE: usize = 48_000;
const FRAME_SAMPLES: usize = 960; // per channel, 20 ms
const CHANNELS: usize = 2;
const MAX_OPUS: usize = 1275;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("info,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn")
        .init();
    let args = Args::parse("SweepSend")?;
    let codec = if args.codec == "voice" {
        CodecType::OpusVoice
    } else {
        CodecType::OpusMusic
    };
    let vbr = args.vbr;

    let mut recv_args = args.clone();
    recv_args.nick = "SweepRecv".into();
    let mut con_send =
        tscommon::connect_retry(&args, "data/sweep-send-identity.json", 5).await?;
    let mut con_recv =
        tscommon::connect_retry(&recv_args, "data/sweep-recv-identity.json", 5).await?;
    wait_init(&mut con_send).await?;
    wait_init(&mut con_recv).await?;
    // Let the server settle both clients in the channel before sending.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let (tx, mut rx) = tokio::sync::mpsc::channel::<tsproto_packets::packets::OutPacket>(8);

    let freq = args.freq;
    let seconds = args.seconds;
    let bitrate = args.bitrate;
    let whisper = args.whisper;
    tokio::spawn(async move {
        let mut enc = audiopus::coder::Encoder::new(
            SampleRate::Hz48000,
            Channels::Stereo,
            Application::Audio,
        )
        .expect("opus encoder");
        enc.set_bitrate(Bitrate::BitsPerSecond(bitrate as i32))
            .expect("set bitrate");
        enc.set_vbr(vbr).expect("set vbr");
        // Complex content (tone cluster + noise) so VBR frames are large too.
        let mut pcm = [0f32; FRAME_SAMPLES * CHANNELS];
        let mut out = [0u8; MAX_OPUS * 2 + 8];
        let mut rng: u32 = 0x1234_5678;
        let start = Instant::now();
        let mut sample_pos = 0usize;
        let mut sizes: Vec<usize> = Vec::new();
        for frame in 0..(seconds * 1000 / FRAME_MS) as usize {
            let due = start + Duration::from_millis(FRAME_MS * frame as u64);
            let now = Instant::now();
            if due > now {
                tokio::time::sleep(due - now).await;
            }
            for (i, s) in pcm.iter_mut().enumerate() {
                let t = (sample_pos + i / CHANNELS) as f32 / SAMPLE_RATE as f32;
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let noise = (rng >> 9) as f32 / (1u32 << 23) as f32 - 1.0;
                let tone = (2.0 * std::f32::consts::PI * freq * t).sin()
                    + 0.7 * (2.0 * std::f32::consts::PI * (freq * 1.5) * t).sin()
                    + 0.5 * (2.0 * std::f32::consts::PI * (freq * 2.63) * t).sin();
                *s = 0.22 * tone + 0.12 * noise;
            }
            sample_pos += FRAME_SAMPLES;
            match enc.encode_float(&pcm, &mut out) {
                Ok(n) => {
                    sizes.push(n);
                    let packet = if let Some(cid) = whisper {
                        OutAudio::new(&AudioData::C2SWhisper {
                            id: 0,
                            codec,
                            channels: vec![cid],
                            clients: vec![],
                            data: &out[..n],
                        })
                    } else {
                        OutAudio::new(&AudioData::C2S {
                            id: 0,
                            codec,
                            data: &out[..n],
                        })
                    };
                    if tx.send(packet.into()).await.is_err() {
                        break;
                    }
                }
                Err(e) => tracing::error!("encode: {e}"),
            }
        }
        let min = sizes.iter().min().copied().unwrap_or(0);
        let max = sizes.iter().max().copied().unwrap_or(0);
        let avg = sizes.iter().sum::<usize>() as f64 / sizes.len().max(1) as f64;
        println!(
            "SEND frames={} bitrate={} vbr={} codec={:?} size min={} avg={:.1} max={}",
            sizes.len(),
            bitrate,
            vbr,
            codec,
            min,
            avg,
            max
        );
        // tx drops here -> rx.recv() returns None -> drain phase begins.
    });

    let mut sent = 0usize;
    let mut recv_sizes: Vec<usize> = Vec::new();
    let mut recv_times: Vec<Instant> = Vec::new();
    let mut drain_deadline: Option<Instant> = None;
    let mut recv_events = con_recv.events();
    let mut decoder = audiopus::coder::Decoder::new(SampleRate::Hz48000, Channels::Stereo)
        .expect("opus decoder");
    let mut pcm = [0f32; FRAME_SAMPLES * CHANNELS];
    let mut decode_errs = 0usize;
    let mut peak = 0f32;

    loop {
        if let Some(dl) = drain_deadline {
            if Instant::now() >= dl {
                break;
            }
        }
        let timeout = drain_deadline
            .map(|dl| dl.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(3600));
        // Per-iteration temporary (tone.rs pattern): select! drops the losing
        // futures before running the winning arm, releasing the &mut borrow
        // of con_send so send_audio can take it.
        let send_drain = con_send.events().try_for_each(|_e| future::ready(Ok(())));
        tokio::select! {
            p = rx.recv() => {
                match p {
                    Some(packet) => {
                        con_send.send_audio(packet)?;
                        sent += 1;
                    }
                    None => {
                        if drain_deadline.is_none() {
                            drain_deadline = Some(Instant::now() + Duration::from_millis(1500));
                        }
                    }
                }
            }
            _ = send_drain => {
                tracing::warn!("sender stream closed");
            }
            e = tokio::time::timeout(timeout, recv_events.next()) => {
                match e {
                    Err(_) => { if drain_deadline.is_some() { break; } }
                    Ok(None) => { tracing::warn!("receiver stream closed"); break; }
                    Ok(Some(Ok(StreamItem::Audio(packet)))) => {
                        let data = match packet.data().data() {
                            AudioData::S2C { data, .. } | AudioData::S2CWhisper { data, .. } => *data,
                            _ => continue,
                        };
                        if data.is_empty() { continue; }
                        recv_sizes.push(data.len());
                        recv_times.push(Instant::now());
                        use std::convert::TryFrom;
                        match audiopus::packet::Packet::try_from(data) {
                            Ok(pkt) => {
                                let outs = audiopus::MutSignals::try_from(&mut pcm[..])
                                    .expect("decode buffer");
                                match decoder.decode_float(Some(pkt), outs, false) {
                                    Ok(n) => {
                                        for &x in &pcm[..n * CHANNELS] {
                                            peak = peak.max(x.abs());
                                        }
                                    }
                                    Err(_) => decode_errs += 1,
                                }
                            }
                            Err(_) => decode_errs += 1,
                        }
                    }
                    Ok(Some(Ok(_))) => {}
                    Ok(Some(Err(e))) => { tracing::warn!("recv stream error: {e}"); }
                }
            }
        }
    }

    drop(recv_events);
    let _ = con_send.disconnect(tsclientlib::DisconnectOptions::new());
    let _ = tokio::time::timeout(Duration::from_secs(2), con_send.events().next()).await;
    let _ = con_recv.disconnect(tsclientlib::DisconnectOptions::new());
    let _ = tokio::time::timeout(Duration::from_secs(2), con_recv.events().next()).await;

    // --- analysis ---
    let lost = sent.saturating_sub(recv_sizes.len());
    let loss_pct = lost as f64 * 100.0 / sent.max(1) as f64;
    let rmin = recv_sizes.iter().min().copied().unwrap_or(0);
    let rmax = recv_sizes.iter().max().copied().unwrap_or(0);
    let ravg = recv_sizes.iter().sum::<usize>() as f64 / recv_sizes.len().max(1) as f64;
    let mut max_gap_ms = 0f64;
    let mut big_gaps = 0usize;
    for w in recv_times.windows(2) {
        let g = w[1].duration_since(w[0]).as_secs_f64() * 1000.0;
        max_gap_ms = max_gap_ms.max(g);
        if g > 45.0 {
            big_gaps += 1;
        }
    }
    println!(
        "RECV packets={} lost={} ({loss_pct:.2}%) size min={} avg={:.1} max={} gap_max={max_gap_ms:.1}ms big_gaps={big_gaps} decode_errs={decode_errs} peak={peak:.4}",
        recv_sizes.len(),
        lost,
        rmin,
        ravg,
        rmax
    );
    if lost == 0 && recv_sizes.len() >= sent * 99 / 100 && decode_errs == 0 && peak > 0.01 {
        println!("SWEEP PASS bitrate={}", args.bitrate);
    } else {
        println!("SWEEP LOSS bitrate={}", args.bitrate);
    }
    Ok(())
}
