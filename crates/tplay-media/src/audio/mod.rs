//! Pure-Rust audio decoding (`symphonia` 0.6 + `symphonia-opus`), WSOLA
//! pitch-preserving time-stretching, shared visualization tap, and `cpal`
//! output sink (with silent wall-clock fallback).

pub mod output;
pub mod player;
pub mod stretch;
pub mod tap;

pub use output::{AudioSink, OutputState};
pub use player::{OpenedAudio, PureAudioPlayer, PureAudioSource, PureAudioSubtitles, probe_audio};
pub use stretch::Wsola;
pub use tap::AudioTap;
