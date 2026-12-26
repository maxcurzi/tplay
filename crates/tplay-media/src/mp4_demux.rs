//! Pure-Rust ISO BMFF (MP4 / MOV / fragmented MP4) container demuxer.
//!
//! Handles regular MP4 (`stts`/`ctts`/`stss`/`stsc`/`stsz`/`stco`/`co64`) and
//! fragmented MP4 (`mvex`/`trex`/`sidx`/`moof`/`traf`/`tfhd`/`tfdt`/`trun`),
//! including YouTube DASH streams and `moov`-at-end files.

use crate::container::{
    DemuxPacket, PacketStream, SubtitleFormat, SubtitleTrackInfo, VideoCodec, VideoDemuxer,
    VideoTrackInfo,
};
use crate::io::MediaInput;
use crate::{ERROR_OPENING_VIDEO, MediaError};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::io::{self, Read, Seek, SeekFrom};

const MAX_BOX_READ: u64 = 32 * 1024 * 1024;
const MAX_SAMPLE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MP4_TABLE_ENTRIES: usize = 1_000_000;
/// Samples in all tracks of a `moov` together. A few bytes can declare a million of
/// one size, so a small file could otherwise take all the memory.
const MAX_MOOV_SAMPLES: usize = 4 * MAX_MP4_TABLE_ENTRIES;
/// Bytes of one fragment to hold at a time.
const MAX_FRAGMENT_BYTES: u64 = 512 * 1024 * 1024;

fn bounded_table_count(declared: usize, len: usize, header: usize, entry_size: usize) -> usize {
    let max_in_buf = len.saturating_sub(header) / entry_size.max(1);
    declared.min(max_in_buf).min(MAX_MP4_TABLE_ENTRIES)
}

#[derive(Debug, Clone)]
struct SampleEntry {
    offset: u64,
    size: u32,
    dts: i64,
    pts: i64,
    duration: u32,
    is_keyframe: bool,
}

#[derive(Debug, Clone)]
struct SidxEntry {
    offset: u64,
    start_secs: f64,
}

#[derive(Debug, Clone, Default)]
struct TrexDefaults {
    duration: u32,
    size: u32,
    flags: u32,
}

#[derive(Debug, Clone)]
struct TrackMeta {
    id: u32,
    handler: [u8; 4],
    timescale: u32,
    duration_ticks: u64,
    edit_media_time_ticks: i64,
    language: Option<String>,
    codec_fourcc: [u8; 4],
    width: u32,
    height: u32,
    extra_data: Vec<u8>,
    samples: Vec<SampleEntry>,
}

struct QueuedPacket {
    pts_secs: f64,
    seq: u64,
    packet: DemuxPacket,
}

impl PartialEq for QueuedPacket {
    fn eq(&self, other: &Self) -> bool {
        self.pts_secs.total_cmp(&other.pts_secs) == Ordering::Equal && self.seq == other.seq
    }
}

impl Eq for QueuedPacket {}

