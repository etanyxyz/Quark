//! Audio pipeline (PLAN.md Phase 3): Jellyfin bytes → symphonia decode →
//! 48 kHz stereo PCM ring → 20 ms Opus pacer → TeamSpeak voice.
//!
//! Threading model (PLAN "Concurrency rules"): the decoder runs on a dedicated
//! blocking thread feeding `ring::PcmRing`; `pacer::run` ticks on an
//! absolute-time schedule on its own thread and encodes with `encoder::OpusEncoder`.

pub mod encoder;
pub mod pacer;
pub mod resample;
pub mod ring;
pub mod settings;
pub mod source;
