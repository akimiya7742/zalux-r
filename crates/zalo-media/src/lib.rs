//! Media codecs/devices cho Zalo Lite.
//!
//! - Audio: Opus 16 kHz mono, 20 ms frame (320 sample) — đúng tham số Zalo.
//! - Video: thêm ở module `video` (H264).

pub mod audio;
pub mod audio_test;
pub mod bg_effect;
pub mod denoise;
mod resample;
pub mod video;
