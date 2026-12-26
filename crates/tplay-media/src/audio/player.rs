//! Pure-Rust audio player built on Symphonia 0.6 + `symphonia-opus`, driving
//! [`AudioSink`] (`cpal` or silent wall-clock fallback) through [`Wsola`] for
//! pitch-preserving speed control (`0.5x..=2.0x`).

use crate::audio::output::{AudioSink, OutputState};
use crate::audio::stretch::Wsola;
use crate::audio::tap::AudioTap;
use crate::container::{SubtitleFormat, SubtitleSink};
use crate::io::{MediaInput, PipeStream, StopFn};
use crate::{MediaError, OpenError, duration_from_secs};
use crossbeam_channel::{Receiver, Sender, unbounded};
use std::collections::HashMap;
use std::f32::consts::FRAC_1_SQRT_2;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use symphonia_core::audio::{Channels, Position};
use symphonia_core::codecs::CodecParameters;
use symphonia_core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia_core::codecs::registry::CodecRegistry;
use symphonia_core::codecs::subtitle::well_known::{
    CODEC_ID_ASS, CODEC_ID_MOV_TEXT, CODEC_ID_SRT, CODEC_ID_SSA, CODEC_ID_TEXT_UTF8,
    CODEC_ID_WEBVTT,
};
use symphonia_core::common::Tier;
use symphonia_core::errors::{Error as SymphoniaError, SeekErrorKind};
use symphonia_core::formats::probe::Hint;
use symphonia_core::formats::{
    Attachment, FormatOptions, FormatReader, SeekMode, SeekTo, TrackType,
};
use symphonia_core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia_core::meta::MetadataOptions;
use symphonia_core::units::{Time, TimeBase};

/// Subtitle side-channel passed to [`PureAudioPlayer`] for audio-only containers.
pub struct PureAudioSubtitles {
    pub sink: Arc<dyn SubtitleSink>,
    pub tracks: HashMap<u32, (usize, SubtitleFormat)>,
}

/// Where [`PureAudioPlayer`] reads audio from.
pub enum PureAudioSource {
    /// Reuse an already-probed Symphonia demuxer (single-open music).
    Opened {
        format: Box<dyn FormatReader>,
        track_id: u32,
        /// The time in the file that is 0 for the viewer, if it isn't this track that
        /// tells (see [`OpenedAudio::in_time_with`]).
        start_secs: Option<f64>,
        tap: Option<Arc<Mutex<AudioTap>>>,
        subtitles: Option<PureAudioSubtitles>,
        /// Interrupts the read that `format` may be waiting in.
        interrupt: Arc<AtomicBool>,
    },
    /// Open a local file or HTTP(S) URL.
    Path(String),
    /// Read from a buffered streaming pipe.
    Pipe(Box<dyn PipeStream>),
}

/// Result of probing an audio stream with Symphonia before starting playback.
pub struct OpenedAudio {
    format: Box<dyn FormatReader>,
    track_id: u32,
    start_secs: Option<f64>,
    duration_secs: Option<f64>,
    interrupt: Arc<AtomicBool>,
}

impl OpenedAudio {
    /// Duration in seconds of the selected audio track, if known.
    pub fn duration_secs(&self) -> Option<f64> {
        self.duration_secs
    }

    /// Has the sound start together with the video that it belongs to:
    /// `sound_start_secs` is for each sound track the time that is 0 seconds for the
    /// viewer.
    #[must_use]
    pub fn in_time_with(mut self, sound_start_secs: &HashMap<u32, f64>) -> Self {
        self.start_secs = sound_start_secs.get(&self.track_id).copied();
        self
    }

    /// Scans metadata visuals and image attachments, returning the first item
    /// accepted by `decode`.
    pub fn extract_cover_art<T>(
        &mut self,
        mut decode: impl FnMut(&[u8]) -> Option<T>,
    ) -> Option<T> {
        if let Some(rev) = self.format.metadata().current() {
            for visual in &rev.media.visuals {
                if let Some(img) = decode(&visual.data) {
                    return Some(img);
                }
            }
        }
        for att in self.format.attachments() {
            if let Attachment::File(file) = att {
                let is_image_mime = file
                    .media_type
                    .as_deref()
                    .is_some_and(|m| m.starts_with("image/"));
                let is_image_name = std::path::Path::new(&file.name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| {
                        matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "jpg" | "jpeg" | "png" | "webp" | "bmp"
                        )
                    });
                if is_image_mime || is_image_name {
                    if let Some(img) = decode(&file.data) {
                        return Some(img);
                    }
                }
            }
        }
        None
    }

    /// Returns embedded text subtitle tracks as `(container_track_id, language, format)`.
    pub fn subtitle_tracks(&self) -> Vec<(u32, Option<String>, SubtitleFormat)> {
        let mut out = Vec::new();
        for track in self.format.tracks() {
            let Some(CodecParameters::Subtitle(sub)) = &track.codec_params else {
                continue;
            };
            let fmt = if sub.codec == CODEC_ID_TEXT_UTF8
                || sub.codec == CODEC_ID_SRT
                || sub.codec == CODEC_ID_WEBVTT
            {
                SubtitleFormat::PlainText
            } else if sub.codec == CODEC_ID_ASS || sub.codec == CODEC_ID_SSA {
                SubtitleFormat::MkvAss
            } else if sub.codec == CODEC_ID_MOV_TEXT {
                SubtitleFormat::MovText
            } else {
                continue;
            };
            out.push((track.id, track.language.clone(), fmt));
        }
        out
    }

    /// Converts this probed handle into a [`PureAudioSource`] for [`PureAudioPlayer::new`].
    pub fn into_source(
        self,
        tap: Option<Arc<Mutex<AudioTap>>>,
        subtitles: Option<PureAudioSubtitles>,
    ) -> PureAudioSource {
        PureAudioSource::Opened {
            format: self.format,
            track_id: self.track_id,
            start_secs: self.start_secs,
            tap,
            subtitles,
            interrupt: self.interrupt,
        }
    }
}

/// Probes `input` with Symphonia and verifies a pure-Rust decoder exists for its
/// selected audio track.
pub fn probe_audio(
    input: MediaInput,
    hint_ext_or_path: Option<&str>,
) -> Result<OpenedAudio, MediaError> {
    let interrupt = Arc::new(AtomicBool::new(false));
    let format = probe_format(input.or_stop_on(&interrupt), hint_ext_or_path)?;
    let track_id = open_a_track(format.as_ref())?.id;
    let duration_secs = track_duration_secs(format.as_ref(), track_id);
    Ok(OpenedAudio {
        format,
        track_id,
        start_secs: None,
        duration_secs,
        interrupt,
    })
}

