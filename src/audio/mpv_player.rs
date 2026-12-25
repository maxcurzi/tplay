//! High level audio player control based on MPV
use crate::audio::player::AudioPlayerControls;
use crate::common::{errors::MyError, sync::Cancel};
use crate::pipeline::piped::PipedReader;
use libmpv::{Mpv, mpv_error, protocol::Protocol};
use std::io::{Seek, SeekFrom};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The AudioPlayer struct handles audio playback using the libmpv backend.
pub struct MpvAudioPlayer {
    /// The mpv instance responsible for managing the audio playback.
    mpv: Mpv,
    /// Current playback speed multiplier (1.0 = normal speed).
    current_speed: f64,
    /// Where playback starts: the position until mpv reports one (it
    /// reports none while it opens a stream, and 0 then would pull the
    /// picture back to the top).
    start_at: f64,
    /// What mpv reads, if it comes through a pipe and until mpv opens it.
    _piped: Supply,
}

type Waiting = Arc<Mutex<Option<PipedReader>>>;

/// What waits for mpv to open it. Dropped with it, if mpv never does.
struct Supply(Waiting);

impl Drop for Supply {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

impl MpvAudioPlayer {
    /// Creates a new AudioPlayer instance.
    ///
    /// # Arguments
    ///
    /// * input_path - The path to the audio file to be played.
    /// * piped - What to play instead, if it comes through a pipe.
    /// * start_at - Where to start (seconds), if not at the top.
    ///
    /// # Returns
    ///
    /// A new AudioPlayer instance.
    pub(crate) fn new(
        input_path: &str,
        piped: Option<PipedReader>,
        start_at: Option<f64>,
        _cancel: &Cancel, // (mpv opens it in the background)
    ) -> Result<Self, MyError> {
        let mpv =
            Mpv::new().map_err(|err| MyError::Audio(format!("Failed to start mpv: {err:?}")))?;

        mpv.set_property("vid", "no")
            .map_err(|err| MyError::Audio(format!("Failed to set no-video property: {:?}", err)))?;
        mpv.set_property("audio-display", "no").map_err(|err| {
            MyError::Audio(format!(
                "Failed to set no-audio-display property: {:?}",
                err
            ))
        })?;
        // Enable pitch-preserving time-stretching (scaletempo2 is MPV's default)
        mpv.set_property("audio-pitch-correction", "yes")
            .map_err(|err| {
                MyError::Audio(format!(
                    "Failed to set audio-pitch-correction property: {:?}",
                    err
                ))
            })?;

        // Without a sound device (a server, a container), play on in silence: the
        // picture follows mpv's clock.
        let _ = mpv.set_property("audio-fallback-to-null", "yes");
        mpv.set_property("keep-open", "yes")
            .map_err(|err| MyError::Audio(format!("Failed to set keep-open: {:?}", err)))?;
        // mpv only plays the sound, but on a network stream it would read
        // (and download) up to an hour ahead, video included, and take the
        // bandwidth the picture needs. A short buffer is plenty for sound.
        let _ = mpv.set_property("cache-secs", 20);
        let _ = mpv.set_property("demuxer-max-bytes", "64MiB");
        if let Some(at) = start_at {
            let _ = mpv.set_property("start", format!("{at:.3}"));
        }
        let is_piped = piped.is_some();
        let piped = Supply(Arc::new(Mutex::new(piped)));
        let input_path = if is_piped {
            supply(&mpv, &piped.0)?;
            PIPED_URL
        } else {
            input_path
        };
        mpv.command("loadfile", &[input_path])
            .map_err(|err| MyError::Audio(format!("Failed to load audio file: {:?}", err)))?;
        mpv.set_property("pause", true)
            .map_err(|err| MyError::Audio(format!("Failed to set pause property: {:?}", err)))?;

        Ok(Self {
            mpv,
            current_speed: 1.0,
            start_at: start_at.unwrap_or(0.0),
            _piped: piped,
        })
    }
}

const PIPED: &str = "tplay-pipe";
const PIPED_URL: &str = "tplay-pipe://";

/// Has mpv read from `piped` when it opens `PIPED_URL`. (mpv could read the
/// temporary file, but takes a pause of two seconds in what arrives for its end.)
fn supply(mpv: &Mpv, piped: &Waiting) -> Result<(), MyError> {
    type Reader = Option<PipedReader>;
    const FAILED: i64 = mpv_error::Generic as i64;
    const UNSUPPORTED: i64 = mpv_error::Unsupported as i64;
    fn number(n: u64) -> i64 {
        i64::try_from(n).unwrap_or(FAILED)
    }
    // SAFETY: none of the functions calls mpv.
    let protocol = unsafe {
        Protocol::<Reader, Waiting>::new(
            mpv,
            PIPED.to_string(),
            Arc::clone(piped),
            |piped, _| piped.lock().ok().and_then(|mut piped| piped.take()),
            drop,
            |reader, buf| {
                // SAFETY: the same bytes, as unsigned ones.
                let buf = &mut *(std::ptr::from_mut(buf) as *mut [u8]);
                let read = reader.as_mut().and_then(|r| r.read_waiting(buf).ok());
                read.map_or(-1, |n| number(n as u64))
            },
            Some(|reader, to| {
                let to = SeekFrom::Start(to.max(0) as u64);
                let at = reader.as_mut().and_then(|r| r.seek(to).ok());
                at.map_or(UNSUPPORTED, number)
            }),
            Some(|reader| {
                let size = reader.as_ref().and_then(|r| r.size());
                size.map_or(UNSUPPORTED, number)
            }),
        )
    };
    protocol
        .register()
        .map_err(|err| MyError::Audio(format!("Failed to hand mpv the pipe: {err:?}")))?;
    // mpv keeps a pointer to it for as long as it exists.
    std::mem::forget(protocol);
    Ok(())
}

impl AudioPlayerControls for MpvAudioPlayer {
    /// Pauses the audio playback.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn pause(&mut self) -> Result<(), MyError> {
        self.mpv
            .set_property("pause", true)
            .map_err(|err| MyError::Audio(format!("{:?}", err)))
    }

