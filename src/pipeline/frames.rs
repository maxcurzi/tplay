//! Provides functionality to open and iterate over various media types.
//!
//! This module contains the `FrameIterator` enum and its associated functions for handling
//! different media types such as images, videos, and animated GIFs. It also includes helper
//! functions to open and process media files, as well as downloading and opening YouTube videos.
#[cfg(feature = "ffmpeg")]
use crate::pipeline::ffmpeg_video;
use crate::{
    audio::player::AudioSource,
    common::{errors::*, sync::Cancel},
    downloader::youtube,
    pipeline::{
        music::{self, Music},
        piped::Piped,
        video_decoder::{
            self, OpenError, VideoDecoder, make_subtitle_store_and_sink, open_pure_decoder,
        },
    },
    subtitle::SubtitleStore,
};
#[cfg(feature = "ffmpeg")]
use ffmpeg_next::{format::context::Input, format::stream::Disposition, media::Type};
use gif;
use image::{AnimationDecoder, DynamicImage, ImageReader, codecs::webp::WebPDecoder};
use std::{
    fs::File,
    io::{BufReader, Read, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tempfile::{TempDir, TempPath, tempdir};
#[cfg(not(feature = "ffmpeg"))]
use tplay_media::Unsupported;
use tplay_media::{
    AudioTap, MediaError, MediaInput, OpenedAudio, ProbedMedia, StopFn, is_http_url, probe_audio,
    probe_video,
};
use url::Url;

/// An iterator over the frames of a media file.
///
/// This enum represents an iterator for different types of media files, such as
/// static images, videos, and animated GIFs/WEBPs.
///
/// # Variants
///
/// * `Image` - Represents a single-frame static image. Contains an
///   `Option<DynamicImage>`.
/// * `Video` - Represents a video file. Contains a `VideoDecoder` object.
/// * `Music` - Something to look at while music plays.
/// * `AnimatedGif` - Represents an animated GIF file. Contains a vector of
///   `DynamicImage` frames and the index of the current frame.
pub enum FrameIterator {
    Image(Option<DynamicImage>),
    Video(VideoDecoder),
    Music(Box<Music>),
    AnimatedImage {
        frames: Vec<DynamicImage>,
        current_frame: usize,
    },
}

/// A named struct for storing the data returned by `open_media`.
#[derive(Default)]
pub struct MediaData {
    pub frame_iter: FrameIterator,
    pub fps: Option<f64>,
    pub audio: Option<AudioSource>,
    pub subtitles: Option<Arc<SubtitleStore>>,
    pub piped: Option<Piped>,
    pub downloaded: Option<TempDir>,
    pub downloaded_file: Option<TempPath>,
    /// Something that the viewer should know.
    pub notice: Option<String>,
}

impl Default for FrameIterator {
    fn default() -> Self {
        FrameIterator::Image(None)
    }
}

/// Implements the `Iterator` trait for `FrameIterator`.
///
/// This implementation allows `FrameIterator` to iterate over the frames of the media file it
/// represents, returning a `DynamicImage` for each frame. The behavior of the `next()` method
/// depends on the variant of the `FrameIterator`:
///
/// * `Image` - Returns the single `DynamicImage` and sets the `Option` to `None`.
/// * `Video` - Captures and returns the next video frame as a grayscale `DynamicImage`.
/// * `AnimatedGif` - Returns the next frame in the animation sequence as a `DynamicImage`.
impl Iterator for FrameIterator {
    type Item = DynamicImage;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            FrameIterator::Image(img) => img.take(),
            FrameIterator::Video(video) => video.next_frame(),
            FrameIterator::Music(music) => music.next_picture(),
            FrameIterator::AnimatedImage {
                frames,
                current_frame,
            } => {
                if *current_frame == frames.len() {
                    None
                } else {
                    let frame = frames.get(*current_frame).cloned();
                    *current_frame += 1;
                    frame
                }
            }
        }
    }
}

impl FrameIterator {
    /// Skips the specified number of frames.
    ///
    /// # Arguments
    ///
    /// * `n` - The number of frames to skip.
    ///
    /// # Returns
    ///
    /// A relevant FrameIterator.
    pub fn skip_frames(&mut self, n: usize) {
        match self {
            FrameIterator::Image(_) => {
                // For a single image, skipping is a no-op, since there's only one frame
            }
            FrameIterator::Video(video) => {
                video.skip_frames(n);
            }
            FrameIterator::Music(music) => music.skip(n),
            FrameIterator::AnimatedImage {
                current_frame,
                frames,
            } => {
                *current_frame = (*current_frame + n) % frames.len();
            }
        }
    }

    /// Starts over. Returns false if it can't, as with a stream that can't be
    /// rewound.
    pub fn reset(&mut self) -> bool {
        match self {
            // For a single image, reset is a no-op, since there's only one frame
            FrameIterator::Image(_) => true,
            FrameIterator::Video(video) => video.reset(),
            FrameIterator::Music(music) => music.seek_to(0.0),
            FrameIterator::AnimatedImage { current_frame, .. } => {
                *current_frame = 0;
                true
            }
        }
    }

    /// Why there are no more pictures, if it isn't the end.
    pub fn take_error(&mut self) -> Option<MyError> {
        match self {
            FrameIterator::Video(video) => video.take_error(),
            _ => None,
        }
    }

    /// Whether the sound is over before the next picture is due: a clock that
    /// follows the sound never gets there.
    pub fn ends_before_next(&self) -> bool {
        matches!(self, FrameIterator::Music(music) if music.ends_before_next())
    }

    /// Checks if the media has reached the end (no more frames available).
    ///
    /// # Returns
    ///
    /// `true` if the media has ended, `false` otherwise.
    pub fn is_at_end(&self) -> bool {
        match self {
            FrameIterator::Image(img) => img.is_none(),
            FrameIterator::Video(video) => video.is_at_end(),
            FrameIterator::Music(music) => music.is_at_end(),
            FrameIterator::AnimatedImage {
                frames,
                current_frame,
            } => *current_frame >= frames.len(),
        }
    }