const BUFFER_TARGET_SECS: f64 = 0.25;
const IDLE_SLEEP: Duration = Duration::from_millis(10);
const TIMELINE_DRIFT_TOLERANCE: f64 = 0.05;
/// How long the sound may let the video go ahead, in seconds. (A damaged file can
/// claim that it starts in a year.)
const MAX_SILENCE: f64 = 60.0;
const MAX_CONSECUTIVE_DECODE_ERRORS: u32 = 32;

/// Builds a Symphonia codec registry with all enabled decoders plus `symphonia-opus`.
pub(crate) fn build_codec_registry() -> CodecRegistry {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    registry.register_audio_decoder_at_tier::<symphonia_opus::OpusDecoder>(Tier::Fallback);
    registry
}

/// Wraps a seekable reader and replaces selected 4-byte MP4 box tags (e.g.
/// oversized `hvcC`/`avcC` atoms rejected by `symphonia-format-isomp4`) with
/// `free`, preserving every byte offset in the file.
struct PatchingMediaSource<R> {
    inner: R,
    pos: u64,
    patches: Vec<u64>,
}

impl<R: std::io::Read> std::io::Read for PatchingMediaSource<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        let read_start = self.pos;
        let read_end = read_start.saturating_add(n as u64);
        for &patch_off in &self.patches {
            let patch_end = patch_off.saturating_add(4);
            let ov_start = read_start.max(patch_off);
            let ov_end = read_end.min(patch_end);
            if ov_start < ov_end {
                let dst_start = (ov_start - read_start) as usize;
                let dst_end = (ov_end - read_start) as usize;
                let src_start = (ov_start - patch_off) as usize;
                let src_end = (ov_end - patch_off) as usize;
                buf[dst_start..dst_end].copy_from_slice(&b"free"[src_start..src_end]);
            }
        }
        self.pos = read_end;
        Ok(n)
    }
}

impl<R: std::io::Seek> std::io::Seek for PatchingMediaSource<R> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        let new_pos = self.inner.seek(pos)?;
        self.pos = new_pos;
        Ok(new_pos)
    }
}

impl<R: MediaSource> MediaSource for PatchingMediaSource<R> {
    fn is_seekable(&self) -> bool {
        self.inner.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.inner.byte_len()
    }
}

/// Probes a [`MediaInput`] using Symphonia 0.6.
pub(crate) fn probe_format(
    mut input: MediaInput,
    hint_ext_or_path: Option<&str>,
) -> Result<Box<dyn FormatReader>, MediaError> {
    let mut hint = Hint::new();
    if let Some(name) = hint_ext_or_path {
        let path_part = name.split(['?', '#']).next().unwrap_or(name);
        if let Some(ext) = std::path::Path::new(path_part)
            .extension()
            .and_then(|e| e.to_str())
        {
            if !ext.is_empty() {
                hint.with_extension(ext);
            }
        }
    }
    let patches = if input.is_seekable() {
        crate::mp4_demux::find_oversized_video_config_boxes(&mut input)
    } else {
        Vec::new()
    };
    let source: Box<dyn MediaSource> = if patches.is_empty() {
        Box::new(input)
    } else {
        Box::new(PatchingMediaSource {
            inner: input,
            pos: 0,
            patches,
        })
    };
    let mss = MediaSourceStream::new(source, MediaSourceStreamOptions::default());
    symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| MediaError::Audio(format!("failed to probe audio: {e}")))
}

/// Computes the duration in seconds for a Symphonia track, if known.
pub(crate) fn track_duration_secs(format: &dyn FormatReader, track_id: u32) -> Option<f64> {
    let track = format.tracks().iter().find(|t| t.id == track_id)?;
    if let (Some(tb), Some(dur)) = (track.time_base, track.duration) {
        if let Some(secs) = tb.calc_duration(dur).map(|t| t.as_secs_f64()) {
            if secs.is_finite() && secs > 0.0 {
                return Some(secs);
            }
        }
    }
    if let (Some(tb), Some(nframes), Some(CodecParameters::Audio(ap))) = (
        track.time_base,
        track.num_frames,
        track.codec_params.as_ref(),
    ) {
        if let Some(rate) = ap.sample_rate.filter(|&r| r > 0) {
            let secs = nframes as f64 / rate as f64;
            if secs.is_finite() && secs > 0.0 {
                return Some(secs);
            }
        }
        if let Some(secs) = tb
            .calc_duration(symphonia_core::units::Duration::from(nframes))
            .map(|t| t.as_secs_f64())
        {
            if secs.is_finite() && secs > 0.0 {
                return Some(secs);
            }
        }
    }
    let mi = format.media_info();
    if let (Some(tb), Some(dur)) = (mi.time_base, mi.duration) {
        if let Some(secs) = tb.calc_duration(dur).map(|t| t.as_secs_f64()) {
            if secs.is_finite() && secs > 0.0 {
                return Some(secs);
            }
        }
    }
    None
}

enum DecodeCmd {
    Seek(f64, u64),
    SetSpeed(f64),
    Stop,
}

/// Pure-Rust audio player backed by `cpal` (or a silent wall-clock sink).
pub struct PureAudioPlayer {
    _sink: AudioSink,
    state: Arc<OutputState>,
    cmd_tx: Sender<DecodeCmd>,
    worker: Option<JoinHandle<()>>,
    stop_flag: Arc<AtomicBool>,
    seek_gen: Arc<AtomicU64>,
    tap: Option<Arc<Mutex<AudioTap>>>,
    fatal_error: Arc<Mutex<Option<String>>>,
    current_speed: f64,
    volume_percent: f64,
    duration_secs: Option<f64>,
}

