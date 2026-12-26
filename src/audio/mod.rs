//! The `audio` module handles in-process audio decoding (pure-Rust `tplay-media`
//! by default, or optional FFmpeg via `--features ffmpeg`), pitch-preserving
//! time-stretching (`WSOLA`), and output playback (`cpal` with a silent
//! wall-clock fallback).
#[cfg(feature = "ffmpeg")]
pub mod ffmpeg_player;
pub mod player;
pub mod runner;