    /// Seeks forward or backward by the specified number of seconds.
    ///
    /// # Arguments
    ///
    /// * `seconds` - The number of seconds to seek. Positive values seek forward,
    ///   negative values seek backward.
    /// * `fps` - The frame rate of the media, used to calculate frame positions for animated images.
    ///
    /// # Returns
    ///
    /// `true` if the seek was successful or partially successful, `false` otherwise.
    pub fn seek_seconds(&mut self, seconds: f64, fps: f64) -> bool {
        match self {
            FrameIterator::Image(_) => false,
            FrameIterator::Video(video) => video.seek_seconds(seconds),
            FrameIterator::Music(music) => music.seek_to(music.position_secs() + seconds),
            FrameIterator::AnimatedImage {
                current_frame,
                frames,
            } => {
                if frames.is_empty() {
                    return false;
                }
                let frames_to_seek = (seconds * fps).round() as i64;
                let new_frame = (*current_frame as i64 + frames_to_seek)
                    .rem_euclid(frames.len() as i64) as usize;
                *current_frame = new_frame;
                true
            }
        }
    }

    /// Returns the frame rate reported by the source, if it knows one.
    pub fn source_fps(&self) -> Option<f64> {
        match self {
            FrameIterator::Video(video) => {
                let fps = video.fps();
                (fps > 0.0).then_some(fps)
            }
            FrameIterator::Music(music) => Some(music.fps()),
            _ => None,
        }
    }

    /// Asks a video to decode straight to this size (images are resized later).
    pub fn set_output_size(&mut self, width: u32, height: u32, smooth: bool) {
        match self {
            FrameIterator::Video(video) => video.set_output_size(width, height, smooth),
            FrameIterator::Music(music) => music.set_output_size(width, height),
            _ => {}
        }
    }

    /// The video frame returned last, converted again at the current output
    /// size. `None` for images, which keep their full size anyway.
    pub fn reconvert_last(&mut self) -> Option<DynamicImage> {
        match self {
            FrameIterator::Video(video) => video.reconvert_last(),
            FrameIterator::Music(music) => Some(music.picture()),
            _ => None,
        }
    }

    /// Returns whether the source is a network stream.
    pub fn is_streaming(&self) -> bool {
        match self {
            FrameIterator::Video(video) => video.is_streaming(),
            FrameIterator::Music(music) => music.is_streaming(),
            _ => false,
        }
    }

    /// Returns the source media dimensions (width, height), if available.
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        match self {
            FrameIterator::Image(Some(img)) => Some((img.width(), img.height())),
            FrameIterator::Image(None) => None,
            FrameIterator::Video(video) => Some(video.dimensions()),
            FrameIterator::Music(music) => music.dimensions(),
            FrameIterator::AnimatedImage { frames, .. } => {
                frames.first().map(|f| (f.width(), f.height()))
            }
        }
    }

    /// Seeks to an absolute position in seconds.
    pub fn seek_to_seconds(&mut self, seconds: f64, fps: f64) -> bool {
        match self {
            FrameIterator::Image(_) => false,
            FrameIterator::Video(video) => video.seek_to_seconds_abs(seconds),
            FrameIterator::Music(music) => music.seek_to(seconds),
            FrameIterator::AnimatedImage {
                current_frame,
                frames,
            } => {
                if frames.is_empty() {
                    return false;
                }
                let target_frame = (seconds * fps).round() as usize;
                *current_frame = target_frame.min(frames.len().saturating_sub(1));
                true
            }
        }
    }

    /// Returns the total duration in seconds, or None if unknown.
    pub fn duration_secs(&self) -> Option<f64> {
        match self {
            FrameIterator::Image(_) => None,
            FrameIterator::Video(video) => video.duration_secs(),
            FrameIterator::Music(music) => music.duration_secs(),
            FrameIterator::AnimatedImage { .. } => {
                // Duration depends on fps, which we don't store here
                None
            }
        }
    }

    /// The position in seconds: for a video, from its frames' own timestamps.
    pub fn position_secs(&self, fps: f64) -> f64 {
        match self {
            FrameIterator::Video(video) => video.position_secs(),
            FrameIterator::Music(music) => music.position_secs(),
            _ => self.get_position_frames() as f64 / fps.max(1.0),
        }
    }

    /// Returns the current frame index (0-based) that will be read next.
    pub fn get_position_frames(&self) -> i64 {
        match self {
            FrameIterator::Image(_) => 0,
            FrameIterator::Video(video) => video.get_position_frames(),
            FrameIterator::Music(music) => (music.position_secs() * music.fps()).round() as i64,
            FrameIterator::AnimatedImage { current_frame, .. } => *current_frame as i64,
        }
    }
}

/// Opens the specified media file and returns a `FrameIterator` for iterating over its frames.
///
/// This function takes a path or downloadable URL to a media file and identifies its type based on the file extension,
/// or else on its first bytes. It supports images (PNG, BMP, ICO, TIF, TIFF, JPG, JPEG), animated GIFs/WEBPs, and
/// the videos and music that FFmpeg can read. If the URL pointing to a YouTube video, the content will be handled in a custom manner.
///
/// # Arguments
///
/// * `path` - A reference to a path or a URL of the media file.
/// * `cancel` - Gives up opening it when set.
///
/// # Returns
///
/// A `Result` containing a `FrameData` struct if the media file is successfully opened, or a
/// `MyError` if an error occurs.
pub fn open_media(
    path: String,
    browser: Option<String>,
    cancel: &Cancel,
) -> Result<MediaData, MyError> {
    // Check for streaming protocol URLs (RTSP, RTMP, SRT, UDP, etc.)
    // These require FFmpeg (`--features ffmpeg`).
    if video_decoder::is_stream_url(&path) && !is_http_url(&path) {
        return open_ffmpeg_only(&path, cancel);
    }

    // Check if the path is a URL
    if let Ok(url) = Url::parse(path.as_str()) {
        // (Not `domain`: that is `None` for an IP address.)
        if let Some(domain) = url.host_str() {
            // handle YouTube domains specially
            if domain.ends_with("youtube.com") || domain.ends_with("youtu.be") {
                // Try streaming first (avoids downloading the entire video)
                let get_urls =
                    || youtube::get_streaming_url(path.as_str(), browser.as_deref(), cancel).ok();
                if let Some((decoder, audio)) =
                    open_youtube_stream(get_urls, YOUTUBE_GIVE_UP_AFTER, cancel)
                {
                    let subtitles = decoder.subtitles();
                    let frame_iter = FrameIterator::Video(decoder);
                    let fps = frame_iter.source_fps();
                    return Ok(MediaData {
                        frame_iter,
                        fps,
                        audio: Some(audio),
                        subtitles,
                        ..Default::default()
                    });
                }
                // Fall back to full download
                let video = youtube::download_video(path.as_str(), browser.as_deref(), cancel)?;
                let mut media = open_playable(path_str(&video)?, cancel)?;
                media.downloaded_file = Some(video);
                return Ok(media);
            } else {
                let url_str = url.as_str().to_string();
                let name = url
                    .path_segments()
                    .and_then(|s| s.last())
                    .unwrap_or("unknown_media");
                let ext = Path::new(name)
                    .extension()
                    .and_then(std::ffi::OsStr::to_str);

                // For video-like URLs, try streaming directly via ffmpeg
                let is_image = matches!(
                    ext,
                    Some("png")
                        | Some("jpg")
                        | Some("jpeg")
                        | Some("bmp")
                        | Some("gif")
                        | Some("webp")
                        | Some("tif")
                        | Some("tiff")
                        | Some("ico")
                );
                // Streaming manifests (m3u8, mpd) require FFmpeg (`--features ffmpeg`).
                let is_streaming_manifest = matches!(ext, Some("m3u8") | Some("mpd"));

                if is_streaming_manifest {
                    return open_ffmpeg_only(&url_str, cancel);
                }

                if !is_image {
                    match open_playable(&url_str, cancel) {
                        Ok(media) => return Ok(media),
                        // (Nor after a stop: that interrupts it, and nobody wants it.)
                        Err(e) if cancel.is_cancelled() => return Err(e),
                        Err(_) => {} // fall through to download for regular files
                    }
                }

                // Fall back to downloading the file
                let tmp = tempdir()?;
                let p = tmp.path().join(name);
                download_url_to_file(p.as_path(), url, cancel)?;
                let mut media = open_media_from_path(p.as_path(), cancel)?;
                media.downloaded = Some(tmp);
                Ok(media)
            }
        } else {
            open_media_from_path(Path::new(path.as_str()), cancel)
        }
    } else {
        open_media_from_path(Path::new(path.as_str()), cancel)
    }
}

