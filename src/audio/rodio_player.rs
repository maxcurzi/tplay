//! High level audio player control based on rodio
use crate::audio::player::AudioPlayerControls;
use crate::audio::utils::extract_audio;
use crate::common::errors::MyError;
use crate::common::sync::Cancel;
use crate::pipeline::piped::PipedReader;
use rodio;
use std::io::{Cursor, Read};
use std::time::Duration;

/// The AudioPlayer struct handles audio playback using the rodio backend.
pub struct RodioAudioPlayer {
    sink: rodio::Sink,
    _stream: rodio::OutputStream,
    #[allow(dead_code)]
    stream_handle: rodio::OutputStreamHandle,
    content: Vec<u8>,
    /// Volume level (for mute/unmute tracking)
    volume: f32,
    /// Current playback speed multiplier (1.0 = normal speed).
    /// Note: Rodio's speed control does affect pitch. For pitch-preserving
    /// playback, use the MPV backend instead.
    current_speed: f64,
    /// Where in the media the sink last started from.
    started_from: Duration,
}

impl RodioAudioPlayer {
    /// Creates a new AudioPlayer instance.
    ///
    /// # Arguments
    ///
    /// * input_path - The path to the audio file to be played.
    /// * _piped - Not needed: what came through a pipe is in that file by now.
    /// * start_at - Where to start (seconds), if not at the top.
    ///
    /// # Returns
    ///
    /// A new AudioPlayer instance.
    pub(crate) fn new(
        input_path: &str,
        _piped: Option<PipedReader>,
        start_at: Option<f64>,
        cancel: &Cancel,
    ) -> Result<Self, MyError> {
        let (_stream, stream_handle) = rodio::OutputStream::try_default().map_err(|err| {
            MyError::Audio(format!("Failed to initialize audio stream: {:?}", err))
        })?;

        let audio_track = extract_audio(input_path, cancel)?;

        // Read audio content into memory
        let file = std::fs::File::open(audio_track.path())
            .map_err(|err| MyError::Audio(format!("Failed to open audio file: {:?}", err)))?;
        let mut buf = std::io::BufReader::new(file);
        let mut content = Vec::new();
        buf.read_to_end(&mut content)?;

        // Create sink
        let sink = rodio::Sink::try_new(&stream_handle)
            .map_err(|err| MyError::Audio(format!("Failed to create audio sink: {:?}", err)))?;

        // Create decoder and append to sink
        let cursor = Cursor::new(content.clone());
        let decoder = rodio::decoder::Decoder::new(cursor)
            .map_err(|err| MyError::Audio(format!("Failed to decode audio: {:?}", err)))?;
        sink.append(decoder);
        sink.pause(); // Start paused

        let mut player = Self {
            sink,
            _stream,
            stream_handle,
            content,
            volume: 1.0,
            current_speed: 1.0,
            started_from: Duration::ZERO,
        };
        if let Some(at) = start_at {
            player.seek_absolute(at)?;
        }
        Ok(player)
    }

    /// Rebuild the audio pipeline at a given position. (The sink keeps its volume,
    /// so what is muted stays muted.)
    fn rebuild_at_position(&mut self, target_position: Duration) -> Result<(), MyError> {
        let was_paused = self.sink.is_paused();

        self.sink.clear();

        // Create new decoder
        let cursor = Cursor::new(self.content.clone());
        let decoder = rodio::decoder::Decoder::new(cursor).map_err(|err| {
            MyError::Audio(format!("Failed to decode audio for rebuild: {:?}", err))
        })?;

        // Seek to target position, at normal speed: rodio multiplies it otherwise.
        self.sink.set_speed(1.0);
        self.sink.append(decoder);
        let seeked = self.sink.try_seek(target_position);
        self.started_from = if seeked.is_ok() {
            target_position
        } else {
            Duration::ZERO
        };
        self.sink.set_speed(self.current_speed as f32);

        // Restore pause state
        if was_paused {
            self.sink.pause();
        } else {
            self.sink.play();
        }

        seeked.map_err(|err| MyError::Audio(format!("Failed to seek: {err:?}")))
    }
}

impl AudioPlayerControls for RodioAudioPlayer {
    /// Pauses the audio playback.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.

