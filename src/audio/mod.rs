//! The `audio` module handles in-process audio decoding (`libavcodec` +
//! `libswresample`), pitch-preserving time-stretching (`WSOLA`), and output
//! playback (`cpal` with a silent wall-clock fallback).
pub mod ffmpeg_player;
pub mod output;
pub mod player;
pub mod runner;
pub mod stretch;
