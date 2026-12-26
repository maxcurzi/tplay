//! Reads the packets of a sound track, whatever kind of file it is in.

use crate::audio::aac::Aac;
use crate::container::{DemuxPacket, PacketStream, SoundDemuxer, SubtitleTrackInfo};
use crate::io::MediaInput;
use crate::mkv_demux::MkvSoundDemuxer;
use crate::mp4_demux::Mp4SoundDemuxer;
use crate::names::sound_codec_name;
use crate::sniff::{ContainerKind, mp3_in_wav, sniff_container};
use crate::{MediaError, Unsupported};
use std::io::{Read, Seek, SeekFrom};
use symphonia_core::codecs::CodecParameters;
use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia_core::codecs::registry::CodecRegistry;
use symphonia_core::common::Tier;
use symphonia_core::errors::{Error as SymphoniaError, SeekErrorKind};
use symphonia_core::formats::probe::Hint;
use symphonia_core::formats::{
    Attachment, FormatOptions, FormatReader, SeekMode, SeekTo, TrackType,
};
use symphonia_core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia_core::meta::MetadataOptions;
use symphonia_core::packet::Packet;
use symphonia_core::units::{Duration, Time, TimeBase, Timestamp};

/// How many times in a row a damaged file may fail to give a packet.
const MAX_CONSECUTIVE_ERRORS: u32 = 1000;

/// What comes next in a file.
pub(crate) enum Item {
    /// Sound, and its time in the file, if it says.
    Sound(Packet, Option<f64>),
    Subtitle(DemuxPacket),
    /// Another stream starts in a chained Ogg file, such as the next song of a recorded
    /// web radio. It has tracks and times of its own, and a track has to be chosen anew.
    NewStream,
    /// Something of no interest, or damaged.
    Nothing,
    End,
}

/// How a jump ended.
#[derive(PartialEq)]
pub(crate) enum Sought {
    Done,
    PastTheEnd,
    /// It is still where it was.
    Failed,
}

/// A track that is ready to be played.
pub(crate) struct Track {
    pub(crate) decoder: Box<dyn AudioDecoder>,
    /// The time in the file at which it starts.
    pub(crate) start_secs: Option<f64>,
    /// The sound can also start later than that: not every reader knows.
    pub(crate) may_start_later: bool,
    /// The codec of the track that would be played if it could be decoded.
    pub(crate) passed_over: Option<String>,
}

/// Reads from a file.
pub(crate) enum SoundReader {
    /// One that can also have a video: this crate reads both.
    Container {
        demuxer: Box<dyn SoundDemuxer>,
        /// Of the track that is played.
        sample_rate: u32,
    },
    Other(SymphoniaReader),
}

pub(crate) struct SymphoniaReader {
    format: Box<dyn FormatReader>,
    track_id: u32,
    time_base: Option<TimeBase>,
    errors: u32,
}

/// Whether the name is that of a sound file that has no mark at the start.
fn is_name_of_sound(name: &str) -> bool {
    let name = extension(name).unwrap_or_default().to_ascii_lowercase();
    ["mp3", "mp2", "mp1", "mpga", "aac"].contains(&name.as_str())
}

/// The extension of a file or a URL.
fn extension(name: &str) -> Option<&str> {
    let path = name.split(['?', '#']).next()?;
    std::path::Path::new(path).extension()?.to_str()
}

impl SoundReader {
    /// Finds out what kind of file it is. A track has to be chosen before the first
    /// packet: see [`open_a_track`](Self::open_a_track).
    pub(crate) fn open(input: MediaInput, name: Option<&str>) -> Result<Self, MediaError> {
        let (input, head) = input.sniff()?;
        let sound: Box<dyn SoundDemuxer> = match sniff_container(&head) {
            ContainerKind::Mkv => Box::new(MkvSoundDemuxer::open(input)?),
            ContainerKind::Mp4 => Box::new(Mp4SoundDemuxer::open(input)?),
            ContainerKind::Unsupported(what) => return Err(MediaError::Unsupported(what)),
            ContainerKind::Unknown if !name.is_some_and(is_name_of_sound) => {
                return Err(MediaError::Unsupported(Unsupported::Format(None)));
            }
            ContainerKind::Sound | ContainerKind::Unknown => {
                let start = mp3_in_wav(&head).unwrap_or(0);
                let reader = SymphoniaReader::open(input, start, name)?;
                return Ok(SoundReader::Other(reader));
            }
        };
        Ok(SoundReader::Container {
            demuxer: sound,
            sample_rate: 0,
        })
    }

