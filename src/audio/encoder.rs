//! Opus frame encoder for TS voice (PLAN.md Phase 3).
//!
//! Fixed geometry: 48 kHz stereo, 20 ms frames (960 samples/channel), which
//! is what TS OpusVoice requires (verified in Phase 1).

use anyhow::{Context, Result, bail};
use audiopus::{Application, Bitrate, Channels, SampleRate};

pub const SAMPLE_RATE: usize = 48_000;
pub const CHANNELS: usize = 2;
pub const FRAME_SAMPLES: usize = 960; // per channel, 20 ms
pub const FRAME_STEREO_SAMPLES: usize = FRAME_SAMPLES * CHANNELS;
const MAX_OPUS: usize = 1275;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum App {
    /// Music content (default for music streaming).
    Audio,
    /// Speech-optimised; matches TS if the channel codec settings say so.
    Voip,
}

pub struct OpusEncoder {
    enc: audiopus::coder::Encoder,
    out: Vec<u8>,
    bitrate: u32,
    app: App,
}

impl OpusEncoder {
    pub fn new(app: App, bitrate_bps: u32) -> Result<Self> {
        let application = match app {
            App::Audio => Application::Audio,
            App::Voip => Application::Voip,
        };
        let enc = audiopus::coder::Encoder::new(SampleRate::Hz48000, Channels::Stereo, application)
            .context("creating opus encoder")?;
        let this = Self {
            enc,
            out: vec![0u8; MAX_OPUS],
            bitrate: 0,
            app,
        };
        let mut this = this;
        this.set_bitrate(bitrate_bps)?;
        Ok(this)
    }

    /// `0` = let libopus choose a VBR default.
    pub fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        let want = if bps == 0 {
            Bitrate::Auto
        } else {
            Bitrate::BitsPerSecond(bps.clamp(6_000, 510_000) as i32)
        };
        if bps != 0 && self.bitrate == bps {
            return Ok(());
        }
        self.enc.set_bitrate(want).context("opus bitrate")?;
        self.bitrate = bps;
        Ok(())
    }

    pub fn app(&self) -> App {
        self.app
    }

    /// Current encoder target in bits/s (0 = libopus auto).
    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    /// Encode one 20 ms frame of interleaved stereo f32 ([-1.0, 1.0]).
    pub fn encode_frame(&mut self, pcm: &[f32]) -> Result<&[u8]> {
        if pcm.len() != FRAME_STEREO_SAMPLES {
            bail!("expected {FRAME_STEREO_SAMPLES} samples, got {}", pcm.len());
        }
        let n = self
            .enc
            .encode_float(pcm, &mut self.out)
            .context("opus encode")?;
        Ok(&self.out[..n])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_a_tone() {
        let mut enc = OpusEncoder::new(App::Audio, 128_000).unwrap();
        let mut pcm = [0f32; FRAME_STEREO_SAMPLES];
        for i in 0..FRAME_SAMPLES {
            let t = i as f32 / SAMPLE_RATE as f32;
            let s = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            pcm[2 * i] = s;
            pcm[2 * i + 1] = s;
        }
        let mut sizes = Vec::new();
        let mut last = Vec::new();
        for f in 0..200 {
            // re-randomise phase-ish by offsetting amplitude slightly
            let a = 0.4 + 0.1 * (f as f32 * 0.3).sin();
            for i in 0..FRAME_SAMPLES {
                let t = (i + f * FRAME_SAMPLES) as f32 / SAMPLE_RATE as f32;
                let s = a * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                pcm[2 * i] = s;
                pcm[2 * i + 1] = s;
            }
            let pkt = enc.encode_frame(&pcm).unwrap();
            assert!(!pkt.is_empty());
            sizes.push(pkt.len());
            last = pkt.to_vec();
        }
        // VBR frames for a 440 Hz tone at 128 kbps: sane sizes, decodable.
        let avg = sizes.iter().sum::<usize>() / sizes.len();
        assert!(avg > 40 && avg < 800, "odd avg frame size {avg}");
        let max = *sizes.iter().max().unwrap();
        assert!(max <= MAX_OPUS);
        let _ = last;

        use std::convert::TryFrom;
        let mut dec = audiopus::coder::Decoder::new(SampleRate::Hz48000, Channels::Stereo).unwrap();
        // Decode a run of packets (a lone mid-stream packet is not what the
        // real pipeline ever does); measure the last frame's level.
        let mut last10: Vec<Vec<u8>> = Vec::new();
        let mut pcm2 = [0f32; FRAME_STEREO_SAMPLES];
        for i in 0..FRAME_SAMPLES {
            let t = i as f32 / SAMPLE_RATE as f32;
            let s = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            pcm2[2 * i] = s;
            pcm2[2 * i + 1] = s;
        }
        for _ in 0..10 {
            last10.push(enc.encode_frame(&pcm2).unwrap().to_vec());
        }
        let mut out = [0f32; FRAME_STEREO_SAMPLES];
        let mut n = 0;
        for p in &last10 {
            let pkt = audiopus::packet::Packet::try_from(&p[..]).unwrap();
            n = dec
                .decode_float(
                    Some(pkt),
                    audiopus::MutSignals::try_from(&mut out[..]).unwrap(),
                    false,
                )
                .unwrap();
        }
        assert!(n >= FRAME_SAMPLES / 2);
        let peak = out[..n * CHANNELS]
            .iter()
            .fold(0f32, |m, &x| m.max(x.abs()));
        assert!(peak > 0.35, "decoded tone too quiet: {peak}");
    }

    #[test]
    fn rejects_wrong_frame_length() {
        let mut enc = OpusEncoder::new(App::Voip, 0).unwrap();
        assert!(enc.encode_frame(&[0f32; 100]).is_err());
    }
}
