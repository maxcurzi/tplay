//! High-level audio player wrapper, [`AudioSource`], and the
//! [`AudioPlayerControls`] trait.
#[cfg(feature = "ffmpeg")]
use crate::audio::ffmpeg_player::FfmpegAudioPlayer;
use crate::pipeline::piped::PipedReader;
#[cfg(feature = "ffmpeg")]
use crate::subtitle::SubtitleStore;
use crate::{MyError, common::sync::Cancel};
use std::sync::Arc;
#[cfg(feature = "ffmpeg")]
use std::sync::Mutex;
use std::time::Duration;
#[cfg(feature = "ffmpeg")]
use tplay_media::audio::AudioTap;
use tplay_media::audio::{PureAudioPlayer, PureAudioSource};
use tplay_media::io::StopFn;

/// Where [`AudioPlayer`] reads audio from.
pub(crate) enum AudioSource {
    /// Reuse an already-opened pure-Rust `tplay-media` demuxer (single-open music).
    PureOpened(PureAudioSource),
    /// Open a local file or URL (separate audio stream, or video file with audio).
    Path(String),
    /// Read from a pipe while data is still arriving.
    Piped(PipedReader),
    /// Reuse an already-opened FFmpeg demuxer (opt-in `--features ffmpeg`).
    #[cfg(feature = "ffmpeg")]
    FfmpegOpened {
        input: ffmpeg_next::format::context::Input,
        tap: Option<Arc<Mutex<AudioTap>>>,
        subtitles: Option<(
            Arc<SubtitleStore>,
            Vec<crate::pipeline::ffmpeg_video::SubtitleDecoderTrack>,
        )>,
    },
}

enum AudioBackend {
    Pure(PureAudioPlayer),
    #[cfg(feature = "ffmpeg")]
    Ffmpeg(FfmpegAudioPlayer),
}

pub struct AudioPlayer {
    pub player: AudioPlayerInner,
}

struct EndOnDrop(Cancel);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.0.playback_ended();
    }
}

pub struct AudioPlayerInner {
    // Dropped before `backend` so blocked `Opened` streaming readers wake before worker join.
    _end: EndOnDrop,
    backend: AudioBackend,
}

fn cancel_to_stop(cancel: &Cancel) -> StopFn {
    let cancel = cancel.clone();
    Arc::new(move || cancel.is_cancelled())
}

impl AudioPlayer {
    /// Opens `source` to play from `start_at` seconds (or the top). Gives up
    /// when `cancel` is set.
    pub(crate) fn new(
        source: AudioSource,
        start_at: Option<f64>,
        cancel: &Cancel,
    ) -> Result<Self, MyError> {
        let stop = cancel_to_stop(cancel);
        let backend = match source {
            #[cfg(feature = "ffmpeg")]
            s @ AudioSource::FfmpegOpened { .. } => {
                AudioBackend::Ffmpeg(FfmpegAudioPlayer::new(s, start_at, cancel)?)
            }
            AudioSource::PureOpened(src) => {
                AudioBackend::Pure(PureAudioPlayer::new(src, start_at, stop)?)
            }
            #[cfg(not(feature = "ffmpeg"))]
            AudioSource::Path(path) => AudioBackend::Pure(PureAudioPlayer::new(
                PureAudioSource::Path(path),
                start_at,
                stop,
            )?),
            #[cfg(not(feature = "ffmpeg"))]
            AudioSource::Piped(reader) => AudioBackend::Pure(PureAudioPlayer::new(
                PureAudioSource::Pipe(Box::new(reader)),
                start_at,
                stop,
            )?),
            #[cfg(feature = "ffmpeg")]
            AudioSource::Path(path) => {
                match PureAudioPlayer::new(PureAudioSource::Path(path.clone()), start_at, stop) {
                    Ok(pure) => AudioBackend::Pure(pure),
                    Err(_) if cancel.is_cancelled() => {
                        return Err(MyError::Audio("stopped".to_string()));
                    }
                    Err(_) => AudioBackend::Ffmpeg(FfmpegAudioPlayer::new(
                        AudioSource::Path(path),
                        start_at,
                        cancel,
                    )?),
                }
            }
            #[cfg(feature = "ffmpeg")]
            AudioSource::Piped(reader) => AudioBackend::Ffmpeg(FfmpegAudioPlayer::new(
                AudioSource::Piped(reader),
                start_at,
                cancel,
            )?),
        };
        Ok(Self {
            player: AudioPlayerInner {
                _end: EndOnDrop(cancel.clone()),
                backend,
            },
        })
    }
}

macro_rules! delegate_audio {
    ($self:expr, $method:ident $(, $arg:expr)*) => {
        match &mut $self.backend {
            AudioBackend::Pure(p) => p.$method($($arg),*).map_err(MyError::from),
            #[cfg(feature = "ffmpeg")]
            AudioBackend::Ffmpeg(p) => p.$method($($arg),*),
        }
    };
}

macro_rules! delegate_audio_raw {
    ($self:expr, $method:ident $(, $arg:expr)*) => {
        match &mut $self.backend {
            AudioBackend::Pure(p) => p.$method($($arg),*),
            #[cfg(feature = "ffmpeg")]
            AudioBackend::Ffmpeg(p) => p.$method($($arg),*),
        }
    };
}

macro_rules! delegate_audio_ref {
    ($self:expr, $method:ident $(, $arg:expr)*) => {
        match &$self.backend {
            AudioBackend::Pure(p) => p.$method($($arg),*),
            #[cfg(feature = "ffmpeg")]
            AudioBackend::Ffmpeg(p) => p.$method($($arg),*),
        }
    };
}

impl AudioPlayerControls for AudioPlayerInner {
    fn pause(&mut self) -> Result<(), MyError> {
        delegate_audio!(self, pause)
    }
    fn resume(&mut self) -> Result<(), MyError> {
        delegate_audio!(self, resume)
    }
    fn stop(&mut self) -> Result<(), MyError> {
        self._end.0.playback_ended();
        delegate_audio!(self, stop)
    }
    fn volume_up(&mut self) -> Result<(), MyError> {
        delegate_audio!(self, volume_up)
    }
    fn volume_down(&mut self) -> Result<(), MyError> {
        delegate_audio!(self, volume_down)
    }
    fn set_volume(&mut self, percent: f64) -> Result<(), MyError> {
        delegate_audio!(self, set_volume, percent)
    }
    fn rewind(&mut self) -> Result<(), MyError> {
        delegate_audio!(self, rewind)
    }
    fn toggle_mute(&mut self) -> Result<(), MyError> {
        delegate_audio!(self, toggle_mute)
    }
    fn seek(&mut self, seconds: f64) -> Result<(), MyError> {
        delegate_audio!(self, seek, seconds)
    }
    fn seek_absolute(&mut self, seconds: f64) -> Result<(), MyError> {
        delegate_audio!(self, seek_absolute, seconds)
    }
    fn seek_percent(&mut self, pct: f64) -> Result<(), MyError> {
        delegate_audio!(self, seek_percent, pct)
    }
    fn get_position(&self) -> Duration {
        delegate_audio_ref!(self, get_position)
    }
    fn get_active_speed(&self) -> f64 {
        delegate_audio_ref!(self, get_active_speed)
    }
    fn take_error(&mut self) -> Option<String> {
        delegate_audio_raw!(self, take_error)
    }
    fn set_speed(&mut self, speed: f64) -> Result<(), MyError> {
        delegate_audio!(self, set_speed, speed)
    }
    fn get_speed(&self) -> f64 {
        delegate_audio_ref!(self, get_speed)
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
