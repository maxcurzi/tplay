//! Shared playback synchronization state between audio and video threads.
//! Audio acts as the master clock and updates the position, video reads it to sync frames.
//!
//! The audio thread can only sample the player's position every so often
//! (~16 ms, and the player's own position moves in audio-buffer steps). Video
//! at 60 fps needs a new frame every 16.7 ms, so reading those samples
//! directly makes two frames due at once on some samples and none on others:
//! frames come in bursts (measured: a few ms apart, then ~50 ms gaps). The
//! clock therefore runs on its own between samples and is steered gently
//! toward each new sample; only a large difference (a seek) jumps it.
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Tells work that can block for long (yt-dlp, opening a network stream) that
/// playback was stopped or has ended, so it gives up instead of finishing first.
#[derive(Clone, Default)]
pub struct Cancel(Arc<CancelState>);

#[derive(Default)]
struct CancelState {
    stopped: AtomicBool,
    ended: AtomicBool,
}

impl Cancel {
    /// The viewer, or the host program, stops playback.
    pub fn cancel(&self) {
        self.0.stopped.store(true, Ordering::Release);
    }
    /// Playback has ended by itself, or failed: nobody needs what is still
    /// being read.
    pub fn playback_ended(&self) {
        self.0.ended.store(true, Ordering::Release);
    }
    pub fn is_cancelled(&self) -> bool {
        self.was_stopped() || self.0.ended.load(Ordering::Acquire)
    }
    /// Whether it was `cancel`, not the end or a failure.
    pub fn was_stopped(&self) -> bool {
        self.0.stopped.load(Ordering::Acquire)
    }
}

/// What a host program shows about playback (scrub bar, play/pause state),
/// published by the video thread.
#[derive(Default)]
pub struct PlaybackStatus {
    position_ms: AtomicU64,
    /// 0: not known.
    duration_ms: AtomicU64,
    paused: AtomicBool,
    /// Playback is under way (the media is open, frames are coming).
    started: AtomicBool,
    /// The media has played to its end.
    ended: AtomicBool,
    /// Something that the viewer should know.
    notice: OnceLock<String>,
}

impl PlaybackStatus {
    pub fn position(&self) -> Duration {
        Duration::from_millis(self.position_ms.load(Ordering::Relaxed))
    }
    pub fn set_position(&self, position: Duration) {
        self.position_ms
            .store(position.as_millis() as u64, Ordering::Relaxed);
    }
    pub fn duration(&self) -> Option<Duration> {
        match self.duration_ms.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(Duration::from_millis(ms)),
        }
    }
    pub fn set_duration(&self, duration: Option<f64>) {
        let ms = duration.map_or(0, |secs| (secs.max(0.0) * 1000.0) as u64);
        self.duration_ms.store(ms, Ordering::Relaxed);
    }
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }
    pub fn has_started(&self) -> bool {
        self.started.load(Ordering::Relaxed)
    }
    pub fn set_started(&self) {
        self.started.store(true, Ordering::Relaxed);
    }
    pub fn has_ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }
    pub fn notice(&self) -> Option<&str> {
        self.notice.get().map(String::as_str)
    }
    pub fn set_notice(&self, notice: String) {
        let _ = self.notice.set(notice);
    }
    pub fn set_ended(&self, ended: bool) {
        self.ended.store(ended, Ordering::Relaxed);
    }
}
use std::time::{Duration, Instant};
use tplay_media::duration_from_secs;

/// A sample further than this from the running clock is a jump (seek,
/// replay): take it as is instead of steering toward it.
const JUMP: f64 = 0.25;
/// Fraction of the difference to a new sample corrected at once. Small enough
/// that sample noise doesn't show, large enough to follow real drift quickly.
const STEER: f64 = 0.1;

pub struct PlaybackClock {
    /// Position (seconds) at an instant; the clock runs from there.
    anchor: Mutex<(f64, Instant)>,
    paused: AtomicBool,
    /// Playback speed stored as f32 bits (use f32::to_bits/from_bits).
    speed_bits: AtomicU32,
}

impl PlaybackClock {
    pub fn new() -> Self {
        Self {
            anchor: Mutex::new((0.0, Instant::now())),
            paused: AtomicBool::new(true),
            speed_bits: AtomicU32::new(1.0_f32.to_bits()),
        }
    }

    /// Takes a sample of the audio position.
    pub fn set_position(&self, pos: Duration) {
        let sample = pos.as_secs_f64();
        let now = Instant::now();
        let paused = self.is_paused();
        let speed = self.speed();
        let Ok(mut anchor) = self.anchor.lock() else {
            return;
        };
        let running = Self::position_at(*anchor, now, paused, speed);
        let error = sample - running;
        *anchor = if paused || error.abs() > JUMP {
            (sample, now)
        } else {
            (running + error * STEER, now)
        };
    }

    pub fn get_position(&self) -> Duration {
        let paused = self.is_paused();
        let speed = self.speed();
        let anchor = self
            .anchor
            .lock()
            .map(|a| *a)
            .unwrap_or((0.0, Instant::now()));
        duration_from_secs(Self::position_at(anchor, Instant::now(), paused, speed))
    }

    pub fn set_paused(&self, paused: bool) {
        self.restart_anchor();
        self.paused.store(paused, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Sets the playback speed multiplier.
    pub fn set_speed(&self, speed: f32) {
        self.restart_anchor();
        self.speed_bits.store(speed.to_bits(), Ordering::Release);
    }

    /// Gets the current playback speed multiplier.
    #[allow(dead_code)]
    pub fn get_speed(&self) -> f32 {
        f32::from_bits(self.speed_bits.load(Ordering::Acquire))
    }

    fn speed(&self) -> f64 {
        self.get_speed() as f64
    }

    /// Moves the anchor to now, so a change of pause or speed applies from now on.
    fn restart_anchor(&self) {
        let now = Instant::now();
        let paused = self.is_paused();
        let speed = self.speed();
        if let Ok(mut anchor) = self.anchor.lock() {
            *anchor = (Self::position_at(*anchor, now, paused, speed), now);
        }
    }

    fn position_at((pos, at): (f64, Instant), now: Instant, paused: bool, speed: f64) -> f64 {
        if paused {
            pos
        } else {
            pos + now.saturating_duration_since(at).as_secs_f64() * speed
        }
    }
}

impl Default for PlaybackClock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_runs_between_samples() {
        let clock = PlaybackClock::new();
        clock.set_paused(false);
        clock.set_position(Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(30));
        let pos = clock.get_position().as_secs_f64();
        assert!((10.025..10.2).contains(&pos), "{pos}");
    }

    #[test]
    fn test_jumps_on_seek_and_holds_when_paused() {
        let clock = PlaybackClock::new();
        clock.set_paused(false);
        clock.set_position(Duration::from_secs(10));
        clock.set_position(Duration::from_secs(40));
        assert!(clock.get_position().as_secs_f64() >= 40.0);
        clock.set_paused(true);
        let held = clock.get_position();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(clock.get_position(), held);
    }

    #[test]
    fn test_steers_toward_small_differences() {
        let clock = PlaybackClock::new();
        clock.set_paused(false);
        clock.set_position(Duration::from_secs(10));
        // A sample 100 ms ahead moves the clock only part of the way.
        clock.set_position(Duration::from_millis(10_100));
        let pos = clock.get_position().as_secs_f64();
        assert!(pos > 10.005 && pos < 10.05, "{pos}");
    }
}
