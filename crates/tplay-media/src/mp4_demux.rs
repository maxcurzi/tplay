//! Pure-Rust ISO BMFF (MP4 / MOV / fragmented MP4) container demuxer.
//!
//! Handles regular MP4 (`stts`/`ctts`/`stss`/`stsc`/`stsz`/`stco`/`co64`) and
//! fragmented MP4 (`mvex`/`trex`/`sidx`/`moof`/`traf`/`tfhd`/`tfdt`/`trun`),
//! including YouTube DASH streams and `moov`-at-end files.

use crate::container::{
    ColorInfo, DemuxPacket, PacketStream, SoundDemuxer, SoundTrackInfo, SubtitleFormat,
    SubtitleTrackInfo, VideoCodec, VideoDemuxer, VideoTrackInfo,
};
use crate::io::MediaInput;
use crate::names::video_codec_name;
use crate::sound_params::{self, FRAMES_IN_PACKET, Mp4Sound};
use crate::{ERROR_OPENING_VIDEO, MediaError, Unsupported};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::io::{self, Read, Seek, SeekFrom};

const MAX_BOX_READ: u64 = 32 * 1024 * 1024;
const MAX_SAMPLE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MP4_TABLE_ENTRIES: usize = 1_000_000;
/// Samples in all tracks of a `moov` together. A few bytes can declare a million of
/// one size, so a small file could otherwise take all the memory.
const MAX_MOOV_SAMPLES: usize = 4 * MAX_MP4_TABLE_ENTRIES;

/// Fragments to look for the first samples in, as each track can have its own: in a
/// file on this computer, and on a server, where each one can take a request.
const FIRST_FRAGMENTS: (usize, usize) = (1000, 8);
/// Samples to look at for the first time of a track: they are out of order.
const FIRST_SAMPLES: usize = 32;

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

/// When each track goes on in the next fragment, in its own ticks: some fragments don't
/// say.
type NextTimes = HashMap<u32, i64>;

impl SampleEntry {
    /// When it is taken off the screen.
    fn end_pts(&self) -> i64 {
        self.pts.saturating_add(self.duration.into())
    }
}

/// Where a part of a fragmented file is, and when it starts by the times of its track.
#[derive(Debug, Clone)]
struct IndexEntry {
    offset: u64,
    start_secs: f64,
    duration_secs: f64,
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
    is_enabled: bool,
    timescale: u32,
    duration_ticks: u64,
    edit: Edit,
    language: Option<String>,
    codec_fourcc: [u8; 4],
    width: u32,
    height: u32,
    color: ColorInfo,
    sound: Mp4Sound,
    extra_data: Vec<u8>,
    samples: Vec<SampleEntry>,
}

/// What `stsd` says about the samples of a track.
#[derive(Default)]
struct SampleDescription {
    fourcc: [u8; 4],
    width: u32,
    height: u32,
    color: ColorInfo,
    sound: Mp4Sound,
    extra_data: Vec<u8>,
}

/// What an edit list does to a track.
#[derive(Debug, Clone, Copy, Default)]
struct Edit {
    /// The track starts this much later, in ticks of the movie.
    delay_ticks: u64,
    /// The first time of the track that is played, in its own ticks.
    media_time_ticks: i64,
}

impl TrackMeta {
    fn is_subtitle(&self) -> bool {
        matches!(&self.handler, b"sbtl" | b"text" | b"subt")
            && matches!(&self.codec_fourcc, b"tx3g" | b"text")
    }

    /// The time of the movie at which the track starts, if its first sample is at
    /// `first_pts`.
    fn begin_secs(&self, first_pts: i64, movie_timescale: u32) -> f64 {
        // An edit list can leave out the beginning.
        let begin = first_pts.max(self.edit.media_time_ticks);
        begin as f64 / self.timescale.max(1) as f64 - self.edit_offset_secs(movie_timescale)
    }

    /// What to take off the times of the track to get those of the movie.
    fn edit_offset_secs(&self, movie_timescale: u32) -> f64 {
        self.edit.media_time_ticks as f64 / self.timescale.max(1) as f64
            - self.edit.delay_ticks as f64 / movie_timescale.max(1) as f64
    }
}

/// A sample of the current fragment.
struct QueuedSample {
    dts_secs: f64,
    seq: u64,
    track_id: u32,
    sample: SampleEntry,
}

