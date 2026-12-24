//! Message broker for the terminal, pipeline and audio.
//!
//! The broker is responsible for handling the communication between the terminal, pipeline and
//! audio threads. It receives commands from the terminal and forwards them to the pipeline and
//! audio threads, and receives commands from the pipeline and audio threads and forwards them to
//! the terminal thread.
use crate::{
    audio::runner::Control as AudioControl, common::errors::MyError,
    pipeline::runner::Control as PipelineControl,
};
use crossbeam_channel::{Receiver, Sender, select};

/// Enum representing the different control commands that can be sent to the Runner.
#[derive(Debug, PartialEq)]
pub enum Control {
    /// Command to toggle between pause and continue playback.
    PauseContinue,
    /// Replay the sources
    Replay,
    /// Command to stop the playback and exit the Runner.
    Exit,
    /// Command to toggle between mute and unmute.
    MuteUnmute,
    /// Command to increase and decrease the volume of the audio
    VolumeUp,
    VolumeDown,
    /// Command to set the volume, in percent.
    SetVolume(f64),
    /// Command to pause (true) or resume (false), whatever the state is now.
    SetPaused(bool),
    /// Command to set the character map used by the image pipeline.
    /// The argument represents the index of the desired character map.
    SetCharMap(u32),
    /// Command to resize the target resolution of the image pipeline.
    /// The arguments represent the new target width and height, respectively.
    Resize(u16, u16),
    /// Command to seek forward or backward by the specified number of seconds.
    Seek(f64),
    /// Command to seek to an absolute position in seconds.
    SeekAbsolute(f64),
    /// Command to seek to a percentage of the total duration (0.0 to 1.0).
    SeekPercent(f64),
    /// Command to move audio (the master clock) to the video's actual position.
    /// Sent by the pipeline when the video can't be placed exactly where the
    /// audio is — seeking a slow network stream can stop short of the target.
    ResyncAudio(f64),
    /// Command to cycle through available subtitle tracks.
    CycleSubtitle,
    /// Command to toggle subtitle visibility on/off.
    ToggleSubtitle,
    /// Command to adjust playback speed by a relative amount (e.g., +0.1, -0.25).
    AdjustSpeed(f64),
    /// Command to reset playback speed to 1.0x.
    ResetSpeed,
}

type BrokerControl = Control;

/// The `MessageBroker` struct handles the communication between the terminal, pipeline and audio
/// threads.
///
/// It receives commands from the terminal and forwards them to the pipeline and audio threads,
/// and receives commands from the pipeline and audio threads and forwards them to the terminal
/// thread.
pub struct MessageBroker {
    rx_channel_terminal: Receiver<BrokerControl>,
    tx_channel_pipeline: Option<Sender<PipelineControl>>,
    tx_channel_audio: Option<Sender<AudioControl>>,
}

impl MessageBroker {
    pub fn new(
        rx_channel_terminal: Receiver<BrokerControl>,
        tx_channel_pipeline: Option<Sender<PipelineControl>>,
        tx_channel_audio: Option<Sender<AudioControl>>,
    ) -> Self {
        Self {
            rx_channel_terminal,
            tx_channel_pipeline,
            tx_channel_audio,
        }
    }

    /// The main function responsible for handling the communication between the terminal, pipeline
    /// and audio threads.
    ///
    /// It receives commands from the terminal and forwards them to the pipeline and audio threads,
    /// and receives commands from the pipeline and audio threads and forwards them to the terminal
    /// thread.
    ///
    /// # Arguments
    ///
    /// * `barrier` - A barrier used to synchronize the start of the audio playback.
    ///
    /// # Returns
    ///
    /// * `Result<(), MyError>` - A result indicating whether the function succeeded or failed.
    pub fn run(&mut self, barrier: std::sync::Arc<std::sync::Barrier>) -> Result<(), MyError> {
        barrier.wait();
        let mut running = true;
        while running || !self.rx_channel_terminal.is_empty() {
            select! {
                recv(self.rx_channel_terminal) -> msg => {
                    match msg {
                        Ok(BrokerControl::Exit) => {
                            running = false;
                            if let Some(tx) = &self.tx_channel_pipeline {
                                let _ = tx.send(PipelineControl::Exit);
                            }
                            if let Some(tx) = &self.tx_channel_audio{
                                let _ = tx.send(AudioControl::Exit);
                            }
                        }
                        Ok(BrokerControl::PauseContinue) => {
                            if let Some(tx) = &self.tx_channel_pipeline {
                                let _ = tx.send(PipelineControl::PauseContinue);
                            }
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::PauseContinue);
                            }
                        }
                        Ok(BrokerControl::SetPaused(paused)) => {
                            if let Some(tx) = &self.tx_channel_pipeline {
                                let _ = tx.send(PipelineControl::SetPaused(paused));
                            }
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::SetPaused(paused));
                            }
                        }
                        Ok(BrokerControl::Replay) => {
                            if let Some(tx) = &self.tx_channel_pipeline {
                                let _ = tx.send(PipelineControl::Replay);
                            }
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::Replay);
                            }
                        }
                        Ok(BrokerControl::Resize(width, height)) => {
                            if let Some(tx) = &self.tx_channel_pipeline {
                                let _ = tx.send(PipelineControl::Resize(width, height));
                            }
                        }
                        Ok(BrokerControl::SetCharMap(char_map)) => {
                            if let Some(tx) = &self.tx_channel_pipeline {
                                let _ = tx.send(PipelineControl::SetCharMap(char_map));
                            }
                        }
                        Ok(BrokerControl::MuteUnmute) => {
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::MuteUnmute);
                            }
                        }
                        Ok(BrokerControl::VolumeDown) => {
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::VolumeDown);
                            }
                        }

                        Ok(BrokerControl::SetVolume(percent)) => {
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::SetVolume(percent));
                            }
                        }
                        Ok(BrokerControl::VolumeUp) => {
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::VolumeUp);
                            }
                        }

                        Ok(BrokerControl::Seek(seconds)) => {
                            if let Some(tx) = &self.tx_channel_pipeline {
                                let _ = tx.send(PipelineControl::Seek(seconds));
                            }
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::Seek(seconds));
                            }
                        }
                        Ok(BrokerControl::SeekAbsolute(seconds)) => {
                            if let Some(tx) = &self.tx_channel_pipeline {
                                let _ = tx.send(PipelineControl::SeekAbsolute(seconds));
                            }
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::SeekAbsolute(seconds));
                            }
                        }
                        Ok(BrokerControl::SeekPercent(pct)) => {
                            if let Some(tx) = &self.tx_channel_pipeline {
                                let _ = tx.send(PipelineControl::SeekPercent(pct));
                            }
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::SeekPercent(pct));
                            }
                        }
                        Ok(BrokerControl::ResyncAudio(seconds)) => {
                            // Audio only: the video is already there.
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::SeekAbsolute(seconds));
                            }
                        }
                        Ok(BrokerControl::CycleSubtitle) => {
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::CycleSubtitle);
                            }
                        }
                        Ok(BrokerControl::ToggleSubtitle) => {
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::ToggleSubtitle);
                            }
                        }
                        Ok(BrokerControl::AdjustSpeed(delta)) => {
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::AdjustSpeed(delta));
                            }
                        }
                        Ok(BrokerControl::ResetSpeed) => {
                            if let Some(tx) = &self.tx_channel_audio {
                                let _ = tx.send(AudioControl::ResetSpeed);
                            }
                        }
                        Err(_) => {
                            // eprintln!("Error: {}", e);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
