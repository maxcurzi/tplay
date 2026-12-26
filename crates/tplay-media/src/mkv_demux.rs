//! Pure-Rust EBML / Matroska / WebM container demuxer.
//!
//! Designed for local files, HTTP byte-range streams, and growing pipes (never
//! calls `SeekFrom::End`). Supports `Cues`-based keyframe seeking, Xiph/EBML/
//! fixed lacing, video codec private data, sound tracks, and embedded text
//! subtitles (`S_TEXT/UTF8`, `S_TEXT/ASS`, `S_TEXT/SSA`, WebVTT).

use crate::container::{
    ColorInfo, DemuxPacket, PacketStream, SoundDemuxer, SoundTrackInfo, SubtitleFormat,
    SubtitleTrackInfo, VideoCodec, VideoDemuxer, VideoTrackInfo,
};
use crate::io::MediaInput;
use crate::names::video_codec_name;
use crate::sound_params;
use crate::{ERROR_OPENING_VIDEO, MediaError, Unsupported};
use flate2::read::ZlibDecoder;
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
const ID_FLAG_DEFAULT: u32 = 0x88;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_CODEC_DELAY: u32 = 0x56AA;
const ID_DEFAULT_DURATION: u32 = 0x23E3_83;
const ID_LANGUAGE: u32 = 0x22B5_9C;
const ID_LANGUAGE_BCP47: u32 = 0x22B5_9D;
const ID_VIDEO: u32 = 0xE0;
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;
const ID_AUDIO: u32 = 0xE1;
const ID_SAMPLING_FREQUENCY: u32 = 0xB5;
const ID_CHANNELS: u32 = 0x9F;
const ID_BIT_DEPTH: u32 = 0x6264;
const ID_COLOUR: u32 = 0x55B0;
const ID_MATRIX_COEFFICIENTS: u32 = 0x55B1;
const ID_RANGE: u32 = 0x55B9;
const ID_CONTENT_ENCODINGS: u32 = 0x6D80;
const ID_CONTENT_ENCODING: u32 = 0x6240;
const ID_CONTENT_ENCODING_SCOPE: u32 = 0x5032;
const ID_CONTENT_COMPRESSION: u32 = 0x5034;
const ID_CONTENT_ENCRYPTION: u32 = 0x5035;
const ID_CONTENT_COMP_ALGO: u32 = 0x4254;
const ID_CONTENT_COMP_SETTINGS: u32 = 0x4255;
const ID_ATTACHMENTS: u32 = 0x1941_A469;
const ID_ATTACHED_FILE: u32 = 0x61A7;
const ID_FILE_MEDIA_TYPE: u32 = 0x4660;
const ID_FILE_NAME: u32 = 0x466E;
const ID_FILE_DATA: u32 = 0x465C;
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
const MAX_BLOCK_BYTES: u64 = 64 * 1024 * 1024;
/// Track number, relative timestamp and flags, at most.
const BLOCK_HEADER_BYTES: u64 = 8 + 3;

#[derive(Debug, Clone, Default)]
struct MkvTrack {
    number: u64,
    track_type: u64,
    is_default: bool,
    codec_id: String,
    codec_private: Vec<u8>,
    /// What the decoder needs to get going, in nanoseconds: the times of the track are
    /// later than its pictures or sound by this.
    codec_delay_ns: u64,
    default_duration_ns: Option<u64>,
    language: Option<String>,
    pixel_width: u32,
    pixel_height: u32,
    color: ColorInfo,
    sampling_frequency: f64,
    channels: u64,
    bit_depth: u64,
    /// How its frames are stored, if they can be read.
    packing: Option<Packing>,
}

/// What has been done to the frames of a track to save space.
#[derive(Debug, Clone, Default)]
enum Packing {
    #[default]
    None,
    /// They all begin with this, which is left out.
    Stripped(Vec<u8>),
    Zlib,
}

impl Packing {
    fn unpack(&self, mut frame: Vec<u8>) -> Option<Vec<u8>> {
        match self {
            Packing::None => {}
            Packing::Stripped(start) => drop(frame.splice(..0, start.iter().copied())),
            Packing::Zlib => {
                let mut unpacked = Vec::new();
                let mut decoder = ZlibDecoder::new(&frame[..]).take(MAX_BLOCK_BYTES);
                decoder.read_to_end(&mut unpacked).ok()?;
                frame = unpacked;
            }
        }
        Some(frame)
    }
}

