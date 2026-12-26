//! Audio output via `cpal`, with a wall-clock `NullSink` fallback when no sound
//! device is available (containers, servers, CI).
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Fallback sample rate when no audio device can be opened.
const NULL_SAMPLE_RATE: u32 = 48_000;
const NULL_CHANNELS: usize = 2;
/// How long an unpaused live stream with queued audio may stop calling back
/// before falling back to the silent wall-clock pacemaker.
const WATCHDOG_TIMEOUT_MS: u64 = 2_000;
const WATCHDOG_POLL: Duration = Duration::from_millis(250);
/// How far off what a device says about its delay may be, in seconds. More than that means
/// that it has been interrupted.
const MAX_DELAY_ERROR: f64 = 0.1;
/// The longest delay that is believed.
const MAX_DELAY: Duration = Duration::from_secs(2);

/// One chunk of stretched interleaved `f32` PCM tagged with its media timeline.
struct AudioSegment {
    samples: Vec<f32>,
    /// Read cursor in samples (always a multiple of `channels`).
    offset: usize,
    /// Media timestamp (seconds) of sample index `0`.
    start_secs: f64,
    /// Media seconds consumed per output frame (`speed / sample_rate`).
    secs_per_frame: f64,
    /// Playback speed multiplier active when this segment was produced.
    speed: f32,
}

/// Sound that has been given to the device, which plays it later.
struct GivenOut {
    /// When it starts to be heard, in seconds since the output was opened.
    heard_at: f64,
    secs: f64,
    /// The media timestamps of its start and its end.
    from: f64,
    until: f64,
}

struct SampleQueue {
    segments: VecDeque<AudioSegment>,
    buffered_frames: usize,
    /// The media timestamp of what comes next.
    media_pos_secs: f64,
    /// What isn't heard yet, or not for long.
    given_out: VecDeque<GivenOut>,
    /// When the device has played everything it was given, in seconds since the output was
    /// opened.
    device_end: f64,
    seek_gen: u64,
    /// Once there is no more sound: the speed that the clock goes on at, and the media
    /// seconds per output frame.
    after_end: Option<(f32, f64)>,
}

/// Shared playback buffer and controls between the decode thread and output callback.
pub struct OutputState {
    queue: Mutex<SampleQueue>,
    paused: AtomicBool,
    muted: AtomicBool,
    volume_bits: AtomicU32,
    active_speed_bits: AtomicU32,
    stopped: AtomicBool,
    stream_failed: AtomicBool,
    fallback_active: AtomicBool,
    callbacks_seen: AtomicU64,
    opened: Instant,
}

impl OutputState {
    pub fn new(start_secs: f64) -> Self {
        Self {
            queue: Mutex::new(SampleQueue {
                segments: VecDeque::new(),
                buffered_frames: 0,
                media_pos_secs: start_secs.max(0.0),
                given_out: VecDeque::new(),
                device_end: 0.0,
                seek_gen: 0,
                after_end: None,
            }),
            paused: AtomicBool::new(true),
            muted: AtomicBool::new(false),
            volume_bits: AtomicU32::new(1.0_f32.to_bits()),
            active_speed_bits: AtomicU32::new(1.0_f32.to_bits()),
            stopped: AtomicBool::new(false),
            stream_failed: AtomicBool::new(false),
            fallback_active: AtomicBool::new(false),
            callbacks_seen: AtomicU64::new(0),
            opened: Instant::now(),
        }
    }

    /// Appends a segment only if `seek_gen` still matches the queue's active generation.
    pub fn push_segment(
        &self,
        samples: Vec<f32>,
        start_secs: f64,
        secs_per_frame: f64,
        speed: f32,
        channels: usize,
        seek_gen: u64,
    ) {
        let channels = channels.max(1);
        let frames = samples.len() / channels;
        if frames == 0 {
            return;
        }
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.seek_gen != seek_gen {
            return;
        }
        queue.buffered_frames += frames;
        queue.segments.push_back(AudioSegment {
            samples,
            offset: 0,
            start_secs,
            secs_per_frame,
            speed,
        });
    }

