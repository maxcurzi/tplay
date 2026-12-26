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
    /// Failed to demux or decode video frames.
    #[error("{0}")]
    Decode(String),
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
    AudioSink, AudioTap, OpenedAudio, OutputState, PureAudioPlayer, PureAudioSource,
    PureAudioSubtitles, Wsola, probe_audio,
};
pub use container::{
    ColorInfo, ContainerKind, DemuxPacket, PacketStream, SubtitleFormat, SubtitleSink,
    SubtitleTrackInfo, VideoCodec, VideoDemuxer, VideoTrackInfo, sniff_container,
};
pub use io::{MediaInput, PipeStream, StopFn, is_http_url, is_loopback, is_stream_url};
pub use mkv_demux::{MkvDemuxer, MkvProbe};
pub use mp4_demux::{Mp4Demuxer, Mp4Probe, find_oversized_video_config_boxes};
#[cfg(target_os = "linux")]
pub use v4l2::V4l2Capture;
pub use video::{FRAME_RATES, PureVideoDecoder};