impl PartialOrd for QueuedPacket {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedPacket {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .pts_secs
            .total_cmp(&self.pts_secs)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// Container probe summary for MP4/MOV/fMP4 files.
pub struct Mp4Probe {
    pub has_video: bool,
    pub has_audio: bool,
    pub has_supported_audio: bool,
    pub demuxer: Option<Mp4Demuxer>,
}

struct TrackCursor {
    timescale: u32,
    edit_offset_secs: f64,
    stream: PacketStream,
    samples: Vec<SampleEntry>,
    index: usize,
}

/// Pure-Rust MP4 / MOV / fragmented MP4 demuxer.
pub struct Mp4Demuxer {
    reader: MediaInput,
    video_info: VideoTrackInfo,
    subtitle_tracks: Vec<SubtitleTrackInfo>,
    subtitle_map: HashMap<u32, (usize, SubtitleFormat)>,
    cursors: Vec<TrackCursor>,
    fragmented: bool,
    trex: HashMap<u32, TrexDefaults>,
    sidx: Vec<SidxEntry>,
    first_moof_pos: u64,
    next_box_pos: u64,
    total_len: Option<u64>,
    frag_timescale: HashMap<u32, u32>,
    frag_edit_offset: HashMap<u32, f64>,
    frag_pending: BinaryHeap<QueuedPacket>,
    frag_seq: u64,
    eof: bool,
}

impl Mp4Demuxer {
    /// Opens an MP4/MOV/fMP4 container and classifies its tracks.
    pub fn probe(mut reader: MediaInput) -> Result<Mp4Probe, MediaError> {
        let total_len = reader.byte_len();
        let mut pos = 0u64;
        let mut moov_bytes: Option<Vec<u8>> = None;
        let mut first_moof_pos: Option<u64> = None;
        let mut sidx_by_track: HashMap<u32, Vec<SidxEntry>> = HashMap::new();

        while total_len.is_none_or(|len| pos < len) {
            let box_start = pos;
            let Some((kind, header_len, total_size)) =
                read_box_header(&mut reader, pos, total_len)?
            else {
                break;
            };
            if let Some(s) = total_size {
                if s < header_len {
                    break;
                }
                let Some(box_end) = box_start.checked_add(s) else {
                    break;
                };
                if total_len.is_some_and(|len| box_end > len) {
                    break;
                }
            }
            let Some(body_start) = box_start.checked_add(header_len) else {
                break;
            };
            let body_len = total_size.map(|s| s.saturating_sub(header_len));
            match &kind {
                b"moov" => {
                    let Some(len) = body_len.filter(|&l| l <= MAX_BOX_READ) else {
                        return Err(MediaError::Open(format!(
                            "{ERROR_OPENING_VIDEO}: oversized moov atom"
                        )));
                    };
                    let mut buf = vec![0u8; len as usize];
                    reader.seek(SeekFrom::Start(body_start))?;
                    reader.read_exact(&mut buf)?;
                    let has_mvex = iter_boxes(&buf).any(|(k, _)| &k == b"mvex");
                    moov_bytes = Some(buf);
                    if let Some(s) = total_size {
                        let Some(next) = box_start.checked_add(s) else {
                            break;
                        };
                        pos = next;
                    } else {
                        break;
                    }
                    // Non-fragmented faststart MP4s need no scanning past `moov`.
                    if !has_mvex || first_moof_pos.is_some() {
                        break;
                    }
                }
                b"sidx" => {
                    if let Some(len) = body_len.filter(|&l| l <= MAX_BOX_READ) {
                        let mut buf = vec![0u8; len as usize];
                        reader.seek(SeekFrom::Start(body_start))?;
                        reader.read_exact(&mut buf)?;
                        let next_after = box_start
                            .checked_add(total_size.unwrap_or(header_len.saturating_add(len)));
                        if let Some(next_after) = next_after {
                            let (ref_id, parsed) = parse_sidx(&buf, next_after);
                            if !parsed.is_empty() {
                                sidx_by_track.entry(ref_id).or_default().extend(parsed);
                            }
                        }
                    }
                    let Some(s) = total_size else { break };
                    let Some(next) = box_start.checked_add(s) else {
                        break;
                    };
                    pos = next;
                }
                b"moof" => {
                    if first_moof_pos.is_none() {
                        first_moof_pos = Some(box_start);
                    }
                    // Once both moov and first moof are known, stop scanning.
                    if moov_bytes.is_some() {
                        break;
                    }
                    let Some(s) = total_size else { break };
                    let Some(next) = box_start.checked_add(s) else {
                        break;
                    };
                    pos = next;
                }
                _ => {
                    let Some(s) = total_size else { break };
                    if s == 0 {
                        break;
                    }
                    let Some(next) = box_start.checked_add(s) else {
                        break;
                    };
                    pos = next;
                }
            }
            if reader.seek(SeekFrom::Start(pos)).is_err() {
                break;
            }
        }

        let moov = moov_bytes.ok_or_else(|| {
            MediaError::Open(format!("{ERROR_OPENING_VIDEO}: MP4 missing moov atom"))
        })?;
        let (movie_timescale, movie_duration, trex, tracks) = parse_moov(&moov);
        let has_audio = tracks.iter().any(|t| &t.handler == b"soun");
        let has_supported_audio = tracks
            .iter()
            .any(|t| &t.handler == b"soun" && is_supported_mp4_audio(&t.codec_fourcc));
        let has_video = tracks.iter().any(|t| &t.handler == b"vide");

        let video_track = tracks
            .iter()
            .find(|t| &t.handler == b"vide" && map_video_codec(&t.codec_fourcc).is_some());
        let Some(vt) = video_track.cloned() else {
            return Ok(Mp4Probe {
                has_video,
                has_audio,
                has_supported_audio,
                demuxer: None,
            });
        };

        let codec = map_video_codec(&vt.codec_fourcc).expect("checked above");
        let fragmented = first_moof_pos.is_some() || !trex.is_empty();
        let fps = compute_fps(&vt);
        let duration_secs = if vt.timescale > 0 && vt.duration_ticks > 0 {
            Some(vt.duration_ticks as f64 / vt.timescale as f64)
        } else if movie_timescale > 0 && movie_duration > 0 {
            Some(movie_duration as f64 / movie_timescale as f64)
        } else {
            None
        };

        let mut subtitle_tracks = Vec::new();
        let mut subtitle_map = HashMap::new();
        let mut cursors = Vec::new();
        let mut frag_timescale = HashMap::new();
        let mut frag_edit_offset = HashMap::new();

        let vt_edit = if vt.timescale > 0 {
            vt.edit_media_time_ticks as f64 / vt.timescale as f64
        } else {
            0.0
        };
        frag_timescale.insert(vt.id, vt.timescale.max(1));
        frag_edit_offset.insert(vt.id, vt_edit);

        if !fragmented {
            cursors.push(TrackCursor {
                timescale: vt.timescale.max(1),
                edit_offset_secs: vt_edit,
                stream: PacketStream::Video,
                samples: vt.samples.clone(),
                index: 0,
            });
        }

        for t in &tracks {
            if !matches!(&t.handler, b"sbtl" | b"text" | b"subt") {
                continue;
            }
            if !matches!(&t.codec_fourcc, b"tx3g" | b"text") {
                continue;
            }
            let format = SubtitleFormat::MovText;
            let idx = subtitle_tracks.len();
            subtitle_tracks.push(SubtitleTrackInfo {
                container_track_id: t.id as u64,
                store_track_idx: idx,
                language: t.language.clone(),
                format,
            });
            subtitle_map.insert(t.id, (idx, format));
            let edit = if t.timescale > 0 {
                t.edit_media_time_ticks as f64 / t.timescale as f64
            } else {
                0.0
            };
            frag_timescale.insert(t.id, t.timescale.max(1));
            frag_edit_offset.insert(t.id, edit);
            if !fragmented {
                cursors.push(TrackCursor {
                    timescale: t.timescale.max(1),
                    edit_offset_secs: edit,
                    stream: PacketStream::Subtitle {
                        store_track_idx: idx,
                        format,
                    },
                    samples: t.samples.clone(),
                    index: 0,
                });
            }
        }

        // Select sidx entries belonging to the video track.
        let mut sidx_entries = sidx_by_track.remove(&vt.id).unwrap_or_default();
        sidx_entries.sort_by(|a, b| a.start_secs.total_cmp(&b.start_secs));
        let first_moof = first_moof_pos.unwrap_or(0);

        let demuxer = Mp4Demuxer {
            reader,
            video_info: VideoTrackInfo {
                track_id: vt.id as u64,
                codec,
                width: vt.width,
                height: vt.height,
                fps,
                duration_secs,
                start_offset_secs: None,
                extra_data: vt.extra_data,
            },
            subtitle_tracks,
            subtitle_map,
            cursors,
            fragmented,
            trex,
            sidx: sidx_entries,
            first_moof_pos: first_moof,
            next_box_pos: first_moof,
            total_len,
            frag_timescale,
            frag_edit_offset,
            frag_pending: BinaryHeap::new(),
            frag_seq: 0,
            eof: false,
        };

        Ok(Mp4Probe {
            has_video: true,
            has_audio,
            has_supported_audio,
            demuxer: Some(demuxer),
        })
    }

    fn next_non_fragmented_packet(&mut self) -> Result<Option<DemuxPacket>, MediaError> {
        let mut best: Option<(usize, f64)> = None;
        for (i, c) in self.cursors.iter().enumerate() {
            if let Some(s) = c.samples.get(c.index) {
                let dts_secs = s.dts as f64 / c.timescale as f64 - c.edit_offset_secs;
                if best.is_none_or(|(_, best_dts)| dts_secs < best_dts) {
                    best = Some((i, dts_secs));
                }
            }
        }
        let Some((cursor_idx, _)) = best else {
            self.eof = true;
            return Ok(None);
        };
        let cursor = &mut self.cursors[cursor_idx];
        let sample = cursor.samples[cursor.index].clone();
        cursor.index += 1;
        if sample.size as u64 > MAX_SAMPLE_BYTES {
            return Err(MediaError::Open("MP4 sample too large".to_string()));
        }
        let mut data = vec![0u8; sample.size as usize];
        self.reader.seek(SeekFrom::Start(sample.offset))?;
        self.reader.read_exact(&mut data)?;
        let pts_secs = sample.pts as f64 / cursor.timescale as f64 - cursor.edit_offset_secs;
        let duration_secs =
            (sample.duration > 0).then(|| sample.duration as f64 / cursor.timescale as f64);
        Ok(Some(DemuxPacket {
            stream: cursor.stream,
            pts_secs: Some(pts_secs),
            duration_secs,
            is_keyframe: sample.is_keyframe,
            data,
        }))
    }