    fn pause(&mut self) -> Result<(), MyError> {
        self.sink.pause();
        Ok(())
    }

    /// Resumes the audio playback.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn resume(&mut self) -> Result<(), MyError> {
        self.sink.play();
        Ok(())
    }

    /// Rewinds the audio playback.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn rewind(&mut self) -> Result<(), MyError> {
        self.rebuild_at_position(Duration::ZERO)
    }

    // Decreases the volume of the audio

    fn set_volume(&mut self, percent: f64) -> Result<(), MyError> {
        let new_vol = (percent as f32 / 100.0).clamp(0.0, 1.0);
        self.sink.set_volume(new_vol);
        self.volume = new_vol;
        Ok(())
    }

    fn volume_down(&mut self) -> Result<(), MyError> {
        let new_vol = (self.sink.volume() - 0.05).clamp(0.0, 1.0);
        self.sink.set_volume(new_vol);
        self.volume = new_vol;
        Ok(())
    }
    // Increases the volume of the audio
    fn volume_up(&mut self) -> Result<(), MyError> {
        let new_vol = (self.sink.volume() + 0.05).clamp(0.0, 1.0);
        self.sink.set_volume(new_vol);
        self.volume = new_vol;
        Ok(())
    }

    /// Mutes the audio playback.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.

    fn mute(&mut self) -> Result<(), MyError> {
        self.sink.set_volume(0.0);
        Ok(())
    }

    /// Unmutes the audio playback.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn unmute(&mut self) -> Result<(), MyError> {
        self.sink.set_volume(self.volume);
        Ok(())
    }

    /// Toggles the mute state of the audio.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn toggle_mute(&mut self) -> Result<(), MyError> {
        if self.sink.volume() == 0.0 {
            self.unmute()
        } else {
            self.mute()
        }
    }

    /// Stops the audio playback.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn stop(&mut self) -> Result<(), MyError> {
        self.sink.stop();
        Ok(())
    }

    /// Seeks forward or backward by the specified number of seconds.
    /// Note: rodio's try_seek may not work for all audio formats or when audio has finished.
    ///
    /// # Arguments
    ///
    /// * `seconds` - The number of seconds to seek. Positive seeks forward, negative seeks backward.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn seek(&mut self, seconds: f64) -> Result<(), MyError> {
        let current_pos = self.get_position();
        let target_secs = (current_pos.as_secs_f64() + seconds).max(0.0);
        let target_duration = Duration::from_secs_f64(target_secs);

        self.rebuild_at_position(target_duration)
    }

    fn seek_absolute(&mut self, seconds: f64) -> Result<(), MyError> {
        let target_duration = Duration::from_secs_f64(seconds.max(0.0));
        self.rebuild_at_position(target_duration)
    }

    fn seek_percent(&mut self, _pct: f64) -> Result<(), MyError> {
        // Rodio doesn't expose total duration easily; no-op
        Ok(())
    }

    fn cycle_subtitle(&mut self) -> Result<(), MyError> {
        Ok(())
    }

    fn toggle_subtitle(&mut self) -> Result<(), MyError> {
        Ok(())
    }

    fn get_subtitle_text(&self) -> Option<String> {
        None
    }

    /// rodio counts the time it has played, not how far it got: at double speed,
    /// a second of playing is two seconds of the media.
    fn get_position(&self) -> Duration {
        let played = self.sink.get_pos().saturating_sub(self.started_from);
        self.started_from + played.mul_f64(self.current_speed)
    }

    /// Sets the playback speed multiplier.
    /// Note: Rodio's speed control affects pitch (chipmunk effect at high speeds).
    /// For pitch-preserving playback, use the MPV backend instead.
    ///
    /// # Arguments
    ///
    /// * `speed` - The speed multiplier (1.0 = normal, 0.5 = half, 2.0 = double).
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn set_speed(&mut self, speed: f64) -> Result<(), MyError> {
        // Start over from here: rodio's count is only right from the last seek on
        // if the speed stays the same.
        let position = self.get_position();
        self.current_speed = speed.clamp(0.5, 2.0);
        self.rebuild_at_position(position)
    }

    /// Gets the current playback speed multiplier.
    ///
    /// # Returns
    ///
    /// The current speed multiplier.
    fn get_speed(&self) -> f64 {
        self.current_speed
    }
}