impl PureAudioPlayer {
    /// Opens `source` to play from `start_at` seconds (or the top), stopping when `stop` returns `true`.
    pub fn new(
        source: PureAudioSource,
        start_at: Option<f64>,
        stop: StopFn,
    ) -> Result<Self, MediaError> {
        let mut stop_flag = Arc::new(AtomicBool::new(false));
        let seek_gen = Arc::new(AtomicU64::new(0));
        let fatal_error = Arc::new(Mutex::new(None));

        let (mut format, track, start_secs, tap, subtitles) = match source {
            PureAudioSource::Opened {
                format,
                track_id,
                start_secs,
                tap,
                subtitles,
                interrupt,
            } => {
                stop_flag = interrupt;
                let track = open_track(format.as_ref(), track_id)?;
                (format, track, start_secs, tap, subtitles)
            }
            PureAudioSource::Path(path) => {
                let (input, _) = MediaInput::open_path(&path, Arc::clone(&stop))
                    .map_err(|e: OpenError| MediaError::Audio(e.into_error(&path).to_string()))?;
                let format = probe_format(input.or_stop_on(&stop_flag), Some(&path))?;
                let track = open_a_track(format.as_ref())?;
                (format, track, None, None, None)
            }
            PureAudioSource::Pipe(reader) => {
                let input = MediaInput::from_pipe(reader, Arc::clone(&stop));
                let format = probe_format(input.or_stop_on(&stop_flag), None)?;
                let track = open_a_track(format.as_ref())?;
                (format, track, None, None, None)
            }
        };

        let OpenedTrack {
            id: track_id,
            decoder,
            time_base,
            start_offset,
        } = track;
        let duration_secs = track_duration_secs(format.as_ref(), track_id);
        let start_offset = start_secs.or(start_offset);
        let sub_time_bases = subtitle_time_bases(format.as_ref());

        let initial_secs = start_at
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(0.0);
        let pts_offset_secs = if initial_secs > 0.0 {
            Some(start_offset.unwrap_or(0.0))
        } else {
            start_offset
        };
        if initial_secs > 0.0 {
            let abs_secs = initial_secs + pts_offset_secs.unwrap_or(0.0);
            let _ = format.seek(
                SeekMode::Coarse,
                SeekTo::Time {
                    time: Time::try_from_secs_f64(abs_secs).unwrap_or(Time::ZERO),
                    track_id: Some(track_id),
                },
            );
        }

        let sink = AudioSink::new(initial_secs);
        let state = sink.state();
        let out_rate = sink.sample_rate();
        let out_channels = sink.channels();
        let (cmd_tx, cmd_rx) = unbounded();

        let worker_ctx = DecodeWorker {
            format,
            decoder,
            track_id,
            time_base,
            subtitles,
            sub_time_bases,
            pts_offset_secs,
            start_offset,
            start_may_be_later: start_secs.is_none() && initial_secs == 0.0,
            stream_start_secs: 0.0,
            state: Arc::clone(&state),
            out_rate,
            out_channels,
            tap: tap.clone(),
            cmd_rx,
            stop,
            stop_flag: Arc::clone(&stop_flag),
            seek_gen: Arc::clone(&seek_gen),
            seen_gen: 0,
            fatal_error: Arc::clone(&fatal_error),
            consecutive_errors: 0,
            resampler: CubicResampler::new(out_channels),
            stretcher: Wsola::new(out_rate, out_channels),
            discard_until_secs: (initial_secs > 0.0).then_some(initial_secs),
            resync_on_next_frame: false,
            emitted_media_secs: initial_secs,
            have_timeline_anchor: false,
            after_silence: None,
            last_pts_secs: initial_secs,
            eof: false,
            tap_finished: false,
            f32_buf: Vec::new(),
            remixed_buf: Vec::new(),
            resampled_buf: Vec::new(),
            stretched_buf: Vec::new(),
        };

        let worker = thread::Builder::new()
            .name("tplay-audio-decode".into())
            .spawn(move || worker_ctx.run())
            .map_err(|e| MediaError::Audio(format!("failed to start audio thread: {e}")))?;

        Ok(Self {
            _sink: sink,
            state,
            cmd_tx,
            worker: Some(worker),
            stop_flag,
            seek_gen,
            tap,
            fatal_error,
            current_speed: 1.0,
            volume_percent: 100.0,
            duration_secs,
        })
    }

