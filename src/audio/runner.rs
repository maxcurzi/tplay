//! The audio runner owns the [`AudioPlayer`] on its dedicated thread, keeps
//! [`PlaybackClock`] synced to the audio timeline, and applies control commands.
use crate::audio;
use crate::audio::player::AudioPlayerControls;
use crate::common::errors::MyError;
use crate::common::sync::PlaybackClock;
use crossbeam_channel::{Receiver, select};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum State {
    Running,
    Paused,
    Stopped,
}

pub struct Runner {
    audio_player: audio::player::AudioPlayer,
    state: State,
    rx_controls: Receiver<Control>,
    playback_clock: Option<Arc<PlaybackClock>>,
}

#[derive(Debug, PartialEq)]
pub enum Control {
    PauseContinue,
    SetPaused(bool),
    Replay,
    MuteUnmute,
    VolumeUp,
    VolumeDown,
    SetVolume(f64),
    Exit,
    Seek(f64),
    SeekAbsolute(f64),
    SeekPercent(f64),
    AdjustSpeed(f64),
    ResetSpeed,
}

impl Runner {
    pub fn new(
        audio_player: audio::player::AudioPlayer,
        rx_controls: Receiver<Control>,
        playback_clock: Option<Arc<PlaybackClock>>,
    ) -> Self {
        Self {
            audio_player,
            state: State::Running,
            rx_controls,
            playback_clock,
        }
    }

    pub fn run(&mut self, barrier: std::sync::Arc<std::sync::Barrier>) -> Result<(), MyError> {
        self.update_playback_clock();
        barrier.wait();
        self.audio_player.player.resume()?;

        if let Some(ref clock) = self.playback_clock {
            clock.set_paused(false);
        }

        while self.state != State::Stopped {
            if let Some(error) = self.audio_player.player.take_error() {
                return Err(MyError::Audio(error));
            }
            self.update_playback_clock();
            select! {
                recv(self.rx_controls) -> msg => {
                    match msg.unwrap() {
                        Control::PauseContinue => self.set_paused(self.state == State::Running)?,
                        Control::SetPaused(paused) => self.set_paused(paused)?,
                        Control::MuteUnmute => {
                            self.audio_player.player.toggle_mute()?;
                        }
                        Control::VolumeUp => {
                            let _ = self.audio_player.player.volume_up();
                        }
                        Control::VolumeDown => {
                            let _ = self.audio_player.player.volume_down();
                        }
                        Control::SetVolume(percent) => {
                            let _ = self.audio_player.player.set_volume(percent);
                        }
                        Control::Replay => {
                            let _ = self.audio_player.player.rewind();
                            if let Some(ref clock) = self.playback_clock {
                                clock.set_position(Duration::ZERO);
                            }
                        }
                        Control::Exit => {
                            self.state = State::Stopped;
                            self.audio_player.player.stop()?;
                        }
                        Control::Seek(seconds) => {
                            let _ = self.audio_player.player.seek(seconds);
                            self.update_playback_clock();
                        }
                        Control::SeekAbsolute(seconds) => {
                            let _ = self.audio_player.player.seek_absolute(seconds);
                            self.update_playback_clock();
                        }
                        Control::SeekPercent(pct) => {
                            let _ = self.audio_player.player.seek_percent(pct);
                            self.update_playback_clock();
                        }
                        Control::AdjustSpeed(delta) => {
                            let current = self.audio_player.player.get_speed();
                            let new_speed = (current + delta).clamp(0.5, 2.0);
                            let _ = self.audio_player.player.set_speed(new_speed);
                        }
                        Control::ResetSpeed => {
                            let _ = self.audio_player.player.set_speed(1.0);
                        }
                    }
                },
                default(Duration::from_millis(16)) => {}
            }
        }
        Ok(())
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), MyError> {
        let state = if paused {
            State::Paused
        } else {
            State::Running
        };
        if self.state == State::Stopped || self.state == state {
            return Ok(());
        }
        self.state = state;
        if paused {
            self.audio_player.player.pause()?;
        } else {
            self.audio_player.player.resume()?;
        }
        if let Some(ref clock) = self.playback_clock {
            clock.set_paused(paused);
        }
        Ok(())
    }

    fn update_playback_clock(&self) {
        if let Some(ref clock) = self.playback_clock {
            let active_speed = self.audio_player.player.get_active_speed() as f32;
            if (clock.get_speed() - active_speed).abs() > 1e-4 {
                clock.set_speed(active_speed);
            }
            let pos = self.audio_player.player.get_position();
            clock.set_position(pos);
        }
    }
}
