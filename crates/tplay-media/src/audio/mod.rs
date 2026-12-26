//! Pure-Rust audio decoding (`symphonia`, `symphonia-opus`, `rusty_aac`), WSOLA
//! pitch-preserving time-stretching, shared visualization tap, and `cpal`
//! output sink (with silent wall-clock fallback).

mod aac;
pub mod output;
pub mod player;
pub(crate) mod reader;
pub mod stretch;
pub mod tap;

pub use output::{AudioSink, OutputState};
pub use player::{OpenedAudio, PureAudioPlayer, probe_audio};
pub use stretch::Wsola;
pub use tap::AudioTap;