    /// Opens the track that the file wants to be played, or else the first one that can
    /// be decoded.
    pub(crate) fn open_a_track(&mut self, with_subtitles: bool) -> Result<Track, MediaError> {
        match self {
            SoundReader::Container {
                demuxer,
                sample_rate,
            } => {
                let tracks = demuxer.sound_tracks();
                let default = tracks.iter().find(|t| t.is_default).or(tracks.first());
                let default = default.ok_or_else(no_sound)?;
                let name = || sound_codec_name(&default.codec);
                let openable = std::iter::once(default).chain(tracks).find_map(|track| {
                    let params = track.params.as_ref()?;
                    let decoder = decoder(params, &track.codec).ok()?;
                    Some((track.track_id, params.sample_rate, decoder))
                });
                let (track_id, rate, decoder) = openable
                    .ok_or_else(|| MediaError::Unsupported(Unsupported::AudioCodec(name())))?;
                let passed_over = (track_id != default.track_id).then(name);
                *sample_rate = rate.unwrap_or(0);
                demuxer.play(track_id, with_subtitles)?;
                Ok(Track {
                    decoder,
                    start_secs: Some(demuxer.start_secs()),
                    may_start_later: false,
                    passed_over,
                })
            }
            SoundReader::Other(reader) => reader.open_a_track(),
        }
    }

    pub(crate) fn duration_secs(&self) -> Option<f64> {
        match self {
            SoundReader::Container { demuxer, .. } => demuxer.duration_secs(),
            SoundReader::Other(reader) => reader.duration_secs(),
        }
    }

    pub(crate) fn subtitle_tracks(&self) -> &[SubtitleTrackInfo] {
        match self {
            SoundReader::Container { demuxer, .. } => demuxer.subtitle_tracks(),
            SoundReader::Other(_) => &[],
        }
    }

    /// Takes the pictures that come with music.
    pub(crate) fn pictures(&mut self) -> Vec<Vec<u8>> {
        match self {
            SoundReader::Container { demuxer, .. } => demuxer.pictures(),
            SoundReader::Other(reader) => reader.pictures(),
        }
    }

    /// Reads on. An error is one that it can't go on after.
    pub(crate) fn next(&mut self) -> Result<Item, MediaError> {
        let (demuxer, sample_rate) = match self {
            SoundReader::Container {
                demuxer,
                sample_rate,
            } => (demuxer, *sample_rate),
            SoundReader::Other(reader) => return reader.next(),
        };
        let packet = match demuxer.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => return Ok(Item::End),
            Err(error @ MediaError::Read(_)) => return Err(error),
            // It is cut off, or damaged from here on.
            Err(_) => return Ok(Item::End),
        };
        Ok(match packet.stream {
            PacketStream::Sound => {
                let frames = packet.duration_secs.unwrap_or(0.0) * f64::from(sample_rate);
                let duration = Duration::from(frames.round() as u64);
                let sound = Packet::new(0, Timestamp::ZERO, duration, packet.data);
                Item::Sound(sound, packet.pts_secs)
            }
            PacketStream::Subtitle { .. } => Item::Subtitle(packet),
            PacketStream::Video => Item::Nothing,
        })
    }

    /// Goes to a packet at or before the time `secs` in the file.
    pub(crate) fn seek(&mut self, secs: f64) -> Sought {
        let secs = secs.max(0.0);
        match self {
            SoundReader::Container { demuxer, .. } => match demuxer.seek(secs) {
                Ok(true) => Sought::Done,
                _ => Sought::Failed,
            },
            SoundReader::Other(reader) => reader.seek(secs),
        }
    }
}

fn no_sound() -> MediaError {
    MediaError::Audio("no audio stream found".to_string())
}

/// `codec` is its name in the file.
fn decoder(
    params: &AudioCodecParameters,
    codec: &str,
) -> Result<Box<dyn AudioDecoder>, MediaError> {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    registry.register_audio_decoder_at_tier::<symphonia_opus::OpusDecoder>(Tier::Fallback);
    registry.register_audio_decoder_at_tier::<Aac>(Tier::Preferred);
    registry
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(|_| MediaError::Unsupported(Unsupported::AudioCodec(sound_codec_name(codec))))
}