/// Plays what comes through a pipe.
pub fn open_piped(
    source: impl Read + Send + 'static,
    cancel: &Cancel,
) -> Result<MediaData, MyError> {
    let piped = Piped::new(source)?;
    let start = piped.start(32, cancel)?;
    if start.is_empty() {
        let nothing = "nothing came through the pipe".to_string();
        return Err(MyError::Application(nothing));
    }
    let kind = Kind::of_content(&start);
    if kind != Kind::Other {
        piped.wait_until_complete(cancel);
        return kind.open(piped.path(), cancel);
    }
    let opened = open_pure(&Origin::Piped(&piped), cancel).map_err(|e| e.into_error("the pipe"));
    let mut media = match opened {
        Ok(data) => data,
        Err(err) => {
            #[cfg(feature = "ffmpeg")]
            {
                let _ = err;
                let mut ff =
                    ffmpeg_playable(ffmpeg_video::open_piped_input(&piped, cancel)?, false)?;
                if ff.has_sound && ff.data.audio.is_none() {
                    ff.data.audio = Some(AudioSource::Piped(piped.reader(cancel)?));
                }
                ff.data
            }
            #[cfg(not(feature = "ffmpeg"))]
            {
                return Err(err);
            }
        }
    };
    media.piped = Some(piped);
    Ok(media)
}

/// How a file has to be opened.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Image,
    Gif,
    Webp,
    /// Whatever FFmpeg makes of it: a video, music.
    Other,
}

impl Kind {
    /// By the file's name, or else by its first bytes.
    fn of_file(path: &Path) -> Self {
        let extension = path.extension().and_then(std::ffi::OsStr::to_str);
        match extension.map(str::to_ascii_lowercase).as_deref() {
            Some("png" | "bmp" | "ico" | "tif" | "tiff" | "jpg" | "jpeg") => Kind::Image,
            Some("gif") => Kind::Gif,
            Some("webp") => Kind::Webp,
            Some("mp4" | "avi" | "webm" | "mkv" | "mov" | "flv" | "ogg") => Kind::Other,
            _ => {
                // (Not a webcam, for example.)
                if !path.is_file() {
                    return Kind::Other;
                }
                let mut start = Vec::new();
                let read = File::open(path).map(|file| file.take(32).read_to_end(&mut start));
                read.map_or(Kind::Other, |_| Kind::of_content(&start))
            }
        }
    }

    fn of_content(start: &[u8]) -> Self {
        match image::guess_format(start) {
            Ok(image::ImageFormat::Gif) => Kind::Gif,
            Ok(image::ImageFormat::WebP) => Kind::Webp,
            Ok(format) if format.reading_enabled() => Kind::Image,
            _ => Kind::Other,
        }
    }

    fn open(self, path: &Path, cancel: &Cancel) -> Result<MediaData, MyError> {
        let (frame_iter, fps) = match self {
            Kind::Image => (open_image(path)?, None),
            Kind::Gif => open_gif(path).map(|(frames, fps)| (frames, Some(fps)))?,
            Kind::Webp => open_webp(path)?,
            Kind::Other => return open_playable(path_str(path)?, cancel),
        };
        Ok(MediaData {
            frame_iter,
            fps,
            ..Default::default()
        })
    }
}

/// Opens a media file from a local path: an image, an animation, a video or music.
fn open_media_from_path(path: &Path, cancel: &Cancel) -> Result<MediaData, MyError> {
    // A named pipe, or `<(command)` in a shell: it can be read only once.
    #[cfg(unix)]
    if std::fs::metadata(path)
        .is_ok_and(|m| std::os::unix::fs::FileTypeExt::is_fifo(&m.file_type()))
    {
        return open_piped(File::open(path)?, cancel);
    }
    Kind::of_file(path).open(path, cancel)
}

fn path_str(path: &Path) -> Result<&str, MyError> {
    path.to_str()
        .ok_or_else(|| MyError::Application(ERROR_OPENING_VIDEO.to_string()))
}

/// What kind of stream it is, by its address.
#[cfg(not(feature = "ffmpeg"))]
fn stream_name(url: &str) -> String {
    match url.split_once("://") {
        Some(("http" | "https", rest)) if rest.contains(".mpd") => "A DASH stream".to_string(),
        Some(("http" | "https", _)) | None => "An HLS stream".to_string(),
        Some((protocol, _)) => format!("A stream by {}", protocol.to_uppercase()),
    }
}

/// Opens a stream protocol or manifest that requires FFmpeg.
fn open_ffmpeg_only(path: &str, cancel: &Cancel) -> Result<MediaData, MyError> {
    #[cfg(feature = "ffmpeg")]
    {
        open_ffmpeg_playable(path, cancel)
    }
    #[cfg(not(feature = "ffmpeg"))]
    {
        let _ = cancel;
        Err(MyError::NeedsFfmpeg(format!(
            "{} needs tplay with",
            stream_name(path)
        )))
    }
}