    /// Clears queued audio and advances `seek_gen` if `seek_gen >= current`.
    pub fn clear_and_seek(&self, target_secs: f64, seek_gen: u64) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if seek_gen < queue.seek_gen {
            return;
        }
        queue.seek_gen = seek_gen;
        queue.segments.clear();
        queue.buffered_frames = 0;
        queue.media_pos_secs = target_secs.max(0.0);
        queue.given_out.clear();
        queue.after_end = None;
    }

    pub fn buffered_frames(&self) -> usize {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .buffered_frames
    }

    /// The media timestamp of what is heard now.
    pub fn media_pos_secs(&self) -> f64 {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.opened.elapsed().as_secs_f64();
        let heard = queue.given_out.iter().rfind(|part| part.heard_at <= now);
        match (heard, queue.given_out.front()) {
            (Some(part), _) => {
                let share = ((now - part.heard_at) / part.secs).clamp(0.0, 1.0);
                part.from + (part.until - part.from) * share
            }
            (None, Some(first)) => first.from,
            (None, None) => queue.media_pos_secs,
        }
    }

    pub fn active_speed(&self) -> f32 {
        f32::from_bits(self.active_speed_bits.load(Ordering::Acquire))
    }

    /// Has the clock go on by itself after the queued sound, which is the last: the
    /// picture that follows it can be longer.
    pub fn go_on_after_end(&self, speed: f64, sample_rate: u32, seek_gen: u64) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.seek_gen == seek_gen {
            queue.after_end = Some((speed as f32, speed / sample_rate.max(1) as f64));
        }
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    /// Sets the volume, from 0 to 150 %. Each step sounds about as large as the next: half
    /// the percentage is an eighth of the amplitude, as in mpv.
    pub fn set_volume_percent(&self, percent: f64) {
        let percent = if percent.is_finite() { percent } else { 100.0 };
        let amplitude = (percent.clamp(0.0, 150.0) / 100.0).powi(3) as f32;
        self.volume_bits
            .store(amplitude.to_bits(), Ordering::Release);
    }

    /// What the samples are multiplied by.
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Acquire))
    }

    pub fn set_stopped(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// The same as [`fill_output`](Self::fill_output), for a device that plays it only
    /// after `delay`.
    fn fill_delayed(&self, out: &mut [f32], channels: usize, sample_rate: u32, delay: Duration) {
        let now = self.opened.elapsed().as_secs_f64();
        let secs_per_frame = 1.0 / f64::from(sample_rate.max(1));
        let secs = (out.len() / channels.max(1)) as f64 * secs_per_frame;
        let from = {
            let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            while queue.given_out.get(1).is_some_and(|p| p.heard_at <= now) {
                queue.given_out.pop_front();
            }
            let from = queue.segments.front();
            let from = from.map(|s| s.start_secs + (s.offset / channels) as f64 * s.secs_per_frame);
            (from.unwrap_or(queue.media_pos_secs), queue.seek_gen)
        };
        let frames = self.fill_output(out, channels);

        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        // It follows what the device was given before. What it says about its delay is not
        // exact, so it is followed slowly.
        let said = now + delay.as_secs_f64();
        let expected = queue.device_end;
        let heard_at = if (said - expected).abs() > MAX_DELAY_ERROR {
            said
        } else {
            expected + (said - expected) * 0.05
        };
        queue.device_end = heard_at + secs;
        let (from, seek_gen) = from;
        if frames > 0 && queue.seek_gen == seek_gen {
            let until = queue.media_pos_secs;
            queue.given_out.push_back(GivenOut {
                heard_at,
                secs: frames as f64 * secs_per_frame,
                from,
                until,
            });
        }
    }

    /// Fills `out` with interleaved `f32` audio and advances the media clock
    /// only for decoded frames actually consumed, or after the end of the sound. Returns
    /// for how many frames that was.
    pub fn fill_output(&self, out: &mut [f32], channels: usize) -> usize {
        self.callbacks_seen.fetch_add(1, Ordering::Relaxed);
        if self.is_paused() || self.is_stopped() {
            out.fill(0.0);
            return 0;
        }
        let channels = channels.max(1);
        let gain = if self.is_muted() { 0.0 } else { self.volume() };
        let mut written = 0;
        let mut frames_advanced = 0;

        {
            let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            while written < out.len() {
                let Some(seg) = queue.segments.front_mut() else {
                    break;
                };
                let avail = seg.samples.len() - seg.offset;
                let take = avail.min(out.len() - written);
                // Keep transfers aligned to whole frames.
                let take = take - (take % channels);
                if take == 0 {
                    if avail == 0 {
                        queue.segments.pop_front();
                        continue;
                    }
                    // Remaining output buffer holds less than one full frame:
                    // leave the segment queued for the next callback.
                    break;
                }
                for (dst, &src) in out[written..written + take]
                    .iter_mut()
                    .zip(&seg.samples[seg.offset..seg.offset + take])
                {
                    *dst = soft_limit(src * gain);
                }
                seg.offset += take;
                written += take;
                let frames_taken = take / channels;
                frames_advanced += frames_taken;
                let frames_consumed = seg.offset / channels;
                let next_pos = seg.start_secs + frames_consumed as f64 * seg.secs_per_frame;
                let seg_speed = seg.speed;
                let finished = seg.offset >= seg.samples.len();
                queue.buffered_frames = queue.buffered_frames.saturating_sub(frames_taken);
                queue.media_pos_secs = next_pos;
                self.active_speed_bits
                    .store(seg_speed.to_bits(), Ordering::Release);
                if finished {
                    queue.segments.pop_front();
                }
            }
            if let (true, Some((speed, secs_per_frame))) =
                (queue.segments.is_empty(), queue.after_end)
            {
                let frames = (out.len() - written) / channels;
                frames_advanced += frames;
                queue.media_pos_secs += frames as f64 * secs_per_frame;
                self.active_speed_bits
                    .store(speed.to_bits(), Ordering::Release);
            }
        }

        if written < out.len() {
            out[written..].fill(0.0);
        }
        frames_advanced
    }
}

