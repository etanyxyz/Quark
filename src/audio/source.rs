//! Track source: fetch bytes from Jellyfin (with transcode fallback) and
//! decode them to 48 kHz stereo f32 (PLAN.md Phase 3).
//!
//! Decoding runs on a dedicated thread (blocking) and emits into a callback,
//! which the pipeline wires to the PCM ring. Because files are fully buffered
//! in memory, seeking is a `symphonia` seek on an in-memory source.

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow};
use bytes::Bytes;
use thiserror::Error;

use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

use crate::audio::resample::To48Stereo;

#[derive(Error, Debug)]
pub enum SourceError {
    /// Container/codec symphonia cannot open — caller should fall back to a
    /// Jellyfin transcode request.
    #[error("unsupported audio format: {0}")]
    Unsupported(String),
    #[error("seek failed: {0}")]
    Seek(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type SourceResult<T> = std::result::Result<T, SourceError>;

#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeStats {
    /// 48 kHz stereo frames emitted.
    pub frames: usize,
    pub packets: usize,
    pub decode_errors: usize,
    /// Set when the decode loop aborted early (stop flag).
    pub aborted: bool,
}

/// An encoded audio file in memory (prefetchable, cheap to clone).
#[derive(Clone)]
pub struct EncodedFile {
    pub data: Bytes,
    /// Container hint from Jellyfin metadata (e.g. "flac", "mp3").
    pub ext: Option<String>,
    /// True when the bytes came from a server-side transcode.
    pub transcoded: bool,
}

/// Open bytes with symphonia and return the input format params, or
/// `Unsupported` if no demuxer/decoder exists. Used to decide on fallback.
pub fn probe_params(data: &Bytes, ext: Option<&str>) -> SourceResult<(u32, usize)> {
    let (rate, ch) = with_open(data, ext, |format| {
        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| SourceError::Unsupported("no audio track".into()))?;
        let ap = track
            .codec_params
            .as_ref()
            .and_then(|c| c.audio())
            .ok_or_else(|| SourceError::Unsupported("no audio codec params".into()))?;
        let rate = ap
            .sample_rate
            .ok_or_else(|| SourceError::Unsupported("unknown sample rate".into()))?;
        let ch = ap.channels.as_ref().map_or(2, |c| c.count().max(1));
        // Fail here if there is no decoder for the codec.
        symphonia::default::get_codecs()
            .make_audio_decoder(ap, &AudioDecoderOptions::default())
            .map_err(|e| SourceError::Unsupported(format!("{e}")))?;
        Ok((rate, ch))
    })?;
    Ok((rate, ch))
}

/// Download a track for playback: static stream first; if symphonia cannot
/// decode it (or the original is over the size cap), ask Jellyfin to
/// transcode to MP3 instead.
///
/// Hi-res FLAC originals can run 150-250 MB: buffering one whole before the
/// first audible sample stalls playback. `Jellyfin::max_static_bytes`
/// (`MAX_STATIC_MB`, default off) forces the smaller MP3 route for those —
/// useful when the server transcodes faster than it reads from disk.
pub async fn fetch(
    jf: &crate::jellyfin::Jellyfin,
    track: &crate::jellyfin::models::Track,
) -> Result<EncodedFile> {
    let ext = track
        .container
        .as_deref()
        .map(|c| c.trim_start_matches('.').to_owned());
    if track.size_bytes.is_some_and(|s| s > jf.max_static_bytes) {
        tracing::info!(
            "track {:?} is {} MB (> MAX_STATIC_MB), going straight to transcode",
            track.title,
            track.size_bytes.unwrap_or(0) / 1_048_576
        );
        return transcode(jf, track).await;
    }
    let primary = jf.audio(&track.id).await;
    match primary {
        Ok(data) => match probe_params(&data, ext.as_deref()) {
            Ok(_) => Ok(EncodedFile {
                data,
                ext,
                transcoded: false,
            }),
            Err(SourceError::Unsupported(msg)) => {
                tracing::info!(
                    "track {:?} not decodable locally ({msg}), requesting transcode",
                    track.title
                );
                transcode(jf, track).await
            }
            Err(e) => Err(e.into()),
        },
        Err(e) => {
            // Size-cap or stream error: a transcode is smaller and streamable.
            tracing::info!(
                "static fetch for {:?} failed ({e}), requesting transcode",
                track.title
            );
            transcode(jf, track).await
        }
    }
}