/// Opens a video or music file/URL using pure-Rust first, falling back to
/// FFmpeg when compiled with `--features ffmpeg`.
fn open_playable(path: &str, cancel: &Cancel) -> Result<MediaData, MyError> {
    match open_pure_playable(path, cancel) {
        Ok(data) => Ok(data),
        Err(OpenError::Forbidden) => Err(OpenError::Forbidden.into_error(path)),
        Err(err) if cancel.is_cancelled() => Err(err.into_error(path)),
        Err(err) => {
            #[cfg(feature = "ffmpeg")]
            {
                let _ = err;
                open_ffmpeg_playable(path, cancel)
            }
            #[cfg(not(feature = "ffmpeg"))]
            {
                Err(err.into_error(path))
            }
        }
    }
}

fn cancel_stop(cancel: &Cancel) -> StopFn {
    let cancel = cancel.clone();
    Arc::new(move || cancel.is_cancelled())
}

fn open_pure_playable(path: &str, cancel: &Cancel) -> Result<MediaData, OpenError> {
    #[cfg(target_os = "linux")]
    if tplay_media::V4l2Capture::is_device_path(path) {
        let capture = tplay_media::V4l2Capture::open(path, &cancel_stop(cancel))
            .map_err(|e| OpenError::Other(MyError::from(e)))?;
        let frame_iter = FrameIterator::Video(VideoDecoder::from_v4l2(capture));
        let fps = frame_iter.source_fps();
        return Ok(MediaData {
            frame_iter,
            fps,
            ..Default::default()
        });
    }

    open_pure(&Origin::Path(path), cancel)
}

/// Where media come from.
enum Origin<'a> {
    /// A file path or a URL.
    Path(&'a str),
    Piped(&'a Piped),
}

impl Origin<'_> {
    /// Also returns whether it is a network stream.
    fn open(&self, cancel: &Cancel) -> Result<(MediaInput, bool), OpenError> {
        match self {
            Origin::Path(path) => Ok(MediaInput::open_path(path, cancel_stop(cancel))?),
            Origin::Piped(piped) => {
                let reader = piped.reader(cancel);
                let reader = reader.map_err(|e| OpenError::Other(MyError::from(e)))?;
                let input = MediaInput::from_pipe(Box::new(reader), cancel_stop(cancel));
                Ok((input, false))
            }
        }
    }

    fn name(&self) -> Option<&str> {
        match self {
            Origin::Path(path) => Some(path),
            Origin::Piped(_) => None,
        }
    }

    /// Its sound, for FFmpeg to play.
    #[cfg(feature = "ffmpeg")]
    fn sound_for_ffmpeg(&self, cancel: &Cancel) -> Result<AudioSource, MyError> {
        Ok(match self {
            Origin::Path(path) => AudioSource::Path((*path).to_string()),
            Origin::Piped(piped) => AudioSource::Piped(piped.reader(cancel)?),
        })
    }
}

/// Opens a video or music without FFmpeg.
fn open_pure(origin: &Origin, cancel: &Cancel) -> Result<MediaData, OpenError> {
    let other = |error| OpenError::Other(MyError::from(error));
    let (input, is_streaming) = origin.open(cancel)?;
    let (demuxer, has_audio) = match probe_video(input).map_err(other)? {
        ProbedMedia::Video { demuxer, has_audio } => (demuxer, has_audio),
        ProbedMedia::NoVideo(input) => {
            let input = match input {
                Some(input) => input,
                None => origin.open(cancel)?.0,
            };
            let sound = probe_audio(input, origin.name()).map_err(other)?;
            return open_music(sound, is_streaming).map_err(OpenError::Other);
        }
    };
    let decoder = open_pure_decoder(demuxer, is_streaming).map_err(OpenError::Other)?;
    let subtitles = decoder.subtitles();
    let frame_iter = FrameIterator::Video(decoder);
    let mut media = MediaData {
        fps: frame_iter.source_fps(),
        frame_iter,
        subtitles,
        ..Default::default()
    };
    if has_audio {
        let sound = (origin.open(cancel))
            .map_err(|e| MediaError::Open(e.into_error("the sound").to_string()))
            .and_then(|(input, _)| probe_audio(input, None));
        match sound {
            #[cfg(feature = "ffmpeg")]
            Ok(sound) if sound.passed_over().is_some() => {
                media.audio = Some(origin.sound_for_ffmpeg(cancel).map_err(OpenError::Other)?);
            }
            Ok(sound) => {
                media.notice = (sound.passed_over()).map(|codec| {
                    format!("{codec} needs FFmpeg: playing another track. {SEE_HELP}")
                });
                media.audio = Some(AudioSource::Pure(Box::new(sound)));
            }
            #[cfg(feature = "ffmpeg")]
            Err(_) => {
                media.audio = Some(origin.sound_for_ffmpeg(cancel).map_err(OpenError::Other)?);
            }
            // Better to see it without the sound than not at all.
            #[cfg(not(feature = "ffmpeg"))]
            Err(error) => {
                let why = match error {
                    MediaError::Unsupported(Unsupported::AudioCodec(codec)) => {
                        format!("{codec} needs FFmpeg. {SEE_HELP}")
                    }
                    error => error.to_string(),
                };
                media.notice = Some(format!("No sound: {why}"));
            }
        }
    }
    Ok(media)
}

/// Where to read more, short enough for a notice.
const SEE_HELP: &str = "See github.com/maxcurzi/tplay#ffmpeg";

fn open_music(mut sound: OpenedAudio, is_streaming: bool) -> Result<MediaData, MyError> {
    let passed_over = sound.passed_over().map(str::to_string);
    if cfg!(feature = "ffmpeg")
        && let Some(codec) = passed_over
    {
        // FFmpeg plays the right one.
        return Err(MyError::Audio(format!("{codec} can't be decoded")));
    }
    let cover_image = sound.extract_cover_art(music::normalize_cover);
    let tap = Arc::new(Mutex::new(AudioTap::default()));
    let frame_iter = FrameIterator::Music(Box::new(Music::new(
        cover_image,
        sound.duration_secs(),
        is_streaming,
        Arc::clone(&tap),
    )));
    let (subtitles, sink) = make_subtitle_store_and_sink(sound.subtitle_tracks());
    sound = sound.with_tap(tap);
    if let Some(sink) = sink {
        sound = sound.with_subtitles(sink);
    }
    Ok(MediaData {
        fps: frame_iter.source_fps(),
        frame_iter,
        audio: Some(AudioSource::Pure(Box::new(sound))),
        subtitles,
        ..Default::default()
    })
}

