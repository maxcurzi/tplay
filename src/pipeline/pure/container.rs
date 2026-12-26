//! Common container demuxer types shared by the pure-Rust MKV/WebM and MP4/fMP4
//! demuxers and audio-only subtitle pumping.

use crate::common::errors::MyError;
use crate::subtitle::{SubtitleEntry, SubtitleStore, parse_ass_dialogue, strip_formatting};
use std::time::Duration;

/// Video codecs supported by the pure-Rust backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoCodec {
    H264,
    Hevc,
    Vp9,
    Av1,
    Mjpeg,
}

/// Text subtitle encodings found inside MKV/WebM and MP4 containers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubtitleFormat {
    /// UTF-8 plain text (SRT / WebVTT / `S_TEXT/UTF8`).
    PlainText,
    /// Matroska `S_TEXT/ASS` / `S_TEXT/SSA` block (`ReadOrder,Layer,...,Text`).
    MkvAss,
    /// Full ASS `Dialogue:` line.
    #[allow(dead_code)]
    Ass,
    /// MP4 `tx3g` timed text (`u16` BE byte length prefix + UTF-8).
    MovText,
}

/// Metadata for the selected video stream in a container.
#[derive(Debug, Clone)]
pub(crate) struct VideoTrackInfo {
    pub(crate) track_id: u64,
    pub(crate) codec: VideoCodec,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) fps: f64,
    pub(crate) duration_secs: Option<f64>,
    pub(crate) start_offset_secs: Option<f64>,
    /// Container codec private data (`avcC`, `hvcC`, `vpcC`, `av1C`, etc.).
    pub(crate) extra_data: Vec<u8>,
}

/// Metadata for an embedded text subtitle track.
#[derive(Debug, Clone)]
pub(crate) struct SubtitleTrackInfo {
    pub(crate) container_track_id: u64,
    pub(crate) store_track_idx: usize,
    pub(crate) language: Option<String>,
    pub(crate) format: SubtitleFormat,
}

/// Which logical stream a demuxed packet belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PacketStream {
    Video,
    Subtitle {
        store_track_idx: usize,
        format: SubtitleFormat,
    },
}

/// A single compressed video or subtitle packet emitted by a [`VideoDemuxer`].
#[derive(Debug, Clone)]
pub(crate) struct DemuxPacket {
    pub(crate) stream: PacketStream,
    pub(crate) pts_secs: Option<f64>,
    pub(crate) duration_secs: Option<f64>,
    #[allow(dead_code)]
    pub(crate) is_keyframe: bool,
    pub(crate) data: Vec<u8>,
}

/// Trait implemented by pure-Rust container demuxers (MKV/WebM and MP4/fMP4).
pub(crate) trait VideoDemuxer: Send {
    fn video_info(&self) -> &VideoTrackInfo;
    fn subtitle_tracks(&self) -> &[SubtitleTrackInfo];
    /// Returns the next video or subtitle packet, or `Ok(None)` at EOF.
    fn next_packet(&mut self) -> Result<Option<DemuxPacket>, MyError>;
    /// Seeks to a keyframe at or before `target_abs_secs`.
    fn seek_keyframe(&mut self, target_abs_secs: f64) -> Result<bool, MyError>;
    /// Rewinds to the start of the media.
    fn reset(&mut self) -> Result<(), MyError>;
}

/// Parses a single subtitle packet and pushes it into `store`.
pub(crate) fn push_subtitle_packet(
    store: &SubtitleStore,
    format: SubtitleFormat,
    track_idx: usize,
    data: &[u8],
    start_secs: f64,
    duration_secs: Option<f64>,
) {
    let text = match format {
        SubtitleFormat::PlainText => {
            let raw = String::from_utf8_lossy(data);
            strip_formatting(&raw)
        }
        SubtitleFormat::MkvAss | SubtitleFormat::Ass => {
            let raw = String::from_utf8_lossy(data);
            parse_ass_dialogue(&raw)
        }
        SubtitleFormat::MovText => {
            if data.len() < 2 {
                return;
            }
            let text_len = u16::from_be_bytes([data[0], data[1]]) as usize;
            let end = 2usize.saturating_add(text_len).min(data.len());
            let raw = String::from_utf8_lossy(&data[2..end]);
            strip_formatting(&raw)
        }
    };
    if text.is_empty() {
        return;
    }
    let start = start_secs.max(0.0);
    let dur = duration_secs
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(5.0);
    let end = start + dur;
    if !start.is_finite() || !end.is_finite() || end <= start {
        return;
    }
    let (Ok(start_dur), Ok(end_dur)) = (
        Duration::try_from_secs_f64(start),
        Duration::try_from_secs_f64(end),
    ) else {
        return;
    };
    store.push_entry(
        track_idx,
        SubtitleEntry {
            start: start_dur,
            end: end_dur,
            text,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_push_subtitle_packet_formats() {
        let store = SubtitleStore::new(vec![Some("eng".into())]);
        store.set_enabled(true);

        push_subtitle_packet(
            &store,
            SubtitleFormat::PlainText,
            0,
            b"<i>Hello</i>\nworld",
            1.0,
            Some(2.0),
        );
        push_subtitle_packet(
            &store,
            SubtitleFormat::MkvAss,
            0,
            b"0,0,Default,,0,0,0,,{\\i1}ASS\\Nline{\\i0}",
            4.0,
            Some(2.0),
        );
        let mut mov_text = Vec::from(11u16.to_be_bytes());
        mov_text.extend_from_slice(b"Timed text!");
        push_subtitle_packet(
            &store,
            SubtitleFormat::MovText,
            0,
            &mov_text,
            7.0,
            Some(2.0),
        );

        assert_eq!(
            store
                .get_subtitle_at(Duration::from_secs_f64(1.5))
                .as_deref(),
            Some("Hello world")
        );
        assert_eq!(
            store
                .get_subtitle_at(Duration::from_secs_f64(4.5))
                .as_deref(),
            Some("ASS line")
        );
        assert_eq!(
            store
                .get_subtitle_at(Duration::from_secs_f64(7.5))
                .as_deref(),
            Some("Timed text!")
        );
    }

    #[test]
    fn test_push_subtitle_packet_ignores_overflow_timestamps() {
        let store = SubtitleStore::new(vec![Some("eng".into())]);
        store.set_enabled(true);

        push_subtitle_packet(
            &store,
            SubtitleFormat::PlainText,
            0,
            b"huge",
            1e30,
            Some(2.0),
        );
        push_subtitle_packet(
            &store,
            SubtitleFormat::PlainText,
            0,
            b"inf",
            f64::INFINITY,
            Some(2.0),
        );
        assert!(store.get_subtitle_at(Duration::from_secs(0)).is_none());
    }
}
