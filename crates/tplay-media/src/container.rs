//! Common container demuxer types and the
//! [`SubtitleSink`] callback trait shared across demuxers and audio-only
//! subtitle pumping.

use crate::MediaError;
use symphonia_core::codecs::audio::AudioCodecParameters;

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
    /// UTF-8 plain text (SRT / `S_TEXT/UTF8`).
    PlainText,
    /// Matroska `S_TEXT/ASS` / `S_TEXT/SSA` block (`ReadOrder,Layer,...,Text`).
    MkvAss,
    /// Full ASS `Dialogue:` line.
    Ass,
    /// WebM `D_WEBVTT`: a line with the name of the cue, one with its settings, and the
    /// text.
    WebVtt,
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
    Sound,
    Subtitle {
        store_track_idx: usize,
        format: SubtitleFormat,
    },
}

/// A single compressed packet of a container.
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

/// Metadata for a sound track.
#[derive(Debug, Clone)]
pub(crate) struct SoundTrackInfo {
    pub(crate) track_id: u64,
    /// Its codec, as the container calls it.
    pub(crate) codec: String,
    /// The file wants this one to be played.
    pub(crate) is_default: bool,
    /// What a decoder needs to know. `None` if it isn't a codec that there is one for.
    pub(crate) params: Option<AudioCodecParameters>,
}

/// What reads the sound of a container that can also have a video: that has the same
/// times as here.
pub(crate) trait SoundDemuxer: Send {
    fn sound_tracks(&self) -> &[SoundTrackInfo];
    fn subtitle_tracks(&self) -> &[SubtitleTrackInfo];
    /// Chooses the track to read, before the first packet.
    fn play(&mut self, track_id: u64, with_subtitles: bool) -> Result<(), MediaError>;
    /// The time in the file that is 0 seconds for the viewer.
    fn start_secs(&self) -> f64;
    fn duration_secs(&self) -> Option<f64>;
    /// Takes the pictures that belong to the music, such as its cover.
    fn pictures(&mut self) -> Vec<Vec<u8>>;
    /// Returns the next sound or subtitle packet, or `Ok(None)` at the end.
    fn next_packet(&mut self) -> Result<Option<DemuxPacket>, MediaError>;
    /// Goes to a packet at or before `target_abs_secs`.
    fn seek(&mut self, target_abs_secs: f64) -> Result<bool, MediaError>;
}
