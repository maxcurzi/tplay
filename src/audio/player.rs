//! High-level audio player wrapper and the [`AudioPlayerControls`] trait.
use crate::audio::ffmpeg_player::{AudioSource, FfmpegAudioPlayer};
use crate::{MyError, common::sync::Cancel};
use std::time::Duration;

pub struct AudioPlayer {
    pub player: FfmpegAudioPlayer,
}

impl AudioPlayer {
    /// Opens `source` to play from `start_at` seconds (or the top). Gives up
    /// when `cancel` is set.
    pub(crate) fn new(
        source: AudioSource,
        start_at: Option<f64>,
        cancel: &Cancel,
    ) -> Result<Self, MyError> {
        let player = FfmpegAudioPlayer::new(source, start_at, cancel)?;
        Ok(Self { player })
    }
}

pub trait AudioPlayerControls {
    fn pause(&mut self) -> Result<(), MyError>;
    fn resume(&mut self) -> Result<(), MyError>;
    fn stop(&mut self) -> Result<(), MyError>;
    fn volume_up(&mut self) -> Result<(), MyError>;
    fn volume_down(&mut self) -> Result<(), MyError>;
    /// Sets the volume, in percent (100: unchanged level).
    fn set_volume(&mut self, percent: f64) -> Result<(), MyError>;
    fn rewind(&mut self) -> Result<(), MyError>;
    fn toggle_mute(&mut self) -> Result<(), MyError>;
    fn seek(&mut self, seconds: f64) -> Result<(), MyError>;
    fn seek_absolute(&mut self, seconds: f64) -> Result<(), MyError>;
    fn seek_percent(&mut self, pct: f64) -> Result<(), MyError>;
    fn get_position(&self) -> Duration;
    /// Active playback speed currently coming out of the audio queue.
    fn get_active_speed(&self) -> f64;
    /// Fatal audio decode/resampling error, if one occurred.
    fn take_error(&mut self) -> Option<String>;
    /// Sets the playback speed multiplier (pitch-preserving).
    /// Speed is clamped to range 0.5 to 2.0.
    fn set_speed(&mut self, speed: f64) -> Result<(), MyError>;
    /// Gets the current playback speed multiplier.
    fn get_speed(&self) -> f64;
}