    /// Resumes the audio playback.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn resume(&mut self) -> Result<(), MyError> {
        self.mpv
            .set_property("pause", false)
            .map_err(|err| MyError::Audio(format!("{:?}", err)))
    }

    /// Mutes the audio playback.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn mute(&mut self) -> Result<(), MyError> {
        self.mpv
            .set_property("mute", true)
            .map_err(|err| MyError::Audio(format!("{:?}", err)))
    }

    /// Unmutes the audio playback.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn unmute(&mut self) -> Result<(), MyError> {
        self.mpv
            .set_property("mute", false)
            .map_err(|err| MyError::Audio(format!("{:?}", err)))
    }

    /// Toggles the mute state of the audio.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn toggle_mute(&mut self) -> Result<(), MyError> {
        let muted = self
            .mpv
            .get_property("mute")
            .map_err(|err| MyError::Audio(format!("{:?}", err)))?;

        if muted { self.unmute() } else { self.mute() }
    }

    /// Increases the volume of the audio
    fn volume_up(&mut self) -> Result<(), MyError> {
        let current: f64 = self.mpv.get_property("volume").unwrap_or(100.0);
        let new_vol = (current + 5.0).clamp(0.0, 150.0);
        self.mpv
            .set_property("volume", new_vol)
            .map_err(|err| MyError::Audio(format!("Volume up failed: {:?}", err)))
    }

    fn set_volume(&mut self, percent: f64) -> Result<(), MyError> {
        self.mpv
            .set_property("volume", percent.clamp(0.0, 150.0))
            .map_err(|err| MyError::Audio(format!("Set volume failed: {:?}", err)))
    }

    /// Decreases the volume of the audio
    fn volume_down(&mut self) -> Result<(), MyError> {
        let current: f64 = self.mpv.get_property("volume").unwrap_or(100.0);
        let new_vol = (current - 5.0).clamp(0.0, 150.0);
        self.mpv
            .set_property("volume", new_vol)
            .map_err(|err| MyError::Audio(format!("Volume down failed: {:?}", err)))
    }

    /// Stops the audio playback.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn stop(&mut self) -> Result<(), MyError> {
        self.mpv
            // `stop` takes no argument but the optional flag `keep-playlist`;
            // `false` made it fail with "invalid parameter" on every quit.
            .command("stop", &[])
            .map_err(|err| MyError::Audio(format!("{:?}", err)))
    }

    fn rewind(&mut self) -> Result<(), MyError> {
        self.mpv
            .set_property("time-pos", 0.0)
            .map_err(|e| MyError::Audio(format!("Rewind failed: {:?}", e)))
    }

    /// Seeks forward or backward by the specified number of seconds.
    ///
    /// # Arguments
    ///
    /// * `seconds` - The number of seconds to seek. Positive seeks forward, negative seeks backward.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn seek(&mut self, seconds: f64) -> Result<(), MyError> {
        let seek_arg = format!("{}", seconds);
        self.mpv
            // Exact: mpv otherwise lands on a nearby keyframe, away from
            // where the picture goes.
            .command("seek", &[&seek_arg, "relative+exact"])
            .map_err(|err| MyError::Audio(format!("Seek failed: {:?}", err)))
    }

    fn seek_absolute(&mut self, seconds: f64) -> Result<(), MyError> {
        let seek_arg = format!("{}", seconds);
        self.mpv
            .command("seek", &[&seek_arg, "absolute+exact"])
            .map_err(|err| MyError::Audio(format!("Seek absolute failed: {:?}", err)))
    }

    fn seek_percent(&mut self, pct: f64) -> Result<(), MyError> {
        let percent = (pct * 100.0).clamp(0.0, 100.0);
        let seek_arg = format!("{}", percent);
        self.mpv
            .command("seek", &[&seek_arg, "absolute-percent+exact"])
            .map_err(|err| MyError::Audio(format!("Seek percent failed: {:?}", err)))
    }

    /// Cycles through available subtitle tracks.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn cycle_subtitle(&mut self) -> Result<(), MyError> {
        self.mpv
            .command("cycle", &["sub"])
            .map_err(|err| MyError::Audio(format!("Cycle subtitle failed: {:?}", err)))
    }

    /// Toggles subtitle visibility on/off.
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn toggle_subtitle(&mut self) -> Result<(), MyError> {
        let visible: bool = self.mpv.get_property("sub-visibility").unwrap_or(true);
        self.mpv
            .set_property("sub-visibility", !visible)
            .map_err(|err| MyError::Audio(format!("Toggle subtitle failed: {:?}", err)))
    }

    /// Sets the playback speed multiplier (pitch-preserving via scaletempo2).
    ///
    /// # Arguments
    ///
    /// * `speed` - The speed multiplier (1.0 = normal, 0.5 = half, 2.0 = double).
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or an `MyError::Audio` error.
    fn set_speed(&mut self, speed: f64) -> Result<(), MyError> {
        let clamped_speed = speed.clamp(0.5, 2.0);
        self.mpv
            .set_property("speed", clamped_speed)
            .map_err(|err| MyError::Audio(format!("Set speed failed: {:?}", err)))?;
        self.current_speed = clamped_speed;
        Ok(())
    }

    /// Gets the current playback speed multiplier.
    ///
    /// # Returns
    ///
    /// The current speed multiplier.
    fn get_speed(&self) -> f64 {
        self.current_speed
    }

    fn get_subtitle_text(&self) -> Option<String> {
        self.mpv.get_property::<String>("sub-text").ok()
    }

    fn get_position(&self) -> Duration {
        let pos: f64 = self.mpv.get_property("time-pos").unwrap_or(self.start_at);
        Duration::from_secs_f64(pos.max(0.0))
    }

    /// mpv opens the file after `loadfile` has returned, and goes idle if it
    /// can't. (At the end of a file it doesn't: `keep-open`.)
    fn has_nothing_to_play(&self) -> bool {
        self.mpv.get_property("idle-active").unwrap_or(false)
    }
}