    fn shutdown(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.state.set_stopped();
        let _ = self.cmd_tx.send(DecodeCmd::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    pub fn pause(&mut self) -> Result<(), MediaError> {
        self.state.set_paused(true);
        Ok(())
    }

    pub fn resume(&mut self) -> Result<(), MediaError> {
        self.state.set_paused(false);
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), MediaError> {
        self.shutdown();
        Ok(())
    }

    pub fn toggle_mute(&mut self) -> Result<(), MediaError> {
        self.state.set_muted(!self.state.is_muted());
        Ok(())
    }

    pub fn volume_up(&mut self) -> Result<(), MediaError> {
        self.set_volume(self.volume_percent + 5.0)
    }

    pub fn volume_down(&mut self) -> Result<(), MediaError> {
        self.set_volume(self.volume_percent - 5.0)
    }

    pub fn set_volume(&mut self, percent: f64) -> Result<(), MediaError> {
        let clamped = if percent.is_finite() {
            percent.clamp(0.0, 150.0)
        } else {
            100.0
        };
        self.volume_percent = clamped;
        self.state.set_volume((clamped / 100.0) as f32);
        Ok(())
    }

    pub fn rewind(&mut self) -> Result<(), MediaError> {
        self.seek_absolute(0.0)
    }

    pub fn seek(&mut self, seconds: f64) -> Result<(), MediaError> {
        if !seconds.is_finite() {
            return Ok(());
        }
        let target = (self.get_position().as_secs_f64() + seconds).max(0.0);
        self.seek_absolute(target)
    }

    pub fn seek_absolute(&mut self, seconds: f64) -> Result<(), MediaError> {
        if !seconds.is_finite() {
            return Ok(());
        }
        let target = seconds.max(0.0);
        let seek_id = self.seek_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.state.clear_and_seek(target, seek_id);
        if let Some(tap) = &self.tap {
            if let Ok(mut tap) = tap.lock() {
                tap.reset();
            }
        }
        let _ = self.cmd_tx.send(DecodeCmd::Seek(target, seek_id));
        Ok(())
    }

    pub fn seek_percent(&mut self, pct: f64) -> Result<(), MediaError> {
        if !pct.is_finite() {
            return Ok(());
        }
        if let Some(dur) = self.duration_secs {
            return self.seek_absolute(dur * pct.clamp(0.0, 1.0));
        }
        Ok(())
    }

    pub fn get_position(&self) -> Duration {
        duration_from_secs(self.state.media_pos_secs())
    }

    pub fn get_active_speed(&self) -> f64 {
        self.state.active_speed() as f64
    }

    pub fn take_error(&mut self) -> Option<String> {
        self.fatal_error.lock().ok().and_then(|mut e| e.take())
    }

    pub fn set_speed(&mut self, speed: f64) -> Result<(), MediaError> {
        let clamped = if speed.is_finite() {
            speed.clamp(0.5, 2.0)
        } else {
            1.0
        };
        self.current_speed = clamped;
        let _ = self.cmd_tx.send(DecodeCmd::SetSpeed(clamped));
        Ok(())
    }

    pub fn get_speed(&self) -> f64 {
        self.current_speed
    }
}

impl Drop for PureAudioPlayer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Opens the default sound track, or else the first one that can be decoded.
fn open_a_track(format: &dyn FormatReader) -> Result<OpenedTrack, MediaError> {
    let default = format.default_track(TrackType::Audio).map(|t| t.id);
    let tracks = format.tracks().iter();
    let sound = tracks.filter(|t| t.track_type() == Some(TrackType::Audio));
    let mut first_error = None;
    for id in default.into_iter().chain(sound.map(|t| t.id)) {
        match open_track(format, id) {
            Ok(track) => return Ok(track),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Err(first_error.unwrap_or_else(|| MediaError::Audio("no audio stream found".to_string())))
}

/// What decoding a track takes.
struct OpenedTrack {
    id: u32,
    decoder: Box<dyn AudioDecoder>,
    time_base: Option<TimeBase>,
    /// The time of its first packet.
    start_offset: Option<f64>,
}

fn open_track(format: &dyn FormatReader, track_id: u32) -> Result<OpenedTrack, MediaError> {
    let track = format
        .tracks()
        .iter()
        .find(|t| t.id == track_id)
        .ok_or_else(|| MediaError::Audio("no audio track found".to_string()))?;
    let Some(CodecParameters::Audio(audio_params)) = &track.codec_params else {
        return Err(MediaError::Audio("selected track is not audio".to_string()));
    };
    let decoder = build_codec_registry()
        .make_audio_decoder(audio_params, &AudioDecoderOptions::default())
        .map_err(|e| {
            MediaError::Audio(format!(
                "can't decode the sound: {e} (tplay built with --features ffmpeg may play it)"
            ))
        })?;
    let start = track.time_base.and_then(|tb| tb.calc_time(track.start_ts));
    Ok(OpenedTrack {
        id: track_id,
        decoder,
        time_base: track.time_base,
        start_offset: start.map(|t| t.as_secs_f64()),
    })
}

fn subtitle_time_bases(format: &dyn FormatReader) -> HashMap<u32, Option<TimeBase>> {
    format
        .tracks()
        .iter()
        .filter(|t| t.track_type() == Some(TrackType::Subtitle))
        .map(|t| (t.id, t.time_base))
        .collect()
}

struct DecodeWorker {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    subtitles: Option<PureAudioSubtitles>,
    sub_time_bases: HashMap<u32, Option<TimeBase>>,
    pts_offset_secs: Option<f64>,
    start_offset: Option<f64>,
    /// Nobody says when the sound starts, and there has been none yet: some
    /// containers have it start later than the demuxer tells.
    start_may_be_later: bool,
    /// When the current stream begins: later than 0 in the second and later
    /// streams of a chained Ogg file. It is as far back as the demuxer can seek.
    stream_start_secs: f64,
    state: Arc<OutputState>,
    out_rate: u32,
    out_channels: usize,
    tap: Option<Arc<Mutex<AudioTap>>>,
    cmd_rx: Receiver<DecodeCmd>,
    stop: StopFn,
    stop_flag: Arc<AtomicBool>,
    seek_gen: Arc<AtomicU64>,
    seen_gen: u64,
    fatal_error: Arc<Mutex<Option<String>>>,
    consecutive_errors: u32,
    resampler: CubicResampler,
    stretcher: Wsola,
    discard_until_secs: Option<f64>,
    resync_on_next_frame: bool,
    emitted_media_secs: f64,
    have_timeline_anchor: bool,
    /// Sound that is to come later, and when. Until then, there is silence.
    after_silence: Option<(Vec<f32>, f64)>,
    last_pts_secs: f64,
    eof: bool,
    tap_finished: bool,
    f32_buf: Vec<f32>,
    remixed_buf: Vec<f32>,
    resampled_buf: Vec<f32>,
    stretched_buf: Vec<f32>,
}

impl DecodeWorker {
    fn should_stop(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire) || self.state.is_stopped() || (self.stop)()
    }

    fn target_frames(&self) -> usize {
        (self.out_rate as f64 * BUFFER_TARGET_SECS).round() as usize
    }

    fn is_seek_stale(&self) -> bool {
        self.seek_gen.load(Ordering::Acquire) != self.seen_gen
    }

    fn run(mut self) {
        while !self.should_stop() {
            if !self.drain_commands() {
                break;
            }
            if self.eof {
                if !self.tap_finished && !self.is_seek_stale() && self.state.buffered_frames() == 0
                {
                    if let Some(tap) = &self.tap {
                        if let Ok(mut tap) = tap.lock() {
                            if !self.is_seek_stale() {
                                tap.ended_at = Some(self.last_pts_secs);
                            }
                        }
                    }
                    self.tap_finished = true;
                }
                thread::sleep(IDLE_SLEEP);
                continue;
            }
            if self.state.buffered_frames() >= self.target_frames() {
                thread::sleep(IDLE_SLEEP);
                continue;
            }
            if let Some((samples, at)) = self.after_silence.take() {
                self.add_silence_until(at);
                self.push_resampled(&samples, at);
                continue;
            }
            if !self.decode_one_packet() {
                thread::sleep(IDLE_SLEEP);
            }
        }
    }

    fn drain_commands(&mut self) -> bool {
        let mut pending_seek = None;
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                DecodeCmd::Seek(target, seek_id) => pending_seek = Some((target, seek_id)),
                DecodeCmd::SetSpeed(speed) => {
                    self.stretcher.set_speed(speed);
                    if self.eof {
                        let (speed, rate) = (self.stretcher.speed(), self.out_rate);
                        self.state.go_on_after_end(speed, rate, self.seen_gen);
                    }
                }
                DecodeCmd::Stop => return false,
            }
        }
        if let Some((target, seek_id)) = pending_seek {
            self.apply_seek(target, seek_id);
        }
        true
    }

    fn apply_seek(&mut self, target_secs: f64, seek_id: u64) {
        if seek_id != self.seek_gen.load(Ordering::Acquire) {
            return;
        }
        let stream_start = self.stream_start_secs;
        let target = target_secs.max(stream_start);
        self.seen_gen = seek_id;
        self.state.clear_and_seek(target, seek_id);
        if let Some(tap) = &self.tap {
            if let Ok(mut tap) = tap.lock() {
                tap.reset();
            }
        }
        self.stretcher.reset();
        self.resampler.reset();
        self.after_silence = None;
        // The next packet doesn't tell when the sound starts.
        self.start_may_be_later &= target <= stream_start;
        if target > 0.0 && self.pts_offset_secs.is_none() {
            self.pts_offset_secs = Some(self.start_offset.unwrap_or(0.0));
        }
        let seek_time = if target <= stream_start {
            self.start_offset.unwrap_or(0.0).max(0.0)
        } else {
            target + self.pts_offset_secs.or(self.start_offset).unwrap_or(0.0)
        };
        let sought = self.format.seek(
            SeekMode::Coarse,
            SeekTo::Time {
                time: Time::try_from_secs_f64(seek_time).unwrap_or(Time::ZERO),
                track_id: Some(self.track_id),
            },
        );
        let past_the_end = matches!(
            sought,
            Err(SymphoniaError::SeekError(SeekErrorKind::OutOfRange))
        );
        if sought.is_ok() {
            self.decoder.reset();
            if target <= stream_start {
                self.pts_offset_secs = self.stream_pts_offset();
                if let Some(subs) = &self.subtitles {
                    subs.sink.clear();
                }
            }
            self.discard_until_secs = (target > stream_start).then_some(target);
            self.resync_on_next_frame = false;
        } else {
            self.discard_until_secs = None;
            self.resync_on_next_frame = true;
        }
        self.emitted_media_secs = target;
        self.have_timeline_anchor = false;
        self.last_pts_secs = target;
        self.eof = false;
        self.tap_finished = false;
        if past_the_end {
            self.finish_eof();
        }
    }

    /// The time of a packet minus this is its time in the whole file. Unknown only
    /// before the first packet of a file that doesn't say when it starts.
    fn stream_pts_offset(&self) -> Option<f64> {
        if self.stream_start_secs > 0.0 {
            Some(self.start_offset.unwrap_or(0.0) - self.stream_start_secs)
        } else {
            self.start_offset
        }
    }

    /// Goes on with the next stream of a chained Ogg file, such as the next song of
    /// a recorded web radio: it has tracks, a codec and times of its own.
    fn start_next_stream(&mut self) -> Result<(), MediaError> {
        let track = open_a_track(self.format.as_ref())?;
        self.track_id = track.id;
        self.decoder = track.decoder;
        self.time_base = track.time_base;
        self.start_offset = track.start_offset;
        self.sub_time_bases = subtitle_time_bases(self.format.as_ref());
        self.stream_start_secs = self.last_pts_secs;
        self.pts_offset_secs = self.stream_pts_offset();
        Ok(())
    }

    fn decode_one_packet(&mut self) -> bool {
        if self.should_stop() || self.is_seek_stale() {
            return false;
        }
        let packet = match self.format.next_packet() {
            Ok(Some(pkt)) => pkt,
            Ok(None) => {
                self.finish_eof();
                return false;
            }
            Err(SymphoniaError::ResetRequired) => {
                if let Err(err) = self.start_next_stream() {
                    if let Ok(mut slot) = self.fatal_error.lock() {
                        slot.get_or_insert_with(|| err.to_string());
                    }
                    self.finish_eof();
                    return false;
                }
                return true;
            }
            Err(SymphoniaError::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                self.finish_eof();
                return false;
            }
            Err(err) => {
                self.consecutive_errors += 1;
                // The input has already tried to go on reading for a while.
                if matches!(err, SymphoniaError::IoError(_))
                    || self.consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS
                {
                    if let Ok(mut slot) = self.fatal_error.lock() {
                        slot.get_or_insert_with(|| format!("audio read error: {err}"));
                    }
                    self.finish_eof();
                    return false;
                }
                return true;
            }
        };

        if packet.track_id != self.track_id {
            self.handle_subtitle_packet(&packet);
            return true;
        }

        let pkt_pts_secs = self
            .time_base
            .and_then(|tb| tb.calc_time(packet.pts).map(|t| t.as_secs_f64()));

        let (frames, in_rate, channels) = match self.decoder.decode(&packet) {
            Ok(decoded) => {
                self.consecutive_errors = 0;
                let frames = decoded.frames();
                let in_rate = decoded.spec().rate();
                let channels = decoded.spec().channels().clone();
                if frames == 0 || in_rate == 0 || channels.count() == 0 {
                    return true;
                }
                let total = frames * channels.count();
                self.f32_buf.resize(total, 0.0);
                decoded.copy_to_slice_interleaved(&mut self.f32_buf[..total]);
                (frames, in_rate, channels)
            }
            Err(SymphoniaError::DecodeError(_)) => {
                self.consecutive_errors += 1;
                if self.consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                    if let Ok(mut slot) = self.fatal_error.lock() {
                        slot.get_or_insert_with(|| "too many corrupt audio packets".to_string());
                    }
                    self.finish_eof();
                    return false;
                }
                return true;
            }
            Err(SymphoniaError::ResetRequired) => {
                self.decoder.reset();
                return true;
            }
            Err(err) => {
                if let Ok(mut slot) = self.fatal_error.lock() {
                    slot.get_or_insert_with(|| format!("audio decode error: {err}"));
                }
                self.finish_eof();
                return false;
            }
        };

        self.handle_decoded_f32(frames, in_rate, &channels, pkt_pts_secs);
        true
    }