impl PartialEq for QueuedSample {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for QueuedSample {}

impl PartialOrd for QueuedSample {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedSample {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .dts_secs
            .total_cmp(&self.dts_secs)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// Container probe summary for MP4/MOV/fMP4 files.
pub struct Mp4Probe {
    /// It also has sound.
    pub has_audio: bool,
    /// Reads the video, if there is one.
    pub demuxer: Option<Mp4Demuxer>,
}

/// Pure-Rust MP4 / MOV / fragmented MP4 demuxer for a video and its subtitles.
pub struct Mp4Demuxer {
    file: Mp4File,
    video_info: VideoTrackInfo,
}

impl Mp4Demuxer {
    /// Opens an MP4/MOV/fMP4 container and classifies its tracks.
    pub fn probe(reader: MediaInput) -> Result<Mp4Probe, MediaError> {
        let (mut file, tracks) = Mp4File::open(reader, b"vide")?;
        let of_kind = |kind| tracks.iter().filter(move |t| &t.handler == kind);
        let has_audio = of_kind(b"soun").next().is_some();
        let video = of_kind(b"vide").find_map(|t| Some((t, map_video_codec(&t.codec_fourcc)?)));
        let mut demuxer = None;
        if let Some((track, codec)) = video {
            file.play(track);
            let video_info = VideoTrackInfo {
                track_id: track.id.into(),
                codec,
                width: track.width,
                height: track.height,
                fps: compute_fps(track),
                duration_secs: file.duration_secs,
                start_secs: file.start_secs,
                color: track.color,
                extra_data: track.extra_data.clone(),
            };
            demuxer = Some(Mp4Demuxer { file, video_info });
        } else if let Some(track) = of_kind(b"vide").next() {
            let name = video_codec_name(&String::from_utf8_lossy(&track.codec_fourcc));
            return Err(MediaError::Unsupported(Unsupported::VideoCodec(name)));
        }
        Ok(Mp4Probe { has_audio, demuxer })
    }
}

impl VideoDemuxer for Mp4Demuxer {
    fn video_info(&self) -> &VideoTrackInfo {
        &self.video_info
    }

    fn subtitle_tracks(&self) -> &[SubtitleTrackInfo] {
        &self.file.subtitle_tracks
    }

    fn next_packet(&mut self) -> Result<Option<DemuxPacket>, MediaError> {
        self.file.next_packet()
    }

    fn seek_keyframe(&mut self, target_abs_secs: f64) -> Result<bool, MediaError> {
        Ok(self.file.seek_keyframe(target_abs_secs))
    }

    fn reset(&mut self) -> Result<(), MediaError> {
        self.file.reset();
        Ok(())
    }
}

/// The same for a sound track.
pub(crate) struct Mp4SoundDemuxer {
    file: Mp4File,
    tracks: Vec<TrackMeta>,
    sound_tracks: Vec<SoundTrackInfo>,
}

impl Mp4SoundDemuxer {
    pub(crate) fn open(reader: MediaInput) -> Result<Self, MediaError> {
        let (file, mut tracks) = Mp4File::open(reader, b"soun")?;
        tracks.retain(|t| &t.handler == b"soun");
        let sound_tracks = (tracks.iter())
            .map(|t| SoundTrackInfo {
                track_id: t.id.into(),
                codec: String::from_utf8_lossy(&t.codec_fourcc).trim().to_string(),
                is_default: t.is_enabled,
                params: t.sound.params.clone(),
            })
            .collect();
        Ok(Self {
            file,
            tracks,
            sound_tracks,
        })
    }
}

impl SoundDemuxer for Mp4SoundDemuxer {
    fn sound_tracks(&self) -> &[SoundTrackInfo] {
        &self.sound_tracks
    }

    fn subtitle_tracks(&self) -> &[SubtitleTrackInfo] {
        &self.file.subtitle_tracks
    }

    fn play(&mut self, track_id: u64, with_subtitles: bool) -> Result<(), MediaError> {
        if !with_subtitles {
            self.file.subtitle_map.clear();
        }
        let track = self.tracks.iter().find(|t| u64::from(t.id) == track_id);
        let track = track.ok_or_else(|| MediaError::Audio("no such sound track".to_string()))?;
        self.file.play(track);
        Ok(())
    }

    fn start_secs(&self) -> f64 {
        self.file.start_secs
    }

    fn duration_secs(&self) -> Option<f64> {
        self.file.duration_secs
    }

    fn pictures(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.file.pictures)
    }

    fn next_packet(&mut self) -> Result<Option<DemuxPacket>, MediaError> {
        self.file.next_packet()
    }

    fn seek(&mut self, target_abs_secs: f64) -> Result<bool, MediaError> {
        Ok(self.file.seek_keyframe(target_abs_secs))
    }
}

/// The times of a track: in ticks, and what to take off to get those of the movie.
#[derive(Debug, Clone, Copy)]
struct TrackTimes {
    timescale: f64,
    edit_offset_secs: f64,
}

impl TrackTimes {
    fn secs(&self, ticks: i64) -> f64 {
        ticks as f64 / self.timescale - self.edit_offset_secs
    }

