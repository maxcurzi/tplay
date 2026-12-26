//! In-process FFmpeg audio player (`libavcodec` + `libswresample`), driving
//! [`AudioSink`] (`cpal` or silent wall-clock fallback) through [`Wsola`] for
//! pitch-preserving speed control (`0.5x..=2.0x`).
use crate::audio::output::{AudioSink, OutputState};
use crate::audio::player::AudioPlayerControls;
use crate::audio::stretch::Wsola;
use crate::audio::tap::AudioTap;
use crate::common::{
    errors::MyError,
    sync::{Cancel, duration_from_secs},
};
use crate::pipeline::piped::PipedReader;
use crate::pipeline::video_decoder::{
    self, OpenError, SubtitleDecoderTrack, decode_subtitle_packet, next_packet,
};
use crate::subtitle::SubtitleStore;
use crossbeam_channel::{Receiver, Sender, unbounded};
use ffmpeg_next as ffmpeg;
use ffmpeg_next::ChannelLayout;
use ffmpeg_next::format::{Sample, context::Input, sample, stream::Disposition};
use ffmpeg_next::media::Type;
use ffmpeg_next::software::resampling::Context as Resampler;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// How much stretched audio to keep queued ahead of the output callback.
const BUFFER_TARGET_SECS: f64 = 0.25;
/// How long the decode loop sleeps when the buffer is full or paused.
const IDLE_SLEEP: Duration = Duration::from_millis(10);
/// Drift threshold (seconds) before snapping the stretcher timeline to decoder PTS.
const TIMELINE_DRIFT_TOLERANCE: f64 = 0.05;
/// Consecutive resampling failures before reporting a fatal audio error.
const MAX_CONSECUTIVE_RESAMPLE_ERRORS: u32 = 16;

/// Where [`FfmpegAudioPlayer`] reads audio from.
pub(crate) enum AudioSource {
    /// Reuse an already-opened demuxer (used for audio-only music playback).
    Opened {
        input: Input,
        tap: Option<Arc<Mutex<AudioTap>>>,
        subtitles: Option<(Arc<SubtitleStore>, Vec<SubtitleDecoderTrack>)>,
    },
    /// Open a local file or URL (separate audio stream, or video file with audio).
    Path(String),
    /// Read from a pipe while data is still arriving.
    Piped(PipedReader),
}

enum DecodeCmd {
    Seek(f64, u64),
    SetSpeed(f64),
    Stop,
}

/// In-process FFmpeg audio player backed by `cpal` (or a silent wall-clock sink).
pub struct FfmpegAudioPlayer {
    // Keeps the `cpal::Stream` (or null pacemaker thread) alive until drop/stop.
    _sink: AudioSink,
    state: Arc<OutputState>,
    cmd_tx: Sender<DecodeCmd>,
    worker: Option<JoinHandle<()>>,
    cancel: Cancel,
    stop_flag: Arc<AtomicBool>,
    seek_gen: Arc<AtomicU64>,
    tap: Option<Arc<Mutex<AudioTap>>>,
    fatal_error: Arc<Mutex<Option<String>>>,
    current_speed: f64,
    volume_percent: f64,
    duration_secs: Option<f64>,
}

impl FfmpegAudioPlayer {
    pub(crate) fn new(
        source: AudioSource,
        start_at: Option<f64>,
        cancel: &Cancel,
    ) -> Result<Self, MyError> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let seek_gen = Arc::new(AtomicU64::new(0));
        let fatal_error = Arc::new(Mutex::new(None));

        let (mut input, tap, subtitles) = match source {
            AudioSource::Opened {
                input,
                tap,
                subtitles,
            } => (input, tap, subtitles),
            AudioSource::Path(path) => {
                let (cancel_stop, flag_stop) = (cancel.clone(), Arc::clone(&stop_flag));
                let (input, _) = video_decoder::open_input_with_stop(&path, move || {
                    cancel_stop.is_cancelled() || flag_stop.load(Ordering::Acquire)
                })
                .map_err(|e: OpenError| MyError::Audio(e.into_error(&path).to_string()))?;
                (input, None, None)
            }
            AudioSource::Piped(reader) => {
                let (cancel_stop, flag_stop) = (cancel.clone(), Arc::clone(&stop_flag));
                let input = video_decoder::open_piped_input_reader(reader, move || {
                    cancel_stop.is_cancelled() || flag_stop.load(Ordering::Acquire)
                })
                .map_err(|e| MyError::Audio(e.to_string()))?;
                (input, None, None)
            }
        };