    fn handle_subtitle_packet(&self, packet: &symphonia_core::packet::Packet) {
        let Some(subs) = &self.subtitles else {
            return;
        };
        let Some(&(track_idx, format)) = subs.tracks.get(&packet.track_id) else {
            return;
        };
        let tb = self.sub_time_bases.get(&packet.track_id).copied().flatten();
        let offset = self.pts_offset_secs.or(self.start_offset).unwrap_or(0.0);
        let start_secs = tb
            .and_then(|tb| tb.calc_time(packet.pts).map(|t| t.as_secs_f64() - offset))
            .unwrap_or(self.last_pts_secs);
        let dur_secs = tb.and_then(|tb| {
            (packet.dur.get() > 0)
                .then(|| tb.calc_duration(packet.dur).map(|t| t.as_secs_f64()))
                .flatten()
        });
        subs.sink
            .push_packet(track_idx, format, &packet.data, start_secs, dur_secs);
    }

    fn handle_decoded_f32(
        &mut self,
        frames: usize,
        in_rate: u32,
        channels: &Channels,
        pkt_pts_secs: Option<f64>,
    ) {
        let frame_dur = frames as f64 / in_rate as f64;
        let frame_pts = match pkt_pts_secs {
            Some(raw_secs) => {
                let offset = *self.pts_offset_secs.get_or_insert(raw_secs);
                if std::mem::take(&mut self.start_may_be_later) && raw_secs > offset {
                    self.pts_offset_secs = Some(raw_secs);
                    self.start_offset = Some(raw_secs);
                }
                let secs = raw_secs - self.pts_offset_secs.unwrap_or(raw_secs);
                // What an encoder needs to get going, or what is cut off.
                if secs + frame_dur <= 0.001 {
                    return;
                }
                secs.max(0.0)
            }
            None => self.last_pts_secs,
        };
        self.last_pts_secs = frame_pts + frame_dur;

        if let Some(target) = self.discard_until_secs {
            if frame_pts + frame_dur <= target {
                return;
            }
        }

        let total = frames * channels.count();
        let out_channels = self.out_channels.max(1);
        remix_channels(
            &self.f32_buf[..total],
            channels,
            out_channels,
            &mut self.remixed_buf,
        );

        self.resampled_buf.clear();
        self.resampler.process(
            &self.remixed_buf,
            in_rate,
            self.out_rate,
            &mut self.resampled_buf,
        );
        if self.resampled_buf.is_empty() {
            return;
        }

        let mut start_idx = 0usize;
        let mut seg_pts = frame_pts;
        if let Some(target) = self.discard_until_secs.take() {
            if target > frame_pts {
                let trim_frames = ((target - frame_pts) * self.out_rate as f64).round() as usize;
                let trim_samples = trim_frames * out_channels;
                if trim_samples >= self.resampled_buf.len() {
                    return;
                }
                start_idx = trim_samples;
                seg_pts = target;
            }
        }

        let buf = std::mem::take(&mut self.resampled_buf);
        self.push_resampled(&buf[start_idx..], seg_pts);
        self.resampled_buf = buf;
    }

