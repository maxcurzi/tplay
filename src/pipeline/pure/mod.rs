//! Pure-Rust media pipeline: HTTP/piped I/O, MKV/WebM and MP4/fMP4 demuxers,
//! video codecs (H.264, HEVC, VP9, AV1, MJPEG), YUV-to-RGB conversion, and
//! Linux V4L2 webcam capture.

pub(crate) mod container;
pub(crate) mod convert;
pub(crate) mod io;
pub(crate) mod mkv_demux;
pub(crate) mod mp4_demux;
#[cfg(target_os = "linux")]
pub(crate) mod v4l2;
pub(crate) mod video;
pub(crate) mod video_codec;

use crate::subtitle::SubtitleStore;
use std::sync::Arc;

/// Subtitle side-channel passed to [`crate::audio::pure_player::PureAudioPlayer`]
/// for audio-only MKV/WebM/MP4 files with embedded text subtitles.
pub(crate) struct PureAudioSubtitles {
    pub(crate) store: Arc<SubtitleStore>,
    pub(crate) tracks: Vec<container::SubtitleTrackInfo>,
}