async fn transcode(
    jf: &crate::jellyfin::Jellyfin,
    track: &crate::jellyfin::models::Track,
) -> Result<EncodedFile> {
    let fmt = "mp3".to_string();
    // container == codec for mp3 (the verified Jellyfin 12 pair, see
    // AGENT.md); other containers would need their own codec name (#14).
    let data = jf.transcode(&track.id, &fmt, "mp3", 320_000).await?;
    if let Ok(p) = std::env::var("TRANSCODE_DUMP") {
        std::fs::write(&p, &data).ok();
        tracing::info!("transcode dumped to {p}");
    }
    tracing::debug!(
        "transcode: {} bytes, head={:02x?}",
        data.len(),
        &data[..data.len().min(24)]
    );
    match probe_params(&data, Some(&fmt)) {
        Ok(_) => Ok(EncodedFile {
            data,
            ext: Some(fmt),
            transcoded: true,
        }),
        Err(e) => Err(anyhow!(
            "transcode for {:?} not decodable: {e}",
            track.title
        )),
    }
}

/// Skip a leading ID3v2 tag. Jellyfin's MP3 transcodes embed a v2.3 tag with
/// TXXX frames; symphonia 0.6.1 then demuxes fine but decodes every packet to
/// an empty buffer (silent playback, no error). Verified fix: strip it.
///
/// Layout facts (ID3v2 spec, verified against id3v2.2.0.txt §3.1): the tag
/// header is 10 bytes in *every* version, and the size at bytes 6..10 covers
/// everything after the header — **extended header included** — so stripping
/// needs no ext-header arithmetic. The size is a 28-bit synchsafe integer
/// for v2.2 and v2.4, plain big-endian for v2.3. (The 3-byte size v2.2 is
/// famous for applies to its *frames*, not the tag header.)
///
/// The result is a refcounted `Bytes` view (`slice`), never a copy (#30).
fn strip_id3(data: &Bytes) -> Bytes {
    if data.len() < 10 || &data[..3] != b"ID3" {
        return data.clone();
    }
    let major = data[3];
    let size = if major == 3 {
        u32::from_be_bytes([data[6], data[7], data[8], data[9]]) as usize
    } else {
        // v2.2 / v2.4: synchsafe (7 bits per byte).
        synchsafe(&data[6..10])
    };
    let skip = 10 + size;
    if skip <= data.len() {
        tracing::debug!("strip_id3: skipping {skip} bytes (v2.{major})");
        data.slice(skip..)
    } else {
        // Declared size runs past the end: malformed; leave as-is and let
        // the probe/decode path report it.
        data.clone()
    }
}

/// 28-bit synchsafe integer: 7 bits per byte, most significant first.
fn synchsafe(b: &[u8]) -> usize {
    ((b[0] as usize & 0x7f) << 21)
        | ((b[1] as usize & 0x7f) << 14)
        | ((b[2] as usize & 0x7f) << 7)
        | (b[3] as usize & 0x7f)
}

/// Open `data`, run `f` with the format reader, return its result.
fn with_open<T>(
    data: &Bytes,
    ext: Option<&str>,
    f: impl FnOnce(&mut Box<dyn symphonia::core::formats::FormatReader>) -> SourceResult<T>,
) -> SourceResult<T> {
    // Zero-copy (#30): the tag strip is a refcounted `Bytes` view and the
    // Cursor wraps it — `MediaSourceStream` demands 'static, which a bare
    // slice cannot offer, but the old `to_vec()` copied every file (twice
    // per track: probe + decode).
    let audio = strip_id3(data);
    let mss = MediaSourceStream::new(Box::new(Cursor::new(audio)), Default::default());
    let mut hint = Hint::new();
    if let Some(e) = ext {
        hint.with_extension(e);
    }
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| SourceError::Unsupported(format!("{e}")))?;
    f(&mut format)
}

