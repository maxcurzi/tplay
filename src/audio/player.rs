//! This is the high level module for the audio player, it simply provides a
//! basic structure that contains the audio player instance (depending on which
//! audio backend is used). It also defines a trait AudioPlayerControls, which
//! serves as the interface that audio backends are expected to implement.
use crate::{MyError, common::sync::Cancel, pipeline::piped::PipedReader};
use std::time::Duration;

#[cfg(not(feature = "rodio_audio"))]
use super::mpv_player::MpvAudioPlayer as BackendAudioPlayer;

#[cfg(feature = "rodio_audio")]
use super::rodio_player::RodioAudioPlayer as BackendAudioPlayer;

pub struct AudioPlayer {
    pub player: BackendAudioPlayer,
}

impl AudioPlayer {
    /// Opens `input_file`, to play from `start_at` seconds (or the top). If it
    /// comes through a pipe, `piped` supplies the same. Gives up when `cancel` is set.
    pub fn new(
        input_file: &str,
        piped: Option<PipedReader>,
        start_at: Option<f64>,
        cancel: &Cancel,
    ) -> Result<Self, MyError> {
        let player = BackendAudioPlayer::new(input_file, piped, start_at, cancel)?;

        Ok(Self { player })
    }
}

pub trait AudioPlayerControls {
    fn pause(&mut self) -> Result<(), MyError>;
    fn resume(&mut self) -> Result<(), MyError>;
    fn stop(&mut self) -> Result<(), MyError>;
    fn mute(&mut self) -> Result<(), MyError>;
    fn volume_up(&mut self) -> Result<(), MyError>;
    fn volume_down(&mut self) -> Result<(), MyError>;
    /// Sets the volume, in percent (100: unchanged level).
    fn set_volume(&mut self, percent: f64) -> Result<(), MyError>;
    fn unmute(&mut self) -> Result<(), MyError>;
    fn rewind(&mut self) -> Result<(), MyError>;
    fn toggle_mute(&mut self) -> Result<(), MyError>;
    fn seek(&mut self, seconds: f64) -> Result<(), MyError>;
    fn seek_absolute(&mut self, seconds: f64) -> Result<(), MyError>;
    fn seek_percent(&mut self, pct: f64) -> Result<(), MyError>;
    fn cycle_subtitle(&mut self) -> Result<(), MyError>;
    fn toggle_subtitle(&mut self) -> Result<(), MyError>;
    fn get_subtitle_text(&self) -> Option<String>;
    fn get_position(&self) -> Duration;
    /// Whether there is nothing to play (any more): the sound couldn't be opened.
    fn has_nothing_to_play(&self) -> bool {
        false
    }
    /// Sets the playback speed multiplier (pitch-preserving).
    /// Speed is clamped to range 0.5 to 2.0.
    fn set_speed(&mut self, speed: f64) -> Result<(), MyError>;
    /// Gets the current playback speed multiplier.
    fn get_speed(&self) -> f64;
}