    fn ticks(&self, secs: f64) -> i64 {
        ((secs + self.edit_offset_secs) * self.timescale).round() as i64
    }
}

struct TrackCursor {
    track_id: u32,
    samples: Vec<SampleEntry>,
    index: usize,
}

/// Reads the packets of one track, and of the subtitles.
struct Mp4File {
    reader: MediaInput,
    total_len: Option<u64>,
    /// When the picture or the sound starts, whichever is first, and how long it goes
    /// on from there.
    start_secs: f64,
    duration_secs: Option<f64>,
    movie_secs: Option<f64>,
    first_pts: HashMap<u32, i64>,
    movie_timescale: u32,
    /// The track that is played, and what its packets are.
    track_id: u32,
    stream: PacketStream,
    times: HashMap<u32, TrackTimes>,
    subtitle_tracks: Vec<SubtitleTrackInfo>,
    subtitle_map: HashMap<u32, (usize, SubtitleFormat)>,
    pictures: Vec<Vec<u8>>,
    cursors: Vec<TrackCursor>,
    fragmented: bool,
    trex: HashMap<u32, TrexDefaults>,
    /// The parts of a fragmented file that can be found without reading all of it, by
    /// the track whose times they tell.
    index: HashMap<u32, Vec<IndexEntry>>,
    first_moof_pos: u64,
    next_box_pos: u64,
    next_times: NextTimes,
    frag_pending: BinaryHeap<QueuedSample>,
    frag_seq: u64,
    eof: bool,
}

impl Mp4File {
    /// Reads what there is to know, with the samples of all tracks of this `kind`. A
    /// track has to be chosen before the first packet: see [`play`](Self::play).
    fn open(mut reader: MediaInput, kind: &[u8; 4]) -> Result<(Self, Vec<TrackMeta>), MediaError> {
        let total_len = reader.byte_len();
        let mut pos = 0u64;
        let mut moov_bytes: Option<Vec<u8>> = None;
        let mut first_moof_pos: Option<u64> = None;
        let mut sidx_by_track: HashMap<u32, Vec<IndexEntry>> = HashMap::new();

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
        let (movie_timescale, movie_duration, trex, mut tracks) = parse_moov(&moov, kind);
        let fragmented = first_moof_pos.is_some() || !trex.is_empty();
        let movie_secs = (movie_timescale > 0 && movie_duration > 0)
            .then(|| movie_duration as f64 / movie_timescale as f64);

        let mut subtitle_tracks = Vec::new();
        let mut subtitle_map = HashMap::new();
        let mut cursors = Vec::new();
        let mut times = HashMap::new();
        for t in &mut tracks {
            let edit_offset_secs = t.edit_offset_secs(movie_timescale);
            times.insert(
                t.id,
                TrackTimes {
                    timescale: t.timescale.max(1).into(),
                    edit_offset_secs,
                },
            );
            if t.is_subtitle() {
                let format = SubtitleFormat::MovText;
                let idx = subtitle_tracks.len();
                subtitle_tracks.push(SubtitleTrackInfo {
                    container_track_id: t.id.into(),
                    store_track_idx: idx,
                    language: t.language.clone(),
                    format,
                });
                subtitle_map.insert(t.id, (idx, format));
                if !fragmented {
                    cursors.push(TrackCursor {
                        track_id: t.id,
                        samples: std::mem::take(&mut t.samples),
                        index: 0,
                    });
                }
            }
        }

        let first_moof = first_moof_pos.unwrap_or(0);
        let mut file = Mp4File {
            reader,
            total_len,
            start_secs: 0.0,
            duration_secs: None,
            movie_secs,
            first_pts: HashMap::new(),
            movie_timescale,
            track_id: 0,
            stream: PacketStream::Video,
            times,
            subtitle_tracks,
            subtitle_map,
            pictures: cover_pictures(&moov),
            cursors,
            fragmented,
            trex,
            index: sidx_by_track,
            first_moof_pos: first_moof,
            next_box_pos: first_moof,
            next_times: NextTimes::new(),
            frag_pending: BinaryHeap::new(),
            frag_seq: 0,
            eof: false,
        };
        if fragmented && file.index.is_empty() {
            file.index = file.read_random_access_index().unwrap_or_default();
        }
        for entries in file.index.values_mut() {
            entries.sort_by(|a, b| a.start_secs.total_cmp(&b.start_secs));
        }

        // The movie starts with whichever track does.
        let is_playable = |t: &&TrackMeta| {
            &t.handler == b"soun"
                || &t.handler == b"vide" && map_video_codec(&t.codec_fourcc).is_some()
        };
        let mut playable: Vec<_> = tracks.iter().filter(is_playable).collect();
        // (Only the first video is played.)
        let mut videos = 0;
        playable.retain(|t| {
            videos += u32::from(&t.handler == b"vide");
            &t.handler == b"soun" || videos == 1
        });
        file.first_pts = if fragmented {
            file.first_fragment_times(playable.iter().map(|t| t.id).collect())
        } else {
            let first = |t: &TrackMeta| t.samples.iter().take(FIRST_SAMPLES).map(|s| s.pts).min();
            let first = |t: &&TrackMeta| Some((t.id, first(t)?));
            playable.iter().filter_map(first).collect()
        };
        file.start_secs = (playable.iter())
            .filter_map(|t| Some(t.begin_secs(*file.first_pts.get(&t.id)?, movie_timescale)))
            .min_by(f64::total_cmp)
            .unwrap_or(0.0);
        Ok((file, tracks))
    }