#[cfg(feature = "ffmpeg")]
fn open_ffmpeg_playable(path: &str, cancel: &Cancel) -> Result<MediaData, MyError> {
    let (input, is_streaming) =
        ffmpeg_video::open_input(path, cancel).map_err(|e| e.into_error(path))?;
    let mut media = ffmpeg_playable(input, is_streaming)?;
    if media.has_sound && media.data.audio.is_none() {
        media.data.audio = Some(AudioSource::Path(path.to_string()));
    }
    Ok(media.data)
}

#[cfg(feature = "ffmpeg")]
struct Playable {
    data: MediaData,
    has_sound: bool,
}

#[cfg(feature = "ffmpeg")]
fn ffmpeg_playable(input: Input, is_streaming: bool) -> Result<Playable, MyError> {
    let has = |kind| input.streams().any(|s| s.parameters().medium() == kind);
    let has_sound = has(Type::Audio);
    let has_video = input.streams().any(|s| {
        s.parameters().medium() == Type::Video
            && !s.disposition().contains(Disposition::ATTACHED_PIC)
    });
    if has_video || !has_sound {
        let decoder = ffmpeg_video::FfmpegVideoDecoder::with_input(input, is_streaming)?;
        let subtitles = decoder.subtitles();
        let frame_iter = FrameIterator::Video(VideoDecoder::from_ffmpeg(decoder));
        Ok(Playable {
            data: MediaData {
                fps: frame_iter.source_fps(),
                frame_iter,
                subtitles,
                ..Default::default()
            },
            has_sound,
        })
    } else {
        let cover_image = music::cover(&input);
        let duration = (input.duration() > 0).then(|| input.duration() as f64 / 1_000_000.0);
        let (subtitles, subtitle_decoders) = ffmpeg_video::open_subtitle_tracks(&input);
        let opened_subs = subtitles.clone().map(|store| (store, subtitle_decoders));
        let tap = Arc::new(Mutex::new(AudioTap::default()));
        let frame_iter = FrameIterator::Music(Box::new(Music::new(
            cover_image,
            duration,
            is_streaming,
            Arc::clone(&tap),
        )));
        Ok(Playable {
            data: MediaData {
                fps: frame_iter.source_fps(),
                frame_iter,
                audio: Some(AudioSource::FfmpegOpened {
                    input,
                    tap: Some(tap),
                    subtitles: opened_subs,
                }),
                subtitles,
                ..Default::default()
            },
            has_sound: true,
        })
    }
}

/// Writes the content downloaded from a url to a file.
///
//
/// # Arguments
///
/// * `path` - A path to the file to be written
/// * `url` - The url from which to download the file content
/// * `cancel` - Gives up downloading when set.
///
/// # Returns
///
/// A `Result`
/// `MyError` if an error occurs.
fn download_url_to_file(path: &Path, url: Url, cancel: &Cancel) -> Result<(), MyError> {
    let mut file = File::create(path)?;
    // Some servers refuse clients that don't say what they are.
    let mut response = reqwest::blocking::Client::builder()
        .user_agent(concat!("tplay/", env!("CARGO_PKG_VERSION")))
        .build()
        .and_then(|client| client.get(url).send())
        .and_then(|response| response.error_for_status())
        .map_err(|err| MyError::Application(format!("{ERROR_DOWNLOADING_RESOURCE}: {err}")))?;
    let mut chunk = vec![0; 64 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Err(MyError::Application("stopped".to_string()));
        }
        match response.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => file.write_all(&chunk[..n])?,
            Err(err) => {
                return Err(MyError::Application(format!(
                    "{error}: {err:?}",
                    error = ERROR_DOWNLOADING_RESOURCE
                )));
            }
        }
    }
}

/// Opens the specified image file and returns a `FrameIterator`.
///
/// This helper function opens an image file and creates a `FrameIterator::Image` variant.
///
/// # Arguments
///
/// * `path` - A reference to the path of the image file.
///
/// # Returns
///
/// A `Result` containing a `FrameIterator` if the image file is successfully opened, or a
/// `MyError` if an error occurs.
fn open_image(path: &Path) -> Result<FrameIterator, MyError> {
    let img = (ImageReader::open(path)?.with_guessed_format()?)
        .decode()
        .map_err(|e| MyError::Application(format!("{ERROR_DECODING_IMAGE}: {e:?}")))?;
    Ok(FrameIterator::Image(Some(img)))
}

/// How long to keep trying for YouTube URLs that work before downloading.
const YOUTUBE_GIVE_UP_AFTER: Duration = Duration::from_secs(15);

/// Opens a YouTube video for streaming. Returns its decoder and its
/// audio, or `None` if it can't be streamed and has to be downloaded.
///
/// YouTube answers some of the URLs it hands out with 403 Forbidden: some only
/// for the first few seconds, others for good. Giving up on a 403 means
/// downloading the whole video, minutes on a long one. So after a 403 this asks
/// `get_urls` for another pair (which takes yt-dlp a few seconds), and tries that
/// and then the refused ones again, until `give_up_after` has passed. A pair that
/// fails in any other way is dropped; when no refused pair is left, there is
/// nothing to wait for.
fn open_youtube_stream(
    mut get_urls: impl FnMut() -> Option<youtube::StreamUrls>,
    give_up_after: Duration,
    cancel: &Cancel,
) -> Option<(VideoDecoder, AudioSource)> {
    const MAX_PAIRS: usize = 5;
    const RETRY_EVERY: Duration = Duration::from_millis(500);
    // Newest first.
    let mut pairs = vec![get_urls()?];
    let mut asked = 1;
    let started = Instant::now();
    loop {
        let mut refused = Vec::new();
        for (i, urls) in pairs.into_iter().enumerate() {
            // However late it is, the newest pair gets its chance.
            if i > 0 && started.elapsed() > give_up_after {
                return None;
            }
            match open_pair(&urls, cancel) {
                Ok(opened) => return Some(opened),
                Err(OpenError::Forbidden) => refused.push(urls),
                Err(OpenError::Other(_)) => {}
            }
        }
        if refused.is_empty() || started.elapsed() > give_up_after || cancel.is_cancelled() {
            return None;
        }
        pairs = refused;
        let new_pair = if asked < MAX_PAIRS { get_urls() } else { None };
        asked += 1;
        match new_pair {
            Some(urls) => pairs.insert(0, urls),
            None => std::thread::sleep(RETRY_EVERY),
        }
    }
}