/// Linear below `0.9`, smoothly compressed toward `±1.0` above it so volume
/// boosts (100%–150%) avoid harsh digital clipping.
fn soft_limit(sample: f32) -> f32 {
    const KNEE: f32 = 0.9;
    let abs = sample.abs();
    if abs <= KNEE {
        sample
    } else {
        let compressed = KNEE + (1.0 - KNEE) * ((abs - KNEE) / (1.0 - KNEE)).tanh();
        compressed.copysign(sample)
    }
}

enum SinkBackend {
    Cpal {
        // Dropping `stream` stops playback; keep it owned here (`cpal::Stream` is `!Send`).
        _stream: cpal::Stream,
        stop_tx: Option<Sender<()>>,
        watchdog: Option<JoinHandle<()>>,
    },
    Null(Option<JoinHandle<()>>),
}

/// Active audio output sink (either a live `cpal` stream or silent pacemaker).
pub struct AudioSink {
    state: Arc<OutputState>,
    sample_rate: u32,
    channels: usize,
    backend: SinkBackend,
}

impl AudioSink {
    /// Opens the default output device, or falls back to a silent wall-clock
    /// pacemaker so playback proceeds without a sound card.
    pub fn new(start_secs: f64) -> Self {
        let state = Arc::new(OutputState::new(start_secs));
        if let Some((stream, sample_rate, channels)) = try_open_cpal(Arc::clone(&state)) {
            let (stop_tx, stop_rx) = bounded(0);
            let wd_state = Arc::clone(&state);
            let watchdog = thread::Builder::new()
                .name("tplay-audio-watchdog".into())
                .spawn(move || run_watchdog(wd_state, stop_rx, sample_rate, channels))
                .ok();
            Self {
                state,
                sample_rate,
                channels,
                backend: SinkBackend::Cpal {
                    _stream: stream,
                    stop_tx: Some(stop_tx),
                    watchdog,
                },
            }
        } else {
            let thread_state = Arc::clone(&state);
            let handle =
                thread::spawn(move || run_null_sink(thread_state, NULL_SAMPLE_RATE, NULL_CHANNELS));
            Self {
                state,
                sample_rate: NULL_SAMPLE_RATE,
                channels: NULL_CHANNELS,
                backend: SinkBackend::Null(Some(handle)),
            }
        }
    }