    /// Chooses the track to read.
    fn play(&mut self, track: &TrackMeta) {
        self.track_id = track.id;
        self.stream = if &track.handler == b"vide" {
            PacketStream::Video
        } else {
            PacketStream::Sound
        };
        let is_subtitle = |id: u32| self.subtitle_map.contains_key(&id);
        self.cursors.retain(|c| is_subtitle(c.track_id));
        if !self.fragmented {
            self.cursors.push(TrackCursor {
                track_id: track.id,
                samples: track.samples.clone(),
                index: 0,
            });
        }

        // From the start of the track to its end, by what the file says.
        let track_secs = if track.timescale > 0 && track.duration_ticks > 0 {
            Some(track.duration_ticks as f64 / track.timescale as f64)
        } else {
            let parts = self.index.get(&track.id);
            parts
                .map(|parts| parts.iter().map(|s| s.duration_secs).sum())
                .filter(|secs| *secs > 0.0)
        };
        let begin = (self.first_pts.get(&track.id)).map_or(self.start_secs, |pts| {
            track.begin_secs(*pts, self.movie_timescale)
        });
        // Until the last sample ends, for the viewer.
        let times = self.times(track.id);
        let last_sample_end = track.samples.iter().map(SampleEntry::end_pts).max();
        self.duration_secs = last_sample_end
            .map(|end| times.secs(end))
            .or_else(|| Some(begin + track_secs?))
            .map(|end| end - self.start_secs)
            .or(self.movie_secs)
            .or_else(|| Some(self.end_of_last_fragment()? - self.start_secs))
            .filter(|secs| *secs > 0.0);
    }

    fn times(&self, track_id: u32) -> TrackTimes {
        let unknown = TrackTimes {
            timescale: 1000.0,
            edit_offset_secs: 0.0,
        };
        self.times.get(&track_id).copied().unwrap_or(unknown)
    }

    /// Whether anybody wants the packets of this track.
    fn stream_of(&self, track_id: u32) -> Option<PacketStream> {
        if track_id == self.track_id {
            return Some(self.stream);
        }
        let &(store_track_idx, format) = self.subtitle_map.get(&track_id)?;
        Some(PacketStream::Subtitle {
            store_track_idx,
            format,
        })
    }

