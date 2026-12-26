//! Decodes sound on a thread of its own, and plays it with [`AudioSink`] (`cpal`, or a
//! clock if there is no sound card), through [`Wsola`] to change the speed but not the
//! pitch (`0.5x..=2.0x`).

use crate::audio::output::{AudioSink, OutputState};
use crate::audio::reader::{Item, Sought, SoundReader, Track};
use crate::audio::stretch::Wsola;
use crate::audio::tap::AudioTap;
use crate::container::{DemuxPacket, PacketStream, SubtitleSink, SubtitleTrackInfo};
use crate::io::{MediaInput, StopFn};
use crate::{MediaError, duration_from_secs};
use crossbeam_channel::{Receiver, Sender, unbounded};
use std::f32::consts::FRAC_1_SQRT_2;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use symphonia_core::audio::{Channels, Position};
use symphonia_core::codecs::audio::AudioDecoder;
use symphonia_core::errors::Error as SymphoniaError;
use symphonia_core::packet::Packet;

/// Sound that is ready to be played: see [`probe_audio`].
pub struct OpenedAudio {
    reader: SoundReader,
    track: Track,
    tap: Option<Arc<Mutex<AudioTap>>>,
    subtitles: Option<Arc<dyn SubtitleSink>>,
    /// Interrupts the read that `reader` may be waiting in.
    interrupt: Arc<AtomicBool>,
}

impl OpenedAudio {
    /// How long it is in seconds, if known.
    pub fn duration_secs(&self) -> Option<f64> {
        self.reader.duration_secs()
    }

    /// The codec of the track that the file wants to be played, if another one will be
    /// because that can't be decoded.
    pub fn passed_over(&self) -> Option<&str> {
        self.track.passed_over.as_deref()
    }

    /// Returns the first of the pictures that come with the music that `decode` accepts.
    pub fn extract_cover_art<T>(&mut self, decode: impl FnMut(&[u8]) -> Option<T>) -> Option<T> {
        let pictures = self.reader.pictures();
        pictures.iter().map(Vec::as_slice).find_map(decode)
    }

    /// The subtitles that come with it.
    pub fn subtitle_tracks(&self) -> &[SubtitleTrackInfo] {
        self.reader.subtitle_tracks()
    }

    /// Also gives the sound to `tap`, to draw it.
    #[must_use]
    pub fn with_tap(mut self, tap: Arc<Mutex<AudioTap>>) -> Self {
        self.tap = Some(tap);
        self
    }

    /// Gives the subtitles to `sink` while it plays.
    #[must_use]
    pub fn with_subtitles(mut self, sink: Arc<dyn SubtitleSink>) -> Self {
        self.subtitles = Some(sink);
        self
    }
}

/// Opens the sound of a file or a stream, and makes sure that it can be decoded. `name`
/// is that of the file, if it has one.
pub fn probe_audio(input: MediaInput, name: Option<&str>) -> Result<OpenedAudio, MediaError> {
    let interrupt = Arc::new(AtomicBool::new(false));
    let mut reader = SoundReader::open(input.or_stop_on(&interrupt), name)?;
    let track = reader.open_a_track(true)?;
    Ok(OpenedAudio {
        reader,
        track,
        tap: None,
        subtitles: None,
        interrupt,
    })
}