/// Decode `file` to 48 kHz stereo frames, calling `emit` with interleaved
/// f32 runs. Aborts promptly when `stop` is set (seek / stop / track change).
/// `start_secs` seeks before decoding (sample-accurate where the container
/// allows it).
pub fn decode_to_emit(
    file: &EncodedFile,
    start_secs: f64,
    stop: &AtomicBool,
    mut emit: impl FnMut(&[f32]),
) -> SourceResult<DecodeStats> {
    let mut stats = DecodeStats::default();
    let mut tmp: Vec<f32> = Vec::new();

    with_open(&file.data, file.ext.as_deref(), |format| {
        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| SourceError::Unsupported("no audio track".into()))?
            .clone();
        let params = track
            .codec_params
            .as_ref()
            .and_then(|c| c.audio())
            .ok_or_else(|| SourceError::Unsupported("no audio codec params".into()))?
            .clone();
        let rate = params.sample_rate.unwrap_or(48_000);
        let ch = params.channels.as_ref().map_or(2, |c| c.count().max(1));
        tracing::debug!(
            "decode: codec={:?} rate={:?} ch={:?}",
            params.codec,
            params.sample_rate,
            params.channels.as_ref().map(|c| c.count())
        );
        let track_id = track.id;
        let mut decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|e| SourceError::Unsupported(format!("{e}")))?;

        if start_secs > 0.0 {
            let time = Time::try_from_secs_f64(start_secs)
                .ok_or_else(|| SourceError::Seek("bad seek time".into()))?;
            let _seeked = format
                .seek(
                    SeekMode::Accurate,
                    SeekTo::Time {
                        time,
                        track_id: Some(track_id),
                    },
                )
                .map_err(|e| SourceError::Seek(format!("{e}")))?;
            decoder.reset();
        }

        let mut res = To48Stereo::new(rate, ch)?;
        loop {
            if stop.load(Ordering::Relaxed) {
                stats.aborted = true;
                return Ok(stats);
            }
            let packet = match format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => break,
                Err(SymError::ResetRequired) => {
                    tracing::debug!("symphonia reset required, ending decode");
                    break;
                }
                Err(e) => {
                    stats.decode_errors += 1;
                    if stats.decode_errors > 16 {
                        return Err(SourceError::Other(anyhow!("decode: {e}")));
                    }
                    continue;
                }
            };
            if packet.track_id != track_id {
                continue;
            }
            match decoder.decode(&packet) {
                Ok(decoded) => {
                    stats.packets += 1;
                    if stats.packets <= 3 {
                        tracing::debug!(
                            "decode packet {}: frames={} spec_rate={} spec_ch={} spec_empty={}",
                            stats.packets,
                            decoded.frames(),
                            decoded.spec().rate(),
                            decoded.spec().channels().count(),
                            decoded.frames() == 0
                        );
                    }
                    let nch = decoded.spec().channels().count().max(1);
                    if nch != res.wants_channels() {
                        res = To48Stereo::new(rate, nch)?;
                    }
                    tmp.clear();
                    decoded.copy_to_vec_interleaved(&mut tmp);
                    let mut emitted = 0usize;
                    res.push_interleaved(&tmp, tmp.len() / nch, &mut |out| {
                        emitted += out.len() / 2;
                        emit(out);
                    });
                    stats.frames += emitted;
                }
                Err(SymError::IoError(_)) | Err(SymError::DecodeError(_)) => {
                    stats.decode_errors += 1;
                    continue;
                }
                Err(e) => {
                    return Err(SourceError::Other(anyhow!("decode fatal: {e}")));
                }
            }
        }
        let mut tail = 0usize;
        res.flush(&mut |out| {
            tail += out.len() / 2;
            emit(out);
        });
        stats.frames += tail;
        Ok(stats)
    })
}

