//! Pure-Rust EBML / Matroska / WebM container demuxer.
//!
//! Designed for local files, HTTP byte-range streams, and growing pipes (never
//! calls `SeekFrom::End`). Supports `Cues`-based keyframe seeking, Xiph/EBML/
//! fixed lacing, video codec private data, audio track detection, and embedded
//! text subtitles (`S_TEXT/UTF8`, `S_TEXT/ASS`, `S_TEXT/SSA`, `S_TEXT/WEBVTT`).

use crate::container::{
    ColorInfo, DemuxPacket, PacketStream, SubtitleFormat, SubtitleTrackInfo, VideoCodec,
    VideoDemuxer, VideoTrackInfo,
};
use crate::io::MediaInput;
use crate::{ERROR_OPENING_VIDEO, MediaError};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Seek, SeekFrom};

// EBML / Matroska element IDs (raw big-endian integers including marker bit).
const ID_EBML: u32 = 0x1A45_DFA3;
const ID_DOC_TYPE: u32 = 0x4282;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_SEEK_HEAD: u32 = 0x114D_9B74;
const ID_SEEK: u32 = 0x4DBB;
const ID_SEEK_ID: u32 = 0x53AB;
const ID_SEEK_POSITION: u32 = 0x53AC;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u32 = 0x2AD7_B1;
const ID_DURATION: u32 = 0x4489;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_DEFAULT_DURATION: u32 = 0x23E3_83;
const ID_LANGUAGE: u32 = 0x22B5_9C;
const ID_LANGUAGE_BCP47: u32 = 0x22B5_9D;
const ID_VIDEO: u32 = 0xE0;
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;
const ID_COLOUR: u32 = 0x55B0;
const ID_MATRIX_COEFFICIENTS: u32 = 0x55B1;
const ID_RANGE: u32 = 0x55B9;
const ID_CONTENT_ENCODINGS: u32 = 0x6D80;
const ID_CONTENT_ENCODING: u32 = 0x6240;
const ID_CONTENT_ENCODING_SCOPE: u32 = 0x5032;
const ID_CONTENT_COMPRESSION: u32 = 0x5034;
const ID_CONTENT_COMP_ALGO: u32 = 0x4254;
const ID_CONTENT_COMP_SETTINGS: u32 = 0x4255;
const ID_CUES: u32 = 0x1C53_BB6B;
const ID_CUE_POINT: u32 = 0xBB;
const ID_CUE_TIME: u32 = 0xB3;
const ID_CUE_TRACK_POSITIONS: u32 = 0xB7;
const ID_CUE_TRACK: u32 = 0xF7;
const ID_CUE_CLUSTER_POSITION: u32 = 0xF1;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_CLUSTER_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;
const ID_BLOCK_GROUP: u32 = 0xA0;
const ID_BLOCK: u32 = 0xA1;
const ID_BLOCK_DURATION: u32 = 0x9B;
const ID_REFERENCE_BLOCK: u32 = 0xFB;

const TRACK_TYPE_VIDEO: u64 = 1;
const TRACK_TYPE_AUDIO: u64 = 2;
const TRACK_TYPE_SUBTITLE: u64 = 0x11;