/// Opens the video of a pair of URLs, if its audio can be opened as well:
/// without audio the playback clock never moves, so the picture would freeze.
fn open_pair(
    urls: &youtube::StreamUrls,
    cancel: &Cancel,
) -> Result<(VideoDecoder, AudioSource), OpenError> {
    // Separate audio track when the format isn't muxed; otherwise the audio
    // player opens the same stream.
    let audio = urls.audio.as_ref().unwrap_or(&urls.video);
    let (input, _) = MediaInput::open_path(audio, cancel_stop(cancel))?;
    let sound = probe_audio(input, None).map(|sound| AudioSource::Pure(Box::new(sound)));
    #[cfg(feature = "ffmpeg")]
    let sound = sound.or_else(|_| Ok(AudioSource::Path(audio.clone())));
    let sound = sound.map_err(|e: MediaError| OpenError::Other(MyError::from(e)))?;
    Ok((VideoDecoder::try_open(&urls.video, cancel)?, sound))
}

/// Opens the specified animated GIF file and returns a `FrameIterator`.
///
/// This helper function opens an animated GIF file and creates a `FrameIterator::AnimatedGif`
/// variant containing all the frames of the animation.
///
/// # Arguments
///
/// * `path` - A reference to the path of the animated GIF file.
///
/// # Returns
///
/// A `Result` containing a `FrameIterator` and fps if the animated GIF file is successfully opened, or a
/// `MyError` if an error occurs.
fn open_gif(path: &Path) -> Result<(FrameIterator, f64), MyError> {
    let file = File::open(path).map_err(|e| {
        MyError::Application(format!("{error}: {e:?}", error = ERROR_OPENING_RESOURCE))
    })?;
    let mut options = gif::DecodeOptions::new();
    // https://lib.rs/crates/gif-dispose
    // for gif_dispose frame composing for rgba output, we need to set this as indexed.
    options.set_color_output(gif::ColorOutput::Indexed);
    let mut decoder = options.read_info(file).map_err(|e| {
        MyError::Application(format!("{error}: {e:?}", error = ERROR_READING_GIF_HEADER))
    })?;

    // delay is in units of 10ms, so we'll divide by 100.0, not 1000.0
    let mut delay: u64 = 0;
    let mut frames = Vec::new();
    // The gif crate only exposes raw frame data that is not sufficient to render animated GIFs properly.
    // GIF requires special composing of frames which is non-trivial.
    let mut screen = gif_dispose::Screen::new_decoder(&decoder);
    while let Ok(Some(frame)) = decoder.read_next_frame() {
        delay += frame.delay as u64;
        screen.blit_frame(&frame).map_err(|e| {
            MyError::Application(format!("{error}: {e:?}", error = ERROR_DECODING_IMAGE))
        })?;
        let (buf, width, height) = screen.pixels_rgba().to_contiguous_buf();
        frames.push(DynamicImage::ImageRgba8(image::RgbaImage::from_fn(
            width as u32,
            height as u32,
            |x, y| {
                let rgba = buf.as_ref()[y as usize * width + x as usize];
                image::Rgba([rgba.r, rgba.g, rgba.b, rgba.a])
            },
        )));
    }

    // fps is only an average across all frames, there is no per frame delay modelling
    let fps = frames.len() as f64 / (delay.max(1) as f64 / 100.0);
    Ok((
        FrameIterator::AnimatedImage {
            frames,
            current_frame: 0,
        },
        fps,
    ))
}