/// Blocking helper used by the pipeline: decode `file` into `ring`, applying
/// backpressure until done, stopped, or the ring owner disappears.
pub fn decode_to_ring(
    file: &EncodedFile,
    start_secs: f64,
    ring: &crate::audio::ring::PcmRing,
    stop: &AtomicBool,
) -> SourceResult<DecodeStats> {
    decode_to_emit(file, start_secs, stop, |chunk| {
        let mut off = 0;
        while off < chunk.len() && !stop.load(Ordering::Relaxed) {
            let n = ring.push(&chunk[off..]);
            if n == 0 {
                std::thread::sleep(std::time::Duration::from_millis(2));
            } else {
                off += n;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn garbage_is_unsupported_not_panic() {
        let r = probe_params(&Bytes::from_static(&[0u8; 512]), None);
        assert!(matches!(r, Err(SourceError::Unsupported(_))));
    }

    #[test]
    fn strip_id3_covers_all_versions() {
        // v2.3, plain size, no extended header (the Jellyfin case):
        // the size covers everything after the 10-byte header.
        let mut d = b"ID3\x03\x00\x00".to_vec();
        d.extend_from_slice(&[0, 0, 0, 20]);
        d.extend_from_slice(&[0; 20]); // tag content
        d.extend_from_slice(&[0xAA; 20]); // audio
        assert_eq!(&strip_id3(&Bytes::from(d))[..], &[0xAA; 20][..]);

        // v2.3 + extended header: the tag size covers the ext header too,
        // so a single size field locates the audio — no ext arithmetic.
        let mut d = b"ID3\x03\x00\x40".to_vec();
        d.extend_from_slice(&[0, 0, 0, 10]); // tag size = ext header only
        d.extend_from_slice(&[0, 0, 0, 6]); // ext size field = 6
        d.extend_from_slice(&[0; 6]); // ext remainder → 4+6 = 10 bytes
        d.extend_from_slice(&[0xBB; 5]); // audio after the tag
        assert_eq!(&strip_id3(&Bytes::from(d))[..], &[0xBB; 5][..]);

        // v2.4 synchsafe tag size: 128 = $00 00 01 00 (plain BE would
        // read 1 and stop inside the tag).
        let mut d = b"ID3\x04\x00\x00".to_vec();
        d.extend_from_slice(&[0, 0, 1, 0]);
        d.extend_from_slice(&[0; 128]); // tag content
        d.extend_from_slice(&[0xCC; 9]); // audio
        assert_eq!(&strip_id3(&Bytes::from(d))[..], &[0xCC; 9][..]);

        // v2.2: same 10-byte header, synchsafe size (spec §3.1).
        // 130 = $00 00 01 02 (plain BE would read 258).
        let mut d = b"ID3\x02\x00\x00".to_vec();
        d.extend_from_slice(&[0, 0, 1, 2]);
        d.extend_from_slice(&[0; 130]); // tag content
        d.extend_from_slice(&[0xDD; 9]); // audio
        assert_eq!(&strip_id3(&Bytes::from(d))[..], &[0xDD; 9][..]);

        // Not a tag: untouched. Tag-only file: stripped to empty (the
        // probe then fails → transcode fallback beats silent decode).
        assert_eq!(
            &strip_id3(&Bytes::from_static(b"not a tag"))[..],
            b"not a tag"
        );
        let mut d = b"ID3\x03\x00\x00".to_vec();
        d.extend_from_slice(&[0, 0, 0, 3]);
        d.extend_from_slice(&[0, 0, 0]);
        assert!(strip_id3(&Bytes::from(d)).is_empty());

        // Declared size past the end: malformed, left as-is.
        let mut d = b"ID3\x03\x00\x00".to_vec();
        d.extend_from_slice(&[0, 0xFF, 0xFF, 0xFF]);
        d.extend_from_slice(&[0xEE; 4]);
        let db = Bytes::from(d);
        assert_eq!(strip_id3(&db), db);
    }

    #[test]
    fn decode_wav_fixture_to_48k_stereo() {
        let Some(bytes) = fixture("tone_441_mono.wav") else {
            println!("SKIP: tests/fixtures missing (generate via scripts/make-fixtures.sh)");
            return;
        };
        let f = EncodedFile {
            data: Bytes::from(bytes),
            ext: Some("wav".into()),
            transcoded: false,
        };
        let stop = AtomicBool::new(false);
        let mut out: Vec<f32> = Vec::new();
        let stats = decode_to_emit(&f, 0.0, &stop, |c| out.extend_from_slice(c)).unwrap();
        // 2 s of 44.1 kHz mono -> ~96k stereo frames
        let secs = stats.frames as f64 / 48_000.0;
        assert!((secs - 2.0).abs() < 0.1, "decoded {secs}s, expected ~2s");
        assert!(out.len().is_multiple_of(2));
        let peak = out.iter().fold(0f32, |m, &x| m.max(x.abs()));
        assert!(peak > 0.3, "tone lost in decode: {peak}");
        assert_eq!(stats.decode_errors, 0);
    }

    #[test]
    fn seek_shortens_decode() {
        let Some(bytes) = fixture("tone_441_mono.wav") else {
            return;
        };
        let f = EncodedFile {
            data: Bytes::from(bytes),
            ext: Some("wav".into()),
            transcoded: false,
        };
        let stop = AtomicBool::new(false);
        let stats = decode_to_emit(&f, 1.4, &stop, |_| {}).unwrap();
        let secs = stats.frames as f64 / 48_000.0;
        assert!(
            secs > 0.2 && secs < 0.9,
            "seeked decode produced {secs}s (expected ~0.6s)"
        );
    }

    #[test]
    fn stop_flag_aborts() {
        let Some(bytes) = fixture("tone_441_mono.wav") else {
            return;
        };
        let f = EncodedFile {
            data: Bytes::from(bytes),
            ext: Some("wav".into()),
            transcoded: false,
        };
        let stop = AtomicBool::new(true);
        let stats = decode_to_emit(&f, 0.0, &stop, |_| {}).unwrap();
        assert!(stats.aborted);
        assert_eq!(stats.frames, 0);
    }

    #[test]
    fn all_codec_fixtures_decode() {
        let stop = AtomicBool::new(false);
        for (name, ext) in [
            ("tone_441_stereo.mp3", "mp3"),
            ("tone_441_stereo.flac", "flac"),
            ("tone_441_stereo.m4a", "m4a"),
            ("tone_441_stereo.ogg", "ogg"),
        ] {
            let Some(bytes) = fixture(name) else {
                println!("SKIP {name}");
                continue;
            };
            let f = EncodedFile {
                data: Bytes::from(bytes),
                ext: Some(ext.into()),
                transcoded: false,
            };
            let (rate, ch) = probe_params(&f.data, f.ext.as_deref())
                .unwrap_or_else(|e| panic!("{name}: probe failed: {e}"));
            let mut samples = 0usize;
            let stats = decode_to_emit(&f, 0.0, &stop, |c| samples += c.len())
                .unwrap_or_else(|e| panic!("{name}: decode failed: {e}"));
            let secs = stats.frames as f64 / 48_000.0;
            println!(
                "{name}: in {rate}Hz/{ch}ch -> {secs:.2}s, {} pkts",
                stats.packets
            );
            assert!(
                secs > 1.5 && secs < 2.6,
                "{name}: got {secs}s for a 2s fixture"
            );
            assert!(samples > 96_000);
        }
    }

    #[test]
    fn gapless_two_tracks_one_ring() {
        let ring = crate::audio::ring::PcmRing::standard();
        let Some(bytes) = fixture("tone_441_mono.wav") else {
            println!("SKIP");
            return;
        };
        let f = EncodedFile {
            data: Bytes::from(bytes),
            ext: Some("wav".into()),
            transcoded: false,
        };
        let stop = AtomicBool::new(false);
        let s1 = decode_to_ring(&f, 0.0, &ring, &stop).unwrap_or_default();
        println!(
            "gapless dbg: s1.frames={} ring.len={}",
            s1.frames,
            ring.len()
        );
        // drain as the pacer would, then decode a second track back-to-back
        let mut got = vec![0f32; 48 * 1024];
        let mut total = 0usize;
        loop {
            let n = ring.pop(&mut got);
            if n == 0 {
                break;
            }
            total += n;
        }
        let s2 = decode_to_ring(&f, 0.0, &ring, &stop).unwrap_or_default();
        println!("gapless dbg: drained={total} s2.frames={}", s2.frames,);
        assert!(!s1.aborted && !s2.aborted);
        assert!(s1.frames > 90_000 && s2.frames > 90_000);
        assert_eq!(total, s1.frames * 2, "ring undelivered samples: {total}");
    }

    pub(crate) fn fixture(name: &str) -> Option<Vec<u8>> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        std::fs::read(p).ok()
    }
}
