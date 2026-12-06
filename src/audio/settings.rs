//! Live audio output settings (whisper mode + codec quality).
//!
//! Shared by the player actor (owner of changes), the pacer (applies the
//! bitrate to the Opus encoder), the connection supervisor (wraps frames as
//! channel whispers) and the web API/UI. Cheap atomics — readable on the
//! 20 ms audio hot path without locks.
//!
//! Background (research/REPORT.md): stock TS6 silently drops *normal voice*
//! packets over 500 bytes total (484-byte Opus payload ≈ 193.6 kbps CBR),
//! while *whisper* packets are allowed up to 9000 bytes on both server and
//! client. Whisper mode therefore unlocks the full Opus bitrate range
//! without any server modification.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Safe ceiling for normal (non-whisper) voice on stock TS6: 128 kbps VBR
/// peaks stay under the 484-byte payload cap (measured max 482 B).
pub const MAX_NORMAL_KBPS: u32 = 128;
/// Whisper packets carry up to 9000 bytes — the full libopus range fits.
pub const MAX_WHISPER_KBPS: u32 = 510;
/// libopus minimum.
pub const MIN_KBPS: u32 = 6;

#[derive(Clone)]
pub struct AudioSettings {
    inner: Arc<Inner>,
}

struct Inner {
    whisper: AtomicBool,
    bitrate_kbps: AtomicU32,
}

impl AudioSettings {
    /// Initial values are clamped by the same rules as [`Self::configure`].
    pub fn new(whisper: bool, bitrate_kbps: u32) -> Self {
        let s = Self {
            inner: Arc::new(Inner {
                whisper: AtomicBool::new(false),
                bitrate_kbps: AtomicU32::new(MAX_NORMAL_KBPS),
            }),
        };
        s.configure(Some(whisper), Some(bitrate_kbps));
        s
    }

    pub fn whisper(&self) -> bool {
        self.inner.whisper.load(Ordering::Relaxed)
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.inner.bitrate_kbps.load(Ordering::Relaxed)
    }

    /// `(whisper, bitrate_kbps)` — consistent-enough pair for snapshots.
    pub fn snapshot(&self) -> (bool, u32) {
        (self.whisper(), self.bitrate_kbps())
    }

    /// Apply a partial update with the safety clamps; returns the effective
    /// `(whisper, bitrate_kbps)`. Turning whisper off caps the bitrate at
    /// [`MAX_NORMAL_KBPS`] so a high-quality setting cannot silently degrade
    /// into packet loss on the normal voice path.
    pub fn configure(&self, whisper: Option<bool>, bitrate_kbps: Option<u32>) -> (bool, u32) {
        let mut w = self.whisper();
        let mut b = self.bitrate_kbps();
        if let Some(v) = whisper {
            w = v;
        }
        if let Some(v) = bitrate_kbps {
            b = v;
        }
        b = b.clamp(MIN_KBPS, MAX_WHISPER_KBPS);
        if !w {
            b = b.min(MAX_NORMAL_KBPS);
        }
        self.inner.whisper.store(w, Ordering::Relaxed);
        self.inner.bitrate_kbps.store(b, Ordering::Relaxed);
        (w, b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_mode_caps_bitrate() {
        let s = AudioSettings::new(false, 510);
        assert_eq!(s.snapshot(), (false, MAX_NORMAL_KBPS));
        // Raising the bitrate while whisper is off stays capped.
        assert_eq!(s.configure(None, Some(384)), (false, MAX_NORMAL_KBPS));
    }

    #[test]
    fn whisper_unlocks_full_range_and_clamps() {
        let s = AudioSettings::new(true, 256);
        assert_eq!(s.snapshot(), (true, 256));
        assert_eq!(s.configure(None, Some(999)), (true, MAX_WHISPER_KBPS));
        assert_eq!(s.configure(None, Some(1)), (true, MIN_KBPS));
    }

    #[test]
    fn toggling_whisper_off_clamps_existing_bitrate() {
        let s = AudioSettings::new(true, 510);
        assert_eq!(s.configure(Some(false), None), (false, MAX_NORMAL_KBPS));
        // ...and back on keeps the (now capped) bitrate until raised again.
        assert_eq!(s.configure(Some(true), None), (true, MAX_NORMAL_KBPS));
        assert_eq!(s.configure(None, Some(510)), (true, 510));
    }

    #[test]
    fn clones_share_state() {
        let a = AudioSettings::new(false, 96);
        let b = a.clone();
        a.configure(Some(true), Some(384));
        assert_eq!(b.snapshot(), (true, 384));
    }
}