    pub fn state(&self) -> Arc<OutputState> {
        Arc::clone(&self.state)
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }
}

impl Drop for AudioSink {
    fn drop(&mut self) {
        self.state.set_stopped();
        match &mut self.backend {
            SinkBackend::Cpal {
                stop_tx, watchdog, ..
            } => {
                // Dropping `stop_tx` wakes `run_watchdog` immediately instead of waiting for timeout.
                stop_tx.take();
                if let Some(handle) = watchdog.take() {
                    let _ = handle.join();
                }
            }
            SinkBackend::Null(handle) => {
                if let Some(handle) = handle.take() {
                    let _ = handle.join();
                }
            }
        }
    }
}

/// Switches to the silent pacemaker if the live audio device dies mid-playback.
fn run_watchdog(state: Arc<OutputState>, stop_rx: Receiver<()>, sample_rate: u32, channels: usize) {
    let mut last_seen = state.callbacks_seen.load(Ordering::Relaxed);
    let mut stalled_since: Option<Instant> = None;
    while !state.is_stopped() {
        match stop_rx.recv_timeout(WATCHDOG_POLL) {
            Ok(()) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
        if state.is_stopped() {
            return;
        }
        let seen = state.callbacks_seen.load(Ordering::Relaxed);
        let failed = state.stream_failed.load(Ordering::Acquire);
        let stalled = if failed {
            true
        } else if seen != last_seen || state.is_paused() || state.buffered_frames() == 0 {
            last_seen = seen;
            stalled_since = None;
            false
        } else {
            let since = *stalled_since.get_or_insert_with(Instant::now);
            since.elapsed() >= Duration::from_millis(WATCHDOG_TIMEOUT_MS)
        };
        if stalled {
            state.fallback_active.store(true, Ordering::Release);
            let mut queue = state.queue.lock().unwrap_or_else(|e| e.into_inner());
            queue.given_out.clear();
            drop(queue);
            run_null_sink(state, sample_rate, channels);
            return;
        }
    }
}

/// Silent pacemaker used when no audio device exists or after device loss.
fn run_null_sink(state: Arc<OutputState>, sample_rate: u32, channels: usize) {
    let sample_rate = sample_rate.max(1);
    let channels = channels.max(1);
    let mut last = Instant::now();
    let mut frac_frames = 0.0_f64;
    let mut scratch = Vec::new();
    while !state.is_stopped() {
        thread::sleep(Duration::from_millis(10));
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(last).as_secs_f64();
        last = now;
        if state.is_paused() || state.is_stopped() {
            frac_frames = 0.0;
            continue;
        }
        frac_frames += elapsed * sample_rate as f64;
        let frames = (frac_frames.floor() as usize).min(sample_rate as usize / 5);
        if frames == 0 {
            continue;
        }
        frac_frames = (frac_frames - frames as f64).min(sample_rate as f64 / 5.0);
        scratch.resize(frames * channels, 0.0);
        state.fill_output(&mut scratch, channels);
    }
}

/// Attempts to open the system's default output stream without printing to stderr.
fn try_open_cpal(state: Arc<OutputState>) -> Option<(cpal::Stream, u32, usize)> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let _alsa_guard = AlsaErrorGuard::silence();
    #[cfg(windows)]
    keep_com_loaded();

    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let default_config = device.default_output_config().ok()?;
    let sample_rate = default_config.sample_rate().0;
    let sample_format = default_config.sample_format();

    // Prefer stereo when the default device reports >2 channels (e.g., 5.1/7.1)
    // and natively supports stereo at the same rate.
    let channels = if default_config.channels() > 2 {
        let supports_stereo = device
            .supported_output_configs()
            .ok()
            .is_some_and(|mut configs| {
                configs.any(|c| {
                    c.channels() == 2
                        && c.sample_format() == sample_format
                        && c.min_sample_rate().0 <= sample_rate
                        && c.max_sample_rate().0 >= sample_rate
                })
            });
        if supports_stereo {
            2
        } else {
            default_config.channels()
        }
    } else {
        default_config.channels()
    };

    let config = StreamConfig {
        channels,
        sample_rate: cpal::SampleRate(sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };

    let stream = match sample_format {
        SampleFormat::F32 => build_stream::<f32>(&device, &config, state)?,
        SampleFormat::I16 => build_stream::<i16>(&device, &config, state)?,
        SampleFormat::U16 => build_stream::<u16>(&device, &config, state)?,
        SampleFormat::I32 => build_stream::<i32>(&device, &config, state)?,
        SampleFormat::F64 => build_stream::<f64>(&device, &config, state)?,
        SampleFormat::U8 => build_stream::<u8>(&device, &config, state)?,
        SampleFormat::I8 => build_stream::<i8>(&device, &config, state)?,
        SampleFormat::I64 => build_stream::<i64>(&device, &config, state)?,
        SampleFormat::U32 => build_stream::<u32>(&device, &config, state)?,
        SampleFormat::U64 => build_stream::<u64>(&device, &config, state)?,
        _ => return None,
    };

    stream.play().ok()?;
    Some((stream, sample_rate, channels as usize))
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    state: Arc<OutputState>,
) -> Option<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let sample_rate = config.sample_rate.0;
    let mut scratch = Vec::<f32>::new();
    let error_state = Arc::clone(&state);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let mut alsa_silenced = false;

    device
        .build_output_stream(
            config,
            move |data: &mut [T], info| {
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                if !alsa_silenced {
                    alsa_silenced = true;
                    set_alsa_local_handler(Some(ignore_alsa_error));
                }
                if state.fallback_active.load(Ordering::Acquire) {
                    data.fill(T::from_sample(0.0));
                    return;
                }
                if scratch.len() != data.len() {
                    scratch.resize(data.len(), 0.0);
                }
                let time = info.timestamp();
                let delay = time
                    .playback
                    .duration_since(&time.callback)
                    .unwrap_or_default();
                state.fill_delayed(&mut scratch, channels, sample_rate, delay.min(MAX_DELAY));
                for (dst, &src) in data.iter_mut().zip(&scratch) {
                    *dst = T::from_sample(src);
                }
            },
            // Never print audio errors to stderr while the terminal is in raw mode;
            // signal the watchdog so playback seamlessly falls back to the null sink.
            move |_| {
                error_state.stream_failed.store(true, Ordering::Release);
            },
            None,
        )
        .ok()
}