/// Opens a static or animated WebP file using pure-Rust `image-webp`.
fn open_webp(path: &Path) -> Result<(FrameIterator, Option<f64>), MyError> {
    let file = File::open(path).map_err(|e| {
        MyError::Application(format!("{error}: {e:?}", error = ERROR_OPENING_RESOURCE))
    })?;
    let decoder = WebPDecoder::new(BufReader::new(file)).map_err(|e| {
        MyError::Application(format!("{error}: {e:?}", error = ERROR_DECODING_IMAGE))
    })?;
    if !decoder.has_animation() {
        let img = DynamicImage::from_decoder(decoder).map_err(|e| {
            MyError::Application(format!("{error}: {e:?}", error = ERROR_DECODING_IMAGE))
        })?;
        return Ok((FrameIterator::Image(Some(img)), None));
    }

    let loop_count = decoder.loop_count();
    let mut frames = Vec::new();
    let mut total_ms = 0.0_f64;
    for frame in decoder.into_frames() {
        let frame = frame.map_err(|e| {
            MyError::Application(format!("{error}: {e:?}", error = ERROR_DECODING_IMAGE))
        })?;
        let (num, den) = frame.delay().numer_denom_ms();
        // Clamp zero/tiny delays to 10 ms (matching browser defaults) to avoid spinning.
        total_ms += (f64::from(num) / f64::from(den.max(1))).max(10.0);
        frames.push(DynamicImage::ImageRgba8(frame.into_buffer()));
    }
    if frames.is_empty() {
        return Err(MyError::Application(format!(
            "{ERROR_DECODING_IMAGE}: WebP contains no frames"
        )));
    }
    // fps is an average across all frames, matching open_gif.
    let fps = frames.len() as f64 / (total_ms / 1000.0).max(0.01);
    // Repeat finite loops (>1), capped to prevent runaway memory usage; infinite
    // animations play one pass (matching GIF and `-l` / `--loop-playback`).
    const MAX_EXPANDED_FRAMES: usize = 10_000;
    if let image::metadata::LoopCount::Finite(n) = loop_count {
        let base_len = frames.len();
        let copies = (n.get() as usize).min(MAX_EXPANDED_FRAMES / base_len.max(1));
        if copies > 1 {
            let base = frames.clone();
            for _ in 1..copies {
                frames.extend(base.iter().cloned());
            }
        }
    }
    Ok((
        FrameIterator::AnimatedImage {
            frames,
            current_frame: 0,
        },
        Some(fps),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_animated_image_seek_forward() {
        // Create a mock animated image with 100 frames
        let frames: Vec<DynamicImage> = (0..100).map(|_| DynamicImage::new_rgb8(1, 1)).collect();
        let mut frame_iter = FrameIterator::AnimatedImage {
            frames,
            current_frame: 0,
        };

        let fps = 30.0;
        // Seek forward 1 second (30 frames at 30fps)
        frame_iter.seek_seconds(1.0, fps);

        if let FrameIterator::AnimatedImage { current_frame, .. } = frame_iter {
            assert_eq!(current_frame, 30);
        } else {
            panic!("Expected AnimatedImage variant");
        }
    }

    #[test]
    fn test_animated_image_seek_backward() {
        // Create a mock animated image with 100 frames
        let frames: Vec<DynamicImage> = (0..100).map(|_| DynamicImage::new_rgb8(1, 1)).collect();
        let mut frame_iter = FrameIterator::AnimatedImage {
            frames,
            current_frame: 50,
        };

        let fps = 30.0;
        // Seek backward 1 second (30 frames at 30fps)
        frame_iter.seek_seconds(-1.0, fps);

        if let FrameIterator::AnimatedImage { current_frame, .. } = frame_iter {
            assert_eq!(current_frame, 20);
        } else {
            panic!("Expected AnimatedImage variant");
        }
    }

    #[test]
    fn test_animated_image_seek_wraps_around() {
        // Create a mock animated image with 100 frames
        let frames: Vec<DynamicImage> = (0..100).map(|_| DynamicImage::new_rgb8(1, 1)).collect();
        let mut frame_iter = FrameIterator::AnimatedImage {
            frames,
            current_frame: 10,
        };

        let fps = 30.0;
        // Seek backward beyond start should wrap to end
        frame_iter.seek_seconds(-1.0, fps);

        if let FrameIterator::AnimatedImage { current_frame, .. } = frame_iter {
            // 10 - 30 = -20, which wraps to 80 (100 - 20)
            assert_eq!(current_frame, 80);
        } else {
            panic!("Expected AnimatedImage variant");
        }
    }

    #[test]
    fn test_image_seek_is_noop() {
        let img = DynamicImage::new_rgb8(1, 1);
        let mut frame_iter = FrameIterator::Image(Some(img));

        let result = frame_iter.seek_seconds(5.0, 30.0);
        // Seeking a single image should return false (no-op)
        assert!(!result);
    }

    #[test]
    fn test_animated_image_is_at_end() {
        // Create a mock animated image with 10 frames
        let frames: Vec<DynamicImage> = (0..10).map(|_| DynamicImage::new_rgb8(1, 1)).collect();

        // At the start, not at end
        let frame_iter = FrameIterator::AnimatedImage {
            frames: frames.clone(),
            current_frame: 0,
        };
        assert!(!frame_iter.is_at_end());

        // In the middle, not at end
        let frame_iter = FrameIterator::AnimatedImage {
            frames: frames.clone(),
            current_frame: 5,
        };
        assert!(!frame_iter.is_at_end());

        // At the end
        let frame_iter = FrameIterator::AnimatedImage {
            frames: frames.clone(),
            current_frame: 10,
        };
        assert!(frame_iter.is_at_end());

        // Past the end
        let frame_iter = FrameIterator::AnimatedImage {
            frames,
            current_frame: 15,
        };
        assert!(frame_iter.is_at_end());
    }

    #[test]
    fn test_image_is_at_end() {
        // Image with content is not at end
        let frame_iter = FrameIterator::Image(Some(DynamicImage::new_rgb8(1, 1)));
        assert!(!frame_iter.is_at_end());

        // Image without content (consumed) is at end
        let frame_iter = FrameIterator::Image(None);
        assert!(frame_iter.is_at_end());
    }

    /// Serves the decoder's test video on localhost and returns its base URL.
    /// `/ok/..` serves it, `/refused/..` always answers 403, `/later/..` answers
    /// 403 to the first four requests, and `/missing/..` answers 404.
    fn serve_test_video() -> String {
        use std::io::{BufRead, BufReader};
        use std::sync::{Arc, Mutex};

        let file = video_decoder::tests::create_test_video_with_sound();
        let video = Arc::new(std::fs::read(file.path()).unwrap());
        let later = Arc::new(Mutex::new(0));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (video, later) = (video.clone(), later.clone());
                std::thread::spawn(move || {
                    let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
                    let request = lines.next().unwrap_or_default();
                    let mut from = 0;
                    for line in lines.take_while(|l| !l.is_empty()) {
                        if let Some(range) = line.to_lowercase().strip_prefix("range: bytes=") {
                            from = range.split('-').next().unwrap().parse().unwrap_or(0);
                        }
                    }
                    let served = if request.starts_with("GET /later/") {
                        let mut requests = later.lock().unwrap();
                        *requests += 1;
                        *requests > 4
                    } else {
                        request.starts_with("GET /ok/")
                    };
                    let mut out = &stream;
                    let _ = if served {
                        let body = &video[from.min(video.len())..];
                        write!(
                            out,
                            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\n\
                             Content-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\n\
                             Connection: close\r\n\r\n",
                            from,
                            video.len() - 1,
                            video.len(),
                            body.len()
                        )
                        .and_then(|_| out.write_all(body))
                    } else {
                        let status = if request.starts_with("GET /missing/") {
                            "404 Not Found"
                        } else {
                            "403 Forbidden"
                        };
                        write!(
                            out,
                            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    };
                });
            }
        });
        base
    }

    /// Runs `open_youtube_stream` on (video, audio) paths handed out in turn, and
    /// nothing after that. Returns whether it opened one, and how many times it asked
    /// for URLs.
    fn open_from(pairs: &[(&str, &str)], give_up_after: Duration) -> (bool, usize) {
        let base = serve_test_video();
        let mut asked = 0;
        let get_urls = || {
            asked += 1;
            let (video, audio) = pairs.get(asked - 1)?;
            Some(youtube::StreamUrls {
                video: format!("{base}/{video}"),
                audio: Some(format!("{base}/{audio}")),
            })
        };
        let opened = open_youtube_stream(get_urls, give_up_after, &Cancel::default());
        (opened.is_some(), asked)
    }

    const PLENTY: Duration = Duration::from_secs(30);

    #[test]
    fn test_download_reports_what_the_server_said() {
        let base = serve_test_video();
        let dir = tempdir().unwrap();
        let path = dir.path().join("file");
        let get = |what: &str, cancel: &Cancel| {
            let url = Url::parse(&format!("{base}/{what}")).unwrap();
            download_url_to_file(&path, url, cancel).map_err(|e| e.to_string())
        };
        get("ok/file", &Cancel::default()).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > 0);
        let error = get("refused/file", &Cancel::default()).unwrap_err();
        assert!(error.contains("403"), "{error}");
        let stopped = Cancel::default();
        stopped.cancel();
        assert!(get("ok/file", &stopped).is_err());
    }

    #[test]
    fn test_youtube_stream_opens_the_first_good_pair() {
        assert_eq!(open_from(&[("ok/v", "ok/a")], PLENTY), (true, 1));
    }

    #[test]
    fn test_youtube_stream_replaces_refused_urls() {
        // Refused audio, then refused video, then a good pair.
        let pairs = [
            ("ok/v1", "refused/a1"),
            ("refused/v2", "ok/a2"),
            ("ok/v3", "ok/a3"),
        ];
        assert_eq!(open_from(&pairs, PLENTY), (true, 3));
    }

    #[test]
    fn test_youtube_stream_waits_for_urls_that_start_working() {
        // The other pairs are refused for good or broken, and then yt-dlp has no
        // more: it keeps trying the first pair, which starts working.
        let pairs = [
            ("ok/v1", "later/a1"),
            ("ok/v2", "refused/a2"),
            ("missing/v3", "ok/a3"),
        ];
        assert!(open_from(&pairs, PLENTY).0);
        assert!(open_from(&pairs[..1], PLENTY).0);
    }

    #[test]
    fn test_youtube_stream_gives_up() {
        // Refused for good: when the time is up.
        let refused = [("refused/v", "ok/a"); 20];
        let (opened, asked) = open_from(&refused, Duration::from_millis(700));
        assert!(!opened);
        assert!(asked <= 5, "{asked}");
        // Any other error, in the video or in the audio: at once.
        assert_eq!(open_from(&[("missing/v", "ok/a")], PLENTY), (false, 1));
        assert_eq!(open_from(&[("ok/v", "missing/a")], PLENTY), (false, 1));
        // No URLs at all: at once.
        assert_eq!(open_from(&[], PLENTY), (false, 1));
    }

    #[test]
    fn test_youtube_stream_out_of_time_still_tries_the_newest_pair() {
        let pairs = [("ok/v1", "refused/a1"), ("ok/v2", "ok/a2")];
        let base = serve_test_video();
        let mut asked = 0;
        let get_urls = || {
            asked += 1;
            if asked == 2 {
                std::thread::sleep(Duration::from_millis(1600)); // a slow yt-dlp
            }
            let (video, audio) = pairs[asked - 1];
            Some(youtube::StreamUrls {
                video: format!("{base}/{video}"),
                audio: Some(format!("{base}/{audio}")),
            })
        };
        assert!(
            open_youtube_stream(get_urls, Duration::from_millis(1500), &Cancel::default())
                .is_some()
        );
    }

    #[test]
    fn test_video_with_sound_that_cannot_be_decoded() {
        let dir = tempdir().unwrap();
        let open = |name: &str, options: &[&str]| {
            let path = dir.path().join(name);
            let status = std::process::Command::new("ffmpeg")
                .args(["-y", "-v", "error"])
                .args(["-f", "lavfi", "-i", "testsrc2=s=64x64:r=10:d=1"])
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=cl=5.1:d=1",
                    "-c:v",
                    "libx264",
                ])
                .args(options)
                .arg(&path)
                .status()
                .expect("failed to run ffmpeg");
            assert!(status.success());
            let path = path.to_str().unwrap().to_string();
            open_media(path, None, &Cancel::default()).unwrap()
        };
        // AC-3 first, which is the default track, and then AAC.
        let maps = ["-map", "0", "-map", "1", "-map", "1"];
        let codecs = ["-c:a:0", "ac3", "-c:a:1", "aac", "-ac:a:1", "2"];
        for (name, options, sound) in [
            ("two.mkv", &[maps, codecs].concat()[..], true),
            ("surround.mp4", &["-c:a", "aac"], true),
            ("one.mkv", &["-c:a", "ac3"], false),
        ] {
            let mut media = open(name, options);
            assert!(media.frame_iter.next().is_some());
            let without_ffmpeg = matches!(media.audio, Some(AudioSource::Pure(_)));
            if cfg!(feature = "ffmpeg") {
                // FFmpeg plays the first track.
                assert!(media.audio.is_some() && media.notice.is_none());
                assert_eq!(without_ffmpeg, name == "surround.mp4");
            } else {
                assert_eq!(without_ffmpeg, sound, "{name}");
                let notice = media.notice.unwrap_or_default();
                assert_eq!(notice.contains("AC-3 needs FFmpeg"), name != "surround.mp4");
                assert!(notice.len() < 80, "{notice}");
            }
        }
    }

    #[test]
    #[cfg(not(feature = "ffmpeg"))]
    fn test_what_needs_ffmpeg() {
        let dir = tempdir().unwrap();
        for (name, codec, expected) in [
            ("a.avi", "mpeg4", "AVI files need"),
            ("a.ts", "libx264", "MPEG-TS files need"),
            ("a.mkv", "mpeg4", "MPEG-4 video needs"),
            ("a.mp4", "mpeg4", "MPEG-4 video needs"),
        ] {
            let path = dir.path().join(name);
            let made = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=64x64:d=1"])
                .args(["-pix_fmt", "yuv420p", "-c:v", codec])
                .arg(&path)
                .status();
            assert!(made.expect("failed to run ffmpeg").success());
            let path = path.to_str().unwrap().to_string();
            let Err(error) = open_media(path, None, &Cancel::default()) else {
                panic!("{name} opens");
            };
            assert!(matches!(error, MyError::NeedsFfmpeg(_)), "{error}");
            assert!(error.to_string().starts_with(expected), "{error}");
        }
        let Err(error) = open_media("rtsp://localhost/a".into(), None, &Cancel::default()) else {
            panic!("RTSP opens");
        };
        assert!(error.to_string().starts_with("A stream by RTSP needs"));
        assert!(error.to_string().ends_with(FFMPEG_HELP));
    }

    #[test]
    fn test_open_static_webp_pure_rust() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("static.webp");
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            8,
            6,
            image::Rgb([10, 120, 240]),
        ));
        img.save_with_format(&path, image::ImageFormat::WebP)
            .unwrap();
        let (mut iter, fps) = open_webp(&path).unwrap();
        assert!(fps.is_none());
        let decoded = iter.next().unwrap();
        assert_eq!((decoded.width(), decoded.height()), (8, 6));
        assert!(iter.next().is_none());
    }

    #[test]
    fn test_open_animated_webp_pure_rust() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("anim.webp");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=16x16:r=5:d=1",
                "-c:v",
                "libwebp",
                "-loop",
                "0",
                path.to_str().unwrap(),
            ])
            .status();
        if !status.is_ok_and(|s| s.success()) {
            return; // skip if this FFmpeg lacks libwebp encoder
        }
        let (iter, fps) = open_webp(&path).unwrap();
        assert!(fps.is_some_and(|f| f > 0.0));
        assert!(
            matches!(iter, FrameIterator::AnimatedImage { ref frames, .. } if frames.len() >= 2)
        );
    }
}