    fn push_resampled(&mut self, samples: &[f32], seg_pts: f64) {
        if samples.is_empty() || self.is_seek_stale() {
            return;
        }
        if self.resync_on_next_frame {
            self.resync_on_next_frame = false;
            self.state.clear_and_seek(seg_pts, self.seen_gen);
            self.emitted_media_secs = seg_pts;
        }
        if !self.have_timeline_anchor {
            let silence = seg_pts - self.emitted_media_secs;
            if (TIMELINE_DRIFT_TOLERANCE..=MAX_SILENCE).contains(&silence) {
                self.after_silence = Some((samples.to_vec(), seg_pts));
                return;
            }
            self.emitted_media_secs = seg_pts;
            self.have_timeline_anchor = true;
        }
        let out_rate = self.out_rate as f64;
        let chs = self.out_channels.max(1);
        let in_frames = samples.len() / chs;

        if let Some(tap) = &self.tap {
            if let Ok(mut tap) = tap.lock() {
                if !self.is_seek_stale() {
                    let scale = 1.0 / chs as f32;
                    let mono = samples
                        .chunks_exact(chs)
                        .map(|c| c.iter().copied().sum::<f32>() * scale);
                    tap.add(Some(seg_pts), out_rate, mono);
                }
            }
        }

        let speed = self.stretcher.speed();
        let was_passthrough =
            (speed - 1.0).abs() < 1e-4 && self.stretcher.buffered_input_secs() == 0.0;
        self.stretched_buf.clear();
        self.stretcher.push(samples, &mut self.stretched_buf);

        let out_frames = self.stretched_buf.len() / chs;
        if out_frames == 0 || self.is_seek_stale() {
            return;
        }

        let seg_start = if was_passthrough && (speed - 1.0).abs() < 1e-4 {
            seg_pts
        } else {
            let estimated = (seg_pts + in_frames as f64 / out_rate
                - self.stretcher.buffered_input_secs()
                - out_frames as f64 * speed / out_rate)
                .max(0.0);
            if (estimated - self.emitted_media_secs).abs() > TIMELINE_DRIFT_TOLERANCE {
                estimated
            } else {
                self.emitted_media_secs
            }
        };

        let secs_per_frame = speed / out_rate;
        let segment = std::mem::take(&mut self.stretched_buf);
        self.emitted_media_secs = seg_start + out_frames as f64 * secs_per_frame;
        self.state.push_segment(
            segment,
            seg_start,
            secs_per_frame,
            speed as f32,
            chs,
            self.seen_gen,
        );
    }

    /// Queues silence until the sound starts, but not more than usual at a time, so
    /// that a change of speed doesn't have to wait for its end.
    fn add_silence_until(&mut self, at: f64) {
        let (speed, chs) = (self.stretcher.speed(), self.out_channels.max(1));
        let secs = (at - self.emitted_media_secs).min(BUFFER_TARGET_SECS * speed);
        let frames = (secs / speed * self.out_rate as f64).round() as usize;
        self.state.push_segment(
            vec![0.0; frames * chs],
            self.emitted_media_secs,
            speed / self.out_rate as f64,
            speed as f32,
            chs,
            self.seen_gen,
        );
        self.emitted_media_secs += secs;
    }

    fn finish_eof(&mut self) {
        if self.is_seek_stale() {
            return;
        }
        let chs = self.out_channels.max(1);
        let out_rate = self.out_rate as f64;
        let speed = self.stretcher.speed();
        self.stretched_buf.clear();
        self.stretcher.flush(&mut self.stretched_buf);
        let out_frames = self.stretched_buf.len() / chs;
        if out_frames > 0 && !self.is_seek_stale() {
            let secs_per_frame = speed / out_rate;
            let seg = std::mem::take(&mut self.stretched_buf);
            let start = self.emitted_media_secs;
            self.emitted_media_secs = start + out_frames as f64 * secs_per_frame;
            self.state
                .push_segment(seg, start, secs_per_frame, speed as f32, chs, self.seen_gen);
        }
        if !self.is_seek_stale() {
            let (speed, rate) = (self.stretcher.speed(), self.out_rate);
            self.state.go_on_after_end(speed, rate, self.seen_gen);
            self.eof = true;
        }
    }
}

/// How loud each channel is in the left and right one of a stereo downmix.
fn downmix_gains(channels: &Channels) -> Vec<(f32, f32)> {
    const LEFT: Position = Position::FRONT_LEFT
        .union(Position::FRONT_LEFT_CENTER)
        .union(Position::FRONT_LEFT_WIDE);
    const RIGHT: Position = Position::FRONT_RIGHT
        .union(Position::FRONT_RIGHT_CENTER)
        .union(Position::FRONT_RIGHT_WIDE);
    const SURROUND_LEFT: Position = Position::REAR_LEFT
        .union(Position::SIDE_LEFT)
        .union(Position::TOP_FRONT_LEFT)
        .union(Position::TOP_REAR_LEFT)
        .union(Position::TOP_SIDE_LEFT);
    const SURROUND_RIGHT: Position = Position::REAR_RIGHT
        .union(Position::SIDE_RIGHT)
        .union(Position::TOP_FRONT_RIGHT)
        .union(Position::TOP_REAR_RIGHT)
        .union(Position::TOP_SIDE_RIGHT);
    const REAR_CENTER: Position = Position::REAR_CENTER.union(Position::TOP_REAR_CENTER);

    let front = Position::FRONT_LEFT | Position::FRONT_RIGHT;
    let sides = Position::SIDE_LEFT | Position::SIDE_RIGHT;
    let rears = Position::REAR_LEFT | Position::REAR_RIGHT;
    let center = Position::FRONT_CENTER;
    let layout = match channels {
        Channels::Positioned(positions) => *positions,
        // The usual layout of so many channels.
        other => match other.count() {
            3 => front | center,
            4 => front | rears,
            5 => front | center | rears,
            6 => front | center | Position::LFE1 | rears,
            7 => front | center | Position::LFE1 | Position::REAR_CENTER | sides,
            8 => front | center | Position::LFE1 | rears | sides,
            _ => front,
        },
    };
    let surround_pairs = (layout & SURROUND_LEFT).iter().count();
    let surround = if surround_pairs > 1 { 0.35 } else { 0.5 };
    layout
        .iter()
        .map(|position| {
            if LEFT.contains(position) {
                (1.0, 0.0)
            } else if RIGHT.contains(position) {
                (0.0, 1.0)
            } else if position == Position::FRONT_CENTER {
                (FRAC_1_SQRT_2, FRAC_1_SQRT_2)
            } else if SURROUND_LEFT.contains(position) {
                (surround, 0.0)
            } else if SURROUND_RIGHT.contains(position) {
                (0.0, surround)
            } else if REAR_CENTER.contains(position) {
                (0.35, 0.35)
            } else {
                // The low-frequency effects, for one.
                (0.0, 0.0)
            }
        })
        .collect()
}

