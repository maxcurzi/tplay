//! The `audio` module handles in-process audio decoding (`libavcodec` +
//! `libswresample`), pitch-preserving time-stretching (`WSOLA`), and output
//! playback (ALSA on Linux, `cpal` elsewhere, a silent wall clock without a device).
#[cfg_attr(target_os = "linux", path = "device_alsa.rs")]
#[cfg_attr(not(target_os = "linux"), path = "device_cpal.rs")]
mod device;
pub mod ffmpeg_player;
pub mod output;
pub mod player;
pub mod runner;
pub mod stretch;
pub(crate) mod tap;
