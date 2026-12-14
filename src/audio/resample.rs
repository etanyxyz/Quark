//! Convert decoded audio to 48 kHz stereo f32 (PLAN.md Phase 3).
//!
//! Mono sources are upmixed by duplication; >2-channel sources are downmixed
//! to mono first. `rubato` (sinc, async) is only constructed when the input
//! rate differs from 48 kHz.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, FixedAsync, Indexing, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};

use super::source::{SourceError, SourceResult};

const CHUNK: usize = 2048; // input frames per resampler call
const STEREO: usize = 2;
pub const TARGET_RATE: u32 = 48_000;

pub struct To48Stereo {
    in_channels: usize,
    resampler: Option<Async<f32>>,
    /// 2-channel interleaved input waiting for a full chunk.
    staged: Vec<f32>,
    scratch_in: Vec<f32>,
    scratch_out: Vec<f32>,
    out_cap: usize,
    /// Leading output frames to drop: rubato's async resampler emits the
    /// filter-delay region (zeros) first.
    skip: usize,
    skipped: usize,
    ratio: f64,
}

impl To48Stereo {
    /// A degenerate rate (e.g. 0 from a malformed container — `probe_params`
    /// only rejects *missing* rates) surfaces as `Unsupported` instead of
    /// panicking the decode thread, so the failure is skippable and
    /// diagnosable (#38).
    pub fn new(in_rate: u32, in_channels: usize) -> SourceResult<Self> {
        if in_rate == 0 {
            return Err(SourceError::Unsupported("sample rate 0".into()));
        }
        let in_channels = in_channels.clamp(1, 8);
        let resampler = if in_rate == TARGET_RATE {
            None
        } else {
            let params = SincInterpolationParameters::new(128, WindowFunction::BlackmanHarris2)
                .oversampling_factor(128)
                .interpolation(SincInterpolationType::Cubic);
            let r = Async::<f32>::new_sinc(
                TARGET_RATE as f64 / in_rate as f64,
                2.0, // covers 22.05 kHz .. 96 kHz sources
                &params,
                CHUNK,
                STEREO,
                FixedAsync::Input,
            )
            .map_err(|e| SourceError::Unsupported(format!("resampler for {in_rate} Hz: {e}")))?;
            Some(r)
        };
        let out_cap = resampler.as_ref().map_or(CHUNK, |r| r.output_frames_max());
        let skip = resampler.as_ref().map_or(0, |r| r.output_delay());
        Ok(Self {
            in_channels,
            resampler,
            staged: Vec::with_capacity(CHUNK * STEREO * 2),
            scratch_in: vec![0.0f32; CHUNK * STEREO],
            scratch_out: vec![0.0f32; out_cap.max(skip + 1) * STEREO],
            out_cap: out_cap.max(skip + 1),
            skip,
            skipped: 0,
            ratio: TARGET_RATE as f64 / in_rate.max(1) as f64,
        })
    }

    pub fn wants_channels(&self) -> usize {
        self.in_channels
    }

    /// Feed one decoded chunk: `src` is `frames` frames of `wants_channels()`
    /// interleaved channels. `emit` receives 48 kHz stereo runs.
    ///
    /// # Panics
    /// If `src.len() != frames * wants_channels()`.
    pub fn push_interleaved(&mut self, src: &[f32], frames: usize, emit: &mut impl FnMut(&[f32])) {
        assert_eq!(src.len(), frames * self.in_channels);
        self.normalise_into(src, frames);
        self.pump(false, emit);
    }

    /// End of stream: process the partial tail. The sinc filter's last few ms
    /// may be truncated — inaudible across a track boundary.
    pub fn flush(&mut self, emit: &mut impl FnMut(&[f32])) {
        self.pump(true, emit);
        self.staged.clear();
    }