/// Remixes interleaved audio of `channels` to `out_ch` channels.
fn remix_channels(src: &[f32], channels: &Channels, out_ch: usize, dst: &mut Vec<f32>) {
    dst.clear();
    let in_ch = channels.count();
    if in_ch == 0 || out_ch == 0 {
        return;
    }
    if in_ch == out_ch {
        dst.extend_from_slice(src);
        return;
    }
    let frames = src.len() / in_ch;
    dst.reserve(frames * out_ch);
    if in_ch > 2 && out_ch == 2 {
        let gains = downmix_gains(channels);
        for frame in src.chunks_exact(in_ch) {
            let (mut left, mut right) = (0.0, 0.0);
            for (sample, (to_left, to_right)) in frame.iter().zip(&gains) {
                left += sample * to_left;
                right += sample * to_right;
            }
            dst.extend([left, right]);
        }
        return;
    }
    for frame in src.chunks_exact(in_ch) {
        if in_ch == 1 {
            let s = frame[0];
            for _ in 0..out_ch {
                dst.push(s);
            }
        } else if out_ch == 1 {
            let sum: f32 = frame.iter().copied().sum();
            dst.push(sum / in_ch as f32);
        } else {
            for ch in 0..out_ch {
                dst.push(frame.get(ch).copied().unwrap_or(0.0));
            }
        }
    }
}

/// Stateful cubic Hermite (Catmull-Rom) interleaved resampler with unity fast-path.
struct CubicResampler {
    channels: usize,
    in_rate: u32,
    out_rate: u32,
    history: Vec<f32>,
    phase: f64,
}

impl CubicResampler {
    fn new(channels: usize) -> Self {
        Self {
            channels: channels.max(1),
            in_rate: 0,
            out_rate: 0,
            history: Vec::new(),
            phase: 0.0,
        }
    }

    fn reset(&mut self) {
        self.history.clear();
        self.phase = 0.0;
    }

    fn process(&mut self, input: &[f32], in_rate: u32, out_rate: u32, out: &mut Vec<f32>) {
        if input.is_empty() || in_rate == 0 || out_rate == 0 {
            return;
        }
        if in_rate == out_rate {
            out.extend_from_slice(input);
            self.in_rate = in_rate;
            self.out_rate = out_rate;
            return;
        }
        if self.in_rate != in_rate || self.out_rate != out_rate {
            self.reset();
            self.in_rate = in_rate;
            self.out_rate = out_rate;
        }
        let chs = self.channels;
        self.history.extend_from_slice(input);
        let total_frames = self.history.len() / chs;
        if total_frames < 4 {
            return;
        }
        let ratio = in_rate as f64 / out_rate as f64;
        let max_phase = (total_frames - 3) as f64;
        while self.phase < max_phase {
            let idx = self.phase.floor() as usize;
            let t = (self.phase - idx as f64) as f32;
            let base = idx * chs;
            for ch in 0..chs {
                let p0 = self.history[base + ch];
                let p1 = self.history[base + chs + ch];
                let p2 = self.history[base + 2 * chs + ch];
                let p3 = self.history[base + 3 * chs + ch];
                out.push(hermite(p0, p1, p2, p3, t));
            }
            self.phase += ratio;
        }
        let drop_frames = self.phase.floor() as usize;
        if drop_frames > 0 && drop_frames <= total_frames {
            self.history.drain(..drop_frames * chs);
            self.phase -= drop_frames as f64;
        }
    }
}