    fn next_non_fragmented_packet(&mut self) -> Result<Option<DemuxPacket>, MediaError> {
        let mut best: Option<(usize, f64)> = None;
        for (i, c) in self.cursors.iter().enumerate() {
            if let Some(s) = c.samples.get(c.index) {
                let dts_secs = self.times(c.track_id).secs(s.dts);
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
        let (sample, track_id) = (cursor.samples[cursor.index].clone(), cursor.track_id);
        cursor.index += 1;
        self.read_sample(&sample, track_id).map(Some)
    }

    fn read_sample(
        &mut self,
        sample: &SampleEntry,
        track_id: u32,
    ) -> Result<DemuxPacket, MediaError> {
        // One this large is damaged, and an empty one costs no more than its picture.
        let size = Some(sample.size).filter(|size| u64::from(*size) <= MAX_SAMPLE_BYTES);
        let mut data = vec![0u8; size.unwrap_or(0) as usize];
        self.reader.seek(SeekFrom::Start(sample.offset))?;
        self.reader.read_exact(&mut data)?;
        let times = self.times(track_id);
        Ok(DemuxPacket {
            stream: self.stream_of(track_id).unwrap_or(self.stream),
            pts_secs: Some(times.secs(sample.pts)),
            duration_secs: (sample.duration > 0)
                .then(|| f64::from(sample.duration) / times.timescale),
            is_keyframe: sample.is_keyframe,
            data,
        })
    }

    /// Reads a fragment's header, whose body is `body_len` long.
    fn read_moof(
        &mut self,
        moof_pos: u64,
        header_len: u64,
        body_len: u64,
        next_times: &mut NextTimes,
    ) -> Result<Vec<(u32, Vec<SampleEntry>)>, MediaError> {
        let mut moof = vec![0u8; body_len as usize];
        self.reader.seek(SeekFrom::Start(moof_pos + header_len))?;
        self.reader.read_exact(&mut moof)?;
        Ok(parse_moof(&moof, moof_pos, &self.trex, next_times))
    }

    /// When these tracks start in the first fragments, in their own ticks.
    fn first_fragment_times(&mut self, mut missing: Vec<u32>) -> HashMap<u32, i64> {
        let mut times = HashMap::new();
        let mut next_times = NextTimes::new();
        let mut pos = self.first_moof_pos;
        let is_file = matches!(self.reader, MediaInput::File { .. });
        let (in_file, on_server) = FIRST_FRAGMENTS;
        let mut fragments = if is_file { in_file } else { on_server };
        while !missing.is_empty() && fragments > 0 {
            let Ok(Some((kind, header_len, Some(size)))) =
                read_box_header(&mut self.reader, pos, self.total_len)
            else {
                break;
            };
            let Some(body_len) = size.checked_sub(header_len) else {
                break;
            };
            if &kind == b"moof" && body_len <= MAX_BOX_READ {
                fragments -= 1;
                let trafs = self.read_moof(pos, header_len, body_len, &mut next_times);
                for (id, samples) in trafs.unwrap_or_default() {
                    let first = samples.iter().take(FIRST_SAMPLES).map(|s| s.pts).min();
                    if let (true, Some(first)) = (missing.contains(&id), first) {
                        times.insert(id, first);
                        missing.retain(|other| *other != id);
                    }
                }
            }
            pos = pos.saturating_add(size);
        }
        times
    }

    /// Reads the index that can be at the end of a fragmented file.
    fn read_random_access_index(&mut self) -> Option<HashMap<u32, Vec<IndexEntry>>> {
        // The last box tells its size.
        const LAST: u64 = 16;
        let len = self.total_len.filter(|_| self.reader.is_seekable())?;
        let mut last = [0; LAST as usize];
        let start = len.checked_sub(LAST)?;
        self.reader.seek(SeekFrom::Start(start)).ok()?;
        self.reader.read_exact(&mut last).ok()?;
        let size = u64::from(u32_be(&last, 12)?);
        if &last[4..8] != b"mfro" || !(LAST..=MAX_BOX_READ).contains(&size) {
            return None;
        }
        let mut index = vec![0; size as usize];
        let start = len.checked_sub(size)?;
        self.reader.seek(SeekFrom::Start(start)).ok()?;
        self.reader.read_exact(&mut index).ok()?;
        let (_, tracks) = iter_boxes(&index).find(|(kind, _)| kind == b"mfra")?;
        let tracks = iter_boxes(tracks).filter(|(kind, _)| kind == b"tfra");
        let entries = tracks.filter_map(|(_, track)| {
            let track_id = u32_be(track, 4)?;
            let timescale = self.times.get(&track_id)?.timescale;
            Some((track_id, parse_tfra(track, timescale)))
        });
        Some(entries.filter(|(_, entries)| !entries.is_empty()).collect())
    }

    /// The part of the index before `target` seconds, and when it starts in the ticks
    /// of the track that tells.
    fn find_in_index(&self, target: f64) -> Option<(u64, u32, i64)> {
        let of_track = self.index.get(&self.track_id).map(|e| (self.track_id, e));
        let (track_id, entries) =
            of_track.or_else(|| self.index.iter().map(|(id, e)| (*id, e)).next())?;
        let times = self.times(track_id);
        let entry = (entries.iter().rev())
            .find(|e| e.start_secs - times.edit_offset_secs <= target)
            .or(entries.first())?;
        let ticks = (entry.start_secs * times.timescale).round() as i64;
        Some((entry.offset, track_id, ticks))
    }

    /// When the track ends in the last fragment, for a file that doesn't say how long it
    /// is.
    fn end_of_last_fragment(&mut self) -> Option<f64> {
        let mut next_times = NextTimes::new();
        let mut pos = self.first_moof_pos;
        if let Some((offset, track_id, ticks)) = self.find_in_index(f64::INFINITY) {
            pos = offset;
            next_times.insert(track_id, ticks);
        } else if !matches!(self.reader, MediaInput::File { .. }) {
            // From the start, it would take a request for every fragment.
            pos = self.last_fragment_pos()?;
        }
        let mut end = None;
        while let Ok(Some((kind, header_len, Some(size)))) =
            read_box_header(&mut self.reader, pos, self.total_len)
        {
            if size < header_len {
                break;
            }
            if &kind == b"moof" && size - header_len <= MAX_BOX_READ {
                let trafs = self.read_moof(pos, header_len, size - header_len, &mut next_times);
                let Ok(trafs) = trafs else { break };
                let track = trafs.iter().filter(|(id, _)| *id == self.track_id);
                let ends = track.flat_map(|(_, samples)| samples);
                end = ends.map(SampleEntry::end_pts).max().max(end);
            }
            pos = pos.checked_add(size)?;
        }
        Some(self.times(self.track_id).secs(end?))
    }

    /// Where the last fragment starts that has this track, if that isn't far from the
    /// end.
    fn last_fragment_pos(&mut self) -> Option<u64> {
        let (start, end) = self.reader.read_end()?;
        let kinds = (4..end.len())
            .rev()
            .filter(|&at| end[at..].starts_with(b"moof"));
        let positions = kinds.map(|kind| start + kind as u64 - 4);
        positions.take(FIRST_SAMPLES).find(|&pos| {
            let header = read_box_header(&mut self.reader, pos, self.total_len);
            let Ok(Some((_, header_len, Some(size)))) = header else {
                return false;
            };
            let body = size
                .checked_sub(header_len)
                .filter(|body| *body <= MAX_BOX_READ);
            let trafs =
                body.map(|body| self.read_moof(pos, header_len, body, &mut NextTimes::new()));
            let Some(Ok(trafs)) = trafs else { return false };
            // (Without its time, there is no telling.)
            trafs.iter().any(|(id, samples)| {
                *id == self.track_id && samples.first().is_some_and(|s| s.dts > 0)
            })
        })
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
            let mut next_times = std::mem::take(&mut self.next_times);
            let trafs = self.read_moof(box_start, header_len, body_len, &mut next_times);
            self.next_times = next_times;
            for (track_id, samples) in trafs? {
                if self.stream_of(track_id).is_none() {
                    continue;
                }
                let times = self.times(track_id);
                for sample in samples {
                    self.frag_pending.push(QueuedSample {
                        dts_secs: times.secs(sample.dts),
                        seq: self.frag_seq,
                        track_id,
                        sample,
                    });
                    self.frag_seq += 1;
                }
            }
            if !self.frag_pending.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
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
                return self.read_sample(&q.sample, q.track_id).map(Some);
            }
            if !self.load_next_fragment()? {
                self.eof = true;
                return Ok(None);
            }
        }
    }

