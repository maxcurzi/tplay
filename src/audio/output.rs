//! Audio output to the default sound device ([`device`]), or to a clock when there
//! is none (containers, servers, CI).
use crate::audio::device::{self, Device};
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
pub(crate) const MAX_DELAY: Duration = Duration::from_secs(2);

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
pub(crate) struct OutputState {
    queue: Mutex<SampleQueue>,
    paused: AtomicBool,
    muted: AtomicBool,
    volume_bits: AtomicU32,
    active_speed_bits: AtomicU32,
    stopped: AtomicBool,
    stream_failed: AtomicBool,
    fallback_active: AtomicBool,
    callbacks_seen: AtomicU64,
    /// How often what the device still holds became outdated, by a jump.
    outdated: AtomicU64,
    opened: Instant,
}

impl OutputState {
    pub(crate) fn new(start_secs: f64) -> Self {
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
            outdated: AtomicU64::new(0),
            opened: Instant::now(),
        }
    }

    /// Appends a segment only if `seek_gen` still matches the queue's active generation.
    pub(crate) fn push_segment(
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
    pub(crate) fn clear_and_seek(&self, target_secs: f64, seek_gen: u64) {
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
        self.outdated.fetch_add(1, Ordering::Release);
    }

    /// Whether there is anything to give to the device now. (If not, a device that can
    /// wait plays the next sound sooner than one that is kept busy with silence.)
    pub(crate) fn has_sound(&self) -> bool {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        !self.is_paused() && (!queue.segments.is_empty() || queue.after_end.is_some())
    }

    /// Changes when the device should throw away what it hasn't played yet.
    #[cfg(target_os = "linux")]
    pub(crate) fn outdated(&self) -> u64 {
        self.outdated.load(Ordering::Acquire)
    }

    /// Says that the device has thrown away what it hadn't played yet.
    #[cfg(target_os = "linux")]
    pub(crate) fn device_emptied(&self) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.device_end = 0.0;
    }

    pub(crate) fn buffered_frames(&self) -> usize {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .buffered_frames
    }

    /// Whether everything has been heard, the last of it ending at `end_secs`: the device
    /// can still hold some when the queue is empty.
    pub(crate) fn heard_all(&self, end_secs: f64) -> bool {
        let goes_on = {
            let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if !queue.segments.is_empty() {
                return false;
            }
            queue.after_end.is_some()
        };
        !goes_on || self.media_pos_secs() >= end_secs
    }

    /// The media timestamp of what is heard now.
    pub(crate) fn media_pos_secs(&self) -> f64 {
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

    pub(crate) fn active_speed(&self) -> f32 {
        f32::from_bits(self.active_speed_bits.load(Ordering::Acquire))
    }

    /// Has the clock go on by itself after the queued sound, which is the last: the
    /// picture that follows it can be longer.
    pub(crate) fn go_on_after_end(&self, speed: f64, sample_rate: u32, seek_gen: u64) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.seek_gen == seek_gen {
            queue.after_end = Some((speed as f32, speed / sample_rate.max(1) as f64));
        }
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub(crate) fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub(crate) fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    /// Sets the volume, from 0 to 150 %. Each step sounds about as large as the next: half
    /// the percentage is an eighth of the amplitude, as in mpv.
    pub(crate) fn set_volume_percent(&self, percent: f64) {
        let percent = if percent.is_finite() { percent } else { 100.0 };
        let amplitude = (percent.clamp(0.0, 150.0) / 100.0).powi(3) as f32;
        self.volume_bits
            .store(amplitude.to_bits(), Ordering::Release);
    }

    /// What the samples are multiplied by.
    pub(crate) fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Acquire))
    }

    pub(crate) fn set_stopped(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Says that the sound device can't be used any more.
    pub(crate) fn set_device_failed(&self) {
        self.stream_failed.store(true, Ordering::Release);
    }

    /// Whether the silent pacemaker has taken over from the sound device.
    pub(crate) fn is_silent_instead(&self) -> bool {
        self.fallback_active.load(Ordering::Acquire)
    }

    /// The same as [`fill_output`](Self::fill_output), for a device that plays it only
    /// after `delay`.
    ///
    /// A device that throws away what is [outdated](Self::outdated) says up to which change
    /// it has done so. If there was another since, it gets only silence, and this returns
    /// `false`: the sound after a jump would be thrown away with the rest. The same once
    /// the silent pacemaker has taken over.
    pub(crate) fn fill_delayed(
        &self,
        out: &mut [f32],
        channels: usize,
        sample_rate: u32,
        delay: Duration,
        emptied_at: Option<u64>,
    ) -> bool {
        let now = self.opened.elapsed().as_secs_f64();
        let secs_per_frame = 1.0 / f64::from(sample_rate.max(1));
        let secs = (out.len() / channels.max(1)) as f64 * secs_per_frame;
        // Locked until it is noted when this will be heard: until then, it would look as
        // if it had been.
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        // (It changes only while the queue is locked.)
        let is_outdated = emptied_at.is_some_and(|at| at != self.outdated.load(Ordering::Acquire));
        if is_outdated || self.is_silent_instead() {
            out.fill(0.0);
            return false;
        }
        while queue.given_out.get(1).is_some_and(|p| p.heard_at <= now) {
            queue.given_out.pop_front();
        }
        let from = queue.segments.front();
        let from = from.map(|s| s.start_secs + (s.offset / channels) as f64 * s.secs_per_frame);
        let from = from.unwrap_or(queue.media_pos_secs);
        let frames = self.fill_from(&mut queue, out, channels);

        // It follows what the device was given before. What it says about its delay is not
        // exact, so it is followed slowly.
        let said = now + delay.as_secs_f64();
        let expected = queue.device_end;
        // (If that is over, the device has had nothing to play since.)
        let heard_at = if expected < now || (said - expected).abs() > MAX_DELAY_ERROR {
            said
        } else {
            expected + (said - expected) * 0.05
        };
        queue.device_end = heard_at + secs;
        if frames > 0 {
            let until = queue.media_pos_secs;
            queue.given_out.push_back(GivenOut {
                heard_at,
                secs: frames as f64 * secs_per_frame,
                from,
                until,
            });
        }
        true
    }

    /// Fills `out` with interleaved `f32` audio and advances the media clock
    /// only for decoded frames actually consumed, or after the end of the sound. Returns
    /// for how many frames that was.
    pub(crate) fn fill_output(&self, out: &mut [f32], channels: usize) -> usize {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.fill_from(&mut queue, out, channels)
    }

    fn fill_from(&self, queue: &mut SampleQueue, out: &mut [f32], channels: usize) -> usize {
        self.callbacks_seen.fetch_add(1, Ordering::Relaxed);
        if self.is_paused() || self.is_stopped() {
            out.fill(0.0);
            return 0;
        }
        let channels = channels.max(1);
        let gain = if self.is_muted() { 0.0 } else { self.volume() };
        let mut written = 0;
        let mut frames_advanced = 0;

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
        if let (true, Some((speed, secs_per_frame))) = (queue.segments.is_empty(), queue.after_end)
        {
            let frames = (out.len() - written) / channels;
            frames_advanced += frames;
            queue.media_pos_secs += frames as f64 * secs_per_frame;
            self.active_speed_bits
                .store(speed.to_bits(), Ordering::Release);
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
    Device {
        // Dropping it stops playback.
        _device: Device,
        stop_tx: Option<Sender<()>>,
        watchdog: Option<JoinHandle<()>>,
    },
    Null(Option<JoinHandle<()>>),
}

/// Active audio output sink (either a sound device or a silent pacemaker).
pub(crate) struct AudioSink {
    state: Arc<OutputState>,
    sample_rate: u32,
    channels: usize,
    backend: SinkBackend,
}

impl AudioSink {
    /// Opens the default output device, or falls back to a silent wall-clock
    /// pacemaker so playback proceeds without a sound card.
    pub(crate) fn new(start_secs: f64) -> Self {
        let state = Arc::new(OutputState::new(start_secs));
        if let Some((device, sample_rate, channels)) = device::open(&state) {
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
                backend: SinkBackend::Device {
                    _device: device,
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

    pub(crate) fn state(&self) -> Arc<OutputState> {
        Arc::clone(&self.state)
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub(crate) fn channels(&self) -> usize {
        self.channels
    }
}

impl Drop for AudioSink {
    fn drop(&mut self) {
        self.state.set_stopped();
        match &mut self.backend {
            SinkBackend::Device {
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
        } else if seen != last_seen || !state.has_sound() {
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

/// How many channels of sound to make for a device with this many. FFmpeg knows no
/// standard order for most numbers above 8 (of audio interfaces, for example), so
/// those devices get stereo.
pub(crate) fn sound_channels(device_channels: usize) -> usize {
    if device_channels > 8 {
        2
    } else {
        device_channels
    }
}

/// Puts `sound` in the first channels of a device, and silence in the others.
pub(crate) fn spread(sound: &[f32], device_channels: usize) -> impl Iterator<Item = f32> {
    let frames = sound.chunks(sound_channels(device_channels).max(1));
    frames.flat_map(move |frame| {
        (0..device_channels).map(|i| frame.get(i).copied().unwrap_or_default())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sound_goes_to_the_first_channels_of_a_large_device() {
        let sound = [1.0, 2.0, 3.0, 4.0];
        let same: Vec<f32> = spread(&sound, 2).collect();
        assert_eq!(same, sound);
        let wide: Vec<f32> = spread(&sound, 18).collect();
        assert_eq!(wide.len(), 36);
        assert_eq!(
            (&wide[..3], &wide[18..21]),
            (&[1.0, 2.0, 0.0][..], &[3.0, 4.0, 0.0][..])
        );
        assert_eq!(wide.iter().sum::<f32>(), 10.0);
        // FFmpeg has to know every layout that is asked for.
        for channels in (1..=64).map(sound_channels) {
            assert!(!ffmpeg_next::ChannelLayout::default(channels as i32).is_empty());
        }
    }

    #[test]
    fn test_the_end_is_heard_only_after_the_delay_of_the_device() {
        let state = OutputState::new(0.0);
        state.set_paused(false);
        state.push_segment(vec![0.5; 100], 0.0, 0.001, 1.0, 1, 0);
        state.go_on_after_end(1.0, 1000, 0);
        assert!(!state.heard_all(0.1));
        // The device takes all of it, and some of the silence after it.
        for _ in 0..2 {
            state.fill_delayed(&mut [0.0; 100], 1, 1000, Duration::from_millis(150), None);
        }
        assert!(state.has_sound(), "the clock has to go on, watched over");
        assert!(!state.heard_all(0.1));
        thread::sleep(Duration::from_millis(400));
        assert!(state.heard_all(0.1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_sound_after_a_jump_waits_for_the_device_to_be_emptied() {
        let state = OutputState::new(0.0);
        state.set_paused(false);
        state.push_segment(vec![0.5; 100], 0.0, 0.001, 1.0, 1, 0);
        let emptied_at = state.outdated();
        let mut out = [0.0; 50];
        let mut fill =
            |emptied_at| state.fill_delayed(&mut out, 1, 1000, Duration::ZERO, Some(emptied_at));
        assert!(fill(emptied_at));

        // A jump, while the device waits for room.
        state.clear_and_seek(10.0, 1);
        state.push_segment(vec![0.5; 100], 10.0, 0.001, 1.0, 1, 1);
        assert!(!fill(emptied_at));
        assert_eq!(state.buffered_frames(), 100);

        assert!(fill(state.outdated()));
        assert_eq!(state.buffered_frames(), 50);

        // The silent pacemaker has taken over: what is left is for it.
        state.fallback_active.store(true, Ordering::Release);
        assert!(!fill(state.outdated()));
        assert_eq!(state.buffered_frames(), 50);
    }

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
        state.fill_delayed(&mut buf, 1, RATE, delay, None);
        state.fill_delayed(&mut buf, 1, RATE, delay + Duration::from_millis(50), None);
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