        let stream = input
            .streams()
            .best(Type::Audio)
            .ok_or_else(|| MyError::Audio("no audio stream found".to_string()))?;
        let audio_stream_index = stream.index();
        let time_base = f64::from(stream.time_base());
        // Of the whole file, as for the picture: jumps by percentage go to the
        // same place in both.
        let stream_duration = stream.duration();
        let duration_secs = if input.duration() > 0 {
            Some(input.duration() as f64 / 1_000_000.0)
        } else if stream_duration > 0 && time_base > 0.0 {
            Some(stream_duration as f64 * time_base)
        } else {
            None
        };

        // SAFETY: reads a plain field of the open format context.
        let start_offset = match unsafe { (*input.as_ptr()).start_time } {
            i64::MIN => None,
            t => Some(t as f64 / 1_000_000.0),
        };

        let decoder = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
            .and_then(|ctx| ctx.decoder().audio())
            .map_err(|e| MyError::Audio(format!("failed to open audio decoder: {e:?}")))?;

        let (subtitle_store, subtitle_decoders) = match subtitles {
            Some((store, tracks)) => (Some(store), tracks),
            None => (None, Vec::new()),
        };

        // Ignore video/attachment/unused packets when demuxing for audio (+ optional subtitles).
        let keep_indices: Vec<usize> = std::iter::once(audio_stream_index)
            .chain(subtitle_decoders.iter().map(|t| t.stream_index))
            .collect();
        for mut s in input.streams_mut() {
            if !keep_indices.contains(&s.index()) {
                // SAFETY: `s.as_mut_ptr()` points to a valid AVStream owned by `input`.
                unsafe {
                    (*s.as_mut_ptr()).discard = ffmpeg::ffi::AVDiscard::AVDISCARD_ALL;
                }
            }
        }

        let initial_secs = start_at
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(0.0);
        // Pin the origin before any initial seek so post-seek frames never shift it.
        let pts_offset_secs = if initial_secs > 0.0 {
            Some(start_offset.unwrap_or(0.0))
        } else {
            start_offset
        };
        if initial_secs > 0.0 {
            seek_sound(&mut input, initial_secs + pts_offset_secs.unwrap_or(0.0));
        }

        let sink = AudioSink::new(initial_secs);
        let state = sink.state();
        let out_rate = sink.sample_rate();
        let out_channels = sink.channels();
        let (cmd_tx, cmd_rx) = unbounded();

        let worker_ctx = DecodeWorker {
            input,
            decoder,
            audio_stream_index,
            subtitle_store,
            subtitle_decoders,
            time_base,
            pts_offset_secs,
            start_offset,
            state: Arc::clone(&state),
            out_rate,
            out_channels,
            tap: tap.clone(),
            cmd_rx,
            cancel: cancel.clone(),
            stop_flag: Arc::clone(&stop_flag),
            seek_gen: Arc::clone(&seek_gen),
            seen_gen: 0,
            fatal_error: Arc::clone(&fatal_error),
            consecutive_resample_errors: 0,
            stretcher: Wsola::new(out_rate, out_channels),
            discard_until_secs: (initial_secs > 0.0).then_some(initial_secs),
            resync_on_next_frame: false,
            emitted_media_secs: initial_secs,
            have_timeline_anchor: false,
            last_pts_secs: initial_secs,
            eof: false,
            draining: false,
            tap_finished: false,
            stretched_buf: Vec::new(),
        };

        let worker = thread::Builder::new()
            .name("tplay-audio-decode".into())
            .spawn(move || worker_ctx.run())
            .map_err(|e| MyError::Audio(format!("failed to start audio thread: {e}")))?;