    /// Goes to a keyframe at or before `target_abs_secs`.
    fn seek_keyframe(&mut self, target_abs_secs: f64) -> bool {
        let target = target_abs_secs.max(0.0);
        if self.fragmented {
            self.seek_fragment(target);
            return true;
        }
        let times = self.times(self.track_id);
        let target_ticks = times.ticks(target);
        let Some(cursor) = self.cursors.iter().find(|c| c.track_id == self.track_id) else {
            return false;
        };
        // Find last keyframe with dts/pts <= target_ticks.
        let keyframe = (cursor.samples.iter())
            .rposition(|s| s.is_keyframe && s.pts <= target_ticks)
            .unwrap_or(0);
        let key_secs = (cursor.samples.get(keyframe)).map_or(0.0, |s| times.secs(s.dts));

        for i in 0..self.cursors.len() {
            let times = self.times(self.cursors[i].track_id);
            let cursor = &mut self.cursors[i];
            if cursor.track_id == self.track_id {
                cursor.index = keyframe;
            } else {
                // From the subtitle that is on the screen at that time.
                let ticks = times.ticks(key_secs);
                cursor.index = (cursor.samples).partition_point(|s| s.end_pts() <= ticks);
            }
        }
        self.eof = false;
        true
    }

    /// Goes to the last fragment that starts at or before `target` seconds.
    fn seek_fragment(&mut self, target: f64) {
        self.reset();
        if target <= 0.0 {
            return;
        }
        if let Some((offset, track_id, ticks)) = self.find_in_index(target) {
            self.next_box_pos = offset;
            self.next_times.insert(track_id, ticks);
            return;
        }
        let times = self.times(self.track_id);
        let mut next_times = NextTimes::new();
        let mut pos = self.first_moof_pos;
        while let Ok(Some((kind, header_len, Some(size)))) =
            read_box_header(&mut self.reader, pos, self.total_len)
        {
            let Some(next) = pos.checked_add(size).filter(|_| size >= header_len) else {
                break;
            };
            if self.total_len.is_some_and(|len| next > len) {
                break;
            }
            if &kind == b"moof" && size - header_len <= MAX_BOX_READ {
                let before = next_times.clone();
                let trafs = self.read_moof(pos, header_len, size - header_len, &mut next_times);
                let trafs = trafs.unwrap_or_default();
                let track = trafs.iter().find(|(id, _)| *id == self.track_id);
                if let Some(first) = track.and_then(|(_, samples)| samples.first()) {
                    if times.secs(first.dts) > target {
                        break;
                    }
                    (self.next_box_pos, self.next_times) = (pos, before);
                }
            }
            pos = next;
        }
    }