#[derive(Debug, Clone, Copy)]
struct CueEntry {
    time_ticks: u64,
    track: u64,
    cluster_pos: u64,
}

/// Container probe summary for MKV/WebM files.
pub struct MkvProbe {
    /// It also has sound.
    pub has_audio: bool,
    /// Reads the video, if there is one.
    pub demuxer: Option<MkvDemuxer>,
}

/// Pure-Rust Matroska / WebM demuxer for a video and its subtitles.
pub struct MkvDemuxer {
    file: MkvFile,
    video_info: VideoTrackInfo,
}

impl MkvDemuxer {
    /// Opens an MKV/WebM container and classifies its tracks.
    pub fn probe(reader: MediaInput) -> Result<MkvProbe, MediaError> {
        let (mut file, tracks) = MkvFile::open(reader)?;
        let of_kind = |kind| tracks.iter().filter(move |t| t.track_type == kind);
        let has_audio = of_kind(TRACK_TYPE_AUDIO).next().is_some();
        let video = of_kind(TRACK_TYPE_VIDEO).find_map(|t| {
            let codec = map_video_codec(&t.codec_id).filter(|_| t.packing.is_some())?;
            Some((t, codec))
        });
        let mut demuxer = None;
        if let Some((track, codec)) = video {
            file.play(track, PacketStream::Video)?;
            let video_info = VideoTrackInfo {
                track_id: track.number,
                codec,
                width: track.pixel_width,
                height: track.pixel_height,
                fps: (track.default_duration_ns).map_or(0.0, |ns| 1_000_000_000.0 / ns as f64),
                duration_secs: file.duration_secs,
                start_secs: file.start_secs,
                color: track.color,
                extra_data: track.codec_private.clone(),
            };
            demuxer = Some(MkvDemuxer { file, video_info });
        } else if let Some(track) = of_kind(TRACK_TYPE_VIDEO).next() {
            // For the codecs of AVI files, the private data tell which one it is.
            let fourcc = (track.codec_id == "V_MS/VFW/FOURCC" || track.codec_id == "V_QUICKTIME")
                .then(|| track.codec_private.get(16..20))
                .flatten();
            let name = fourcc.map(String::from_utf8_lossy);
            let name = video_codec_name(&name.unwrap_or((&track.codec_id).into()));
            return Err(MediaError::Unsupported(Unsupported::VideoCodec(name)));
        }
        Ok(MkvProbe { has_audio, demuxer })
    }
}

impl VideoDemuxer for MkvDemuxer {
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
        self.file.seek_keyframe(target_abs_secs)
    }

    fn reset(&mut self) -> Result<(), MediaError> {
        self.file.reset()
    }
}

/// The same for a sound track.
pub(crate) struct MkvSoundDemuxer {
    file: MkvFile,
    tracks: Vec<MkvTrack>,
    sound_tracks: Vec<SoundTrackInfo>,
}

impl MkvSoundDemuxer {
    pub(crate) fn open(reader: MediaInput) -> Result<Self, MediaError> {
        let (file, mut tracks) = MkvFile::open(reader)?;
        tracks.retain(|t| t.track_type == TRACK_TYPE_AUDIO);
        let sound_tracks = (tracks.iter())
            .map(|t| SoundTrackInfo {
                track_id: t.number,
                codec: t.codec_id.clone(),
                is_default: t.is_default,
                params: t.packing.as_ref().and_then(|_| {
                    let (rate, channels) = (t.sampling_frequency, t.channels);
                    sound_params::of_mkv(&t.codec_id, &t.codec_private, rate, channels, t.bit_depth)
                }),
            })
            .collect();
        Ok(Self {
            file,
            tracks,
            sound_tracks,
        })
    }
}

impl SoundDemuxer for MkvSoundDemuxer {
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
        match self.tracks.iter().find(|t| t.number == track_id) {
            Some(track) => self.file.play(track, PacketStream::Sound),
            None => Err(MediaError::Audio("no such sound track".to_string())),
        }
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
        self.file.seek_keyframe(target_abs_secs)
    }
}

