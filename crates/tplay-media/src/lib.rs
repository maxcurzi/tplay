//! Pure-Rust media backend for demuxing, video and audio decoding, YUV-to-RGB
//! conversion, chunked HTTP byte-range I/O, Linux V4L2 webcam capture, and
//! `cpal` + WSOLA pitch-preserving audio output.

pub mod audio;
mod color;
pub mod container;
pub mod convert;
pub mod io;
pub mod mkv_demux;
pub mod mp4_demux;
mod names;
pub mod sniff;
mod sound_params;
#[cfg(target_os = "linux")]
pub mod v4l2;
pub mod video;
pub mod video_codec;

/// Error prefix shared across video-open failures.
pub const ERROR_OPENING_VIDEO: &str = "Error opening video";

/// A time in seconds, or 0 if it can't be one: damaged files have all sorts.
pub fn duration_from_secs(secs: f64) -> std::time::Duration {
    std::time::Duration::try_from_secs_f64(secs).unwrap_or_default()
}

/// Error type returned by `tplay-media` operations.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum MediaError {
    /// Failed to open a file, stream, device, or container.
    #[error("{0}")]
    Open(String),
    /// Failed to read: the connection broke, for example. (Not that the file ends
    /// too early.)
    #[error("{0}")]
    Read(String),
    /// Failed to probe, decode, or control audio playback.
    #[error("{0}")]
    Audio(String),
    /// It may well be fine, but it is of a kind that nothing here can read or decode:
    /// see [`Unsupported`].
    #[error("{0}")]
    Unsupported(Unsupported),
    /// Failed to demux or decode video frames.
    #[error("{0}")]
    Decode(String),
}

/// What this crate can't play. FFmpeg plays most of it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unsupported {
    /// A kind of file, such as "AVI". `None` if it isn't a known one: it may not be a
    /// media file at all.
    Format(Option<&'static str>),
    /// The codec of the pictures, such as "MPEG-4".
    VideoCodec(String),
    /// The codec of the sound, such as "AC-3".
    AudioCodec(String),
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unsupported::Format(Some(name)) => write!(f, "{name} files can't be played"),
            Unsupported::Format(None) => write!(f, "unknown kind of file"),
            Unsupported::VideoCodec(name) => write!(f, "{name} video can't be decoded"),
            Unsupported::AudioCodec(name) => write!(f, "{name} sound can't be decoded"),
        }
    }
}

impl From<std::io::Error> for MediaError {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::UnexpectedEof => MediaError::Open(error.to_string()),
            _ => MediaError::Read(error.to_string()),
        }
    }
}

/// Why a media source could not be opened.
#[derive(Debug)]
pub enum OpenError {
    /// The server answered HTTP 403 Forbidden.
    Forbidden,
    /// Any other open or probe failure.
    Other(MediaError),
}

impl OpenError {
    /// Converts this open error into a [`MediaError`] annotated with `path`.
    pub fn into_error(self, path: &str) -> MediaError {
        match self {
            OpenError::Forbidden => MediaError::Open(format!(
                "{ERROR_OPENING_VIDEO}: {path} (HTTP 403 Forbidden)"
            )),
            OpenError::Other(e) => e,
        }
    }
}

pub use audio::{
    AudioSink, AudioTap, OpenedAudio, OutputState, PureAudioPlayer, Wsola, probe_audio,
};
pub use container::{
    ColorInfo, DemuxPacket, PacketStream, SubtitleFormat, SubtitleSink, SubtitleTrackInfo,
    VideoCodec, VideoDemuxer, VideoTrackInfo,
};
pub use io::{MediaInput, PipeStream, StopFn, is_http_url, is_loopback, is_stream_url};
pub use mkv_demux::{MkvDemuxer, MkvProbe};
pub use mp4_demux::{Mp4Demuxer, Mp4Probe};
pub use sniff::{ContainerKind, SNIFFED_BYTES, sniff_container};
#[cfg(target_os = "linux")]
pub use v4l2::V4l2Capture;
pub use video::{FRAME_RATES, ProbedMedia, PureVideoDecoder, probe_video};