/// Keeps COM loaded for as long as the program runs. cpal holds on to a COM object from
/// the first thread that uses it, and COM goes away together with the last thread that
/// uses it: the next sound to be opened, on another thread, would crash.
#[cfg(windows)]
fn keep_com_loaded() {
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoIncrementMTAUsage(cookie: *mut *mut std::ffi::c_void) -> i32;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let mut cookie = std::ptr::null_mut();
        // SAFETY: `cookie` is a valid place for the handle, which is never given back.
        // If this fails, everything is as it was.
        let _ = unsafe { CoIncrementMTAUsage(&mut cookie) };
    });
}

/// Suppresses ALSA's thread-local error messages on x86_64 Linux (where
/// `va_list` is `*mut __va_list_tag` matching libasound's ABI). The probing
/// guard restores the prior handler on drop; the cpal worker thread keeps its
/// thread-local handler silenced for the thread's lifetime.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct AlsaErrorGuard(AlsaLocalErrorHandler);

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[repr(C)]
struct VaListTag {
    _opaque: [u8; 0],
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
type AlsaLocalErrorHandler = Option<
    unsafe extern "C" fn(
        file: *const std::os::raw::c_char,
        line: std::os::raw::c_int,
        func: *const std::os::raw::c_char,
        err: std::os::raw::c_int,
        fmt: *const std::os::raw::c_char,
        arg: *mut VaListTag,
    ),
>;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[link(name = "asound")]
unsafe extern "C" {
    fn snd_lib_error_set_local(func: AlsaLocalErrorHandler) -> AlsaLocalErrorHandler;
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe extern "C" fn ignore_alsa_error(
    _file: *const std::os::raw::c_char,
    _line: std::os::raw::c_int,
    _func: *const std::os::raw::c_char,
    _err: std::os::raw::c_int,
    _fmt: *const std::os::raw::c_char,
    _arg: *mut VaListTag,
) {
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn set_alsa_local_handler(handler: AlsaLocalErrorHandler) -> AlsaLocalErrorHandler {
    // SAFETY: on x86_64 Linux, libasound's `snd_local_error_handler_t` takes
    // `va_list` (`struct __va_list_tag[1]`, passed as `*mut __va_list_tag`).
    unsafe { snd_lib_error_set_local(handler) }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl AlsaErrorGuard {
    fn silence() -> Self {
        Self(set_alsa_local_handler(Some(ignore_alsa_error)))
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl Drop for AlsaErrorGuard {
    fn drop(&mut self) {
        set_alsa_local_handler(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_output_state_pause_volume_mute_and_seek() {
        let state = OutputState::new(0.0);
        // 4 stereo frames at 0.25 s/frame
        state.push_segment(
            vec![0.5, 0.5, 1.0, 1.0, 0.4, -0.4, 0.2, 0.2],
            1.0,
            0.25,
            1.0,
            2,
            0,
        );

        let mut buf = [9.0_f32; 4];
        state.fill_output(&mut buf, 2);
        assert_eq!(buf, [0.0; 4]);
        assert_eq!(state.media_pos_secs(), 0.0);

        state.set_paused(false);
        state
            .volume_bits
            .store(1.5_f32.to_bits(), Ordering::Release);
        state.fill_output(&mut buf, 2);
        // Frame 0: 0.5 * 1.5 = 0.75 (linear); Frame 1: 1.0 * 1.5 soft-limited < 1.0.
        assert_eq!(buf[0], 0.75);
        assert_eq!(buf[1], 0.75);
        assert!(buf[2] > 0.9 && buf[2] < 1.0);
        assert!(buf[3] > 0.9 && buf[3] < 1.0);
        assert!((state.media_pos_secs() - 1.5).abs() < 1e-6);

        state.set_muted(true);
        state.fill_output(&mut buf, 2);
        assert_eq!(buf, [0.0; 4]);
        assert!((state.media_pos_secs() - 2.0).abs() < 1e-6);
        assert_eq!(state.buffered_frames(), 0);

        // Underrun fills silence without advancing the media clock.
        let pos_before = state.media_pos_secs();
        buf = [1.0; 4];
        state.fill_output(&mut buf, 2);
        assert_eq!(buf, [0.0; 4]);
        assert_eq!(state.media_pos_secs(), pos_before);

        // After the end of the sound, it does advance, and not after the next seek.
        state.go_on_after_end(2.0, 4, 0);
        state.fill_output(&mut buf, 2);
        assert_eq!(state.media_pos_secs(), pos_before + 1.0);
        assert_eq!(state.active_speed(), 2.0);
        state.clear_and_seek(0.0, 1);
        state.go_on_after_end(1.0, 4, 0);
        state.fill_output(&mut buf, 2);
        assert_eq!(state.media_pos_secs(), 0.0);

        // Stale seek generation cannot inject old audio after clear_and_seek.
        state.clear_and_seek(42.0, 2);
        state.push_segment(vec![0.5, 0.5], 0.0, 0.25, 1.0, 2, 1);
        assert_eq!(state.media_pos_secs(), 42.0);
        assert_eq!(state.buffered_frames(), 0);

        // Sub-frame output slice leaves queued frames intact.
        state.push_segment(vec![0.3, -0.3], 42.0, 0.25, 1.0, 2, 2);
        let mut tiny = [1.0_f32; 1];
        state.fill_output(&mut tiny, 2);
        assert_eq!(tiny, [0.0]);
        assert_eq!(state.buffered_frames(), 1);
    }

    #[test]
    fn test_volume_steps() {
        let state = OutputState::new(0.0);
        for (percent, amplitude) in [(100.0, 1.0), (50.0, 0.125), (0.0, 0.0), (500.0, 3.375)] {
            state.set_volume_percent(percent);
            assert_eq!(state.volume(), amplitude);
        }
    }

    #[test]
    fn test_position_of_a_device_that_plays_later() {
        const RATE: u32 = 1000;
        let state = OutputState::new(5.0);
        state.set_paused(false);
        state.push_segment(vec![0.5; 100], 5.0, 0.001, 1.0, 1, 0);
        let mut buf = [0.0; 50];
        let delay = Duration::from_millis(60);
        state.fill_delayed(&mut buf, 1, RATE, delay);
        state.fill_delayed(&mut buf, 1, RATE, delay + Duration::from_millis(50));
        // Nothing is heard yet, then it all is.
        assert_eq!(state.media_pos_secs(), 5.0);
        thread::sleep(Duration::from_millis(110));
        let at = state.media_pos_secs();
        assert!((5.03..=5.1).contains(&at), "{at}");
        thread::sleep(Duration::from_millis(100));
        assert!((state.media_pos_secs() - 5.1).abs() < 1e-9);
        // A jump counts at once.
        state.clear_and_seek(1.0, 1);
        assert_eq!(state.media_pos_secs(), 1.0);
    }

    #[test]
    fn test_opens_again_after_the_first_thread_has_ended() {
        for _ in 0..3 {
            let opened = thread::spawn(|| AudioSink::new(0.0).channels());
            assert!(opened.join().unwrap() > 0);
        }
    }

    #[test]
    fn test_null_sink_advances_when_unpaused_and_holds_when_paused() {
        let state = Arc::new(OutputState::new(0.0));
        let samples = vec![0.1_f32; NULL_SAMPLE_RATE as usize * NULL_CHANNELS];
        state.push_segment(
            samples,
            0.0,
            1.0 / NULL_SAMPLE_RATE as f64,
            1.0,
            NULL_CHANNELS,
            0,
        );
        let thread_state = Arc::clone(&state);
        let handle =
            thread::spawn(move || run_null_sink(thread_state, NULL_SAMPLE_RATE, NULL_CHANNELS));

        thread::sleep(Duration::from_millis(30));
        assert_eq!(state.media_pos_secs(), 0.0);

        state.set_paused(false);
        thread::sleep(Duration::from_millis(80));
        let pos = state.media_pos_secs();
        assert!(pos > 0.04, "expected clock to advance, got {pos}");

        state.set_paused(true);
        thread::sleep(Duration::from_millis(20));
        let held = state.media_pos_secs();
        thread::sleep(Duration::from_millis(40));
        assert_eq!(state.media_pos_secs(), held);

        state.set_stopped();
        handle.join().unwrap();
    }
}