const MAX_HEADER_ELEMENT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SMALL_ELEMENT_BYTES: u64 = 64 * 1024;
const MAX_BLOCK_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
struct MkvTrack {
    number: u64,
    track_type: u64,
    codec_id: String,
    codec_private: Vec<u8>,
    default_duration_ns: Option<u64>,
    language: Option<String>,
    pixel_width: u32,
    pixel_height: u32,
    color: ColorInfo,
    /// Whether its frames are stored as they are, or only without `stripped`.
    readable: bool,
    stripped: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
struct CueEntry {
    time_ticks: u64,
    track: u64,
    cluster_pos: u64,
}

/// Container probe summary for MKV/WebM files.
pub struct MkvProbe {
    pub has_video: bool,
    pub has_audio: bool,
    /// For each sound track, by its number, the time in the file that is 0 for the
    /// viewer: see [`VideoTrackInfo::start_secs`].
    pub sound_start_secs: HashMap<u32, f64>,
    pub demuxer: Option<MkvDemuxer>,
}

/// Pure-Rust Matroska / WebM demuxer.
pub struct MkvDemuxer {
    reader: MediaInput,
    pos: u64,
    segment_end: Option<u64>,
    first_cluster_pos: u64,
    /// The time of the first cluster.
    first_cluster_ticks: Option<u64>,
    timestamp_scale_ns: u64,
    video_default_duration_ns: Option<u64>,
    video_info: VideoTrackInfo,
    subtitle_tracks: Vec<SubtitleTrackInfo>,
    subtitle_map: HashMap<u64, (usize, SubtitleFormat)>,
    /// What every frame of a track begins with, left out to save space.
    stripped: HashMap<u64, Vec<u8>>,
    cues: Vec<CueEntry>,
    cluster_end: Option<u64>,
    cluster_ts_ticks: u64,
    pending: VecDeque<DemuxPacket>,
    eof: bool,
}

impl MkvDemuxer {
    /// Opens an MKV/WebM container and classifies its tracks.
    pub fn probe(mut reader: MediaInput) -> Result<MkvProbe, MediaError> {
        let mut pos = 0u64;
        let ebml_hdr = read_element_header(&mut reader, &mut pos)
            .map_err(|e| MediaError::Open(format!("{ERROR_OPENING_VIDEO}: {e}")))?
            .ok_or_else(|| MediaError::Open(format!("{ERROR_OPENING_VIDEO}: empty file")))?;
        if ebml_hdr.id != ID_EBML {
            return Err(MediaError::Open(format!(
                "{ERROR_OPENING_VIDEO}: not a Matroska/WebM file"
            )));
        }
        let ebml_end = ebml_hdr
            .size
            .map(|s| pos.saturating_add(s))
            .ok_or_else(|| MediaError::Open(format!("{ERROR_OPENING_VIDEO}: unsized EBML")))?;
        let doc_type = parse_ebml_doc_type(&mut reader, &mut pos, ebml_end)?;
        if !matches!(doc_type.as_str(), "matroska" | "webm") {
            return Err(MediaError::Open(format!(
                "{ERROR_OPENING_VIDEO}: unsupported Matroska docType {doc_type:?}"
            )));
        }
        if pos < ebml_end {
            let rem = ebml_end - pos;
            skip_bytes(&mut reader, &mut pos, rem)?;
        }

        // Find Segment element.
        let seg_hdr = loop {
            match read_element_header(&mut reader, &mut pos)? {
                Some(h) if h.id == ID_SEGMENT => break h,
                Some(h) => {
                    let Some(s) = h.size else {
                        return Err(MediaError::Open(format!(
                            "{ERROR_OPENING_VIDEO}: missing Matroska Segment"
                        )));
                    };
                    skip_bytes(&mut reader, &mut pos, s)?;
                }
                None => {
                    return Err(MediaError::Open(format!(
                        "{ERROR_OPENING_VIDEO}: missing Matroska Segment"
                    )));
                }
            }
        };
        let segment_data_offset = pos;
        let segment_end = seg_hdr.size.map(|s| segment_data_offset.saturating_add(s));

        let mut timestamp_scale_ns = 1_000_000u64; // Matroska default: 1 ms
        let mut raw_duration: Option<f64> = None;
        let mut tracks: Vec<MkvTrack> = Vec::new();
        let mut cues: Vec<CueEntry> = Vec::new();
        let mut seek_positions: Vec<(u32, u64)> = Vec::new();
        let mut first_cluster_pos: Option<u64> = None;
        // Where the first cluster ends, if known, while the reader is at its start.
        let mut in_first_cluster: Option<Option<u64>> = None;

        // Parse top-level Segment headers until the first Cluster.
        while segment_end.is_none_or(|end| pos < end) {
            let elem_start = pos;
            let Some(hdr) = read_element_header(&mut reader, &mut pos)? else {
                break;
            };
            match hdr.id {
                ID_SEEK_HEAD => {
                    if let Some(s) = hdr.size.filter(|&s| s <= MAX_HEADER_ELEMENT_BYTES) {
                        let end = pos.saturating_add(s);
                        let mut found = parse_seek_head(&mut reader, &mut pos, end)?;
                        seek_positions.append(&mut found);
                        if pos < end {
                            let rem = end - pos;
                            skip_bytes(&mut reader, &mut pos, rem)?;
                        }
                    } else if let Some(s) = hdr.size {
                        skip_bytes(&mut reader, &mut pos, s)?;
                    }
                }
                ID_INFO => {
                    if let Some(s) = hdr.size.filter(|&s| s <= MAX_HEADER_ELEMENT_BYTES) {
                        let end = pos.saturating_add(s);
                        let (scale, dur) = parse_info(&mut reader, &mut pos, end)?;
                        timestamp_scale_ns = scale;
                        raw_duration = dur;
                        if pos < end {
                            let rem = end - pos;
                            skip_bytes(&mut reader, &mut pos, rem)?;
                        }
                    } else if let Some(s) = hdr.size {
                        skip_bytes(&mut reader, &mut pos, s)?;
                    }
                }
                ID_TRACKS => {
                    if let Some(s) = hdr.size.filter(|&s| s <= MAX_HEADER_ELEMENT_BYTES) {
                        let end = pos.saturating_add(s);
                        tracks = parse_tracks(&mut reader, &mut pos, end)?;
                        if pos < end {
                            let rem = end - pos;
                            skip_bytes(&mut reader, &mut pos, rem)?;
                        }
                    } else if let Some(s) = hdr.size {
                        skip_bytes(&mut reader, &mut pos, s)?;
                    }
                }
                ID_CUES => {
                    if let Some(s) = hdr.size.filter(|&s| s <= MAX_HEADER_ELEMENT_BYTES) {
                        let end = pos.saturating_add(s);
                        cues = parse_cues(&mut reader, &mut pos, end, segment_data_offset)?;
                        if pos < end {
                            let rem = end - pos;
                            skip_bytes(&mut reader, &mut pos, rem)?;
                        }
                    } else if let Some(s) = hdr.size {
                        skip_bytes(&mut reader, &mut pos, s)?;
                    }
                }
                ID_CLUSTER => {
                    first_cluster_pos = Some(elem_start);
                    in_first_cluster = Some(hdr.size.map(|s| pos.saturating_add(s)));
                    break;
                }
                _ => {
                    if let Some(s) = hdr.size {
                        skip_bytes(&mut reader, &mut pos, s)?;
                    } else {
                        break;
                    }
                }
            }
        }

        // Best-effort jump to Cues if SeekHead advertised one and we are seekable.
        if cues.is_empty() && reader.is_seekable() {
            if let Some((_, rel)) = seek_positions.iter().find(|(id, _)| *id == ID_CUES) {
                let target = segment_data_offset.saturating_add(*rel);
                if reader.seek(SeekFrom::Start(target)).is_ok() {
                    let mut cue_pos = target;
                    if let Ok(Some(hdr)) = read_element_header(&mut reader, &mut cue_pos) {
                        if hdr.id == ID_CUES {
                            if let Some(s) = hdr.size.filter(|&s| s <= MAX_HEADER_ELEMENT_BYTES) {
                                let end = cue_pos.saturating_add(s);
                                if let Ok(parsed) =
                                    parse_cues(&mut reader, &mut cue_pos, end, segment_data_offset)
                                {
                                    cues = parsed;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Best-effort Info / Tracks via SeekHead if missing before the first cluster.
        if tracks.is_empty() && reader.is_seekable() {
            if let Some((_, rel)) = seek_positions.iter().find(|(id, _)| *id == ID_TRACKS) {
                let target = segment_data_offset.saturating_add(*rel);
                if reader.seek(SeekFrom::Start(target)).is_ok() {
                    let mut tpos = target;
                    if let Ok(Some(hdr)) = read_element_header(&mut reader, &mut tpos) {
                        if hdr.id == ID_TRACKS {
                            if let Some(s) = hdr.size.filter(|&s| s <= MAX_HEADER_ELEMENT_BYTES) {
                                let end = tpos.saturating_add(s);
                                if let Ok(parsed) = parse_tracks(&mut reader, &mut tpos, end) {
                                    tracks = parsed;
                                }
                            }
                        }
                    }
                }
            }
        }

        let has_audio = tracks.iter().any(|t| t.track_type == TRACK_TYPE_AUDIO);
        let video_track = tracks.iter().find(|t| {
            t.track_type == TRACK_TYPE_VIDEO && t.readable && map_video_codec(&t.codec_id).is_some()
        });
        let has_video = tracks.iter().any(|t| t.track_type == TRACK_TYPE_VIDEO);

        let Some(vt) = video_track.cloned() else {
            return Ok(MkvProbe {
                has_video,
                has_audio,
                sound_start_secs: HashMap::new(),
                demuxer: None,
            });
        };
        let codec = map_video_codec(&vt.codec_id).expect("checked above");
        let first_cluster = first_cluster_pos.unwrap_or(segment_data_offset);
        let mut cluster_end = None;
        match (
            reader.seek(SeekFrom::Start(first_cluster)),
            in_first_cluster,
        ) {
            (Ok(start), _) => pos = start,
            // A server that sends the file only from the start, for example. The
            // jumps above need seeking, so the reader is still where it was.
            (Err(_), Some(end)) if !reader.is_seekable() => cluster_end = end,
            (Err(e), _) => return Err(e.into()),
        }

        let fps = vt
            .default_duration_ns
            .filter(|&ns| ns > 0)
            .map_or(0.0, |ns| 1_000_000_000.0 / ns as f64);
        let duration_secs = raw_duration
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| d * timestamp_scale_ns as f64 / 1_000_000_000.0);

        let width = vt.pixel_width;
        let height = vt.pixel_height;

        let mut subtitle_tracks = Vec::new();
        let mut subtitle_map = HashMap::new();
        for t in &tracks {
            if t.track_type != TRACK_TYPE_SUBTITLE || !t.readable {
                continue;
            }
            let Some(format) = map_subtitle_format(&t.codec_id) else {
                continue;
            };
            let idx = subtitle_tracks.len();
            subtitle_tracks.push(SubtitleTrackInfo {
                container_track_id: t.number,
                store_track_idx: idx,
                language: t.language.clone(),
                format,
            });
            subtitle_map.insert(t.number, (idx, format));
        }

        cues.sort_by_key(|c| c.time_ticks);

        let stripped = (tracks.iter())
            .filter(|t| !t.stripped.is_empty())
            .map(|t| (t.number, t.stripped.clone()))
            .collect();
        let mut demuxer = MkvDemuxer {
            reader,
            pos,
            segment_end,
            first_cluster_pos: first_cluster,
            first_cluster_ticks: None,
            timestamp_scale_ns,
            video_default_duration_ns: vt.default_duration_ns.filter(|&ns| ns > 0),
            video_info: VideoTrackInfo {
                track_id: vt.number,
                codec,
                width,
                height,
                fps,
                duration_secs,
                start_secs: 0.0,
                color: vt.color,
                extra_data: vt.codec_private,
            },
            subtitle_tracks,
            subtitle_map,
            stripped,
            cues,
            cluster_end,
            cluster_ts_ticks: 0,
            pending: VecDeque::new(),
            eof: false,
        };

        // Clusters begin with the time of their first picture or sound, or earlier.
        // (An error here comes up again, or costs a packet, when it is played.)
        while demuxer.first_cluster_ticks.is_none() && demuxer.pending.is_empty() {
            match demuxer.read_element() {
                Ok(true) => {}
                Ok(false) | Err(_) => break,
            }
        }
        let start_ticks = demuxer.first_cluster_ticks.unwrap_or(0);
        let start_secs = demuxer.ticks_to_secs(start_ticks.into());
        demuxer.video_info.start_secs = start_secs;
        let sound_start_secs = (tracks.iter())
            .filter(|t| t.track_type == TRACK_TYPE_AUDIO)
            .map(|t| (t.number as u32, start_secs))
            .collect();

        Ok(MkvProbe {
            has_video: true,
            has_audio,
            sound_start_secs,
            demuxer: Some(demuxer),
        })
    }

    fn ticks_to_secs(&self, ticks: i128) -> f64 {
        ticks as f64 * self.timestamp_scale_ns as f64 / 1_000_000_000.0
    }

    fn secs_to_ticks(&self, secs: f64) -> u64 {
        if !secs.is_finite() || secs <= 0.0 {
            return 0;
        }
        (secs * 1_000_000_000.0 / self.timestamp_scale_ns.max(1) as f64).round() as u64
    }

    fn queue_block(&mut self, block: &[u8], block_duration_ticks: Option<u64>, is_keyframe: bool) {
        let Some((track_num, hdr_len)) = read_vint_slice(block) else {
            return;
        };
        if block.len() < hdr_len + 3 {
            return;
        }
        let rel_ts = i16::from_be_bytes([block[hdr_len], block[hdr_len + 1]]) as i128;
        let flags = block[hdr_len + 2];
        let payload = &block[hdr_len + 3..];
        let is_video = track_num == self.video_info.track_id;
        let sub_info = self.subtitle_map.get(&track_num).copied();
        if !is_video && sub_info.is_none() {
            return;
        }
        let lacing = (flags >> 1) & 0x03;
        let frames = match parse_laced_frames(payload, lacing) {
            Some(f) => f,
            None => return,
        };
        let pts_ticks = self.cluster_ts_ticks as i128 + rel_ts;
        let pts_secs = self.ticks_to_secs(pts_ticks);
        let duration_secs = block_duration_ticks.map(|d| self.ticks_to_secs(d as i128));
        let frame_count = frames.len();
        let frame_duration_secs = if frame_count > 1 {
            duration_secs.map(|d| d / frame_count as f64).or_else(|| {
                is_video
                    .then_some(self.video_default_duration_ns)?
                    .map(|ns| ns as f64 / 1_000_000_000.0)
            })
        } else {
            duration_secs
        };
        let step_secs = if frame_count > 1 {
            frame_duration_secs.unwrap_or(0.0)
        } else {
            0.0
        };
        let stream = if is_video {
            PacketStream::Video
        } else {
            let (store_track_idx, format) = sub_info.expect("checked above");
            PacketStream::Subtitle {
                store_track_idx,
                format,
            }
        };
        for (idx, mut frame_data) in frames.into_iter().enumerate() {
            if let Some(start) = self.stripped.get(&track_num) {
                frame_data.splice(..0, start.iter().copied());
            }
            self.pending.push_back(DemuxPacket {
                stream,
                pts_secs: Some(pts_secs + idx as f64 * step_secs),
                duration_secs: frame_duration_secs,
                is_keyframe,
                data: frame_data,
            });
        }
    }

    fn find_cluster_before(&mut self, target_ticks: u64) -> Result<u64, MediaError> {
        // Prefer cues matching the video track; otherwise use any cue point.
        let video_id = self.video_info.track_id;
        let cue = self
            .cues
            .iter()
            .rev()
            .find(|c| c.track == video_id && c.time_ticks <= target_ticks)
            .or_else(|| {
                self.cues
                    .iter()
                    .rev()
                    .find(|c| c.time_ticks <= target_ticks)
            });
        if let Some(cue) = cue {
            return Ok(cue.cluster_pos);
        }

        // Fallback: scan cluster headers linearly from the first cluster.
        if self
            .reader
            .seek(SeekFrom::Start(self.first_cluster_pos))
            .is_err()
        {
            return Ok(self.first_cluster_pos);
        }
        // Decoding can start only at a cluster whose video starts with a keyframe.
        let mut scan_pos = self.first_cluster_pos;
        let mut best_cluster = self.first_cluster_pos;
        while self.segment_end.is_none_or(|end| scan_pos < end) {
            let cluster_start = scan_pos;
            let Ok(Some(hdr)) = read_element_header(&mut self.reader, &mut scan_pos) else {
                break;
            };
            if hdr.id != ID_CLUSTER {
                let Some(s) = hdr.size else { break };
                if skip_bytes(&mut self.reader, &mut scan_pos, s).is_err() {
                    break;
                }
                continue;
            }
            let next_cluster = hdr.size.map(|s| scan_pos.saturating_add(s));
            // Peek the cluster timestamp (usually the very first child), and
            // whether the first video block is a keyframe.
            let mut ts = None;
            let mut starts_with_keyframe = false;
            let limit = next_cluster.unwrap_or(scan_pos.saturating_add(4096));
            while scan_pos < limit {
                let Ok(Some(ch)) = read_element_header(&mut self.reader, &mut scan_pos) else {
                    break;
                };
                if ch.id == ID_CLUSTER_TIMESTAMP {
                    if let Some(s) = ch.size.filter(|&s| s <= 8) {
                        ts = read_uint(&mut self.reader, &mut scan_pos, s).ok();
                    }
                    if ts.is_none_or(|t| t > target_ticks) {
                        break;
                    }
                    continue;
                }
                let Some(s) = ch.size else { break };
                if matches!(ch.id, ID_SIMPLE_BLOCK | ID_BLOCK_GROUP) {
                    let Ok(keyframe) = self.peek_video_keyframe(ch.id, &mut scan_pos, s) else {
                        break;
                    };
                    if let Some(keyframe) = keyframe {
                        starts_with_keyframe = keyframe;
                        break;
                    }
                    continue;
                }
                if skip_bytes(&mut self.reader, &mut scan_pos, s).is_err() {
                    break;
                }
            }
            if let Some(t) = ts {
                if t > target_ticks {
                    break;
                }
                if starts_with_keyframe {
                    best_cluster = cluster_start;
                }
            }
            let Some(next) = next_cluster else { break };
            if self.reader.seek(SeekFrom::Start(next)).is_err() {
                break;
            }
            scan_pos = next;
        }
        Ok(best_cluster)
    }

    /// Skips a block or block group of `size` bytes. Returns whether it is a
    /// keyframe if it belongs to the video track.
    fn peek_video_keyframe(
        &mut self,
        id: u32,
        pos: &mut u64,
        size: u64,
    ) -> Result<Option<bool>, MediaError> {
        // Track number, relative timestamp and flags.
        const BLOCK_HEADER: u64 = 8 + 3;
        let end = pos.saturating_add(size);
        let mut head = Vec::new();
        let mut has_reference = false;
        if id == ID_SIMPLE_BLOCK {
            head = read_exact_vec(&mut self.reader, pos, size.min(BLOCK_HEADER) as usize)?;
        } else {
            while *pos < end {
                let Some(ch) = read_element_header(&mut self.reader, pos)? else {
                    break;
                };
                let Some(s) = ch.size else { break };
                let ch_end = pos.saturating_add(s);
                match ch.id {
                    ID_BLOCK => {
                        let len = s.min(BLOCK_HEADER) as usize;
                        head = read_exact_vec(&mut self.reader, pos, len)?;
                    }
                    ID_REFERENCE_BLOCK => has_reference = true,
                    _ => {}
                }
                skip_bytes(&mut self.reader, pos, ch_end.saturating_sub(*pos))?;
            }
        }
        skip_bytes(&mut self.reader, pos, end.saturating_sub(*pos))?;
        let Some((track, len)) = read_vint_slice(&head) else {
            return Ok(None);
        };
        let flagged = head.get(len + 2).is_some_and(|flags| flags & 0x80 != 0);
        let keyframe = if id == ID_SIMPLE_BLOCK {
            flagged
        } else {
            !has_reference
        };
        Ok((track == self.video_info.track_id).then_some(keyframe))
    }

    /// Reads the next element, and queues what is in it. False at the end.
    fn read_element(&mut self) -> Result<bool, MediaError> {
        if self.eof {
            return Ok(false);
        }
        if let Some(end) = self.cluster_end {
            if self.pos >= end {
                self.cluster_end = None;
            }
        }
        if self.segment_end.is_some_and(|end| self.pos >= end) {
            self.eof = true;
            return Ok(false);
        }

        let Some(hdr) = read_element_header(&mut self.reader, &mut self.pos)? else {
            self.eof = true;
            return Ok(false);
        };
        match hdr.id {
            ID_CLUSTER => {
                self.cluster_end = hdr.size.map(|s| self.pos.saturating_add(s));
                self.cluster_ts_ticks = 0;
            }
            ID_CLUSTER_TIMESTAMP => {
                if let Some(s) = hdr.size.filter(|&s| s <= 8) {
                    self.cluster_ts_ticks = read_uint(&mut self.reader, &mut self.pos, s)?;
                    self.first_cluster_ticks
                        .get_or_insert(self.cluster_ts_ticks);
                } else if let Some(s) = hdr.size {
                    skip_bytes(&mut self.reader, &mut self.pos, s)?;
                }
            }
            ID_SIMPLE_BLOCK => {
                if let Some(s) = hdr.size.filter(|&s| s <= MAX_BLOCK_BYTES) {
                    let block = read_exact_vec(&mut self.reader, &mut self.pos, s as usize)?;
                    let is_key = read_vint_slice(&block)
                        .and_then(|(_, len)| block.get(len + 2))
                        .is_some_and(|flags| flags & 0x80 != 0);
                    self.queue_block(&block, None, is_key);
                } else if let Some(s) = hdr.size {
                    skip_bytes(&mut self.reader, &mut self.pos, s)?;
                }
            }
            ID_BLOCK_GROUP => {
                if let Some(s) = hdr.size.filter(|&s| s <= MAX_BLOCK_BYTES) {
                    let end = self.pos.saturating_add(s);
                    let mut block_data: Option<Vec<u8>> = None;
                    let mut duration: Option<u64> = None;
                    let mut has_ref = false;
                    while self.pos < end {
                        let Some(ch) = read_element_header(&mut self.reader, &mut self.pos)? else {
                            break;
                        };
                        match ch.id {
                            ID_BLOCK => {
                                if let Some(bs) = ch.size.filter(|&bs| bs <= MAX_BLOCK_BYTES) {
                                    block_data = Some(read_exact_vec(
                                        &mut self.reader,
                                        &mut self.pos,
                                        bs as usize,
                                    )?);
                                } else if let Some(bs) = ch.size {
                                    skip_bytes(&mut self.reader, &mut self.pos, bs)?;
                                }
                            }
                            ID_BLOCK_DURATION => {
                                if let Some(ds) = ch.size.filter(|&ds| ds <= 8) {
                                    duration =
                                        Some(read_uint(&mut self.reader, &mut self.pos, ds)?);
                                } else if let Some(ds) = ch.size {
                                    skip_bytes(&mut self.reader, &mut self.pos, ds)?;
                                }
                            }
                            ID_REFERENCE_BLOCK => {
                                has_ref = true;
                                if let Some(rs) = ch.size {
                                    skip_bytes(&mut self.reader, &mut self.pos, rs)?;
                                }
                            }
                            _ => {
                                if let Some(os) = ch.size {
                                    skip_bytes(&mut self.reader, &mut self.pos, os)?;
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                    if self.pos < end {
                        let rem = end - self.pos;
                        skip_bytes(&mut self.reader, &mut self.pos, rem)?;
                    }
                    if let Some(block) = block_data {
                        self.queue_block(&block, duration, !has_ref);
                    }
                } else if let Some(s) = hdr.size {
                    skip_bytes(&mut self.reader, &mut self.pos, s)?;
                }
            }
            _ => {
                if let Some(s) = hdr.size {
                    skip_bytes(&mut self.reader, &mut self.pos, s)?;
                } else {
                    self.eof = true;
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

impl VideoDemuxer for MkvDemuxer {
    fn video_info(&self) -> &VideoTrackInfo {
        &self.video_info
    }

    fn subtitle_tracks(&self) -> &[SubtitleTrackInfo] {
        &self.subtitle_tracks
    }

    fn next_packet(&mut self) -> Result<Option<DemuxPacket>, MediaError> {
        loop {
            if let Some(pkt) = self.pending.pop_front() {
                return Ok(Some(pkt));
            }
            if !self.read_element()? {
                return Ok(None);
            }
        }
    }

    fn seek_keyframe(&mut self, target_abs_secs: f64) -> Result<bool, MediaError> {
        let target_ticks = self.secs_to_ticks(target_abs_secs);
        let cluster_pos = if target_ticks == 0 {
            self.first_cluster_pos
        } else {
            self.find_cluster_before(target_ticks)?
        };
        if self.reader.seek(SeekFrom::Start(cluster_pos)).is_err() {
            return Ok(false);
        }
        self.pos = cluster_pos;
        self.cluster_end = None;
        self.cluster_ts_ticks = 0;
        self.pending.clear();
        self.eof = false;
        Ok(true)
    }

    fn reset(&mut self) -> Result<(), MediaError> {
        if self.seek_keyframe(0.0)? {
            Ok(())
        } else {
            Err(MediaError::Open("this stream can't be rewound".into()))
        }
    }
}

fn map_video_codec(codec_id: &str) -> Option<VideoCodec> {
    match codec_id {
        "V_MPEG4/ISO/AVC" => Some(VideoCodec::H264),
        "V_MPEGH/ISO/HEVC" => Some(VideoCodec::Hevc),
        "V_VP9" => Some(VideoCodec::Vp9),
        "V_AV1" => Some(VideoCodec::Av1),
        "V_MJPEG" => Some(VideoCodec::Mjpeg),
        _ => None,
    }
}

fn map_subtitle_format(codec_id: &str) -> Option<SubtitleFormat> {
    match codec_id {
        "S_TEXT/UTF8" | "S_TEXT/WEBVTT" => Some(SubtitleFormat::PlainText),
        "S_TEXT/ASS" | "S_TEXT/SSA" => Some(SubtitleFormat::MkvAss),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
struct ElementHeader {
    id: u32,
    /// `None` means unknown/streaming size (all 1s in VINT).
    size: Option<u64>,
}

fn read_byte<R: Read>(r: &mut R, pos: &mut u64) -> Result<Option<u8>, MediaError> {
    let mut b = [0u8; 1];
    loop {
        match r.read(&mut b) {
            Ok(0) => return Ok(None),
            Ok(1) => {
                *pos += 1;
                return Ok(Some(b[0]));
            }
            Ok(_) => unreachable!(),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(MediaError::from(e)),
        }
    }
}

fn read_exact_vec<R: Read>(r: &mut R, pos: &mut u64, len: usize) -> Result<Vec<u8>, MediaError> {
    let mut buf = vec![0u8; len];
    let mut done = 0;
    while done < len {
        match r.read(&mut buf[done..]) {
            Ok(0) => {
                return Err(MediaError::from(io::Error::from(
                    io::ErrorKind::UnexpectedEof,
                )));
            }
            Ok(n) => {
                done += n;
                *pos += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(MediaError::from(e)),
        }
    }
    Ok(buf)
}

fn skip_bytes<R: Read + Seek>(r: &mut R, pos: &mut u64, mut len: u64) -> Result<(), MediaError> {
    if len == 0 {
        return Ok(());
    }
    let offset = i64::try_from(len).map_err(|_| io::Error::from(io::ErrorKind::UnexpectedEof))?;
    if let Ok(new_pos) = r.seek(SeekFrom::Current(offset)) {
        *pos = new_pos;
        return Ok(());
    }
    let mut scratch = [0u8; 8192];
    while len > 0 {
        let take = len.min(scratch.len() as u64) as usize;
        match r.read(&mut scratch[..take]) {
            Ok(0) => {
                return Err(MediaError::from(io::Error::from(
                    io::ErrorKind::UnexpectedEof,
                )));
            }
            Ok(n) => {
                len -= n as u64;
                *pos += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(MediaError::from(e)),
        }
    }
    Ok(())
}

fn read_element_header<R: Read>(
    r: &mut R,
    pos: &mut u64,
) -> Result<Option<ElementHeader>, MediaError> {
    let Some(first_id) = read_byte(r, pos)? else {
        return Ok(None);
    };
    let id_len = first_id.leading_zeros() as usize + 1;
    if id_len > 4 {
        return Err(MediaError::Open(
            "invalid EBML element ID length".to_string(),
        ));
    }
    let mut id = first_id as u32;
    if id_len > 1 {
        let rest = read_exact_vec(r, pos, id_len - 1)?;
        for b in rest {
            id = (id << 8) | b as u32;
        }
    }

    let Some(first_sz) = read_byte(r, pos)? else {
        return Err(MediaError::from(io::Error::from(
            io::ErrorKind::UnexpectedEof,
        )));
    };
    let sz_len = first_sz.leading_zeros() as usize + 1;
    if sz_len > 8 {
        return Err(MediaError::Open(
            "invalid EBML element size length".to_string(),
        ));
    }
    let mask = if sz_len == 8 { 0 } else { 0xFFu8 >> sz_len };
    let mut val = (first_sz & mask) as u64;
    let unknown_val = (1u64 << (7 * sz_len)) - 1;
    if sz_len > 1 {
        let rest = read_exact_vec(r, pos, sz_len - 1)?;
        for b in rest {
            val = (val << 8) | b as u64;
        }
    }
    let size = (val != unknown_val).then_some(val);
    Ok(Some(ElementHeader { id, size }))
}

fn read_uint<R: Read>(r: &mut R, pos: &mut u64, len: u64) -> Result<u64, MediaError> {
    let bytes = read_exact_vec(r, pos, len as usize)?;
    let mut v = 0u64;
    for b in bytes {
        v = (v << 8) | b as u64;
    }
    Ok(v)
}

fn read_float<R: Read>(r: &mut R, pos: &mut u64, len: u64) -> Result<f64, MediaError> {
    let bytes = read_exact_vec(r, pos, len as usize)?;
    match bytes.as_slice() {
        [a, b, c, d] => Ok(f32::from_be_bytes([*a, *b, *c, *d]) as f64),
        [a, b, c, d, e, f, g, h] => Ok(f64::from_be_bytes([*a, *b, *c, *d, *e, *f, *g, *h])),
        _ => Ok(0.0),
    }
}

fn read_string<R: Read>(r: &mut R, pos: &mut u64, len: u64) -> Result<String, MediaError> {
    let bytes = read_exact_vec(r, pos, len as usize)?;
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

fn read_vint_slice(data: &[u8]) -> Option<(u64, usize)> {
    let &first = data.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || data.len() < len {
        return None;
    }
    let mask = if len == 8 { 0 } else { 0xFFu8 >> len };
    let mut val = (first & mask) as u64;
    for &b in &data[1..len] {
        val = (val << 8) | b as u64;
    }
    Some((val, len))
}

fn read_signed_vint_slice(data: &[u8]) -> Option<(i64, usize)> {
    let (unsigned, len) = read_vint_slice(data)?;
    let bias = (1i64 << (7 * len - 1)) - 1;
    Some((unsigned as i64 - bias, len))
}

fn parse_laced_frames(payload: &[u8], lacing: u8) -> Option<Vec<Vec<u8>>> {
    if lacing == 0 {
        return Some(vec![payload.to_vec()]);
    }
    let &count_minus_one = payload.first()?;
    let count = count_minus_one as usize + 1;
    let body = &payload[1..];
    match lacing {
        // Xiph lacing
        1 => {
            let mut idx = 0usize;
            let mut sizes = Vec::with_capacity(count);
            for _ in 0..count - 1 {
                let mut sz = 0usize;
                loop {
                    let &b = body.get(idx)?;
                    idx += 1;
                    sz = sz.checked_add(b as usize)?;
                    if b != 255 {
                        break;
                    }
                }
                sizes.push(sz);
            }
            split_by_sizes(body.get(idx..)?, sizes)
        }
        // Fixed-size lacing
        2 => {
            if body.len() % count != 0 {
                return None;
            }
            let frame_len = body.len() / count;
            if frame_len == 0 {
                return None;
            }
            Some(body.chunks_exact(frame_len).map(|c| c.to_vec()).collect())
        }
        // EBML lacing
        3 if count == 1 => Some(vec![body.to_vec()]),
        3 => {
            let (first, mut idx) = read_vint_slice(body)?;
            let mut sizes = Vec::with_capacity(count);
            let mut prev = first as i64;
            sizes.push(usize::try_from(prev).ok()?);
            for _ in 1..count - 1 {
                let (delta, used) = read_signed_vint_slice(&body[idx..])?;
                idx += used;
                prev = prev.checked_add(delta)?;
                sizes.push(usize::try_from(prev).ok()?);
            }
            split_by_sizes(body.get(idx..)?, sizes)
        }
        _ => None,
    }
}

/// Splits `data` into frames of these sizes, and a last one with what is left.
fn split_by_sizes(mut data: &[u8], sizes: Vec<usize>) -> Option<Vec<Vec<u8>>> {
    let mut out = Vec::with_capacity(sizes.len() + 1);
    for size in sizes {
        let (frame, rest) = data.split_at_checked(size)?;
        out.push(frame.to_vec());
        data = rest;
    }
    out.push(data.to_vec());
    Some(out)
}

fn parse_ebml_doc_type<R: Read + Seek>(
    r: &mut R,
    pos: &mut u64,
    end: u64,
) -> Result<String, MediaError> {
    let mut doc_type = String::new();
    while *pos < end {
        let Some(hdr) = read_element_header(r, pos)? else {
            break;
        };
        if hdr.id == ID_DOC_TYPE {
            if let Some(s) = hdr.size.filter(|&s| s <= 256) {
                doc_type = read_string(r, pos, s)?;
            } else if let Some(s) = hdr.size {
                skip_bytes(r, pos, s)?;
            }
        } else if let Some(s) = hdr.size {
            skip_bytes(r, pos, s)?;
        } else {
            break;
        }
    }
    Ok(doc_type)
}

fn parse_seek_head<R: Read + Seek>(
    r: &mut R,
    pos: &mut u64,
    end: u64,
) -> Result<Vec<(u32, u64)>, MediaError> {
    let mut out = Vec::new();
    while *pos < end {
        let Some(hdr) = read_element_header(r, pos)? else {
            break;
        };
        if hdr.id == ID_SEEK {
            let Some(s) = hdr.size else { break };
            let sub_end = pos.saturating_add(s);
            let mut target_id = None;
            let mut target_pos = None;
            while *pos < sub_end {
                let Some(ch) = read_element_header(r, pos)? else {
                    break;
                };
                match ch.id {
                    ID_SEEK_ID => {
                        if let Some(cs) = ch.size.filter(|&cs| cs <= 4) {
                            target_id = Some(read_uint(r, pos, cs)? as u32);
                        } else if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        }
                    }
                    ID_SEEK_POSITION => {
                        if let Some(cs) = ch.size.filter(|&cs| cs <= 8) {
                            target_pos = Some(read_uint(r, pos, cs)?);
                        } else if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        }
                    }
                    _ => {
                        if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        } else {
                            break;
                        }
                    }
                }
            }
            if let (Some(id), Some(p)) = (target_id, target_pos) {
                out.push((id, p));
            }
            if *pos < sub_end {
                skip_bytes(r, pos, sub_end - *pos)?;
            }
        } else if let Some(s) = hdr.size {
            skip_bytes(r, pos, s)?;
        } else {
            break;
        }
    }
    Ok(out)
}

fn parse_info<R: Read + Seek>(
    r: &mut R,
    pos: &mut u64,
    end: u64,
) -> Result<(u64, Option<f64>), MediaError> {
    let mut scale = 1_000_000u64;
    let mut duration = None;
    while *pos < end {
        let Some(hdr) = read_element_header(r, pos)? else {
            break;
        };
        match hdr.id {
            ID_TIMESTAMP_SCALE => {
                if let Some(s) = hdr.size.filter(|&s| s <= 8) {
                    let v = read_uint(r, pos, s)?;
                    if v > 0 {
                        scale = v;
                    }
                } else if let Some(s) = hdr.size {
                    skip_bytes(r, pos, s)?;
                }
            }
            ID_DURATION => {
                if let Some(s) = hdr.size.filter(|&s| s == 4 || s == 8) {
                    duration = Some(read_float(r, pos, s)?);
                } else if let Some(s) = hdr.size {
                    skip_bytes(r, pos, s)?;
                }
            }
            _ => {
                if let Some(s) = hdr.size {
                    skip_bytes(r, pos, s)?;
                } else {
                    break;
                }
            }
        }
    }
    Ok((scale, duration))
}

/// The elements in the data of an element.
fn elements(mut data: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    std::iter::from_fn(move || {
        let header = read_element_header(&mut data, &mut 0).ok()??;
        let (element, rest) = data.split_at_checked(usize::try_from(header.size?).ok()?)?;
        data = rest;
        Some((header.id, element))
    })
}

fn uint(data: &[u8]) -> u64 {
    data.iter().fold(0, |n, byte| (n << 8) | u64::from(*byte))
}

/// What the frames of a track with these encodings begin with, if leaving that out
/// is all that has been done to them.
fn parse_stripped_start(encodings: &[u8]) -> Option<Vec<u8>> {
    const HEADER_STRIPPING: u64 = 3;
    let mut stripped = Vec::new();
    for (i, (_, encoding)) in elements(encodings)
        .filter(|(id, _)| *id == ID_CONTENT_ENCODING)
        .enumerate()
    {
        let mut algorithm = 0;
        for (id, data) in elements(encoding) {
            match id {
                // Of the frames alone, not of the codec's private data.
                ID_CONTENT_ENCODING_SCOPE if uint(data) != 1 => return None,
                ID_CONTENT_COMPRESSION => {
                    for (id, data) in elements(data) {
                        match id {
                            ID_CONTENT_COMP_ALGO => algorithm = uint(data),
                            ID_CONTENT_COMP_SETTINGS => stripped = data.to_vec(),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if i > 0 || algorithm != HEADER_STRIPPING {
            return None;
        }
    }
    Some(stripped)
}

fn parse_colour(colour: &[u8]) -> ColorInfo {
    let mut color = ColorInfo::default();
    for (id, data) in elements(colour) {
        match (id, uint(data)) {
            (ID_MATRIX_COEFFICIENTS, matrix) => color.matrix = u16::try_from(matrix).ok(),
            (ID_RANGE, 1) => color.full_range = Some(false),
            (ID_RANGE, 2) => color.full_range = Some(true),
            _ => {}
        }
    }
    color
}

fn parse_tracks<R: Read + Seek>(
    r: &mut R,
    pos: &mut u64,
    end: u64,
) -> Result<Vec<MkvTrack>, MediaError> {
    let mut tracks = Vec::new();
    while *pos < end {
        let Some(hdr) = read_element_header(r, pos)? else {
            break;
        };
        if hdr.id == ID_TRACK_ENTRY {
            let Some(s) = hdr.size else { break };
            let sub_end = pos.saturating_add(s);
            let mut t = MkvTrack {
                number: 0,
                track_type: 0,
                codec_id: String::new(),
                codec_private: Vec::new(),
                default_duration_ns: None,
                language: None,
                pixel_width: 0,
                pixel_height: 0,
                color: ColorInfo::default(),
                readable: true,
                stripped: Vec::new(),
            };
            while *pos < sub_end {
                let Some(ch) = read_element_header(r, pos)? else {
                    break;
                };
                match ch.id {
                    ID_TRACK_NUMBER => {
                        if let Some(cs) = ch.size.filter(|&cs| cs <= 8) {
                            t.number = read_uint(r, pos, cs)?;
                        } else if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        }
                    }
                    ID_TRACK_TYPE => {
                        if let Some(cs) = ch.size.filter(|&cs| cs <= 8) {
                            t.track_type = read_uint(r, pos, cs)?;
                        } else if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        }
                    }
                    ID_CODEC_ID => {
                        if let Some(cs) = ch.size.filter(|&cs| cs <= 1024) {
                            t.codec_id = read_string(r, pos, cs)?;
                        } else if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        }
                    }
                    ID_CODEC_PRIVATE => {
                        if let Some(cs) = ch.size.filter(|&cs| cs <= 1024 * 1024) {
                            t.codec_private = read_exact_vec(r, pos, cs as usize)?;
                        } else if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        }
                    }
                    ID_DEFAULT_DURATION => {
                        if let Some(cs) = ch.size.filter(|&cs| cs <= 8) {
                            t.default_duration_ns = Some(read_uint(r, pos, cs)?);
                        } else if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        }
                    }
                    ID_LANGUAGE | ID_LANGUAGE_BCP47 => {
                        if let Some(cs) = ch.size.filter(|&cs| cs <= 64) {
                            let lang = read_string(r, pos, cs)?;
                            if !lang.is_empty() {
                                t.language = Some(lang);
                            }
                        } else if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        }
                    }
                    ID_CONTENT_ENCODINGS => {
                        let Some(cs) = ch.size else { break };
                        if cs <= MAX_SMALL_ELEMENT_BYTES {
                            let encodings = read_exact_vec(r, pos, cs as usize)?;
                            t.stripped = parse_stripped_start(&encodings).unwrap_or_else(|| {
                                t.readable = false;
                                Vec::new()
                            });
                        } else {
                            t.readable = false;
                            skip_bytes(r, pos, cs)?;
                        }
                    }
                    ID_VIDEO => {
                        if let Some(cs) = ch.size {
                            let vid_end = pos.saturating_add(cs);
                            while *pos < vid_end {
                                let Some(vh) = read_element_header(r, pos)? else {
                                    break;
                                };
                                match vh.id {
                                    ID_PIXEL_WIDTH => {
                                        if let Some(vs) = vh.size.filter(|&vs| vs <= 8) {
                                            t.pixel_width = read_uint(r, pos, vs)? as u32;
                                        } else if let Some(vs) = vh.size {
                                            skip_bytes(r, pos, vs)?;
                                        }
                                    }
                                    ID_COLOUR => {
                                        let small = |vs: &u64| *vs <= MAX_SMALL_ELEMENT_BYTES;
                                        if let Some(vs) = vh.size.filter(small) {
                                            let colour = read_exact_vec(r, pos, vs as usize)?;
                                            t.color = parse_colour(&colour);
                                        } else if let Some(vs) = vh.size {
                                            skip_bytes(r, pos, vs)?;
                                        }
                                    }
                                    ID_PIXEL_HEIGHT => {
                                        if let Some(vs) = vh.size.filter(|&vs| vs <= 8) {
                                            t.pixel_height = read_uint(r, pos, vs)? as u32;
                                        } else if let Some(vs) = vh.size {
                                            skip_bytes(r, pos, vs)?;
                                        }
                                    }
                                    _ => {
                                        if let Some(vs) = vh.size {
                                            skip_bytes(r, pos, vs)?;
                                        } else {
                                            break;
                                        }
                                    }
                                }
                            }
                            if *pos < vid_end {
                                skip_bytes(r, pos, vid_end - *pos)?;
                            }
                        }
                    }
                    _ => {
                        if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        } else {
                            break;
                        }
                    }
                }
            }
            if *pos < sub_end {
                skip_bytes(r, pos, sub_end - *pos)?;
            }
            tracks.push(t);
        } else if let Some(s) = hdr.size {
            skip_bytes(r, pos, s)?;
        } else {
            break;
        }
    }
    Ok(tracks)
}

fn parse_cues<R: Read + Seek>(
    r: &mut R,
    pos: &mut u64,
    end: u64,
    segment_data_offset: u64,
) -> Result<Vec<CueEntry>, MediaError> {
    let mut cues = Vec::new();
    while *pos < end {
        let Some(hdr) = read_element_header(r, pos)? else {
            break;
        };
        if hdr.id == ID_CUE_POINT {
            let Some(s) = hdr.size else { break };
            let sub_end = pos.saturating_add(s);
            let mut time_ticks = None;
            let mut positions = Vec::new();
            while *pos < sub_end {
                let Some(ch) = read_element_header(r, pos)? else {
                    break;
                };
                match ch.id {
                    ID_CUE_TIME => {
                        if let Some(cs) = ch.size.filter(|&cs| cs <= 8) {
                            time_ticks = Some(read_uint(r, pos, cs)?);
                        } else if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        }
                    }
                    ID_CUE_TRACK_POSITIONS => {
                        if let Some(cs) = ch.size {
                            let pos_end = pos.saturating_add(cs);
                            let mut track = None;
                            let mut cluster_rel = None;
                            while *pos < pos_end {
                                let Some(ph) = read_element_header(r, pos)? else {
                                    break;
                                };
                                match ph.id {
                                    ID_CUE_TRACK => {
                                        if let Some(ps) = ph.size.filter(|&ps| ps <= 8) {
                                            track = Some(read_uint(r, pos, ps)?);
                                        } else if let Some(ps) = ph.size {
                                            skip_bytes(r, pos, ps)?;
                                        }
                                    }
                                    ID_CUE_CLUSTER_POSITION => {
                                        if let Some(ps) = ph.size.filter(|&ps| ps <= 8) {
                                            cluster_rel = Some(read_uint(r, pos, ps)?);
                                        } else if let Some(ps) = ph.size {
                                            skip_bytes(r, pos, ps)?;
                                        }
                                    }
                                    _ => {
                                        if let Some(ps) = ph.size {
                                            skip_bytes(r, pos, ps)?;
                                        } else {
                                            break;
                                        }
                                    }
                                }
                            }
                            if let (Some(track), Some(rel)) = (track, cluster_rel) {
                                positions.push((track, segment_data_offset.saturating_add(rel)));
                            }
                            if *pos < pos_end {
                                skip_bytes(r, pos, pos_end - *pos)?;
                            }
                        }
                    }
                    _ => {
                        if let Some(cs) = ch.size {
                            skip_bytes(r, pos, cs)?;
                        } else {
                            break;
                        }
                    }
                }
            }
            if let Some(time_ticks) = time_ticks {
                for (track, cluster_pos) in positions {
                    cues.push(CueEntry {
                        time_ticks,
                        track,
                        cluster_pos,
                    });
                }
            }
            if *pos < sub_end {
                skip_bytes(r, pos, sub_end - *pos)?;
            }
        } else if let Some(s) = hdr.size {
            skip_bytes(r, pos, s)?;
        } else {
            break;
        }
    }
    Ok(cues)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn test_read_vint_and_lacing() {
        assert_eq!(read_vint_slice(&[0x81]), Some((1, 1)));
        assert_eq!(read_vint_slice(&[0x40, 0x80]), Some((128, 2)));
        assert_eq!(read_signed_vint_slice(&[0xBF]), Some((0, 1)));

        // Fixed lacing: 2 frames of 3 bytes.
        let fixed = [1u8, 10, 11, 12, 20, 21, 22];
        assert_eq!(
            parse_laced_frames(&fixed, 2),
            Some(vec![vec![10, 11, 12], vec![20, 21, 22]])
        );
        // Empty fixed-laced body must return None instead of panicking on chunks_exact(0).
        assert_eq!(parse_laced_frames(&[0u8], 2), None);

        // Xiph lacing: 2 frames of 2 and 3 bytes.
        let xiph = [1u8, 2, 1, 2, 3, 4, 5];
        assert_eq!(
            parse_laced_frames(&xiph, 1),
            Some(vec![vec![1, 2], vec![3, 4, 5]])
        );

        // EBML lacing: 2 frames of 2 and 3 bytes.
        let ebml = [1u8, 0x82, 1, 2, 3, 4, 5];
        assert_eq!(
            parse_laced_frames(&ebml, 3),
            Some(vec![vec![1, 2], vec![3, 4, 5]])
        );

        // EBML lacing of a single frame, which has no sizes.
        assert_eq!(parse_laced_frames(&[0, 7, 8], 3), Some(vec![vec![7, 8]]));

        // Sizes that go far beyond the data, or beyond what adds up in 64 bits.
        let mut huge = vec![248u8, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE];
        huge.resize(256, 0xFE);
        assert_eq!(parse_laced_frames(&huge, 3), None);
        assert_eq!(parse_laced_frames(&[2, 255, 255, 1, 0], 1), None);
    }

    /// Six seconds with a keyframe every two, in clusters of a fifth of a second and
    /// without cues, as they come out of a pipe.
    fn cueless_video() -> Vec<u8> {
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x64:r=10:d=6",
            ])
            .args(["-f", "lavfi", "-i", "sine=d=6"])
            .args(["-c:v", "libx264", "-g", "20", "-sc_threshold", "0"])
            .args(["-cluster_time_limit", "200", "-f", "matroska", "-"])
            .output()
            .expect("failed to run ffmpeg");
        assert!(out.status.success(), "ffmpeg failed to make a test video");
        out.stdout
    }

    fn never() -> crate::StopFn {
        std::sync::Arc::new(|| false)
    }

    #[test]
    fn test_stripped_frames_and_other_encodings() {
        // ContentEncoding > ContentCompression > algorithm, settings.
        let encoding = |algorithm, start: &[u8]| {
            let mut compression = vec![0x42, 0x54, 0x81, algorithm, 0x42, 0x55];
            compression.push(0x80 | start.len() as u8);
            compression.extend(start);
            let mut out = vec![0x62, 0x40, 0x80 | (compression.len() + 3) as u8, 0x50, 0x34];
            out.push(0x80 | compression.len() as u8);
            out.extend(compression);
            out
        };
        let start = encoding(3, &[1, 2]);
        assert_eq!(parse_stripped_start(&start), Some(vec![1, 2]));
        assert_eq!(parse_stripped_start(&encoding(0, &[])), None);
        // Twice, or a damaged one.
        assert_eq!(parse_stripped_start(&[&start[..], &start].concat()), None);
        assert_eq!(parse_stripped_start(&[0x62, 0x40, 0x80]), None);
        assert_eq!(
            parse_colour(&[0x55, 0xB1, 0x81, 9, 0x55, 0xB9, 0x81, 2]),
            ColorInfo {
                full_range: Some(true),
                matrix: Some(9)
            }
        );
    }

    #[test]
    fn test_seek_without_cues_starts_at_a_keyframe() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        io::Write::write_all(&mut file, &cueless_video()).unwrap();
        let path = file.path().to_str().unwrap();
        let (input, _) = MediaInput::open_path(path, never()).unwrap();
        let mut demuxer = MkvDemuxer::probe(input).unwrap().demuxer.unwrap();
        assert!(demuxer.cues.is_empty());
        for (target, keyframe) in [(3.5, 2.0), (1.5, 0.0), (6.0, 4.0)] {
            assert!(demuxer.seek_keyframe(target).unwrap());
            let packet = demuxer.next_packet().unwrap().unwrap();
            let at = packet.pts_secs.unwrap();
            assert!(packet.is_keyframe);
            assert!((at - keyframe).abs() < 0.3, "{target} s starts at {at} s");
        }
    }

    /// The video from a server that ignores ranges, so that it can't be seeked.
    pub(crate) fn unseekable_video() -> MkvDemuxer {
        use std::io::{BufRead, BufReader, Write};

        let video = cueless_video();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v.mkv", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = BufReader::new(&stream).lines().map_while(Result::ok);
            request.take_while(|line| !line.is_empty()).for_each(drop);
            let len = video.len();
            let _ = write!(stream, "HTTP/1.0 200 OK\r\nContent-Length: {len}\r\n\r\n");
            let _ = stream.write_all(&video);
        });
        let (input, _) = MediaInput::open_path(&url, never()).unwrap();
        assert!(!input.is_seekable());
        MkvDemuxer::probe(input).unwrap().demuxer.unwrap()
    }

    #[test]
    fn test_plays_from_a_server_that_ignores_ranges() {
        let mut demuxer = unseekable_video();
        let mut pictures = 0;
        while demuxer.next_packet().unwrap().is_some() {
            pictures += 1;
        }
        assert_eq!(pictures, 60);
    }
}
