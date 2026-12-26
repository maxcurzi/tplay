//! This module defines the custom error type `MyError` used throughout the application,
//! as well as various error message constants.
use std::io;
use thiserror::Error;
use tplay_media::Unsupported;

/// How to get a tplay that uses FFmpeg.
pub const FFMPEG_HELP: &str = "https://github.com/maxcurzi/tplay/blob/main/docs/ffmpeg.md";

/// Custom error type used throughout the application.
///
/// This enum provides variants for different categories of errors:
/// * `Application`: General application errors with a string description.
/// * `Terminal`: Terminal-related errors with a string description.
/// * `Pipeline`: Image pipeline-related errors with a string description.
/// * `Audio`: Audio-related errors with a string description.
#[derive(Error, Debug, Clone)]
#[non_exhaustive]
pub enum MyError {
    /// Opening or running the media (a file, a link, FFmpeg).
    #[error("Application error: {0}")]
    Application(String),

    /// Turning frames into characters or pixels.
    #[error("Image pipeline error: {0}")]
    Pipeline(String),

    /// Writing to the terminal.
    #[error("Terminal error: {0}")]
    Terminal(String),

    /// It may well be fine, but only tplay with FFmpeg can play it: the feature `ffmpeg`
    /// of this crate. (Only without that feature.)
    #[error("{0} FFmpeg: see {FFMPEG_HELP}")]
    NeedsFfmpeg(String),

    /// Playing the sound.
    #[error("Audio error: {0}")]
    Audio(String),
}

impl From<MyError> for io::Error {
    fn from(error: MyError) -> Self {
        io::Error::new(io::ErrorKind::Other, error.to_string())
    }
}

impl From<io::Error> for MyError {
    fn from(error: io::Error) -> Self {
        MyError::Application(format!("{error}"))
    }
}

impl From<tplay_media::MediaError> for MyError {
    fn from(error: tplay_media::MediaError) -> Self {
        match error {
            tplay_media::MediaError::Audio(msg) => MyError::Audio(msg),
            tplay_media::MediaError::Unsupported(what) => MyError::NeedsFfmpeg(match what {
                Unsupported::Format(Some(name)) => format!("{name} files need tplay with"),
                Unsupported::VideoCodec(name) => format!("{name} video needs tplay with"),
                Unsupported::AudioCodec(name) => format!("{name} sound needs tplay with"),
                _ => "This isn't a kind of file that tplay knows. If it plays elsewhere, try tplay with"
                    .to_string(),
            }),
            other => MyError::Application(other.to_string()),
        }
    }
}

#[cfg(feature = "ffmpeg")]
impl From<ffmpeg_next::Error> for MyError {
    fn from(error: ffmpeg_next::Error) -> Self {
        MyError::Application(format!("{error}"))
    }
}

/// Error message for issues related to decoding an image.
pub const ERROR_DECODING_IMAGE: &str = "Error decoding image";
/// Error message for issues related to opening a video.
pub const ERROR_OPENING_VIDEO: &str = "Error opening video";
/// Error message for issues related to downloading a resource.
pub const ERROR_DOWNLOADING_RESOURCE: &str = "Error downloading resource";
/// Error message for issues related to opening a resource.
pub const ERROR_OPENING_RESOURCE: &str = "Error opening resource";
/// Error message for issues related to reading a GIF header.
pub const ERROR_READING_GIF_HEADER: &str = "Cannot read GIF header";
/// Error message for issue related to channel communication.
pub const ERROR_CHANNEL: &str = "Error during channel communication";
/// Error message for issues related to data processing.
pub const ERROR_DATA: &str = "Data error";
/// Error message for issues related to resizing an image.
pub const ERROR_RESIZE: &str = "Image resizing error";