    /// Move samples from `src` (in_channels) into `staged` (2 channels).
    fn normalise_into(&mut self, src: &[f32], frames: usize) {
        match self.in_channels {
            2 => self.staged.extend_from_slice(src),
            1 => {
                self.staged.reserve(frames * 2);
                for &s in src {
                    self.staged.push(s);
                    self.staged.push(s);
                }
            }
            n => {
                // >2 channels: mono downmix, then duplicate.
                self.staged.reserve(frames * 2);
                for f in 0..frames {
                    let plane = &src[f * n..f * n + n];
                    let m = plane.iter().sum::<f32>() / n as f32;
                    self.staged.push(m);
                    self.staged.push(m);
                }
            }
        }
    }

    fn pump(&mut self, final_chunk: bool, emit: &mut impl FnMut(&[f32])) {
        let Some(mut r) = self.resampler.take() else {
            if !self.staged.is_empty() {
                emit(&std::mem::take(&mut self.staged));
            }
            self.resampler = None;
            return;
        };
        loop {
            let need = r.input_frames_next().min(CHUNK);
            let have = self.staged.len() / STEREO;
            if have == 0 {
                break;
            }
            let (take, partial) = if have >= need {
                (need, None)
            } else if final_chunk {
                (have, Some(have))
            } else {
                break;
            };

            self.scratch_in.fill(0.0);
            self.scratch_in[..take * STEREO].copy_from_slice(&self.staged[..take * STEREO]);

            let written = {
                let input =
                    InterleavedSlice::new(&self.scratch_in, STEREO, need).expect("scratch input");
                let mut output =
                    InterleavedSlice::new_mut(&mut self.scratch_out, STEREO, self.out_cap)
                        .expect("scratch output");
                let mut idx = Indexing::new();
                if let Some(pl) = partial {
                    idx.partial_len = Some(pl);
                }
                let (_fin, fout) = r
                    .process_into_buffer(&input, &mut output, Some(&idx))
                    .expect("resample chunk");
                fout
            };
            // Drop the filter-delay prefix (zeros) from the very first outputs.
            let mut from = 0usize;
            if self.skipped < self.skip {
                let cut = (self.skip - self.skipped).min(written);
                self.skipped += cut;
                from = cut;
            }
            // On the final partial call the resampler still returns a full-size
            // chunk; the zero-tail beyond `take` real frames must not count as
            // audio (it would inflate playback position).
            let to = if partial.is_some() {
                let cap = (take as f64 * self.ratio).ceil() as usize + 32;
                (from + cap).min(written)
            } else {
                written
            };
            if to > from {
                emit(&self.scratch_out[from * STEREO..to * STEREO]);
            }
            self.staged.drain(..take * STEREO);
            if partial.is_some() {
                break;
            }
        }
        self.resampler = Some(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, ch: usize, secs: f64, freq: f32, amp: f32) -> Vec<f32> {
        let n = (rate as f64 * secs) as usize;
        let mut v = vec![0f32; n * ch];
        for i in 0..n {
            let t = i as f32 / rate as f32;
            let s = amp * (2.0 * std::f32::consts::PI * freq * t).sin();
            for c in 0..ch {
                v[i * ch + c] = s;
            }
        }
        v
    }

    fn peak(v: &[f32]) -> f32 {
        v.iter().fold(0f32, |m, &x| m.max(x.abs()))
    }

    fn goertzel(samples: &[f32], freq: f32) -> f32 {
        let n = samples.len() as f32;
        let k = (0.5 + n * freq / TARGET_RATE as f32).floor();
        let w = 2.0 * std::f32::consts::PI * k / n;
        let coeff = 2.0 * w.cos();
        let mut s1 = 0f32;
        let mut s2 = 0f32;
        for &x in samples {
            let s0 = x + coeff * s1 - s2;
            (s1, s2) = (s0, s1);
        }
        (s1 * s1 + s2 * s2 - coeff * s1 * s2).sqrt() / n
    }

    fn run(mut r: To48Stereo, src: &[f32], ch: usize, chunk_frames: usize) -> Vec<f32> {
        let mut out = Vec::new();
        for part in src.chunks(chunk_frames * ch) {
            let frames = part.len() / ch;
            r.push_interleaved(part, frames, &mut |x| out.extend_from_slice(x));
        }
        r.flush(&mut |x| out.extend_from_slice(x));
        out
    }

    #[test]
    fn passthrough_48k_stereo() {
        let src = sine(48_000, 2, 0.1, 1000.0, 0.5);
        let out = run(To48Stereo::new(48_000, 2).unwrap(), &src, 2, 999);
        assert_eq!(out, src);
    }

    #[test]
    fn mono_upmix_duplicates() {
        let src = sine(48_000, 1, 0.05, 440.0, 0.6);
        let out = run(To48Stereo::new(48_000, 1).unwrap(), &src, 1, 500);
        assert_eq!(out.len(), src.len() * 2);
        for f in out.chunks(2) {
            assert_eq!(f[0], f[1]);
        }
        assert!(peak(&out) > 0.5);
    }

    #[test]
    fn resample_441_to_48_keeps_tone_and_length() {
        let secs = 0.5;
        let src = sine(44_100, 1, secs, 1000.0, 0.7);
        let out = run(To48Stereo::new(44_100, 1).unwrap(), &src, 1, 1000);
        let frames = out.len() / 2;
        let expect = (TARGET_RATE as f64 * secs) as usize;
        // 2% tolerance: full chunks convert at exactly ratio*chunk; the capped
        // flush tail leaves <1 chunk of slop.
        assert!(
            (frames as f64 - expect as f64).abs() < expect as f64 * 0.02,
            "got {frames} frames, expected ~{expect}"
        );
        assert!(peak(&out) > 0.5, "level lost: {}", peak(&out));
        let mono: Vec<f32> = out.chunks(2).map(|f| (f[0] + f[1]) * 0.5).collect();
        let skip = mono.len() / 4; // ignore filter ramp-in
        let mag = goertzel(&mono[skip..], 1000.0);
        let refm = goertzel(&mono[skip..], 300.0);
        assert!(mag > refm * 4.0, "tone lost: {mag} vs {refm}");
    }

    #[test]
    fn resample_2205_mono_to_48_stereo() {
        let src = sine(22_050, 1, 0.4, 500.0, 0.8);
        let out = run(To48Stereo::new(22_050, 1).unwrap(), &src, 1, 1300);
        let frames = out.len() / 2;
        let expect = 48_000.0 * 0.4;
        assert!((frames as f64 - expect).abs() < expect * 0.02);
        assert!(peak(&out) > 0.6);
    }

    #[test]
    fn five_channel_downmix() {
        let mut r = To48Stereo::new(48_000, 5).unwrap();
        let mut src = vec![0f32; 10 * 5];
        for f in 0..10 {
            src[f * 5] = 0.4;
            src[f * 5 + 1] = 0.2;
            src[f * 5 + 2] = 0.0;
            src[f * 5 + 3] = -0.1;
            src[f * 5 + 4] = 0.1;
        }
        let mut out = Vec::new();
        r.push_interleaved_check(&src, 10, &mut out);
        let m = (0.4 + 0.2 + 0.0 - 0.1 + 0.1) / 5.0;
        assert!((out[0] - m).abs() < 1e-6 && (out[1] - m).abs() < 1e-6);
    }

    #[test]
    fn degenerate_rate_is_unsupported_not_panic() {
        // #38: a malformed container can claim sample_rate 0; that must be a
        // clean `Unsupported` (skippable track), not a panicked decode thread.
        assert!(matches!(
            To48Stereo::new(0, 2),
            Err(crate::audio::source::SourceError::Unsupported(_))
        ));
    }

    // test-only helper (avoids FnMut capture gymnastics in the call above)
    impl To48Stereo {
        fn push_interleaved_check(&mut self, src: &[f32], frames: usize, out: &mut Vec<f32>) {
            self.push_interleaved(src, frames, &mut |x| out.extend_from_slice(x));
        }
    }
}