const BUFFER_TARGET_SECS: f64 = 0.25;
const IDLE_SLEEP: Duration = Duration::from_millis(10);
const TIMELINE_DRIFT_TOLERANCE: f64 = 0.05;
/// How long the sound may let the video go ahead, in seconds. (A damaged file can
/// claim that it starts in a year.)
const MAX_SILENCE: f64 = 60.0;
/// What a decoder needs to hear before a place in the sound to get it right, in seconds.
const PREROLL: f64 = 0.1;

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
    /// Plays `sound` from `start_at` seconds (or the top), stopping when `stop` returns `true`.
    pub fn new(
        sound: OpenedAudio,
        start_at: Option<f64>,
        stop: StopFn,
    ) -> Result<Self, MediaError> {
        let seek_gen = Arc::new(AtomicU64::new(0));
        let fatal_error = Arc::new(Mutex::new(None));

        let duration_secs = sound.duration_secs();
        let OpenedAudio {
            mut reader,
            track,
            tap,
            subtitles,
            interrupt: stop_flag,
        } = sound;
        let start_offset = track.start_secs;

        let initial_secs = start_at
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(0.0);
        let pts_offset_secs = if initial_secs > 0.0 {
            Some(start_offset.unwrap_or(0.0))
        } else {
            start_offset
        };
        if initial_secs > 0.0 {
            reader.seek(initial_secs - PREROLL + pts_offset_secs.unwrap_or(0.0));
        }

        let sink = AudioSink::new(initial_secs);
        let state = sink.state();
        let out_rate = sink.sample_rate();
        let out_channels = sink.channels();
        let (cmd_tx, cmd_rx) = unbounded();

        let worker_ctx = DecodeWorker {
            reader,
            decoder: track.decoder,
            subtitles,
            pts_offset_secs,
            start_offset,
            start_may_be_later: track.may_start_later && initial_secs == 0.0,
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
            some_decoded: false,
            some_damaged: false,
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
        self.state.set_volume_percent(clamped);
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

struct DecodeWorker {
    reader: SoundReader,
    decoder: Box<dyn AudioDecoder>,
    subtitles: Option<Arc<dyn SubtitleSink>>,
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
    some_decoded: bool,
    some_damaged: bool,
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
            self.start_offset.unwrap_or(0.0)
        } else {
            target - PREROLL + self.pts_offset_secs.or(self.start_offset).unwrap_or(0.0)
        };
        let sought = self.reader.seek(seek_time);
        if sought == Sought::Done {
            self.decoder.reset();
            if target <= stream_start {
                self.pts_offset_secs = self.stream_pts_offset();
                if let Some(subs) = &self.subtitles {
                    subs.clear();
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
        if sought == Sought::PastTheEnd {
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
        let track = self.reader.open_a_track(false)?;
        self.decoder = track.decoder;
        self.start_offset = track.start_secs;
        self.stream_start_secs = self.last_pts_secs;
        self.pts_offset_secs = self.stream_pts_offset();
        Ok(())
    }

    fn decode_one_packet(&mut self) -> bool {
        if self.should_stop() || self.is_seek_stale() {
            return false;
        }
        let (packet, pts_secs) = match self.reader.next() {
            Ok(Item::Sound(packet, pts_secs)) => (packet, pts_secs),
            Ok(Item::Subtitle(packet)) => {
                self.handle_subtitle_packet(&packet);
                return true;
            }
            Ok(Item::Nothing) => return true,
            Ok(Item::NewStream) => {
                if let Err(error) = self.start_next_stream() {
                    self.fail(error.to_string());
                    return false;
                }
                return true;
            }
            Ok(Item::End) => {
                // (A video goes on without its sound.)
                if self.some_damaged && !self.some_decoded && self.tap.is_some() {
                    self.fail("the sound is damaged".to_string());
                } else {
                    self.finish_eof();
                }
                return false;
            }
            Err(error) => {
                self.fail(format!("audio read error: {error}"));
                return false;
            }
        };

        // Far from where to go on after a jump: not worth decoding.
        let secs = pts_secs.zip(self.pts_offset_secs);
        let secs = secs.map(|(pts, offset)| pts - offset);
        if let Some((secs, target)) = secs.zip(self.discard_until_secs)
            && secs < target - 2.0 * PREROLL
        {
            return true;
        }
        self.decode(&packet, pts_secs);
        true
    }

    /// Ends the sound because of an error.
    fn fail(&mut self, error: String) {
        if let Ok(mut slot) = self.fatal_error.lock() {
            slot.get_or_insert(error);
        }
        self.finish_eof();
    }

    fn decode(&mut self, packet: &Packet, pts_secs: Option<f64>) {
        let decoded = match self.decoder.decode(packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::ResetRequired) => {
                self.decoder.reset();
                return;
            }
            // Damaged: there will be silence instead of it.
            Err(_) => {
                self.some_damaged = true;
                return;
            }
        };
        self.some_decoded = true;
        let frames = decoded.frames();
        let in_rate = decoded.spec().rate();
        let channels = decoded.spec().channels().clone();
        if frames == 0 || in_rate == 0 || channels.count() == 0 {
            return;
        }
        let total = frames * channels.count();
        self.f32_buf.resize(total, 0.0);
        decoded.copy_to_slice_interleaved(&mut self.f32_buf[..total]);
        self.handle_decoded_f32(frames, in_rate, &channels, pts_secs);
    }

    fn handle_subtitle_packet(&self, packet: &DemuxPacket) {
        let (
            Some(sink),
            PacketStream::Subtitle {
                store_track_idx,
                format,
            },
        ) = (&self.subtitles, packet.stream)
        else {
            return;
        };
        let offset = self.pts_offset_secs.or(self.start_offset).unwrap_or(0.0);
        let start_secs = packet
            .pts_secs
            .map_or(self.last_pts_secs, |pts| pts - offset);
        sink.push_packet(
            store_track_idx,
            format,
            &packet.data,
            start_secs,
            packet.duration_secs,
        );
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
        // Silence until the sound starts, and instead of what is missing or damaged.
        let queued_until = self.emitted_media_secs + self.stretcher.buffered_input_secs();
        if (TIMELINE_DRIFT_TOLERANCE..=MAX_SILENCE).contains(&(seg_pts - queued_until)) {
            self.flush_stretcher();
            self.after_silence = Some((samples.to_vec(), seg_pts));
            return;
        }
        if !self.have_timeline_anchor {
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
        self.flush_stretcher();
        if !self.is_seek_stale() {
            let (speed, rate) = (self.stretcher.speed(), self.out_rate);
            self.state.go_on_after_end(speed, rate, self.seen_gen);
            self.eof = true;
        }
    }

    /// Queues what is left in the stretcher.
    fn flush_stretcher(&mut self) {
        let chs = self.out_channels.max(1);
        let speed = self.stretcher.speed();
        self.stretched_buf.clear();
        self.stretcher.flush(&mut self.stretched_buf);
        let out_frames = self.stretched_buf.len() / chs;
        if out_frames == 0 || self.is_seek_stale() {
            return;
        }
        let secs_per_frame = speed / f64::from(self.out_rate);
        let start = self.emitted_media_secs;
        self.emitted_media_secs = start + out_frames as f64 * secs_per_frame;
        self.state.push_segment(
            std::mem::take(&mut self.stretched_buf),
            start,
            secs_per_frame,
            speed as f32,
            chs,
            self.seen_gen,
        );
    }
}

/// How much quieter surround sound is made for stereo: several channels add up in each
/// one. (PulseAudio does about the same.)
const DOWNMIX: f32 = 0.62;

/// How loud each channel is in the left and right one of a stereo downmix, before it is
/// all made quieter.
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
            dst.extend([left * DOWNMIX, right * DOWNMIX]);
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
    use crate::PipeStream;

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
        assert_eq!(out, vec![0.2 * DOWNMIX, 0.4 * DOWNMIX]);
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
        let source = probe_audio(input, None).unwrap();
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
            let mut opened = probe_audio(input, None).unwrap();
            opened.track.start_secs = Some(start);
            opened.track.may_start_later = false;
            let mut player = PureAudioPlayer::new(opened, None, Arc::clone(&never)).unwrap();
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
        let source = opened.with_tap(Arc::clone(&tap));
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
}