        Ok(Self {
            _sink: sink,
            state,
            cmd_tx,
            worker: Some(worker),
            cancel: cancel.clone(),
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
        // Also interrupt `AudioSource::Opened` demuxers whose interrupt callback checks `cancel`.
        self.cancel.playback_ended();
        self.state.set_stopped();
        let _ = self.cmd_tx.send(DecodeCmd::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for FfmpegAudioPlayer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl AudioPlayerControls for FfmpegAudioPlayer {
    fn pause(&mut self) -> Result<(), MyError> {
        self.state.set_paused(true);
        Ok(())
    }

    fn resume(&mut self) -> Result<(), MyError> {
        self.state.set_paused(false);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), MyError> {
        self.shutdown();
        Ok(())
    }

    fn toggle_mute(&mut self) -> Result<(), MyError> {
        self.state.set_muted(!self.state.is_muted());
        Ok(())
    }

    fn volume_up(&mut self) -> Result<(), MyError> {
        self.set_volume(self.volume_percent + 5.0)
    }

    fn volume_down(&mut self) -> Result<(), MyError> {
        self.set_volume(self.volume_percent - 5.0)
    }

    fn set_volume(&mut self, percent: f64) -> Result<(), MyError> {
        let clamped = if percent.is_finite() {
            percent.clamp(0.0, 150.0)
        } else {
            100.0
        };
        self.volume_percent = clamped;
        self.state.set_volume_percent(clamped);
        Ok(())
    }

    fn rewind(&mut self) -> Result<(), MyError> {
        self.seek_absolute(0.0)
    }

    fn seek(&mut self, seconds: f64) -> Result<(), MyError> {
        if !seconds.is_finite() {
            return Ok(());
        }
        let target = (self.get_position().as_secs_f64() + seconds).max(0.0);
        self.seek_absolute(target)
    }

    fn seek_absolute(&mut self, seconds: f64) -> Result<(), MyError> {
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

    fn seek_percent(&mut self, pct: f64) -> Result<(), MyError> {
        if !pct.is_finite() {
            return Ok(());
        }
        if let Some(dur) = self.duration_secs {
            return self.seek_absolute(dur * pct.clamp(0.0, 1.0));
        }
        Ok(())
    }

    fn get_position(&self) -> Duration {
        duration_from_secs(self.state.media_pos_secs())
    }

    fn get_active_speed(&self) -> f64 {
        self.state.active_speed() as f64
    }

    fn take_error(&mut self) -> Option<String> {
        self.fatal_error.lock().ok().and_then(|mut e| e.take())
    }

    fn set_speed(&mut self, speed: f64) -> Result<(), MyError> {
        let clamped = if speed.is_finite() {
            speed.clamp(0.5, 2.0)
        } else {
            1.0
        };
        self.current_speed = clamped;
        let _ = self.cmd_tx.send(DecodeCmd::SetSpeed(clamped));
        Ok(())
    }

    fn get_speed(&self) -> f64 {
        self.current_speed
    }
}

/// Moves the input to the sound at `abs_secs`, or a little before.
fn seek_sound(input: &mut Input, abs_secs: f64) -> bool {
    // The index of a Matroska file is about its video. Asked for another stream, FFmpeg
    // reads the whole file up to there instead.
    let video = (input.streams())
        .find(|s| {
            s.parameters().medium() == Type::Video
                && !s.disposition().contains(Disposition::ATTACHED_PIC)
        })
        .filter(|_| input.format().name().contains("matroska"))
        .map(|s| (s.index() as i32, f64::from(s.time_base())));
    // With no stream given, it expects microseconds.
    let (stream, time_base) = video.unwrap_or((-1, 1e-6));
    let to = (abs_secs / time_base) as i64;
    // SAFETY: `input` is an open format context that nothing else uses.
    unsafe { ffmpeg::ffi::avformat_seek_file(input.as_mut_ptr(), stream, i64::MIN, to, to, 0) >= 0 }
}

/// How loud FFmpeg is asked to mix so many channels into two. By itself it makes mono
/// quieter, and lets the channels of surround sound add up to more than there is room for.
/// (Sound servers do about the same as this.)
fn stereo_volume(channels: i32) -> &'static str {
    match channels {
        1 => "1.41421356",
        2 => "1",
        _ => "0.62",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ResamplerKey {
    format: Sample,
    layout: ChannelLayout,
    rate: u32,
}

struct DecodeWorker {
    input: Input,
    decoder: ffmpeg::decoder::Audio,
    audio_stream_index: usize,
    subtitle_store: Option<Arc<SubtitleStore>>,
    subtitle_decoders: Vec<SubtitleDecoderTrack>,
    time_base: f64,
    pts_offset_secs: Option<f64>,
    start_offset: Option<f64>,
    state: Arc<OutputState>,
    out_rate: u32,
    out_channels: usize,
    tap: Option<Arc<Mutex<AudioTap>>>,
    cmd_rx: Receiver<DecodeCmd>,
    cancel: Cancel,
    stop_flag: Arc<AtomicBool>,
    seek_gen: Arc<AtomicU64>,
    seen_gen: u64,
    fatal_error: Arc<Mutex<Option<String>>>,
    consecutive_resample_errors: u32,
    stretcher: Wsola,
    discard_until_secs: Option<f64>,
    resync_on_next_frame: bool,
    emitted_media_secs: f64,
    have_timeline_anchor: bool,
    last_pts_secs: f64,
    eof: bool,
    draining: bool,
    tap_finished: bool,
    stretched_buf: Vec<f32>,
}

impl DecodeWorker {
    fn should_stop(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire)
            || self.state.is_stopped()
            || self.cancel.is_cancelled()
    }

    fn target_frames(&self) -> usize {
        (self.out_rate as f64 * BUFFER_TARGET_SECS).round() as usize
    }

    fn dst_format() -> Sample {
        Sample::F32(sample::Type::Packed)
    }

    fn dst_layout(&self) -> ChannelLayout {
        ChannelLayout::default(self.out_channels.max(1) as i32)
    }

    fn run(mut self) {
        let mut resampler: Option<(ResamplerKey, Resampler)> = None;
        while !self.should_stop() {
            if !self.drain_commands(&mut resampler) {
                break;
            }
            if self.eof {
                // Hold `tap.ended_at` until the tail has been heard, so that Music
                // does not end or loop before that.
                if !self.tap_finished
                    && !self.is_seek_stale()
                    && self.state.heard_all(self.emitted_media_secs)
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
            if !self.decode_one_step(&mut resampler) {
                thread::sleep(IDLE_SLEEP);
            }
        }
    }

    /// Processes all pending commands, coalescing consecutive seeks. Returns
    /// `false` if playback should stop.
    fn drain_commands(&mut self, resampler: &mut Option<(ResamplerKey, Resampler)>) -> bool {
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
            self.apply_seek(target, seek_id, resampler);
        }
        true
    }

    fn apply_seek(
        &mut self,
        target_secs: f64,
        seek_id: u64,
        resampler: &mut Option<(ResamplerKey, Resampler)>,
    ) {
        if seek_id != self.seek_gen.load(Ordering::Acquire) {
            return;
        }
        let target = target_secs.max(0.0);
        self.seen_gen = seek_id;
        self.state.clear_and_seek(target, seek_id);
        if let Some(tap) = &self.tap {
            if let Ok(mut tap) = tap.lock() {
                tap.reset();
            }
        }
        self.stretcher.reset();
        *resampler = None;
        if target > 0.0 && self.pts_offset_secs.is_none() {
            self.pts_offset_secs = Some(self.start_offset.unwrap_or(0.0));
        }
        let seek_ok = if target <= 0.0 {
            self.input.seek(0, ..i64::MAX).is_ok()
        } else {
            let abs_secs = target + self.pts_offset_secs.or(self.start_offset).unwrap_or(0.0);
            seek_sound(&mut self.input, abs_secs)
        };
        if seek_ok {
            self.decoder.flush();
            for track in &mut self.subtitle_decoders {
                track.decoder.flush();
            }
            if target <= 0.0 {
                self.pts_offset_secs = self.start_offset;
                if let Some(store) = &self.subtitle_store {
                    store.clear_entries();
                }
            }
            self.discard_until_secs = (target > 0.0).then_some(target);
            self.resync_on_next_frame = false;
        } else {
            // Never freeze at EOF on a failed seek: keep decoding from where the
            // demuxer stands and snap the clock to the next decoded PTS.
            self.discard_until_secs = None;
            self.resync_on_next_frame = true;
        }
        self.emitted_media_secs = target;
        self.have_timeline_anchor = false;
        self.last_pts_secs = target;
        self.eof = false;
        self.draining = false;
        self.tap_finished = false;
    }

    fn is_seek_stale(&self) -> bool {
        self.seek_gen.load(Ordering::Acquire) != self.seen_gen
    }

    fn decode_one_step(&mut self, resampler: &mut Option<(ResamplerKey, Resampler)>) -> bool {
        if self.eof {
            return false;
        }
        let mut decoded = ffmpeg::frame::Audio::empty();
        if self.decoder.receive_frame(&mut decoded).is_ok() {
            self.handle_decoded_frame(&mut decoded, resampler);
            return true;
        }
        if self.draining {
            self.finish_eof(resampler);
            return false;
        }
        match self.next_audio_packet() {
            Some(packet) => {
                if self.decoder.send_packet(&packet).is_err() {
                    return true;
                }
                while self.decoder.receive_frame(&mut decoded).is_ok() {
                    if self.should_stop() || self.is_seek_stale() {
                        return false;
                    }
                    self.handle_decoded_frame(&mut decoded, resampler);
                }
                true
            }
            None => {
                self.draining = true;
                let _ = self.decoder.send_eof();
                while self.decoder.receive_frame(&mut decoded).is_ok() {
                    if self.should_stop() || self.is_seek_stale() {
                        return false;
                    }
                    self.handle_decoded_frame(&mut decoded, resampler);
                }
                self.finish_eof(resampler);
                false
            }
        }
    }

    fn next_audio_packet(&mut self) -> Option<ffmpeg::Packet> {
        loop {
            if self.should_stop() || self.is_seek_stale() {
                return None;
            }
            let packet = next_packet(&mut self.input)?;
            if packet.stream() == self.audio_stream_index {
                return Some(packet);
            }
            if let Some(store) = &self.subtitle_store {
                let offset = self.pts_offset_secs.or(self.start_offset).unwrap_or(0.0);
                decode_subtitle_packet(
                    store,
                    &mut self.subtitle_decoders,
                    packet.stream(),
                    &packet,
                    offset,
                    self.last_pts_secs,
                );
            }
        }
    }

    fn ensure_resampler(
        &self,
        frame: &mut ffmpeg::frame::Audio,
        resampler: &mut Option<(ResamplerKey, Resampler)>,
    ) -> bool {
        let in_rate = frame.rate().max(1);
        let in_fmt = frame.format();
        let mut in_layout = frame.channel_layout();
        if in_layout.is_empty() {
            in_layout = ChannelLayout::default(frame.channels().max(1) as i32);
            frame.set_channel_layout(in_layout);
        }
        let key = ResamplerKey {
            format: in_fmt,
            layout: in_layout,
            rate: in_rate,
        };
        if resampler.as_ref().is_none_or(|(k, _)| *k != key) {
            let dst_fmt = Self::dst_format();
            let dst_layout = self.dst_layout();
            let mut options = ffmpeg::Dictionary::new();
            if self.out_channels == 2 {
                options.set("rematrix_volume", stereo_volume(in_layout.channels()));
            }
            let Ok(ctx) = Resampler::get_with(
                in_fmt,
                in_layout,
                in_rate,
                dst_fmt,
                dst_layout,
                self.out_rate,
                options,
            ) else {
                return false;
            };
            *resampler = Some((key, ctx));
        }
        true
    }

    fn handle_decoded_frame(
        &mut self,
        frame: &mut ffmpeg::frame::Audio,
        resampler: &mut Option<(ResamplerKey, Resampler)>,
    ) {
        if frame.samples() == 0 {
            return;
        }
        let frame_pts = match frame.pts() {
            Some(pts) => {
                let raw_secs = pts as f64 * self.time_base;
                let offset = *self.pts_offset_secs.get_or_insert(raw_secs);
                (raw_secs - offset).max(0.0)
            }
            None => self.last_pts_secs,
        };
        let frame_dur = frame.samples() as f64 / frame.rate().max(1) as f64;
        self.last_pts_secs = frame_pts + frame_dur;

        // During an exact seek, discard frames that end before the target.
        if let Some(target) = self.discard_until_secs {
            if frame_pts + frame_dur <= target {
                return;
            }
        }

        if !self.ensure_resampler(frame, resampler) {
            self.record_resample_error("failed to create audio resampler");
            return;
        }
        let out_rate = self.out_rate;
        let out_cap = ((frame.samples() as u64 * out_rate as u64)
            .div_ceil(frame.rate().max(1) as u64) as usize)
            + 128;
        let mut resampled =
            ffmpeg::frame::Audio::new(Self::dst_format(), out_cap, self.dst_layout());
        resampled.set_rate(out_rate);

        let Some((_, resampler)) = resampler.as_mut() else {
            return;
        };
        if let Err(err) = resampler.run(frame, &mut resampled) {
            self.record_resample_error(&format!("failed to resample audio: {err:?}"));
            return;
        }
        self.consecutive_resample_errors = 0;
        if resampled.samples() == 0 || resampled.planes() == 0 {
            return;
        }
        let interleaved = resampled.plane::<f32>(0);
        let total_samples = resampled.samples() * self.out_channels;
        if interleaved.len() < total_samples {
            return;
        }
        let mut samples = &interleaved[..total_samples];
        let mut seg_pts = frame_pts;

        if let Some(target) = self.discard_until_secs.take() {
            if target > frame_pts {
                let trim_frames = ((target - frame_pts) * out_rate as f64).round() as usize;
                let trim_samples = trim_frames * self.out_channels;
                if trim_samples >= samples.len() {
                    return;
                }
                samples = &samples[trim_samples..];
                seg_pts = target;
            }
        }

        self.push_resampled(samples, seg_pts);
    }

    fn record_resample_error(&mut self, message: &str) {
        self.consecutive_resample_errors += 1;
        if self.consecutive_resample_errors >= MAX_CONSECUTIVE_RESAMPLE_ERRORS {
            if let Ok(mut slot) = self.fatal_error.lock() {
                slot.get_or_insert_with(|| message.to_string());
            }
            self.eof = true;
        }
    }

    fn push_resampled(&mut self, samples: &[f32], seg_pts: f64) {
        if samples.is_empty() || self.is_seek_stale() {
            return;
        }
        if self.resync_on_next_frame {
            self.resync_on_next_frame = false;
            self.state.clear_and_seek(seg_pts, self.seen_gen);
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
        if !self.have_timeline_anchor {
            self.emitted_media_secs = seg_pts;
            self.have_timeline_anchor = true;
        }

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

    fn finish_eof(&mut self, resampler: &mut Option<(ResamplerKey, Resampler)>) {
        if self.is_seek_stale() {
            return;
        }
        let dst_fmt = Self::dst_format();
        let dst_layout = self.dst_layout();
        let out_rate = self.out_rate;
        let chs = self.out_channels.max(1);

        if let Some((_, mut resampler)) = resampler.take() {
            loop {
                if self.should_stop() || self.is_seek_stale() {
                    return;
                }
                let mut flush_out = ffmpeg::frame::Audio::new(dst_fmt, 4096, dst_layout);
                flush_out.set_rate(out_rate);
                let delay = match resampler.flush(&mut flush_out) {
                    Ok(delay) => delay,
                    Err(_) => break,
                };
                if flush_out.samples() == 0 || flush_out.planes() == 0 {
                    break;
                }
                let total_samples = flush_out.samples() * chs;
                let interleaved = flush_out.plane::<f32>(0);
                if interleaved.len() < total_samples {
                    break;
                }
                let pts = self.last_pts_secs;
                self.last_pts_secs += flush_out.samples() as f64 / out_rate as f64;
                self.push_resampled(&interleaved[..total_samples], pts);
                if delay.is_none() {
                    break;
                }
            }
        }

        let speed = self.stretcher.speed();
        self.stretched_buf.clear();
        self.stretcher.flush(&mut self.stretched_buf);
        let out_frames = self.stretched_buf.len() / chs;
        if out_frames > 0 && !self.is_seek_stale() {
            let secs_per_frame = speed / out_rate as f64;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::NamedTempFile;

    fn create_test_audio() -> NamedTempFile {
        let tmp = tempfile::Builder::new()
            .suffix(".flac")
            .tempfile()
            .expect("temp file");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:r=44100:d=2",
                "-c:a",
                "flac",
                tmp.path().to_str().unwrap(),
            ])
            .status()
            .expect("run ffmpeg");
        assert!(status.success(), "ffmpeg failed to create test audio");
        tmp
    }

    #[test]
    fn test_ffmpeg_audio_player_decodes_seeks_and_sets_speed() {
        let tmp = create_test_audio();
        let tap = Arc::new(Mutex::new(AudioTap::default()));
        let (input, _) =
            video_decoder::open_input(tmp.path().to_str().unwrap(), &Cancel::default()).unwrap();
        let mut player = FfmpegAudioPlayer::new(
            AudioSource::Opened {
                input,
                tap: Some(Arc::clone(&tap)),
                subtitles: None,
            },
            None,
            &Cancel::default(),
        )
        .unwrap();

        player.set_volume(80.0).unwrap();
        assert!((player.state.volume() - 0.512).abs() < 1e-5);
        player.set_speed(1.5).unwrap();
        assert!((player.get_speed() - 1.5).abs() < 1e-6);

        // Wait briefly for initial decode into the queue and tap.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while player.state.buffered_frames() == 0 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(player.state.buffered_frames() > 0);
        assert!(!tap.lock().unwrap().samples.is_empty());

        player.seek_absolute(1.0).unwrap();
        assert!((player.get_position().as_secs_f64() - 1.0).abs() < 0.01);
        player.stop().unwrap();
    }

    #[test]
    fn test_ffmpeg_audio_player_start_at() {
        let tmp = create_test_audio();
        let mut player = FfmpegAudioPlayer::new(
            AudioSource::Path(tmp.path().to_str().unwrap().to_string()),
            Some(0.75),
            &Cancel::default(),
        )
        .unwrap();
        assert!((player.get_position().as_secs_f64() - 0.75).abs() < 0.05);
        player.stop().unwrap();
    }

    #[test]
    fn test_seek_in_matroska_does_not_read_the_whole_file() {
        let tmp = tempfile::Builder::new().suffix(".mkv").tempfile().unwrap();
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-y"])
            .args(["-f", "lavfi", "-i", "testsrc2=s=640x480:r=10:d=20"])
            .args(["-f", "lavfi", "-i", "sine=d=20"])
            .args(["-c:v", "mpeg4", "-q:v", "1", "-g", "10", "-c:a", "flac"])
            .arg(tmp.path())
            .status()
            .unwrap();
        assert!(status.success());
        let (mut input, _) =
            video_decoder::open_input(tmp.path().to_str().unwrap(), &Cancel::default()).unwrap();
        for mut stream in input.streams_mut() {
            if stream.parameters().medium() == Type::Video {
                // SAFETY: the stream belongs to `input`. The player does the same.
                unsafe { (*stream.as_mut_ptr()).discard = ffmpeg::ffi::AVDiscard::AVDISCARD_ALL };
            }
        }
        // SAFETY: reads a plain field of the open file.
        let read = |input: &Input| unsafe { (*(*input.as_ptr()).pb).bytes_read };
        let before = read(&input);
        assert!(seek_sound(&mut input, 17.5));
        let packet = next_packet(&mut input).unwrap();
        let time_base = input.stream(packet.stream()).unwrap().time_base();
        let at = packet.pts().unwrap() as f64 * f64::from(time_base);
        assert!((16.9..=17.5).contains(&at), "{at}");
        let size = tmp.as_file().metadata().unwrap().len() as i64;
        assert!(read(&input) - before < size / 4);
    }
}