/// Reads the packets of one track, and of the subtitles.
struct MkvFile {
    reader: MediaInput,
    pos: u64,
    segment_end: Option<u64>,
    first_cluster_pos: u64,
    /// Where the first cluster ends, if known, while the reader is at its start.
    in_first_cluster: Option<Option<u64>>,
    /// The time of the first cluster.
    first_cluster_ticks: Option<u64>,
    /// The same in seconds: this is when the picture or the sound starts.
    start_secs: f64,
    duration_secs: Option<f64>,
    timestamp_scale_ns: u64,
    /// The track that is played, and what its packets are.
    track_id: u64,
    stream: PacketStream,
    codec_delay_secs: f64,
    default_duration_secs: Option<f64>,
    subtitle_tracks: Vec<SubtitleTrackInfo>,
    subtitle_map: HashMap<u64, (usize, SubtitleFormat)>,
    packing: HashMap<u64, Packing>,
    pictures: Vec<Vec<u8>>,
    cues: Vec<CueEntry>,
    cluster_end: Option<u64>,
    cluster_ts_ticks: u64,
    pending: VecDeque<DemuxPacket>,
    eof: bool,
}

impl MkvFile {
    /// Reads what comes before the first cluster. A track has to be chosen before the
    /// first packet: see [`play`](Self::play).
    fn open(mut reader: MediaInput) -> Result<(Self, Vec<MkvTrack>), MediaError> {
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
        let mut in_first_cluster: Option<Option<u64>> = None;
        let mut pictures = Vec::new();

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
                        tracks = parse_tracks(&read_exact_vec(&mut reader, &mut pos, s as usize)?);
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
                ID_ATTACHMENTS => {
                    if let Some(s) = hdr.size.filter(|&s| s <= MAX_HEADER_ELEMENT_BYTES) {
                        let files = read_exact_vec(&mut reader, &mut pos, s as usize)?;
                        pictures = attached_pictures(&files);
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
                                if let Ok(data) = read_exact_vec(&mut reader, &mut tpos, s as usize)
                                {
                                    tracks = parse_tracks(&data);
                                }
                            }
                        }
                    }
                }
            }
        }

        let duration_secs = raw_duration
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| d * timestamp_scale_ns as f64 / 1_000_000_000.0);

        let mut subtitle_tracks = Vec::new();
        let mut subtitle_map = HashMap::new();
        for t in &tracks {
            if t.track_type != TRACK_TYPE_SUBTITLE || t.packing.is_none() {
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

        let packing = (tracks.iter())
            .filter_map(|t| Some((t.number, t.packing.clone()?)))
            .collect();
        let file = MkvFile {
            reader,
            pos,
            segment_end,
            first_cluster_pos: first_cluster_pos.unwrap_or(segment_data_offset),
            in_first_cluster,
            first_cluster_ticks: None,
            start_secs: 0.0,
            duration_secs,
            timestamp_scale_ns,
            track_id: 0,
            stream: PacketStream::Video,
            codec_delay_secs: 0.0,
            default_duration_secs: None,
            subtitle_tracks,
            subtitle_map,
            packing,
            pictures,
            cues,
            cluster_end: None,
            cluster_ts_ticks: 0,
            pending: VecDeque::new(),
            eof: false,
        };
        Ok((file, tracks))
    }

    /// Chooses the track to read, and goes to its first packet.
    fn play(&mut self, track: &MkvTrack, stream: PacketStream) -> Result<(), MediaError> {
        let secs = |ns| ns as f64 / 1_000_000_000.0;
        (self.track_id, self.stream) = (track.number, stream);
        self.codec_delay_secs = secs(track.codec_delay_ns);
        self.default_duration_secs = track.default_duration_ns.map(secs);

        let end_secs = (self.duration_secs.is_none())
            .then(|| self.end_of_last_cluster())
            .flatten();
        let first_cluster = self.first_cluster_pos;
        match (
            self.reader.seek(SeekFrom::Start(first_cluster)),
            self.in_first_cluster.take(),
        ) {
            (Ok(start), _) => self.pos = start,
            // A server that sends the file only from the start, for example. The
            // jumps above need seeking, so the reader is still where it was.
            (Err(_), Some(end)) if !self.reader.is_seekable() => self.cluster_end = end,
            (Err(e), _) => return Err(e.into()),
        }
        // Clusters begin with the time of their first picture or sound, or earlier.
        // (An error here comes up again, or costs a packet, when it is played.)
        while self.first_cluster_ticks.is_none() && self.pending.is_empty() {
            match self.read_element() {
                Ok(true) => {}
                Ok(false) | Err(_) => break,
            }
        }
        self.start_secs = self.ticks_to_secs(self.first_cluster_ticks.unwrap_or(0).into());
        if let Some(end) = end_secs {
            self.duration_secs = Some(end - self.start_secs).filter(|secs| *secs > 0.0);
        }
        Ok(())
    }

    /// When the last picture or sound starts or ends, for a file that doesn't say how
    /// long it is.
    fn end_of_last_cluster(&mut self) -> Option<f64> {
        let (_, end) = self.reader.read_end()?;
        let starts = (0..end.len()).rev();
        let mut starts = starts.filter(|&at| end[at..].starts_with(&ID_CLUSTER.to_be_bytes()));
        starts.find_map(|at| {
            let mut data = &end[at..];
            read_element_header(&mut data, &mut 0).ok()??;
            let mut cluster_ticks = 0;
            let mut last = None;
            for (id, element) in elements(data) {
                let mut block = None;
                let mut duration = 0;
                match id {
                    ID_CLUSTER_TIMESTAMP => cluster_ticks = uint(element),
                    ID_SIMPLE_BLOCK => block = Some(element),
                    ID_BLOCK_GROUP => {
                        for (id, element) in elements(element) {
                            match id {
                                ID_BLOCK => block = Some(element),
                                ID_BLOCK_DURATION => duration = uint(element),
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                let ticks = block.and_then(|block| {
                    let (_, header) = read_vint_slice(block)?;
                    let ticks = i16::from_be_bytes(*block.get(header..)?.first_chunk()?);
                    Some(i128::from(cluster_ticks) + i128::from(ticks) + i128::from(duration))
                });
                last = ticks.max(last);
            }
            last.map(|ticks| self.ticks_to_secs(ticks))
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

    /// Whether anybody wants the packets of this track.
    fn stream_of(&self, track_id: u64) -> Option<PacketStream> {
        if track_id == self.track_id {
            return Some(self.stream);
        }
        let &(store_track_idx, format) = self.subtitle_map.get(&track_id)?;
        Some(PacketStream::Subtitle {
            store_track_idx,
            format,
        })
    }

    /// Reads a block of `size` bytes, or skips one that nobody wants.
    fn read_block(&mut self, size: u64) -> Result<Option<Vec<u8>>, MediaError> {
        let start = size.min(BLOCK_HEADER_BYTES);
        let mut block = read_exact_vec(&mut self.reader, &mut self.pos, start as usize)?;
        let track = read_vint_slice(&block).map(|(track, _)| track);
        let is_wanted = track.is_some_and(|track| self.stream_of(track).is_some());
        // (Over a network, reading on is faster than a new request.)
        if !is_wanted && matches!(self.reader, MediaInput::File { .. }) {
            skip_bytes(&mut self.reader, &mut self.pos, size - start)?;
            return Ok(None);
        }
        let rest = read_exact_vec(&mut self.reader, &mut self.pos, (size - start) as usize)?;
        block.extend(rest);
        Ok(is_wanted.then_some(block))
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
        let Some(stream) = self.stream_of(track_num) else {
            return;
        };
        let is_played = track_num == self.track_id;
        let lacing = (flags >> 1) & 0x03;
        let frames = match parse_laced_frames(payload, lacing) {
            Some(f) => f,
            None => return,
        };
        let pts_ticks = self.cluster_ts_ticks as i128 + rel_ts;
        let delay = if is_played {
            self.codec_delay_secs
        } else {
            0.0
        };
        let pts_secs = self.ticks_to_secs(pts_ticks) - delay;
        let duration_secs = block_duration_ticks.map(|d| self.ticks_to_secs(d as i128));
        let frame_count = frames.len();
        let step_secs = if frame_count > 1 {
            let of_each = duration_secs.map(|d| d / frame_count as f64);
            of_each.or(self.default_duration_secs.filter(|_| is_played))
        } else {
            duration_secs
        };
        for (idx, frame) in frames.into_iter().enumerate() {
            let packing = self.packing.get(&track_num);
            let Some(data) = packing.and_then(|packing| packing.unpack(frame)) else {
                continue;
            };
            self.pending.push_back(DemuxPacket {
                stream,
                pts_secs: match (idx, step_secs) {
                    (0, _) => Some(pts_secs),
                    (_, Some(step)) => Some(pts_secs + idx as f64 * step),
                    // Sound: it goes on where the last frame ends.
                    (_, None) => None,
                },
                duration_secs: step_secs,
                is_keyframe,
                data,
            });
        }
    }

    fn find_cluster_before(&mut self, target_ticks: u64) -> Result<u64, MediaError> {
        // Prefer cues matching the track; otherwise use any cue point.
        let track_id = self.track_id;
        let cue = self
            .cues
            .iter()
            .rev()
            .find(|c| c.track == track_id && c.time_ticks <= target_ticks)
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
        // (All sound is keyframes.)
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
            let limit = next_cluster.unwrap_or(u64::MAX);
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
                    let Ok(keyframe) = self.peek_keyframe(ch.id, &mut scan_pos, s) else {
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
            // One of unknown size ends where the next one begins.
            let next = next_cluster.or_else(|| self.next_cluster_after(scan_pos));
            let Some(next) = next else { break };
            if self.reader.seek(SeekFrom::Start(next)).is_err() {
                break;
            }
            scan_pos = next;
        }
        Ok(best_cluster)
    }

    /// Where the next cluster begins, looking from the element at `pos` on.
    fn next_cluster_after(&mut self, mut pos: u64) -> Option<u64> {
        loop {
            let start = pos;
            let header = read_element_header(&mut self.reader, &mut pos).ok()??;
            if header.id == ID_CLUSTER {
                return Some(start);
            }
            skip_bytes(&mut self.reader, &mut pos, header.size?).ok()?;
        }
    }

    /// Skips a block or block group of `size` bytes. Returns whether it is a
    /// keyframe if it belongs to the track that is played.
    fn peek_keyframe(
        &mut self,
        id: u32,
        pos: &mut u64,
        size: u64,
    ) -> Result<Option<bool>, MediaError> {
        let end = pos.saturating_add(size);
        let mut head = Vec::new();
        let mut has_reference = false;
        if id == ID_SIMPLE_BLOCK {
            head = read_exact_vec(&mut self.reader, pos, size.min(BLOCK_HEADER_BYTES) as usize)?;
        } else {
            while *pos < end {
                let Some(ch) = read_element_header(&mut self.reader, pos)? else {
                    break;
                };
                let Some(s) = ch.size else { break };
                let ch_end = pos.saturating_add(s);
                match ch.id {
                    ID_BLOCK => {
                        let len = s.min(BLOCK_HEADER_BYTES) as usize;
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
        Ok((track == self.track_id).then_some(keyframe))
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
                    if let Some(block) = self.read_block(s)? {
                        let is_key = read_vint_slice(&block)
                            .and_then(|(_, len)| block.get(len + 2))
                            .is_some_and(|flags| flags & 0x80 != 0);
                        self.queue_block(&block, None, is_key);
                    }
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
                                    block_data = self.read_block(bs)?;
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
        "D_WEBVTT/SUBTITLES" | "D_WEBVTT/CAPTIONS" => Some(SubtitleFormat::WebVtt),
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

fn float(data: &[u8]) -> f64 {
    match *data {
        [a, b, c, d] => f32::from_be_bytes([a, b, c, d]).into(),
        [a, b, c, d, e, f, g, h] => f64::from_be_bytes([a, b, c, d, e, f, g, h]),
        _ => 0.0,
    }
}

fn string(data: &[u8]) -> String {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    String::from_utf8_lossy(&data[..end]).into_owned()
}

/// How the frames of a track with these encodings are stored, if it is one of the
/// ways that are known.
fn parse_encodings(encodings: &[u8]) -> Option<Packing> {
    let mut encodings = elements(encodings).filter(|(id, _)| *id == ID_CONTENT_ENCODING);
    let Some((_, encoding)) = encodings.next() else {
        return Some(Packing::None);
    };
    let (mut algorithm, mut settings) = (0, Vec::new());
    for (id, data) in elements(encoding) {
        match id {
            // Of the frames alone, not of the codec's private data.
            ID_CONTENT_ENCODING_SCOPE if uint(data) != 1 => return None,
            ID_CONTENT_COMPRESSION => {
                for (id, data) in elements(data) {
                    match id {
                        ID_CONTENT_COMP_ALGO => algorithm = uint(data),
                        ID_CONTENT_COMP_SETTINGS => settings = data.to_vec(),
                        _ => {}
                    }
                }
            }
            ID_CONTENT_ENCRYPTION => return None,
            _ => {}
        }
    }
    match (algorithm, encodings.next()) {
        (0, None) => Some(Packing::Zlib),
        (3, None) => Some(Packing::Stripped(settings)),
        _ => None,
    }
}

/// The images among attached files.
fn attached_pictures(attachments: &[u8]) -> Vec<Vec<u8>> {
    let is_image = |media_type: &str, name: &str| {
        let extensions = [".jpg", ".jpeg", ".png", ".webp", ".bmp"];
        let name = name.to_ascii_lowercase();
        media_type.starts_with("image/") || extensions.iter().any(|end| name.ends_with(end))
    };
    let files = elements(attachments).filter(|(id, _)| *id == ID_ATTACHED_FILE);
    files
        .filter_map(|(_, file)| {
            let part = |wanted| elements(file).find(|(id, _)| *id == wanted);
            let text = |id| part(id).map(|(_, data)| string(data)).unwrap_or_default();
            let (_, data) = part(ID_FILE_DATA)?;
            is_image(&text(ID_FILE_MEDIA_TYPE), &text(ID_FILE_NAME)).then(|| data.to_vec())
        })
        .collect()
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

fn parse_tracks(data: &[u8]) -> Vec<MkvTrack> {
    let entries = elements(data).filter(|(id, _)| *id == ID_TRACK_ENTRY);
    entries.map(|(_, entry)| parse_track(entry)).collect()
}

fn parse_track(entry: &[u8]) -> MkvTrack {
    let mut track = MkvTrack {
        is_default: true,
        sampling_frequency: 8000.0,
        channels: 1,
        packing: Some(Packing::None),
        ..Default::default()
    };
    for (id, data) in elements(entry) {
        match id {
            ID_TRACK_NUMBER => track.number = uint(data),
            ID_TRACK_TYPE => track.track_type = uint(data),
            ID_FLAG_DEFAULT => track.is_default = uint(data) != 0,
            ID_CODEC_ID => track.codec_id = string(data),
            ID_CODEC_PRIVATE => track.codec_private = data.to_vec(),
            ID_CODEC_DELAY => track.codec_delay_ns = uint(data),
            ID_DEFAULT_DURATION => {
                track.default_duration_ns = Some(uint(data)).filter(|ns| *ns > 0);
            }
            ID_LANGUAGE | ID_LANGUAGE_BCP47 if !data.is_empty() => {
                track.language = Some(string(data));
            }
            ID_CONTENT_ENCODINGS => track.packing = parse_encodings(data),
            ID_VIDEO => {
                for (id, data) in elements(data) {
                    match id {
                        ID_PIXEL_WIDTH => track.pixel_width = uint(data) as u32,
                        ID_PIXEL_HEIGHT => track.pixel_height = uint(data) as u32,
                        ID_COLOUR => track.color = parse_colour(data),
                        _ => {}
                    }
                }
            }
            ID_AUDIO => {
                for (id, data) in elements(data) {
                    match id {
                        ID_SAMPLING_FREQUENCY => track.sampling_frequency = float(data),
                        ID_CHANNELS => track.channels = uint(data),
                        ID_BIT_DEPTH => track.bit_depth = uint(data),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    track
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
        let stripped = parse_encodings(&start).unwrap();
        assert_eq!(stripped.unpack(vec![3]), Some(vec![1, 2, 3]));
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
        io::Write::write_all(&mut zlib, b"text").unwrap();
        let zipped = parse_encodings(&encoding(0, &[])).unwrap();
        assert_eq!(
            zipped.unpack(zlib.finish().unwrap()),
            Some(b"text".to_vec())
        );
        assert_eq!(zipped.unpack(b"text".to_vec()), None);
        // Another algorithm, or two of them.
        assert!(parse_encodings(&encoding(1, &[])).is_none());
        assert!(parse_encodings(&[&start[..], &start].concat()).is_none());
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
        assert!(demuxer.file.cues.is_empty());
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
