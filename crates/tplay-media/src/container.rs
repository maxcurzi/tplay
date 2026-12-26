//! Common container demuxer types, container sniffing, and the
//! [`SubtitleSink`] callback trait shared across demuxers and audio-only
//! subtitle pumping.

use crate::MediaError;

/// Container magic sniff result for pure-Rust video demuxing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerKind {
    Mkv,
    Mp4,
    Unknown,
}

/// Sniffs MKV/WebM vs MP4/MOV/fMP4 from leading bytes.
pub fn sniff_container(head: &[u8]) -> ContainerKind {
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return ContainerKind::Mkv;
    }
    if head.len() >= 8
        && matches!(
            &head[4..8],
            b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip" | b"styp"
        )
    {
        return ContainerKind::Mp4;
    }
    ContainerKind::Unknown
}

/// Video codecs supported by the pure-Rust backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Vp9,
    Av1,
    Mjpeg,
}

/// Text subtitle encodings found inside MKV/WebM and MP4 containers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleFormat {
    /// UTF-8 plain text (SRT / WebVTT / `S_TEXT/UTF8`).
    PlainText,
    /// Matroska `S_TEXT/ASS` / `S_TEXT/SSA` block (`ReadOrder,Layer,...,Text`).
    MkvAss,
    /// Full ASS `Dialogue:` line.
    Ass,
    /// MP4 `tx3g` timed text (`u16` BE byte length prefix + UTF-8).
    MovText,
}

/// How to turn the samples of a video into colors, as far as it is known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ColorInfo {
    pub full_range: Option<bool>,
    /// The matrix coefficients, by their number in ITU-T H.273.
    pub matrix: Option<u16>,
}

/// Metadata for the selected video stream in a container.
#[derive(Debug, Clone)]
pub struct VideoTrackInfo {
    pub track_id: u64,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    /// Pictures per second, or 0 if the container doesn't say.
    pub fps: f64,
    pub duration_secs: Option<f64>,
    /// When the first picture or sound starts, by the times in the file: 0 seconds
    /// for the viewer.
    pub start_secs: f64,
    pub color: ColorInfo,
    /// Container codec private data (`avcC`, `hvcC`, `vpcC`, `av1C`, etc.).
    pub extra_data: Vec<u8>,
}

/// Metadata for an embedded text subtitle track.
#[derive(Debug, Clone)]
pub struct SubtitleTrackInfo {
    pub container_track_id: u64,
    pub store_track_idx: usize,
    pub language: Option<String>,
    pub format: SubtitleFormat,
}

/// Which logical stream a demuxed packet belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketStream {
    Video,
    Subtitle {
        store_track_idx: usize,
        format: SubtitleFormat,
    },
}

/// A single compressed video or subtitle packet emitted by a [`VideoDemuxer`].
#[derive(Debug, Clone)]
pub struct DemuxPacket {
    pub stream: PacketStream,
    pub pts_secs: Option<f64>,
    pub duration_secs: Option<f64>,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
}

/// Consumer-supplied sink receiving raw embedded subtitle packets.
pub trait SubtitleSink: Send + Sync {
    /// Pushes one raw subtitle packet belonging to logical track `track_idx`.
    fn push_packet(
        &self,
        track_idx: usize,
        format: SubtitleFormat,
        data: &[u8],
        start_secs: f64,
        duration_secs: Option<f64>,
    );
    /// Clears queued subtitle entries (e.g., on reset/loop).
    fn clear(&self);
}

/// Trait implemented by pure-Rust container demuxers (MKV/WebM and MP4/fMP4).
pub trait VideoDemuxer: Send {
    fn video_info(&self) -> &VideoTrackInfo;
    fn subtitle_tracks(&self) -> &[SubtitleTrackInfo];
    /// Returns the next video or subtitle packet, or `Ok(None)` at EOF.
    fn next_packet(&mut self) -> Result<Option<DemuxPacket>, MediaError>;
    /// Seeks to a keyframe at or before `target_abs_secs`.
    fn seek_keyframe(&mut self, target_abs_secs: f64) -> Result<bool, MediaError>;
    /// Rewinds to the start of the media. After an error it is still where it was.
    fn reset(&mut self) -> Result<(), MediaError>;
}