    fn reset(&mut self) {
        self.next_box_pos = self.first_moof_pos;
        self.next_times.clear();
        self.frag_pending.clear();
        for c in &mut self.cursors {
            c.index = 0;
        }
        self.eof = false;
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

/// Lists all samples of the tracks of this `kind` and of subtitles, and only the first
/// ones of the others.
fn parse_moov(
    data: &[u8],
    kind_to_play: &[u8; 4],
) -> (u32, u64, HashMap<u32, TrexDefaults>, Vec<TrackMeta>) {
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
                    if &mk == b"mehd" {
                        let wide = mb.first() == Some(&1);
                        let total = if wide {
                            u64_be(mb, 4)
                        } else {
                            u32_be(mb, 4).map(u64::from)
                        };
                        duration = total.filter(|total| *total > 0).unwrap_or(duration);
                    }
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
                if let Some(t) = parse_trak(body, kind_to_play, &mut room) {
                    tracks.push(t);
                }
            }
            _ => {}
        }
    }
    (timescale, duration, trex, tracks)
}

/// Lists at most `room` samples, and takes them off it.
fn parse_trak(data: &[u8], kind_to_play: &[u8; 4], room: &mut usize) -> Option<TrackMeta> {
    let mut id = 0u32;
    let mut handler = [0u8; 4];
    let mut is_enabled = false;
    let mut timescale = 1000u32;
    let mut duration_ticks = 0u64;
    let mut edit = Edit::default();
    let mut language = None;
    let mut codec_fourcc = [0u8; 4];
    let mut width = 0u32;
    let mut height = 0u32;
    let mut extra_data = Vec::new();
    let mut color = ColorInfo::default();
    let mut sound = Mp4Sound::default();
    let mut samples = Vec::new();

    for (kind, body) in iter_boxes(data) {
        match &kind {
            b"tkhd" => {
                let version = body.first().copied().unwrap_or(0);
                is_enabled = body.get(3).is_some_and(|flags| flags & 1 != 0);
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
                    if &ek == b"elst" {
                        edit = parse_elst(eb);
                    }
                }
            }
            b"mdia" => {
                if let Some((_, hdlr)) = iter_boxes(body).find(|(kind, _)| kind == b"hdlr") {
                    if let Some(h) = hdlr.get(8..12) {
                        handler.copy_from_slice(h);
                    }
                }
                let is_other = matches!(&handler, b"soun" | b"vide") && &handler != kind_to_play;
                let mut few = FIRST_SAMPLES;
                let room = if is_other { &mut few } else { &mut *room };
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
                                    let (description, listed) = parse_stbl(ib, &handler, room);
                                    codec_fourcc = description.fourcc;
                                    if description.width > 0 {
                                        width = description.width;
                                    }
                                    if description.height > 0 {
                                        height = description.height;
                                    }
                                    color = description.color;
                                    sound = description.sound;
                                    extra_data = description.extra_data;
                                    samples = listed;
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
        is_enabled,
        timescale,
        duration_ticks,
        edit,
        language,
        codec_fourcc,
        width,
        height,
        color,
        sound,
        extra_data,
        samples,
    })
}

/// Reads the empty edits at the start of the list, which delay the track, and the
/// one after them.
fn parse_elst(data: &[u8]) -> Edit {
    let mut edit = Edit::default();
    let wide = data.first() == Some(&1);
    let entry_size = if wide { 20 } else { 12 };
    let declared = u32_be(data, 4).unwrap_or(0) as usize;
    for i in 0..bounded_table_count(declared, data.len(), 8, entry_size) {
        let at = 8 + i * entry_size;
        let (duration, media_time) = if wide {
            (u64_be(data, at), i64_be(data, at + 8))
        } else {
            let media_time = i32_be(data, at + 4).map(i64::from);
            (u32_be(data, at).map(u64::from), media_time)
        };
        let (Some(duration), Some(media_time)) = (duration, media_time) else {
            break;
        };
        if media_time >= 0 {
            edit.media_time_ticks = media_time;
            break;
        }
        edit.delay_ticks = edit.delay_ticks.saturating_add(duration);
    }
    edit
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

fn parse_stbl(
    data: &[u8],
    handler: &[u8; 4],
    room: &mut usize,
) -> (SampleDescription, Vec<SampleEntry>) {
    let mut description = SampleDescription::default();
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
                description = parse_stsd(body, handler).unwrap_or_default();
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

    if let ([(_, 1)], Some(block)) = (&stts[..], description.sound.block) {
        let samples = read_in_blocks(&chunk_offsets, &stsc, block, *room);
        *room -= samples.len();
        return (description, samples);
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

    (description, samples)
}

/// Lists sound that isn't in packets, such as PCM: for it, a sample in the tables is
/// one of the sound itself. `block` is so many of these in so many bytes.
fn read_in_blocks(
    chunk_offsets: &[u64],
    samples_per_chunk: &[(u32, u32)],
    (samples_per_block, bytes_per_block): (u32, u32),
    room: usize,
) -> Vec<SampleEntry> {
    let mut packets = Vec::new();
    let mut runs = samples_per_chunk.iter().peekable();
    let (mut in_chunk, mut dts) = (0, 0);
    for (chunk, offset) in (1..).zip(chunk_offsets) {
        while let Some((_, count)) = runs.next_if(|(first, _)| *first <= chunk) {
            in_chunk = *count;
        }
        let (mut offset, mut left) = (*offset, in_chunk / samples_per_block);
        while left > 0 && packets.len() < room {
            let blocks = left.min((FRAMES_IN_PACKET / samples_per_block).max(1));
            let size = blocks.saturating_mul(bytes_per_block);
            let duration = blocks * samples_per_block;
            packets.push(SampleEntry {
                offset,
                size,
                dts,
                pts: dts,
                duration,
                is_keyframe: true,
            });
            left -= blocks;
            offset = offset.saturating_add(size.into());
            dts += i64::from(duration);
        }
    }
    packets
}

/// The pictures of the cover, among the metadata of music.
fn cover_pictures(moov: &[u8]) -> Vec<Vec<u8>> {
    let find = |data, wanted: &[u8; 4]| Some(iter_boxes(data).find(|(kind, _)| kind == wanted)?.1);
    let covers = || {
        let meta = find(find(moov, b"udta")?, b"meta")?;
        // (After its version and flags.)
        find(find(meta.get(4..)?, b"ilst")?, b"covr")
    };
    let pictures = iter_boxes(covers().unwrap_or_default()).filter(|(kind, _)| kind == b"data");
    pictures
        .filter_map(|(_, data)| Some(data.get(8..)?.to_vec()))
        .collect()
}

fn parse_stsd(data: &[u8], handler: &[u8; 4]) -> Option<SampleDescription> {
    let entry_count = u32_be(data, 4)?;
    if entry_count == 0 {
        return None;
    }
    let (fourcc, entry_body) = iter_boxes(data.get(8..)?).next()?;
    let mut description = SampleDescription {
        fourcc,
        ..Default::default()
    };
    if handler == b"soun" {
        description.sound =
            sound_params::of_mp4(&fourcc, entry_body, iter_boxes).unwrap_or_default();
    } else if map_video_codec(&fourcc).is_some() && entry_body.len() >= 78 {
        description.width = u16_be(entry_body, 24).unwrap_or(0) as u32;
        description.height = u16_be(entry_body, 26).unwrap_or(0) as u32;
        for (kind, body) in iter_boxes(&entry_body[78..]) {
            match &kind {
                b"avcC" | b"hvcC" | b"vpcC" | b"av1C" if description.extra_data.is_empty() => {
                    description.extra_data = body.to_vec();
                }
                b"colr" => description.color = parse_colr(body),
                _ => {}
            }
        }
    }
    Some(description)
}

/// Primaries, transfer and matrix, and in `nclx` also the range.
fn parse_colr(data: &[u8]) -> ColorInfo {
    let kind = data.get(..4).unwrap_or_default();
    if kind != b"nclx" && kind != b"nclc" {
        return ColorInfo::default();
    }
    let range = data.get(10).filter(|_| kind == b"nclx");
    ColorInfo {
        full_range: range.map(|flags| flags & 0x80 != 0),
        matrix: u16_be(data, 8),
    }
}

fn parse_sidx(data: &[u8], first_subsegment_offset: u64) -> (u32, Vec<IndexEntry>) {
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
            entries.push(IndexEntry {
                offset: off,
                start_secs: pts as f64 / timescale,
                duration_secs: dur as f64 / timescale,
            });
        }
        off = off.saturating_add(ref_size);
        pts = pts.saturating_add(dur as u64);
        cursor += 12;
    }
    (ref_id, entries)
}

/// The times and places of the fragments with keyframes of a track.
fn parse_tfra(data: &[u8], timescale: f64) -> Vec<IndexEntry> {
    let wide = data.first() == Some(&1);
    let sizes = u32_be(data, 8).unwrap_or(0) as usize;
    let numbers = 3 + (sizes >> 4 & 3) + (sizes >> 2 & 3) + (sizes & 3);
    let entry_size = numbers + if wide { 16 } else { 8 };
    let declared = u32_be(data, 12).unwrap_or(0) as usize;
    let mut entries: Vec<IndexEntry> = Vec::new();
    for i in 0..bounded_table_count(declared, data.len(), 16, entry_size) {
        let at = 16 + i * entry_size;
        let entry = if wide {
            u64_be(data, at).zip(u64_be(data, at + 8))
        } else {
            let entry = u32_be(data, at).zip(u32_be(data, at + 4));
            entry.map(|(time, offset)| (time.into(), offset.into()))
        };
        let Some((time, offset)) = entry else { break };
        if entries.last().is_none_or(|last| last.offset != offset) {
            entries.push(IndexEntry {
                offset,
                start_secs: time as f64 / timescale,
                duration_secs: 0.0,
            });
        }
    }
    entries
}

/// Lists the samples of each track in a fragment. `next_times` are those of the tracks
/// after the fragment before, and are brought up to date.
fn parse_moof(
    data: &[u8],
    moof_pos: u64,
    trex: &HashMap<u32, TrexDefaults>,
    next_times: &mut NextTimes,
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
        let mut decode_time = None;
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
                        u64_be(tb, 4).map(|time| time as i64)
                    } else {
                        u32_be(tb, 4).map(i64::from)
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
        let next_time = next_times.entry(track_id).or_default();
        let mut cur_dts = decode_time.unwrap_or(*next_time);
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
        *next_time = cur_dts;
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
        assert_eq!(
            (entries[0].start_secs, entries[0].duration_secs),
            (0.0, 2.0)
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
        let samples: usize =
            parse_moof(&runs.repeat(20), 0, &HashMap::new(), &mut NextTimes::new())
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
            let track = parse_trak(&track(kind, samples), b"vide", &mut room).unwrap();
            track.samples.len()
        };
        assert_eq!(listed(b"vide", 600), 600);
        // (Of a track that isn't played, only what tells when it starts.)
        assert_eq!(listed(b"soun", 600), FIRST_SAMPLES);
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
        let (_, samples) = parse_stbl(&stbl, b"vide", &mut 1000);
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
        let trafs = parse_moof(&moof, 0, &HashMap::new(), &mut NextTimes::new());
        assert!(trafs.is_empty());
    }
}