impl SymphoniaReader {
    /// Reads the sound that starts at the byte `start`.
    fn open(mut input: MediaInput, start: u64, name: Option<&str>) -> Result<Self, MediaError> {
        let mut hint = Hint::new();
        if let Some(extension) = name.and_then(extension) {
            hint.with_extension(extension);
        }
        let source: Box<dyn MediaSource> = if start == 0 {
            Box::new(input)
        } else {
            std::io::copy(&mut (&mut input).take(start), &mut std::io::sink())?;
            hint = Hint::new();
            Box::new(FromStart { input, start })
        };
        let stream = MediaSourceStream::new(source, MediaSourceStreamOptions::default());
        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                stream,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|error| match error {
                SymphoniaError::Unsupported(_) => {
                    MediaError::Unsupported(Unsupported::Format(None))
                }
                error => MediaError::Audio(format!("can't read the sound: {error}")),
            })?;
        Ok(Self {
            format,
            track_id: 0,
            time_base: None,
            errors: 0,
        })
    }

    fn open_a_track(&mut self) -> Result<Track, MediaError> {
        let default = self.format.default_track(TrackType::Audio);
        let mut first_error = None;
        for track in default.into_iter().chain(self.format.tracks()) {
            let Some(CodecParameters::Audio(params)) = &track.codec_params else {
                continue;
            };
            match decoder(params, "") {
                Ok(decoder) => {
                    let start = track.time_base.and_then(|tb| tb.calc_time(track.start_ts));
                    self.track_id = track.id;
                    self.time_base = track.time_base;
                    return Ok(Track {
                        decoder,
                        start_secs: start.map(|time| time.as_secs_f64()),
                        may_start_later: true,
                        passed_over: None,
                    });
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        Err(first_error.unwrap_or_else(no_sound))
    }

    fn duration_secs(&self) -> Option<f64> {
        let tracks = self.format.tracks();
        let track = tracks.iter().find(|track| track.id == self.track_id)?;
        let secs = |time_base: Option<TimeBase>, duration| {
            Some(time_base?.calc_duration(duration?)?.as_secs_f64())
        };
        let by_frames = || {
            let frames = track.num_frames?;
            let Some(CodecParameters::Audio(params)) = &track.codec_params else {
                return None;
            };
            let rate = params.sample_rate.filter(|rate| *rate > 0);
            rate.map(|rate| frames as f64 / f64::from(rate))
                .or_else(|| secs(track.time_base, Some(Duration::from(frames))))
        };
        let of_all = self.format.media_info();
        let is_valid = |secs: &f64| secs.is_finite() && *secs > 0.0;
        secs(track.time_base, track.duration)
            .filter(is_valid)
            .or_else(by_frames)
            .filter(is_valid)
            .or_else(|| secs(of_all.time_base, of_all.duration))
            .filter(is_valid)
    }

    fn pictures(&mut self) -> Vec<Vec<u8>> {
        let mut pictures = Vec::new();
        if let Some(revision) = self.format.metadata().current() {
            let visuals = revision.media.visuals.iter();
            pictures.extend(visuals.map(|visual| visual.data.to_vec()));
        }
        for attachment in self.format.attachments() {
            if let Attachment::File(file) = attachment {
                pictures.push(file.data.to_vec());
            }
        }
        pictures
    }

    fn next(&mut self) -> Result<Item, MediaError> {
        let packet = match self.format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => return Ok(Item::End),
            Err(SymphoniaError::ResetRequired) => return Ok(Item::NewStream),
            Err(SymphoniaError::IoError(error)) => {
                return match error.kind() {
                    std::io::ErrorKind::UnexpectedEof => Ok(Item::End),
                    // The input has already tried to go on reading for a while.
                    _ => Err(MediaError::Read(error.to_string())),
                };
            }
            Err(_) => {
                self.errors += 1;
                let is_hopeless = self.errors >= MAX_CONSECUTIVE_ERRORS;
                return Ok(if is_hopeless {
                    Item::End
                } else {
                    Item::Nothing
                });
            }
        };
        self.errors = 0;
        if packet.track_id != self.track_id {
            return Ok(Item::Nothing);
        }
        let time = self.time_base.and_then(|tb| tb.calc_time(packet.pts));
        Ok(Item::Sound(packet, time.map(|time| time.as_secs_f64())))
    }

    fn seek(&mut self, secs: f64) -> Sought {
        let sought = self.format.seek(
            SeekMode::Coarse,
            SeekTo::Time {
                time: Time::try_from_secs_f64(secs).unwrap_or(Time::ZERO),
                track_id: Some(self.track_id),
            },
        );
        match sought {
            Ok(_) => Sought::Done,
            Err(SymphoniaError::SeekError(SeekErrorKind::OutOfRange)) => Sought::PastTheEnd,
            Err(_) => Sought::Failed,
        }
    }
}

/// What follows the first `start` bytes of a file, as if it were a file of its own.
struct FromStart {
    input: MediaInput,
    start: u64,
}

impl Read for FromStart {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.input.read(buf)
    }
}

impl Seek for FromStart {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let to = match to {
            SeekFrom::Start(at) => SeekFrom::Start(at.saturating_add(self.start)),
            other => other,
        };
        Ok(self.input.seek(to)?.saturating_sub(self.start))
    }
}

impl MediaSource for FromStart {
    fn is_seekable(&self) -> bool {
        self.input.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.input.byte_len()?.saturating_sub(self.start))
    }
}