#[inline]
fn hermite(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let a = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
    let b = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
    let c = -0.5 * p0 + 0.5 * p2;
    let d = p1;
    ((a * t + b) * t + c) * t + d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_remix_channels_mono_stereo_and_51() {
        let mut out = Vec::new();
        remix_channels(&[0.25, -0.5], &Channels::Discrete(1), 2, &mut out);
        assert_eq!(out, vec![0.25, 0.25, -0.5, -0.5]);

        let stereo = Channels::Discrete(2);
        remix_channels(&[1.0, 0.0, 0.0, 1.0], &stereo, 1, &mut out);
        assert_eq!(out, vec![0.5, 0.5]);

        let surround = Channels::Discrete(6);
        remix_channels(&[0.2, 0.4, 0.0, 0.0, 0.0, 0.0], &surround, 2, &mut out);
        assert_eq!(out, vec![0.2, 0.4]);
    }

    #[test]
    fn test_stereo_downmix_keeps_center_and_surround() {
        let center = FRAC_1_SQRT_2;
        let front = Position::FRONT_LEFT | Position::FRONT_RIGHT;
        let sides = Position::SIDE_LEFT | Position::SIDE_RIGHT;
        let rears = Position::REAR_LEFT | Position::REAR_RIGHT;
        let gains = |layout| downmix_gains(&Channels::Positioned(layout));

        // Speech is in the center.
        assert_eq!(
            gains(front | Position::FRONT_CENTER),
            [(1.0, 0.0), (0.0, 1.0), (center, center)]
        );
        assert_eq!(
            gains(front | rears),
            [(1.0, 0.0), (0.0, 1.0), (0.5, 0.0), (0.0, 0.5)]
        );
        assert_eq!(gains(front | rears), downmix_gains(&Channels::Discrete(4)));
        let five = front | Position::FRONT_CENTER | sides;
        assert_eq!(gains(five), downmix_gains(&Channels::Discrete(5)));
        let all = five | Position::LFE1 | rears;
        assert_eq!(gains(all), downmix_gains(&Channels::Discrete(8)));
        assert_eq!(
            gains(all)[2..5],
            [(center, center), (0.0, 0.0), (0.35, 0.0)]
        );
    }

    /// The start of a WAV file; the rest never comes.
    struct StalledPipe(std::io::Cursor<Vec<u8>>);

    impl std::io::Read for StalledPipe {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.0.read(buf)? {
                0 => {
                    thread::sleep(Duration::from_millis(1));
                    Err(std::io::ErrorKind::Interrupted.into())
                }
                n => Ok(n),
            }
        }
    }

    impl std::io::Seek for StalledPipe {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.0.seek(pos)
        }
    }

    impl PipeStream for StalledPipe {
        fn is_complete(&self) -> bool {
            false
        }

        fn waits_for_the_end(&self) -> bool {
            false
        }
    }

    #[test]
    fn test_stop_interrupts_a_read_that_waits_for_more() {
        const PROMISED: u32 = 1 << 20;
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((PROMISED + 36).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        for word in [1u16, 1, 8000, 0, 16000, 0, 2, 16] {
            wav.extend(word.to_le_bytes());
        }
        wav.extend(b"data");
        wav.extend(PROMISED.to_le_bytes());
        wav.resize(100_000, 0);

        let never: StopFn = Arc::new(|| false);
        let pipe = StalledPipe(std::io::Cursor::new(wav));
        let input = MediaInput::from_pipe(Box::new(pipe), Arc::clone(&never));
        let source = probe_audio(input, None).unwrap().into_source(None, None);
        let (done, stopped) = unbounded();
        thread::spawn(move || {
            let mut player = PureAudioPlayer::new(source, Some(6.0), never).unwrap();
            player.resume().unwrap();
            // Long enough to get to where the bytes end.
            thread::sleep(Duration::from_millis(500));
            player.stop().unwrap();
            let _ = done.send(());
        });
        stopped
            .recv_timeout(Duration::from_secs(10))
            .expect("stop() hangs");
    }

    #[test]
    fn test_sound_that_starts_later_than_the_video() {
        let mut file = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
        let wav = std::process::Command::new("ffmpeg")
            .args([
                "-v", "error", "-f", "lavfi", "-i", "sine=d=2", "-f", "wav", "-",
            ])
            .output()
            .expect("failed to run ffmpeg");
        std::io::Write::write_all(&mut file, &wav.stdout).unwrap();
        let never: StopFn = Arc::new(|| false);
        let position_after = |start: f64, speed: f64| {
            let path = file.path().to_str().unwrap();
            let (input, _) = MediaInput::open_path(path, Arc::clone(&never)).unwrap();
            let opened = probe_audio(input, None).unwrap();
            let starts = opened.format.tracks().iter().map(|t| (t.id, start));
            let starts: HashMap<u32, f64> = starts.collect();
            let source = opened.in_time_with(&starts).into_source(None, None);
            let mut player = PureAudioPlayer::new(source, None, Arc::clone(&never)).unwrap();
            player.resume().unwrap();
            thread::sleep(Duration::from_millis(200));
            let before = player.get_position().as_secs_f64();
            player.set_speed(speed).unwrap();
            thread::sleep(Duration::from_millis(1000));
            (before, player.get_position().as_secs_f64() - before)
        };
        // A second of silence first, or without the first second: the time runs on
        // from 0 in either case.
        for start in [-0.5, 0.0, 0.5] {
            let (at, _) = position_after(start, 1.0);
            assert!((0.02..0.6).contains(&at), "start {start}: at {at} s");
        }
        // The speed can also be changed before the sound starts.
        let (_, passed) = position_after(-10.0, 2.0);
        assert!(passed > 1.3, "{passed} s in a second at double speed");
    }

    #[test]
    fn test_chained_ogg_plays_every_stream() {
        // A recorded web radio: a new stream, here even another codec, per song.
        let song = |codec: &str, rate: &str, hz: u32| {
            let tone = format!("sine=f={hz}:r={rate}:d=0.5");
            let out = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i", &tone, "-ac", "2"])
                .args(["-c:a", codec, "-strict", "-2", "-f", "ogg", "-"])
                .output()
                .expect("failed to run ffmpeg");
            assert!(out.status.success(), "ffmpeg failed to make a test song");
            out.stdout
        };
        let mut file = tempfile::Builder::new().suffix(".ogg").tempfile().unwrap();
        for (codec, rate, hz) in [("vorbis", "44100", 440), ("flac", "48000", 880)] {
            std::io::Write::write_all(&mut file, &song(codec, rate, hz)).unwrap();
        }

        let never: StopFn = Arc::new(|| false);
        let path = file.path().to_str().unwrap();
        let (input, _) = MediaInput::open_path(path, Arc::clone(&never)).unwrap();
        let tap = Arc::new(Mutex::new(AudioTap::default()));
        let opened = probe_audio(input, Some(path)).unwrap();
        let source = opened.into_source(Some(Arc::clone(&tap)), None);
        let mut player = PureAudioPlayer::new(source, None, never).unwrap();
        player.resume().unwrap();
        for _ in 0..500 {
            if tap.lock().unwrap().ended_at.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(player.take_error(), None);
        let tap = tap.lock().unwrap();
        let (from, until) = (tap.from, tap.until());
        assert!(from < 0.1, "from {from} s");
        assert!((0.9..1.2).contains(&until), "until {until} s");
        let second = tap.around(0.75, 1000);
        assert!(
            second.iter().any(|s| s.abs() > 0.05),
            "the second is silent"
        );
    }

    #[test]
    fn test_cubic_resampler_unity_and_upsample() {
        let mut r = CubicResampler::new(1);
        let mut out = Vec::new();
        let src: Vec<f32> = (0..100).map(|i| (i as f32 * 0.1).sin()).collect();
        r.process(&src, 48_000, 48_000, &mut out);
        assert_eq!(out, src);

        out.clear();
        r.reset();
        r.process(&src, 24_000, 48_000, &mut out);
        assert!(out.len() > 180 && out.len() < 210, "len={}", out.len());
    }

    #[test]
    fn test_patching_media_source_split_and_seek() {
        use std::io::{Cursor, Read, Seek, SeekFrom};

        let raw = b"0123hvcC89ab".to_vec();
        let mut src = PatchingMediaSource {
            inner: Cursor::new(raw),
            pos: 0,
            patches: vec![4],
        };
        let mut out = Vec::new();
        let mut chunk = [0u8; 3];
        loop {
            let n = src.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(&out, b"0123free89ab");

        src.seek(SeekFrom::Start(6)).unwrap();
        let mut tail = [0u8; 4];
        src.read_exact(&mut tail).unwrap();
        assert_eq!(&tail, b"ee89");
    }
}