    fn load_next_fragment(&mut self) -> Result<bool, MediaError> {
        while self.total_len.is_none_or(|len| self.next_box_pos < len) {
            let box_start = self.next_box_pos;
            let Some((kind, header_len, total_size)) =
                read_box_header(&mut self.reader, box_start, self.total_len)?
            else {
                return Ok(false);
            };
            let Some(size) = total_size else {
                return Ok(false);
            };
            self.next_box_pos = box_start.saturating_add(size);
            if &kind != b"moof" {
                continue;
            }
            let body_len = size.saturating_sub(header_len);
            if body_len > MAX_BOX_READ {
                continue;
            }
            let mut moof_buf = vec![0u8; body_len as usize];
            self.reader.seek(SeekFrom::Start(box_start + header_len))?;
            self.reader.read_exact(&mut moof_buf)?;
            let trafs = parse_moof(&moof_buf, box_start, &self.trex);
            let video_id = self.video_info.track_id as u32;
            let mut room = MAX_FRAGMENT_BYTES;
            for (track_id, samples) in trafs {
                let stream = if track_id == video_id {
                    PacketStream::Video
                } else if let Some(&(store_track_idx, format)) = self.subtitle_map.get(&track_id) {
                    PacketStream::Subtitle {
                        store_track_idx,
                        format,
                    }
                } else {
                    continue;
                };
                let timescale = self.frag_timescale.get(&track_id).copied().unwrap_or(1000) as f64;
                let edit = self.frag_edit_offset.get(&track_id).copied().unwrap_or(0.0);
                for s in samples {
                    if s.size as u64 > MAX_SAMPLE_BYTES.min(room) {
                        continue;
                    }
                    room -= s.size as u64;
                    let mut data = vec![0u8; s.size as usize];
                    self.reader
                        .seek(SeekFrom::Start(s.offset))
                        .map_err(MediaError::from)?;
                    self.reader
                        .read_exact(&mut data)
                        .map_err(MediaError::from)?;
                    let dts_secs = s.dts as f64 / timescale - edit;
                    let pts_secs = s.pts as f64 / timescale - edit;
                    let duration_secs = (s.duration > 0).then(|| s.duration as f64 / timescale);
                    let seq = self.frag_seq;
                    self.frag_seq += 1;
                    self.frag_pending.push(QueuedPacket {
                        pts_secs: dts_secs,
                        seq,
                        packet: DemuxPacket {
                            stream,
                            pts_secs: Some(pts_secs),
                            duration_secs,
                            is_keyframe: s.is_keyframe,
                            data,
                        },
                    });
                }
            }
            if !self.frag_pending.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl VideoDemuxer for Mp4Demuxer {
    fn video_info(&self) -> &VideoTrackInfo {
        &self.video_info
    }

    fn subtitle_tracks(&self) -> &[SubtitleTrackInfo] {
        &self.subtitle_tracks
    }

    fn next_packet(&mut self) -> Result<Option<DemuxPacket>, MediaError> {
        if self.eof {
            return Ok(None);
        }
        if !self.fragmented {
            return self.next_non_fragmented_packet();
        }
        loop {
            if let Some(q) = self.frag_pending.pop() {
                return Ok(Some(q.packet));
            }
            if !self.load_next_fragment()? {
                self.eof = true;
                return Ok(None);
            }
        }
    }

    fn seek_keyframe(&mut self, target_abs_secs: f64) -> Result<bool, MediaError> {
        let target = target_abs_secs.max(0.0);
        if self.fragmented {
            let video_id = self.video_info.track_id as u32;
            let edit = self.frag_edit_offset.get(&video_id).copied().unwrap_or(0.0);
            let moof_pos = if target <= 0.0 {
                self.first_moof_pos
            } else if !self.sidx.is_empty() {
                self.sidx
                    .iter()
                    .rev()
                    .find(|e| e.start_secs - edit <= target)
                    .map_or(self.first_moof_pos, |e| e.offset)
            } else {
                // Scan moof headers for the latest fragment starting at or before target.
                let timescale = self.frag_timescale.get(&video_id).copied().unwrap_or(1000) as f64;
                let mut best = self.first_moof_pos;
                let mut scan = self.first_moof_pos;
                while self.total_len.is_none_or(|len| scan < len) {
                    let Ok(Some((kind, hdr_len, Some(size)))) =
                        read_box_header(&mut self.reader, scan, self.total_len)
                    else {
                        break;
                    };
                    if size < hdr_len {
                        break;
                    }
                    let Some(next_scan) = scan.checked_add(size) else {
                        break;
                    };
                    if self.total_len.is_some_and(|len| next_scan > len) {
                        break;
                    }
                    if &kind == b"moof" && size.saturating_sub(hdr_len) <= MAX_BOX_READ {
                        let mut buf = vec![0u8; size.saturating_sub(hdr_len) as usize];
                        if self.reader.seek(SeekFrom::Start(scan + hdr_len)).is_ok()
                            && self.reader.read_exact(&mut buf).is_ok()
                        {
                            let trafs = parse_moof(&buf, scan, &self.trex);
                            if let Some((_, samples)) = trafs.iter().find(|(id, _)| *id == video_id)
                            {
                                if let Some(first) = samples.first() {
                                    let secs = first.dts as f64 / timescale - edit;
                                    if secs <= target {
                                        best = scan;
                                    } else {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    scan = next_scan;
                }
                best
            };
            self.next_box_pos = moof_pos;
            self.frag_pending.clear();
            self.eof = false;
            return Ok(true);
        }

        let Some(video_cursor) = self
            .cursors
            .iter()
            .find(|c| matches!(c.stream, PacketStream::Video))
        else {
            return Ok(false);
        };
        let target_ticks = ((target + video_cursor.edit_offset_secs)
            * video_cursor.timescale as f64)
            .round() as i64;
        // Find last keyframe with dts/pts <= target_ticks.
        let key_idx = video_cursor
            .samples
            .iter()
            .enumerate()
            .rev()
            .find(|(_, s)| s.is_keyframe && s.pts <= target_ticks)
            .map_or(0, |(i, _)| i);
        let key_secs = video_cursor.samples.get(key_idx).map_or(0.0, |s| {
            s.dts as f64 / video_cursor.timescale as f64 - video_cursor.edit_offset_secs
        });

        for c in &mut self.cursors {
            if matches!(c.stream, PacketStream::Video) {
                c.index = key_idx;
            } else {
                let ts = ((key_secs + c.edit_offset_secs) * c.timescale as f64).round() as i64;
                c.index = c.samples.partition_point(|s| s.dts < ts);
            }
        }
        self.eof = false;
        Ok(true)
    }

    fn reset(&mut self) -> Result<(), MediaError> {
        if self.fragmented {
            self.next_box_pos = self.first_moof_pos;
            self.frag_pending.clear();
        } else {
            for c in &mut self.cursors {
                c.index = 0;
            }
        }
        self.eof = false;
        Ok(())
    }
}

fn map_video_codec(fourcc: &[u8; 4]) -> Option<VideoCodec> {
    match fourcc {
        b"avc1" | b"avc3" => Some(VideoCodec::H264),
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => Some(VideoCodec::Hevc),
        b"vp09" => Some(VideoCodec::Vp9),
        b"av01" => Some(VideoCodec::Av1),
        b"mjpa" | b"jpeg" => Some(VideoCodec::Mjpeg),
        _ => None,
    }
}

/// The average frame rate, or 0 if the tables don't tell, as in a fragmented file.
fn compute_fps(track: &TrackMeta) -> f64 {
    if !track.samples.is_empty() && track.timescale > 0 {
        let total_dur: u64 = track.samples.iter().map(|s| s.duration as u64).sum();
        if total_dur > 0 {
            return track.samples.len() as f64 * track.timescale as f64 / total_dur as f64;
        }
    }
    if track.duration_ticks > 0 && track.timescale > 0 && !track.samples.is_empty() {
        return track.samples.len() as f64 * track.timescale as f64 / track.duration_ticks as f64;
    }
    0.0
}

fn read_box_header(
    r: &mut MediaInput,
    pos: u64,
    total_len: Option<u64>,
) -> Result<Option<([u8; 4], u64, Option<u64>)>, MediaError> {
    if r.seek(SeekFrom::Start(pos)).is_err() {
        return Ok(None);
    }
    let mut hdr = [0u8; 8];
    match read_exact_or_eof(r, &mut hdr)? {
        true => {}
        false => return Ok(None),
    }
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
    match size32 {
        0 => Ok(Some((
            kind,
            8,
            total_len.map(|len| len.saturating_sub(pos)),
        ))),
        1 => {
            let mut ext = [0u8; 8];
            if !read_exact_or_eof(r, &mut ext)? {
                return Ok(None);
            }
            let size64 = u64::from_be_bytes(ext);
            if size64 < 16 {
                return Err(MediaError::Open("invalid 64-bit MP4 box size".to_string()));
            }
            Ok(Some((kind, 16, Some(size64))))
        }
        2..=7 => Err(MediaError::Open("invalid MP4 box size".to_string())),
        s => Ok(Some((kind, 8, Some(s)))),
    }
}

fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<bool, MediaError> {
    let mut done = 0;
    while done < buf.len() {
        match r.read(&mut buf[done..]) {
            Ok(0) if done == 0 => return Ok(false),
            Ok(0) => {
                return Err(MediaError::from(io::Error::from(
                    io::ErrorKind::UnexpectedEof,
                )));
            }
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(MediaError::from(e)),
        }
    }
    Ok(true)
}

fn iter_boxes(data: &[u8]) -> BoxIter<'_> {
    BoxIter { data, off: 0 }
}

fn iter_boxes_with_offsets(data: &[u8], base_off: u64) -> BoxOffsetIter<'_> {
    BoxOffsetIter {
        data,
        base_off,
        off: 0,
    }
}

struct BoxOffsetIter<'a> {
    data: &'a [u8],
    base_off: u64,
    off: usize,
}

impl<'a> Iterator for BoxOffsetIter<'a> {
    type Item = (u64, u64, [u8; 4], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let rem = self.data.get(self.off..)?;
        if rem.len() < 8 {
            return None;
        }
        let size32 = u32::from_be_bytes([rem[0], rem[1], rem[2], rem[3]]) as usize;
        let kind = [rem[4], rem[5], rem[6], rem[7]];
        let (hdr, total) = match size32 {
            0 => (8, rem.len()),
            1 => {
                if rem.len() < 16 {
                    return None;
                }
                let s = u64::from_be_bytes(rem[8..16].try_into().ok()?);
                (16, usize::try_from(s).ok()?)
            }
            s if s < 8 => return None,
            s => (8, s),
        };
        if total < hdr || total > rem.len() {
            return None;
        }
        let box_off = self.base_off.checked_add(self.off as u64)?;
        let body_off = box_off.checked_add(hdr as u64)?;
        let body = &rem[hdr..total];
        self.off += total;
        Some((box_off, body_off, kind, body))
    }
}

/// Finds file byte offsets of the 4-byte type tags for `hvcC` and `avcC` boxes
/// inside video tracks whose payload exceeds Symphonia's 1 KiB limit.
///
/// Always rewinds `r` back to offset `0` before returning.
pub fn find_oversized_video_config_boxes(r: &mut MediaInput) -> Vec<u64> {
    const SYMPHONIA_VIDEO_CONFIG_LIMIT: usize = 1024;
    if !r.is_seekable() || r.seek(SeekFrom::Start(0)).is_err() {
        return Vec::new();
    }
    let total_len = r.byte_len();
    let mut head = [0u8; 12];
    if read_exact_or_eof(r, &mut head).ok() != Some(true)
        || !matches!(
            &head[4..8],
            b"ftyp" | b"free" | b"wide" | b"skip" | b"moov" | b"mdat" | b"uuid"
        )
    {
        let _ = r.seek(SeekFrom::Start(0));
        return Vec::new();
    }

    let mut patches = Vec::new();
    let mut pos = 0u64;
    while let Ok(Some((kind, hdr_len, Some(box_size)))) = read_box_header(r, pos, total_len) {
        if box_size < hdr_len {
            break;
        }
        let payload_len = box_size - hdr_len;
        if kind == *b"moov" {
            if payload_len <= MAX_BOX_READ {
                let mut moov = vec![0u8; payload_len as usize];
                if read_exact_or_eof(r, &mut moov).ok() == Some(true) {
                    let moov_body_off = pos.saturating_add(hdr_len);
                    collect_oversized_video_config_offsets(
                        &moov,
                        moov_body_off,
                        SYMPHONIA_VIDEO_CONFIG_LIMIT,
                        &mut patches,
                    );
                }
            }
            break;
        }
        let Some(next_pos) = pos.checked_add(box_size) else {
            break;
        };
        if next_pos <= pos {
            break;
        }
        pos = next_pos;
    }

    if r.seek(SeekFrom::Start(0)).is_err() {
        return Vec::new();
    }
    patches
}

fn collect_oversized_video_config_offsets(
    moov: &[u8],
    moov_body_off: u64,
    limit: usize,
    patches: &mut Vec<u64>,
) {
    for (_, trak_off, trak_kind, trak_body) in iter_boxes_with_offsets(moov, moov_body_off) {
        if trak_kind != *b"trak" {
            continue;
        }
        for (_, mdia_off, mdia_kind, mdia_body) in iter_boxes_with_offsets(trak_body, trak_off) {
            if mdia_kind != *b"mdia" {
                continue;
            }
            let is_video =
                iter_boxes(mdia_body).any(|(k, b)| k == *b"hdlr" && b.get(8..12) == Some(b"vide"));
            if !is_video {
                continue;
            }
            for (_, minf_off, minf_kind, minf_body) in iter_boxes_with_offsets(mdia_body, mdia_off)
            {
                if minf_kind != *b"minf" {
                    continue;
                }
                for (_, stbl_off, stbl_kind, stbl_body) in
                    iter_boxes_with_offsets(minf_body, minf_off)
                {
                    if stbl_kind != *b"stbl" {
                        continue;
                    }
                    for (_, stsd_off, stsd_kind, stsd_body) in
                        iter_boxes_with_offsets(stbl_body, stbl_off)
                    {
                        if stsd_kind != *b"stsd" {
                            continue;
                        }
                        let Some(entries) = stsd_body.get(8..) else {
                            continue;
                        };
                        let entries_off = stsd_off.saturating_add(8);
                        for (_, entry_off, _, entry_body) in
                            iter_boxes_with_offsets(entries, entries_off)
                        {
                            // SampleEntry (8 bytes) + VisualSampleEntry fixed fields (70 bytes).
                            let Some(children) = entry_body.get(78..) else {
                                continue;
                            };
                            let children_off = entry_off.saturating_add(78);
                            for (child_box_off, _, child_kind, child_body) in
                                iter_boxes_with_offsets(children, children_off)
                            {
                                if matches!(&child_kind, b"hvcC" | b"avcC")
                                    && child_body.len() > limit
                                {
                                    patches.push(child_box_off.saturating_add(4));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

struct BoxIter<'a> {
    data: &'a [u8],
    off: usize,
}

impl<'a> Iterator for BoxIter<'a> {
    type Item = ([u8; 4], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let rem = self.data.get(self.off..)?;
        if rem.len() < 8 {
            return None;
        }
        let size32 = u32::from_be_bytes([rem[0], rem[1], rem[2], rem[3]]) as usize;
        let kind = [rem[4], rem[5], rem[6], rem[7]];
        let (hdr, total) = match size32 {
            0 => (8, rem.len()),
            1 => {
                if rem.len() < 16 {
                    return None;
                }
                let s = u64::from_be_bytes(rem[8..16].try_into().ok()?);
                (16, usize::try_from(s).ok()?)
            }
            s if s < 8 => return None,
            s => (8, s),
        };
        if total < hdr || total > rem.len() {
            return None;
        }
        let body = &rem[hdr..total];
        self.off += total;
        Some((kind, body))
    }
}

fn u16_be(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(off)?, *b.get(off + 1)?]))
}

fn u32_be(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn i32_be(b: &[u8], off: usize) -> Option<i32> {
    Some(i32::from_be_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn u64_be(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

fn i64_be(b: &[u8], off: usize) -> Option<i64> {
    Some(i64::from_be_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

fn parse_moov(data: &[u8]) -> (u32, u64, HashMap<u32, TrexDefaults>, Vec<TrackMeta>) {
    let mut timescale = 1000u32;
    let mut duration = 0u64;
    let mut trex = HashMap::new();
    let mut tracks = Vec::new();
    let mut room = MAX_MOOV_SAMPLES;
    for (kind, body) in iter_boxes(data) {
        match &kind {
            b"mvhd" => {
                let version = body.first().copied().unwrap_or(0);
                if version == 1 {
                    timescale = u32_be(body, 20).unwrap_or(1000);
                    duration = u64_be(body, 24).unwrap_or(0);
                } else {
                    timescale = u32_be(body, 12).unwrap_or(1000);
                    duration = u32_be(body, 16).unwrap_or(0) as u64;
                }
            }
            b"mvex" => {
                for (mk, mb) in iter_boxes(body) {
                    if &mk == b"trex" && mb.len() >= 24 {
                        let id = u32_be(mb, 4).unwrap_or(0);
                        trex.insert(
                            id,
                            TrexDefaults {
                                duration: u32_be(mb, 12).unwrap_or(0),
                                size: u32_be(mb, 16).unwrap_or(0),
                                flags: u32_be(mb, 20).unwrap_or(0),
                            },
                        );
                    }
                }
            }
            b"trak" => {
                if let Some(t) = parse_trak(body, &mut room) {
                    tracks.push(t);
                }
            }
            _ => {}
        }
    }
    (timescale, duration, trex, tracks)
}

/// Lists at most `room` samples, and takes them off it.
fn parse_trak(data: &[u8], room: &mut usize) -> Option<TrackMeta> {
    let mut id = 0u32;
    let mut handler = [0u8; 4];
    let mut timescale = 1000u32;
    let mut duration_ticks = 0u64;
    let mut edit_media_time_ticks = 0i64;
    let mut language = None;
    let mut codec_fourcc = [0u8; 4];
    let mut width = 0u32;
    let mut height = 0u32;
    let mut extra_data = Vec::new();
    let mut samples = Vec::new();

    for (kind, body) in iter_boxes(data) {
        match &kind {
            b"tkhd" => {
                let version = body.first().copied().unwrap_or(0);
                if version == 1 {
                    id = u32_be(body, 20).unwrap_or(0);
                    width = u32_be(body, 88).unwrap_or(0) >> 16;
                    height = u32_be(body, 92).unwrap_or(0) >> 16;
                } else {
                    id = u32_be(body, 12).unwrap_or(0);
                    width = u32_be(body, 76).unwrap_or(0) >> 16;
                    height = u32_be(body, 80).unwrap_or(0) >> 16;
                }
            }
            b"edts" => {
                for (ek, eb) in iter_boxes(body) {
                    if &ek == b"elst" && eb.len() >= 8 {
                        let version = eb[0];
                        let count = u32_be(eb, 4).unwrap_or(0);
                        if count > 0 {
                            let mt = if version == 1 {
                                i64_be(eb, 16).unwrap_or(0)
                            } else {
                                i32_be(eb, 12).unwrap_or(0) as i64
                            };
                            if mt > 0 {
                                edit_media_time_ticks = mt;
                            }
                        }
                    }
                }
            }
            b"mdia" => {
                if let Some((_, hdlr)) = iter_boxes(body).find(|(kind, _)| kind == b"hdlr") {
                    if let Some(h) = hdlr.get(8..12) {
                        handler.copy_from_slice(h);
                    }
                }
                // The samples of a sound track are Symphonia's to read.
                let mut none = 0;
                let room = if &handler == b"soun" {
                    &mut none
                } else {
                    &mut *room
                };
                for (mk, mb) in iter_boxes(body) {
                    match &mk {
                        b"mdhd" => {
                            let version = mb.first().copied().unwrap_or(0);
                            let lang_off = if version == 1 {
                                timescale = u32_be(mb, 20).unwrap_or(1000);
                                duration_ticks = u64_be(mb, 24).unwrap_or(0);
                                32
                            } else {
                                timescale = u32_be(mb, 12).unwrap_or(1000);
                                duration_ticks = u32_be(mb, 16).unwrap_or(0) as u64;
                                20
                            };
                            if let Some(code) = u16_be(mb, lang_off) {
                                language = decode_iso639_2(code);
                            }
                        }
                        b"minf" => {
                            for (ik, ib) in iter_boxes(mb) {
                                if &ik == b"stbl" {
                                    let (fcc, w, h, ed, s) = parse_stbl(ib, room);
                                    codec_fourcc = fcc;
                                    if w > 0 {
                                        width = w;
                                    }
                                    if h > 0 {
                                        height = h;
                                    }
                                    extra_data = ed;
                                    samples = s;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    Some(TrackMeta {
        id,
        handler,
        timescale,
        duration_ticks,
        edit_media_time_ticks,
        language,
        codec_fourcc,
        width,
        height,
        extra_data,
        samples,
    })
}

fn decode_iso639_2(code: u16) -> Option<String> {
    if code == 0 || code == 0x7FFF {
        return None;
    }
    let chars = [
        (((code >> 10) & 0x1F) as u8).wrapping_add(0x60),
        (((code >> 5) & 0x1F) as u8).wrapping_add(0x60),
        ((code & 0x1F) as u8).wrapping_add(0x60),
    ];
    if chars.iter().all(|c| c.is_ascii_lowercase()) {
        let s = String::from_utf8_lossy(&chars).into_owned();
        (s != "und").then_some(s)
    } else {
        None
    }
}

fn parse_stbl(data: &[u8], room: &mut usize) -> ([u8; 4], u32, u32, Vec<u8>, Vec<SampleEntry>) {
    let mut fourcc = [0u8; 4];
    let mut width = 0u32;
    let mut height = 0u32;
    let mut extra_data = Vec::new();
    let mut stts: Vec<(u32, u32)> = Vec::new();
    let mut ctts: Vec<(u32, i64)> = Vec::new();
    let mut stss: Vec<u32> = Vec::new();
    let mut stsc: Vec<(u32, u32)> = Vec::new(); // (first_chunk_1based, samples_per_chunk)
    let mut sample_sizes: Vec<u32> = Vec::new();
    let mut default_size = 0u32;
    let mut sample_count = 0usize;
    let mut chunk_offsets: Vec<u64> = Vec::new();

    for (kind, body) in iter_boxes(data) {
        match &kind {
            b"stsd" => {
                if let Some((fcc, w, h, ed)) = parse_stsd(body) {
                    fourcc = fcc;
                    width = w;
                    height = h;
                    extra_data = ed;
                }
            }
            b"stts" => {
                let count =
                    bounded_table_count(u32_be(body, 4).unwrap_or(0) as usize, body.len(), 8, 8);
                for i in 0..count {
                    let off = 8 + i * 8;
                    if let (Some(n), Some(d)) = (u32_be(body, off), u32_be(body, off + 4)) {
                        stts.push((n, d));
                    }
                }
            }
            b"ctts" => {
                let version = body.first().copied().unwrap_or(0);
                let count =
                    bounded_table_count(u32_be(body, 4).unwrap_or(0) as usize, body.len(), 8, 8);
                for i in 0..count {
                    let off = 8 + i * 8;
                    let Some(n) = u32_be(body, off) else { break };
                    let delta = if version == 1 {
                        i32_be(body, off + 4).unwrap_or(0) as i64
                    } else {
                        u32_be(body, off + 4).unwrap_or(0) as i64
                    };
                    ctts.push((n, delta));
                }
            }
            b"stss" => {
                let count =
                    bounded_table_count(u32_be(body, 4).unwrap_or(0) as usize, body.len(), 8, 4);
                stss.reserve(count);
                for i in 0..count {
                    if let Some(n) = u32_be(body, 8 + i * 4) {
                        stss.push(n);
                    }
                }
            }
            b"stsc" => {
                let count =
                    bounded_table_count(u32_be(body, 4).unwrap_or(0) as usize, body.len(), 8, 12);
                for i in 0..count {
                    let off = 8 + i * 12;
                    if let (Some(fc), Some(spc)) = (u32_be(body, off), u32_be(body, off + 4)) {
                        stsc.push((fc, spc));
                    }
                }
            }
            b"stsz" => {
                default_size = u32_be(body, 4).unwrap_or(0);
                let declared = u32_be(body, 8).unwrap_or(0) as usize;
                if default_size == 0 {
                    sample_count = bounded_table_count(declared, body.len(), 12, 4);
                    sample_sizes.reserve(sample_count);
                    for i in 0..sample_count {
                        if let Some(sz) = u32_be(body, 12 + i * 4) {
                            sample_sizes.push(sz);
                        }
                    }
                } else {
                    sample_count = declared.min(MAX_MP4_TABLE_ENTRIES);
                }
            }
            b"stco" => {
                let count =
                    bounded_table_count(u32_be(body, 4).unwrap_or(0) as usize, body.len(), 8, 4);
                chunk_offsets.reserve(count);
                for i in 0..count {
                    if let Some(off) = u32_be(body, 8 + i * 4) {
                        chunk_offsets.push(off as u64);
                    }
                }
            }
            b"co64" => {
                let count =
                    bounded_table_count(u32_be(body, 4).unwrap_or(0) as usize, body.len(), 8, 8);
                chunk_offsets.reserve(count);
                for i in 0..count {
                    if let Some(off) = u64_be(body, 8 + i * 8) {
                        chunk_offsets.push(off);
                    }
                }
            }
            _ => {}
        }
    }

    let sample_count = sample_count.min(*room);
    *room -= sample_count;
    let mut samples = Vec::with_capacity(sample_count.min(1024));
    let mut stts_idx = 0usize;
    let mut stts_rem = stts.first().map_or(0, |e| e.0);
    let mut ctts_idx = 0usize;
    let mut ctts_rem = ctts.first().map_or(0, |e| e.0);
    let mut stss_idx = 0usize;
    let mut dts = 0i64;

    let mut chunk_idx = 0usize;
    let mut sample_in_chunk = 0u32;
    let mut stsc_idx = 0usize;
    let mut chunk_byte_off = 0u64;

    for s in 0..sample_count {
        let size = if default_size != 0 {
            default_size
        } else {
            sample_sizes.get(s).copied().unwrap_or(0)
        };
        while stsc_idx + 1 < stsc.len() && (chunk_idx as u32 + 1) >= stsc[stsc_idx + 1].0 {
            stsc_idx += 1;
        }
        let spc = stsc.get(stsc_idx).map_or(1, |e| e.1.max(1));
        if sample_in_chunk >= spc {
            chunk_idx += 1;
            sample_in_chunk = 0;
            chunk_byte_off = 0;
            while stsc_idx + 1 < stsc.len() && (chunk_idx as u32 + 1) >= stsc[stsc_idx + 1].0 {
                stsc_idx += 1;
            }
        }
        let offset = chunk_offsets
            .get(chunk_idx)
            .copied()
            .unwrap_or(0)
            .saturating_add(chunk_byte_off);
        chunk_byte_off = chunk_byte_off.saturating_add(size as u64);
        sample_in_chunk += 1;

        while stts_rem == 0 && stts_idx + 1 < stts.len() {
            stts_idx += 1;
            stts_rem = stts[stts_idx].0;
        }
        let dur = stts.get(stts_idx).map_or(0, |e| e.1);
        stts_rem = stts_rem.saturating_sub(1);

        let cto = if ctts.is_empty() {
            0
        } else {
            while ctts_rem == 0 && ctts_idx + 1 < ctts.len() {
                ctts_idx += 1;
                ctts_rem = ctts[ctts_idx].0;
            }
            let v = ctts.get(ctts_idx).map_or(0, |e| e.1);
            ctts_rem = ctts_rem.saturating_sub(1);
            v
        };

        let sample_num_1based = s as u32 + 1;
        let is_keyframe = if stss.is_empty() {
            true
        } else {
            while stss_idx < stss.len() && stss[stss_idx] < sample_num_1based {
                stss_idx += 1;
            }
            stss.get(stss_idx).copied() == Some(sample_num_1based)
        };

        samples.push(SampleEntry {
            offset,
            size,
            dts,
            pts: dts.saturating_add(cto),
            duration: dur,
            is_keyframe,
        });
        dts = dts.saturating_add(dur as i64);
    }

    (fourcc, width, height, extra_data, samples)
}

fn parse_stsd(data: &[u8]) -> Option<([u8; 4], u32, u32, Vec<u8>)> {
    let entry_count = u32_be(data, 4)?;
    if entry_count == 0 {
        return None;
    }
    let (fourcc, entry_body) = iter_boxes(data.get(8..)?).next()?;
    let (w, h, extra) = if map_video_codec(&fourcc).is_some() && entry_body.len() >= 78 {
        let w = u16_be(entry_body, 24).unwrap_or(0) as u32;
        let h = u16_be(entry_body, 26).unwrap_or(0) as u32;
        let mut extra = Vec::new();
        for (sub_kind, sub_body) in iter_boxes(&entry_body[78..]) {
            if matches!(&sub_kind, b"avcC" | b"hvcC" | b"vpcC" | b"av1C") {
                extra = sub_body.to_vec();
                break;
            }
        }
        (w, h, extra)
    } else {
        (0, 0, Vec::new())
    };
    Some((fourcc, w, h, extra))
}

fn parse_sidx(data: &[u8], first_subsegment_offset: u64) -> (u32, Vec<SidxEntry>) {
    if data.len() < 28 {
        return (0, Vec::new());
    }
    let version = data[0];
    let ref_id = u32_be(data, 4).unwrap_or(0);
    let timescale = u32_be(data, 8).unwrap_or(1).max(1) as f64;
    let (mut pts, first_offset, ref_count_off) = if version == 1 {
        let Some(p) = u64_be(data, 12) else {
            return (ref_id, Vec::new());
        };
        let Some(fo) = u64_be(data, 20) else {
            return (ref_id, Vec::new());
        };
        (p, fo, 30)
    } else {
        let Some(p) = u32_be(data, 12) else {
            return (ref_id, Vec::new());
        };
        let Some(fo) = u32_be(data, 16) else {
            return (ref_id, Vec::new());
        };
        (p as u64, fo as u64, 22)
    };
    let mut cursor = ref_count_off + 2;
    let ref_count = bounded_table_count(
        u16_be(data, ref_count_off).unwrap_or(0) as usize,
        data.len(),
        cursor,
        12,
    );
    let mut off = first_subsegment_offset.saturating_add(first_offset);
    let mut entries = Vec::with_capacity(ref_count);
    for _ in 0..ref_count {
        let Some(w0) = u32_be(data, cursor) else {
            break;
        };
        let Some(dur) = u32_be(data, cursor + 4) else {
            break;
        };
        let Some(_sap) = u32_be(data, cursor + 8) else {
            break;
        };
        let ref_type = (w0 >> 31) & 1;
        let ref_size = (w0 & 0x7FFF_FFFF) as u64;
        if ref_type == 0 {
            entries.push(SidxEntry {
                offset: off,
                start_secs: pts as f64 / timescale,
            });
        }
        off = off.saturating_add(ref_size);
        pts = pts.saturating_add(dur as u64);
        cursor += 12;
    }
    (ref_id, entries)
}

fn parse_moof(
    data: &[u8],
    moof_pos: u64,
    trex: &HashMap<u32, TrexDefaults>,
) -> Vec<(u32, Vec<SampleEntry>)> {
    let mut out = Vec::new();
    // Samples in all runs of all tracks together.
    let mut room = MAX_MP4_TABLE_ENTRIES;
    for (kind, body) in iter_boxes(data) {
        if &kind != b"traf" {
            continue;
        }
        let mut track_id = 0u32;
        let mut base_data_offset = moof_pos;
        let mut default_dur: Option<u32> = None;
        let mut default_size: Option<u32> = None;
        let mut default_flags: Option<u32> = None;
        let mut decode_time = 0i64;
        let mut truns: Vec<&[u8]> = Vec::new();

        for (tk, tb) in iter_boxes(body) {
            match &tk {
                b"tfhd" => {
                    if tb.len() < 8 {
                        continue;
                    }
                    let flags = u32_be(tb, 0).unwrap_or(0) & 0x00FF_FFFF;
                    track_id = u32_be(tb, 4).unwrap_or(0);
                    let mut off = 8;
                    if flags & 0x000001 != 0 {
                        if let Some(bdo) = u64_be(tb, off) {
                            base_data_offset = bdo;
                        }
                        off += 8;
                    } else if flags & 0x020000 != 0 {
                        base_data_offset = moof_pos;
                    }
                    if flags & 0x000002 != 0 {
                        off += 4; // sample_description_index
                    }
                    if flags & 0x000008 != 0 {
                        default_dur = u32_be(tb, off);
                        off += 4;
                    }
                    if flags & 0x000010 != 0 {
                        default_size = u32_be(tb, off);
                        off += 4;
                    }
                    if flags & 0x000020 != 0 {
                        default_flags = u32_be(tb, off);
                    }
                }
                b"tfdt" => {
                    let version = tb.first().copied().unwrap_or(0);
                    decode_time = if version == 1 {
                        u64_be(tb, 4).unwrap_or(0) as i64
                    } else {
                        u32_be(tb, 4).unwrap_or(0) as i64
                    };
                }
                b"trun" => truns.push(tb),
                _ => {}
            }
        }

        let def = trex.get(&track_id).cloned().unwrap_or_default();
        let def_dur = default_dur.unwrap_or(def.duration);
        let def_size = default_size.unwrap_or(def.size);
        let def_flags = default_flags.unwrap_or(def.flags);
        let mut cur_dts = decode_time;
        let mut data_cursor = base_data_offset;
        let mut samples = Vec::new();

        for tb in truns {
            if tb.len() < 8 {
                continue;
            }
            let version = tb[0];
            let flags = u32_be(tb, 0).unwrap_or(0) & 0x00FF_FFFF;
            let declared_count = u32_be(tb, 4).unwrap_or(0) as usize;
            let mut off = 8;
            if flags & 0x000001 != 0 {
                if let Some(rel) = i32_be(tb, off) {
                    data_cursor = base_data_offset.wrapping_add_signed(rel as i64);
                }
                off += 4;
            }
            let first_sample_flags = if flags & 0x000004 != 0 {
                let f = u32_be(tb, off);
                off += 4;
                f
            } else {
                None
            };
            let per_sample_bytes = (((flags & 0x000100) != 0) as usize
                + ((flags & 0x000200) != 0) as usize
                + ((flags & 0x000400) != 0) as usize
                + ((flags & 0x000800) != 0) as usize)
                * 4;
            let count = if per_sample_bytes > 0 {
                bounded_table_count(declared_count, tb.len(), off, per_sample_bytes)
            } else {
                declared_count
            }
            .min(room);
            room -= count;
            for i in 0..count {
                let dur = if flags & 0x000100 != 0 {
                    let d = u32_be(tb, off).unwrap_or(def_dur);
                    off += 4;
                    d
                } else {
                    def_dur
                };
                let size = if flags & 0x000200 != 0 {
                    let s = u32_be(tb, off).unwrap_or(def_size);
                    off += 4;
                    s
                } else {
                    def_size
                };
                let sflags = if flags & 0x000400 != 0 {
                    let f = u32_be(tb, off).unwrap_or(def_flags);
                    off += 4;
                    f
                } else if i == 0 {
                    first_sample_flags.unwrap_or(def_flags)
                } else {
                    def_flags
                };
                let cto = if flags & 0x000800 != 0 {
                    let c = if version == 1 {
                        i32_be(tb, off).unwrap_or(0) as i64
                    } else {
                        u32_be(tb, off).unwrap_or(0) as i64
                    };
                    off += 4;
                    c
                } else {
                    0
                };
                // ISO/IEC 14496-12: bit 16 = sample_is_non_sync_sample.
                let is_keyframe = (sflags & 0x0001_0000) == 0;
                samples.push(SampleEntry {
                    offset: data_cursor,
                    size,
                    dts: cur_dts,
                    pts: cur_dts.saturating_add(cto),
                    duration: dur,
                    is_keyframe,
                });
                data_cursor = data_cursor.saturating_add(size as u64);
                cur_dts = cur_dts.saturating_add(dur as i64);
            }
        }
        if !samples.is_empty() {
            out.push((track_id, samples));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_iso639_2() {
        // 'eng' = (5 << 10) | (14 << 5) | 7
        let eng = (5 << 10) | (14 << 5) | 7;
        assert_eq!(decode_iso639_2(eng).as_deref(), Some("eng"));
        let und = (21 << 10) | (14 << 5) | 4;
        assert_eq!(decode_iso639_2(und), None);
    }

    #[test]
    fn test_parse_sidx_v0() {
        let mut buf = vec![0u8; 36];
        buf[0] = 0; // v0
        buf[4..8].copy_from_slice(&1u32.to_be_bytes()); // ref_id
        buf[8..12].copy_from_slice(&1000u32.to_be_bytes()); // timescale
        buf[12..16].copy_from_slice(&0u32.to_be_bytes()); // earliest_pts
        buf[16..20].copy_from_slice(&16u32.to_be_bytes()); // first_offset
        buf[22..24].copy_from_slice(&1u16.to_be_bytes()); // ref_count
        buf[24..28].copy_from_slice(&512u32.to_be_bytes()); // ref_size
        buf[28..32].copy_from_slice(&2000u32.to_be_bytes()); // subseg_dur
        let (id, entries) = parse_sidx(&buf, 100);
        assert_eq!(id, 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].offset, 116);
        assert!((entries[0].start_secs - 0.0).abs() < 1e-6);
    }

    #[test]
    fn test_find_oversized_video_config_boxes() {
        fn make_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + body.len());
            out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        }

        let ftyp = make_box(b"ftyp", b"isom\0\0\x02\0isom");
        let small_avcc = make_box(b"avcC", &vec![1u8; 1024]);
        let large_hvcc = make_box(b"hvcC", &vec![2u8; 1200]);

        let mut vis_entry_body = vec![0u8; 78];
        vis_entry_body.extend_from_slice(&small_avcc);
        let hvcc_rel_in_entry = vis_entry_body.len();
        vis_entry_body.extend_from_slice(&large_hvcc);
        let vis_entry = make_box(b"hvc1", &vis_entry_body);

        let mut stsd_body = vec![0u8; 4]; // version + flags
        stsd_body.extend_from_slice(&1u32.to_be_bytes()); // entry_count
        stsd_body.extend_from_slice(&vis_entry);
        let stsd = make_box(b"stsd", &stsd_body);
        let stbl = make_box(b"stbl", &stsd);
        let minf = make_box(b"minf", &stbl);
        let mut hdlr_body = vec![0u8; 8];
        hdlr_body.extend_from_slice(b"vide");
        let hdlr = make_box(b"hdlr", &hdlr_body);
        let mut mdia_body = hdlr;
        mdia_body.extend_from_slice(&minf);
        let mdia = make_box(b"mdia", &mdia_body);
        let vide_trak = make_box(b"trak", &mdia);

        // Non-video track with an oversized box matching `hvcC` must be ignored.
        let mut audio_hdlr_body = vec![0u8; 8];
        audio_hdlr_body.extend_from_slice(b"soun");
        let mut audio_entry_body = vec![0u8; 78];
        audio_entry_body.extend_from_slice(&large_hvcc);
        let mut audio_stsd_body = vec![0u8; 4];
        audio_stsd_body.extend_from_slice(&1u32.to_be_bytes());
        audio_stsd_body.extend_from_slice(&make_box(b"mp4a", &audio_entry_body));
        let mut audio_mdia_body = make_box(b"hdlr", &audio_hdlr_body);
        audio_mdia_body.extend_from_slice(&make_box(
            b"minf",
            &make_box(b"stbl", &make_box(b"stsd", &audio_stsd_body)),
        ));
        let soun_trak = make_box(b"trak", &make_box(b"mdia", &audio_mdia_body));

        let mut moov_body = vide_trak;
        moov_body.extend_from_slice(&soun_trak);
        let moov = make_box(b"moov", &moov_body);

        let mut file_bytes = ftyp.clone();
        file_bytes.extend_from_slice(&moov);
        let expected_tag_off =
            (ftyp.len() + 8 + 8 + 8 + (8 + 12) + 8 + 8 + 8 + 8 + 8 + hvcc_rel_in_entry + 4) as u64;
        assert_eq!(
            &file_bytes[expected_tag_off as usize..expected_tag_off as usize + 4],
            b"hvcC"
        );

        let mut patches = Vec::new();
        collect_oversized_video_config_offsets(
            &moov[8..],
            (ftyp.len() + 8) as u64,
            1024,
            &mut patches,
        );
        assert_eq!(patches, vec![expected_tag_off]);

        // Leading `wide` box (no `ftyp`) must still be scanned cleanly via MediaInput.
        let wide = make_box(b"wide", &[]);
        let mut mov_bytes = wide.clone();
        mov_bytes.extend_from_slice(&moov);
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut tmp, &mov_bytes).unwrap();
        let (mut input, _) =
            MediaInput::open_path(tmp.path().to_str().unwrap(), std::sync::Arc::new(|| false))
                .unwrap();
        let mov_expected = expected_tag_off - ftyp.len() as u64 + wide.len() as u64;
        assert_eq!(
            find_oversized_video_config_boxes(&mut input),
            vec![mov_expected]
        );
    }

    #[test]
    fn test_samples_of_all_runs_and_tracks_are_limited_together() {
        fn make_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            [&(8 + body.len() as u32).to_be_bytes(), &kind[..], body].concat()
        }

        // Runs without sizes: eight bytes stand for as many samples as they say.
        let run = make_box(b"trun", &[0, 0, 0, 0, 0, 0x0F, 0, 0]);
        let runs = make_box(b"traf", &run.repeat(20));
        let samples: usize = parse_moof(&runs.repeat(20), 0, &HashMap::new())
            .iter()
            .map(|(_, samples)| samples.len())
            .sum();
        assert_eq!(samples, MAX_MP4_TABLE_ENTRIES);

        // Tracks whose samples all have the same size.
        let table = |samples: u32| {
            let sizes = [0, 1, samples].map(u32::to_be_bytes).concat();
            make_box(b"stbl", &make_box(b"stsz", &sizes))
        };
        let track = |kind: &[u8; 4], samples: u32| {
            let handler = [&[0; 8], &kind[..], &[0; 12]].concat();
            let media = [
                make_box(b"minf", &table(samples)),
                make_box(b"hdlr", &handler),
            ];
            make_box(b"mdia", &media.concat())
        };
        let mut room = 1000;
        let mut listed = |kind, samples| {
            let track = parse_trak(&track(kind, samples), &mut room).unwrap();
            track.samples.len()
        };
        assert_eq!(listed(b"vide", 600), 600);
        assert_eq!(listed(b"soun", 600), 0);
        assert_eq!(listed(b"text", 600), 400);
        assert_eq!(listed(b"text", 600), 0);
    }

    #[test]
    fn test_mp4_bounded_table_counts_no_oom() {
        let mut stsz_body = vec![0u8; 12];
        stsz_body[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        let mut stbl = Vec::new();
        stbl.extend_from_slice(&((8 + stsz_body.len()) as u32).to_be_bytes());
        stbl.extend_from_slice(b"stsz");
        stbl.extend_from_slice(&stsz_body);
        let (_, _, _, _, samples) = parse_stbl(&stbl, &mut 1000);
        assert!(samples.is_empty());

        let mut trun_body = vec![0u8; 8];
        trun_body[1..4].copy_from_slice(&[0x00, 0x02, 0x00]); // sample_size_present
        trun_body[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
        let mut traf = Vec::new();
        traf.extend_from_slice(&((8 + 8) as u32).to_be_bytes());
        traf.extend_from_slice(b"tfhd");
        traf.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        traf.extend_from_slice(&((8 + trun_body.len()) as u32).to_be_bytes());
        traf.extend_from_slice(b"trun");
        traf.extend_from_slice(&trun_body);
        let mut moof = Vec::new();
        moof.extend_from_slice(&((8 + traf.len()) as u32).to_be_bytes());
        moof.extend_from_slice(b"traf");
        moof.extend_from_slice(&traf);
        let trafs = parse_moof(&moof, 0, &HashMap::new());
        assert!(trafs.is_empty());
    }
}

fn is_supported_mp4_audio(fourcc: &[u8; 4]) -> bool {
    matches!(
        fourcc,
        b"mp4a"
            | b"alac"
            | b"fLaC"
            | b"Opus"
            | b".mp3"
            | b"mp3 "
            | b"sowt"
            | b"twos"
            | b"raw "
            | b"in24"
            | b"in32"
            | b"fl32"
            | b"fl64"
            | b"ulaw"
            | b"alaw"
            | b"ipcm"
            | b"fpcm"
            | b"lpcm"
            | b"ima4"
    )
}
