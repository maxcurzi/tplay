//! tplay as a library: play a video, music, an image or a YouTube URL in a
//! rectangle of the terminal, with sound, from your own program, and control it.
//!
//! ```no_run
//! use tplay::{Options, Player, Rect, modes};
//!
//! let options = Options { start_mode: Some(modes::SEXTANT), ..Default::default() };
//! let screen = Rect { x: 0, y: 0, width: 160, height: 45 };
//! let player = Player::start("https://www.youtube.com/watch?v=aqz-KE-bpKQ", &options, screen);
//! player.seek_by(10.0);
//! let status = player.status(); // position and duration for a scrub bar
//! player.stop();
//! ```
//!
//! The host program owns the terminal: it enters the alternate screen and
//! raw mode, reads the keyboard and calls the player's methods, and draws
//! everything outside the video's rectangle. Two rules keep both on screen:
//!
//! - Hold [`Player::output_lock`] while writing to the terminal (for
//!   ratatui, around `terminal.draw`), so output never interleaves.
//! - Leave the video's rectangle alone, except for areas declared with
//!   [`Player::set_overlays`] (menus, popups): the video skips those cells.
//!
//! When the layout changes (a resize, fullscreen), call
//! [`Player::set_viewport`], repaint your screen (for ratatui,
//! `terminal.clear()` and draw), then call [`Player::redraw`] so the video
//! draws in full again. The `tplay` command is such a host: see
//! `src/main.rs`, and `examples/play.rs` for a small one with a scrub bar.
//!
//! # Adding it to a program
//!
//! ```toml
//! [dependencies]
//! tplay = { version = "0.14", default-features = false, features = ["mpv"] }
//! ```
//!
//! `default-features = false` leaves out what only the `tplay` command needs
//! (the `cli` feature); `mpv` plays the sound (`rodio_audio` instead uses
//! rodio). Like the command, the library needs FFmpeg and mpv installed
//! (see the README), and yt-dlp for YouTube links.

#![warn(missing_docs)]
mod audio;
mod common;
mod downloader;
mod msg;
mod pipeline;
mod subtitle;
mod terminal;

use audio::runner::Control as AudioControl;
pub use common::errors::MyError;
use crossbeam_channel::{bounded, unbounded};
use either::Either;
use msg::broker::Control as MediaControl;
use pipeline::{
    char_maps::CHARS3, frames::FrameIterator, frames::open_media, frames::open_piped,
    image_pipeline::ImagePipeline, piped::PipedReader, runner::Control as PipelineControl,
    runner::RunnerOptions,
};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::thread;
use subtitle::{SubtitleManager, extract_subtitles};
use terminal::Terminal;

use common::sync::{Cancel, PlaybackClock, PlaybackStatus};
use crossbeam_channel::Sender;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
pub use terminal::Viewport as Rect;

pub(crate) type StringInfo = (String, Vec<u8>);

/// What the video thread hands the terminal thread.
pub(crate) enum Frame {
    /// A grid of character cells with their colors (the text modes).
    Cells(StringInfo),
    /// A picture, drawn as real pixels (kitty graphics protocol).
    Pixels(Picture),
}

/// An RGB picture and the cells it should cover (centered in the video's
/// rectangle; the terminal scales it to fit them).
pub(crate) struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub cols: u16,
    pub rows: u16,
}

/// A frame and when to show it (`None`: as soon as possible).
pub(crate) type TimedFrame = (Frame, Option<std::time::Instant>);

pub(crate) const DEFAULT_TERMINAL_SIZE: (u32, u32) = (80, 24);
const DEFAULT_FPS: f64 = 30.0;

/// Display modes, as the number keys select them during playback.
pub mod modes {
    /// Characters from the custom char map ([`crate::Options::char_map`]).
    pub const CUSTOM: u32 = 0;
    /// Full block: one pixel per character, in color.
    pub const FULL_BLOCK: u32 = 3;
    /// Half blocks: two pixels per character.
    pub const HALF_BLOCK: u32 = 4;
    /// Sextants: six (2x3) pixels per character.
    pub const SEXTANT: u32 = 5;
    /// Real pixels, independent of the font (terminals with the kitty
    /// graphics protocol: kitty, Ghostty, WezTerm). Experimental.
    pub const PIXELS: u32 = 10;
}

/// Whether the terminal can show [`modes::PIXELS`]. Ask before switching to it: a
/// terminal that can't shows nothing. This also finds out how pictures reach the
/// terminal, which depends on whether it runs on this computer.
///
/// The first call asks the terminal and waits for its answer, up to a second; later
/// calls return the same. The answer comes as input, so call this in raw mode and
/// from the thread that reads the keys. Keys pressed while it waits are lost.
pub fn pixels_supported() -> bool {
    terminal::pixels::supported()
}

/// Experimental: how pixel frames went this session ("123 frames, 1.2 MB
/// each, 4.1 ms to send"), for measuring; `None` if none were sent.
pub fn pixel_stats() -> Option<String> {
    terminal::pixels::stats()
}

/// The default char map for [`Options::char_map`].
pub const DEFAULT_CHAR_MAP: &str = CHARS3;

/// How to play. `Options::default()` matches the `tplay` command's defaults,
/// except that no browser cookies are used.
#[derive(Debug, Clone)]
pub struct Options {
    /// Browser to read YouTube cookies from (`"firefox"`, `"chrome"`, ...),
    /// or `None` for none.
    pub browser: Option<String>,
    /// Play at this frame rate instead of the media's own (above 0).
    pub fps: Option<f64>,
    /// Start over when the media ends.
    pub loop_playback: bool,
    /// Characters for mode 0, from darkest to brightest.
    pub char_map: String,
    /// Mode to start in (a [`modes`] constant, 0-9 as the keys); `None`: mode 0.
    pub start_mode: Option<u32>,
    /// Start this many seconds in (picture and sound), instead of at the top.
    pub start_at: Option<f64>,
    /// Start in grayscale.
    pub gray: bool,
    /// Columns per character of [`Options::char_map`] (2 for double-width
    /// characters such as emoji).
    pub w_mod: u32,
    /// Skip frames to keep up when processing falls behind.
    pub allow_frame_skip: bool,
    /// No longer makes a difference: rows are drawn one by one, so copied text has
    /// its line breaks anyway.
    pub new_lines: bool,
    /// Return when the media ends, instead of waiting for the viewer to quit.
    pub auto_exit: bool,
    /// Fill the terminal, ignoring the media's aspect ratio.
    pub stretch: bool,
    /// Smooth (Catmull-Rom) downscaling for images.
    pub smooth: bool,
    /// Send every change of color to the terminal, however small. Otherwise
    /// changes too small to see are left out, which about halves the output.
    pub exact_colors: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            browser: None,
            fps: None,
            loop_playback: false,
            char_map: DEFAULT_CHAR_MAP.to_string(),
            start_mode: None,
            start_at: None,
            gray: false,
            w_mod: 1,
            allow_frame_skip: false,
            new_lines: false,
            auto_exit: false,
            stretch: false,
            smooth: false,
            exact_colors: false,
        }
    }
}

use std::sync::Barrier;
use std::thread::JoinHandle;

/// Ends playback when the thread that holds it ends, for whatever reason: the
/// others would otherwise play on, or wait for it, without end. That includes
/// waiting for more to read.
struct EndPlayback(Sender<MediaControl>, Cancel);

impl Drop for EndPlayback {
    fn drop(&mut self) {
        self.1.playback_ended();
        let _ = self.0.send(MediaControl::Exit);
    }
}

/// Waits for a message, but returns `None` as soon as `cancel` is set.
fn wait_unless_cancelled<T>(
    rx: &crossbeam_channel::Receiver<T>,
    cancel: &Cancel,
) -> Option<Result<T, crossbeam_channel::RecvError>> {
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(message) => return Some(Ok(message)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                return Some(Err(crossbeam_channel::RecvError));
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if cancel.is_cancelled() {
                    return None;
                }
            }
        }
    }
}

/// How long the sound may take to close once everything else has ended. (mpv
/// sometimes never finishes, for example when PipeWire isn't running.)
const SOUND_MUST_CLOSE_WITHIN: Duration = Duration::from_secs(1);

struct MediaProcessor {
    handles: Vec<JoinHandle<Result<(), MyError>>>,
    audio: Option<JoinHandle<Result<(), MyError>>>,
    barrier: Arc<Barrier>,
    cancel: Cancel,
}

impl MediaProcessor {
    pub fn new(n_threads: usize, cancel: &Cancel) -> Self {
        MediaProcessor {
            handles: Vec::with_capacity(n_threads),
            audio: None,
            barrier: Arc::new(Barrier::new(n_threads)),
            cancel: cancel.clone(),
        }
    }

    pub fn launch_broker_thread(
        &mut self,
        rx_controls: crossbeam_channel::Receiver<MediaControl>,
        tx_controls_pipeline: Option<crossbeam_channel::Sender<PipelineControl>>,
        tx_controls_audio: Option<crossbeam_channel::Sender<AudioControl>>,
    ) -> Result<(), MyError> {
        let barrier = Arc::clone(&self.barrier);
        let handle = thread::spawn(move || -> Result<(), MyError> {
            let mut broker = msg::broker::MessageBroker::new(
                rx_controls,
                tx_controls_pipeline,
                tx_controls_audio,
            );
            broker.run(barrier)
        });
        self.handles.push(handle);
        Ok(())
    }

    pub fn launch_terminal_thread(
        &mut self,
        gray: bool,
        rx_frames: crossbeam_channel::Receiver<Option<TimedFrame>>,
        tx_controls: crossbeam_channel::Sender<MediaControl>,
        subtitle_text: Option<Arc<RwLock<String>>>,
        local_subtitles: Option<SubtitleManager>,
        playback_clock: Option<Arc<PlaybackClock>>,
        embed: terminal::Embed,
        w_mod: u32,
        exact_colors: bool,
    ) -> Result<(), MyError> {
        let (barrier, cancel) = (Arc::clone(&self.barrier), self.cancel.clone());
        let handle = thread::spawn(move || -> Result<(), MyError> {
            let _end = EndPlayback(tx_controls.clone(), cancel);
            let mut term = Terminal::new(
                gray,
                w_mod,
                rx_frames,
                tx_controls,
                subtitle_text,
                local_subtitles,
                playback_clock,
            );
            term.set_exact_colors(exact_colors);
            term.embed(embed);
            term.run(barrier)
        });
        self.handles.push(handle);
        Ok(())
    }

    pub fn launch_pipeline_thread(
        &mut self,
        options: &Options,
        media: FrameIterator,
        fps: Option<f64>,
        tx_frames: crossbeam_channel::Sender<Option<TimedFrame>>,
        rx_controls_pipeline: crossbeam_channel::Receiver<PipelineControl>,
        tx_controls: crossbeam_channel::Sender<MediaControl>,
        playback_clock: Option<Arc<PlaybackClock>>,
        status: Arc<PlaybackStatus>,
    ) -> Result<(), MyError> {
        let (barrier, cancel) = (Arc::clone(&self.barrier), self.cancel.clone());
        let mut use_fps = DEFAULT_FPS;
        if let Some(fps) = fps {
            use_fps = fps;
        }
        if let Some(fps) = options.fps {
            use_fps = fps;
        }
        let cmaps = options.char_map.chars().collect();
        let w_mod = options.w_mod;
        let loop_playback = options.loop_playback;
        let auto_exit = options.auto_exit;
        let allow_frame_skip = options.allow_frame_skip;
        let new_lines = options.new_lines;
        let smooth = options.smooth;
        let preserve_aspect_ratio = !options.stretch;
        let handle = thread::spawn(move || -> Result<(), MyError> {
            let _end = EndPlayback(tx_controls.clone(), cancel);
            let mut pipeline = ImagePipeline::new(DEFAULT_TERMINAL_SIZE, cmaps, new_lines);
            pipeline.smooth_resize = smooth;
            let mut runner = pipeline::runner::Runner::new(
                pipeline,
                media,
                tx_frames,
                rx_controls_pipeline,
                tx_controls,
                RunnerOptions {
                    fps: use_fps,
                    w_mod,
                    loop_playback,
                    auto_exit,
                    preserve_aspect_ratio,
                },
                playback_clock,
            );
            runner.set_status(status);
            runner.run(barrier, allow_frame_skip)
        });
        self.handles.push(handle);
        Ok(())
    }

    /// Opens the sound and starts its thread. Returns whether it could be
    /// opened: if not, the thread has ended with the error, and the others must
    /// not be started (they would wait for it at the barrier).
    pub fn launch_audio_thread(
        &mut self,
        file_path: String,
        piped: Option<PipedReader>,
        start_at: Option<f64>,
        tx_controls: crossbeam_channel::Sender<MediaControl>,
        rx_controls_audio: crossbeam_channel::Receiver<AudioControl>,
        subtitle_text: Option<Arc<RwLock<String>>>,
        playback_clock: Option<Arc<PlaybackClock>>,
    ) -> bool {
        let barrier = Arc::clone(&self.barrier);
        let ended = self.cancel.clone();
        // No buffer: it is sent only if somebody is still waiting for it.
        let (tx_ready, rx_ready) = bounded::<()>(0);
        let handle = thread::spawn(move || -> Result<(), MyError> {
            let player = audio::player::AudioPlayer::new(&file_path, piped, start_at, &ended)?;
            let _end = EndPlayback(tx_controls, ended);
            if tx_ready.send(()).is_err() {
                return Ok(()); // stopped meanwhile
            }
            let mut runner = audio::runner::Runner::new(
                player,
                rx_controls_audio,
                subtitle_text,
                playback_clock,
            );
            runner.run(barrier)
        });
        let opened = wait_unless_cancelled(&rx_ready, &self.cancel);
        self.audio = Some(handle);
        // Without a message, it ended (or panicked) while opening.
        matches!(opened, Some(Ok(())))
    }

    /// Waits for every thread; returns the first error any of them hit. The
    /// sound's comes last: it is left behind if it doesn't close in time.
    pub fn join_threads(self) -> Result<(), MyError> {
        let mut first_error = None;
        let mut join = |handle: JoinHandle<Result<(), MyError>>| {
            let result = handle
                .join()
                .unwrap_or_else(|_| Err(MyError::Application("a playback thread panicked".into())));
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        };
        self.handles.into_iter().for_each(&mut join);
        if let Some(audio) = self.audio {
            let ended = std::time::Instant::now();
            while !audio.is_finished() && ended.elapsed() < SOUND_MUST_CLOSE_WITHIN {
                thread::sleep(Duration::from_millis(5));
            }
            if audio.is_finished() {
                join(audio);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

/// Channels and shared state between a [`Player`] and its threads.
struct Wiring {
    tx_controls: Sender<MediaControl>,
    rx_controls: crossbeam_channel::Receiver<MediaControl>,
    embed: terminal::Embed,
    status: Arc<PlaybackStatus>,
    cancel: Cancel,
}

/// What to play.
enum Source {
    /// A file path, a URL or a YouTube link.
    Named(String),
    /// What this supplies.
    Reader(Box<dyn std::io::Read + Send>),
}

/// Opens the media and plays it until playback ends.
fn run_playback(source: Source, options: &Options, wiring: Wiring) -> Result<(), MyError> {
    let Wiring {
        tx_controls,
        rx_controls,
        embed,
        status,
        cancel,
    } = wiring;
    let valid = |fps: &f64| fps.is_finite() && *fps > 0.0;
    if let Some(fps) = options.fps.filter(|fps| !valid(fps)) {
        return Err(MyError::Application(format!("invalid frame rate: {fps}")));
    }
    let title = match &source {
        Source::Named(input) => input.clone(),
        Source::Reader(_) => String::new(),
    };
    // Opened on a thread of its own: some of it can't be interrupted (plain
    // downloads), and stopping shouldn't have to wait for that.
    let (tx_media, rx_media) = bounded(0);
    {
        let (browser, cancel) = (options.browser.clone(), cancel.clone());
        thread::spawn(move || {
            tx_media.send(match source {
                Source::Named(input) => open_media(input, browser, &cancel),
                Source::Reader(reader) => open_piped(reader, &cancel),
            })
        });
    }
    let media_data = match wait_unless_cancelled(&rx_media, &cancel) {
        // Stopped while it was opening: that's no failure. But the program may
        // exit next, so leave the thread a moment to end yt-dlp.
        _ if cancel.is_cancelled() => {
            let _ = rx_media.recv_timeout(Duration::from_millis(500));
            return Ok(());
        }
        Some(Ok(opened)) => opened?,
        _ => return Err(MyError::Application("opening the media failed".into())),
    };
    // The temporary files have to stay until playback ends.
    let (piped, _downloaded) = (media_data.piped, media_data.downloaded);
    let mut media = media_data.frame_iter;
    let fps = media_data.fps.filter(valid);
    let start_at = options.start_at.filter(|s| s.is_finite() && *s > 0.0);
    if let Some(at) = start_at {
        media.seek_to_seconds(at, fps.unwrap_or(30.0));
    }
    let audio = media_data.audio_path;

    let local_subtitles = if media_data.has_subtitles && Path::new(&title).exists() {
        let tracks = extract_subtitles(Path::new(&title));
        if tracks.is_empty() {
            None
        } else {
            Some(SubtitleManager::new(tracks))
        }
    } else {
        None
    };

    let num_threads = if audio.is_some() { 4 } else { 3 };

    let (tx_frames, rx_frames) = bounded::<Option<TimedFrame>>(1);
    let (tx_controls_pipeline, rx_controls_pipeline) = unbounded::<PipelineControl>();
    let (tx_controls_audio, rx_controls_audio) = unbounded::<AudioControl>();

    let tx_controls_pipeline = Some(tx_controls_pipeline);
    let tx_controls_audio = audio.is_some().then_some(tx_controls_audio);
    let subtitle_text: Option<Arc<RwLock<String>>> = audio
        .is_some()
        .then(|| Arc::new(RwLock::new(String::new())));
    let playback_clock: Option<Arc<PlaybackClock>> =
        audio.is_some().then(|| Arc::new(PlaybackClock::new()));

    let mut media_processor = MediaProcessor::new(num_threads, &cancel);
    if let Some(audio) = &audio {
        let file_path = match audio.as_ref() {
            Either::Left(audio_track) => String::from(audio_track.to_str().unwrap_or(&title)),
            Either::Right(path_string) => path_string.clone(),
        };
        let piped = (piped.as_ref()).map(|p| p.reader(&cancel)).transpose()?;
        if !media_processor.launch_audio_thread(
            file_path,
            piped,
            start_at,
            tx_controls.clone(),
            rx_controls_audio,
            subtitle_text.clone(),
            playback_clock.clone(),
        ) {
            let result = media_processor.join_threads();
            return if cancel.was_stopped() { Ok(()) } else { result };
        }
    }
    media_processor.launch_broker_thread(rx_controls, tx_controls_pipeline, tx_controls_audio)?;

    media_processor.launch_terminal_thread(
        options.gray,
        rx_frames,
        tx_controls.clone(),
        subtitle_text,
        local_subtitles,
        playback_clock.clone(),
        embed,
        options.w_mod,
        options.exact_colors,
    )?;

    media_processor.launch_pipeline_thread(
        options,
        media,
        fps,
        tx_frames,
        rx_controls_pipeline,
        tx_controls,
        playback_clock,
        status,
    )?;

    let result = media_processor.join_threads();
    // What goes wrong while it is being stopped is no failure.
    if cancel.was_stopped() { Ok(()) } else { result }
}

/// Where playback is, as [`Player::status`] reports it.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum State {
    /// Opening the media (for a YouTube link, asking yt-dlp: a few seconds).
    Loading,
    /// Playing.
    Playing,
    /// Paused (see [`Player::toggle_pause`]).
    Paused,
    /// Played to the end; the last frame stays up until [`Player::stop`]
    /// (or, with [`Options::auto_exit`], playback finishes on its own).
    Ended,
    /// Stopped, or finished on its own; nothing more will be drawn.
    Finished,
    /// Could not play (the message says why).
    Failed(String),
}

/// A snapshot for a host's display: state, and position and length for a
/// scrub bar.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Status {
    /// Where playback is.
    pub state: State,
    /// How far into the media playback is.
    pub position: Duration,
    /// `None` when not known (live streams).
    pub duration: Option<Duration>,
}

/// Lifecycle shared with the thread that runs playback.
#[derive(Default)]
struct Lifecycle {
    finished: AtomicBool,
    error: Mutex<Option<MyError>>,
}

impl Lifecycle {
    fn fail(&self, error: MyError) {
        if let Ok(mut slot) = self.error.lock() {
            slot.get_or_insert(error);
        }
    }
}

/// Marks playback as finished when its thread ends, even by a panic.
struct Finish(Arc<Lifecycle>);

impl Drop for Finish {
    fn drop(&mut self) {
        if thread::panicking() {
            let message = "the playback thread panicked".to_string();
            self.0.fail(MyError::Application(message));
        }
        self.0.finished.store(true, Ordering::Release);
    }
}

/// Plays media into a rectangle of the terminal and takes transport
/// commands. Dropping it stops playback (so, as with [`Player::stop`], not while
/// holding the output lock).
pub struct Player {
    controls: Sender<MediaControl>,
    commands: Sender<terminal::Command>,
    output_lock: Arc<Mutex<()>>,
    layout: Arc<Mutex<terminal::Layout>>,
    status: Arc<PlaybackStatus>,
    lifecycle: Arc<Lifecycle>,
    cancel: Cancel,
    thread: Option<thread::JoinHandle<()>>,
}

impl Player {
    /// Starts playing `input` (a file path, a URL or a YouTube link) into
    /// `viewport`. Returns at once; opening the media happens in the
    /// background (see [`State::Loading`]).
    pub fn start(input: &str, options: &Options, viewport: Rect) -> Player {
        Self::start_source(Source::Named(input.to_string()), options, viewport)
    }

    /// Starts playing what `reader` supplies: the contents of a video, music or
    /// image file, for example from a pipe. Playing starts while the rest still
    /// arrives. All of it is kept in a temporary file until playback ends, so
    /// seeking works in the part that is there. If `reader` is waiting for more
    /// when playback ends, it isn't interrupted, and dropped only when that read
    /// returns.
    pub fn start_reader(
        reader: impl std::io::Read + Send + 'static,
        options: &Options,
        viewport: Rect,
    ) -> Player {
        Self::start_source(Source::Reader(Box::new(reader)), options, viewport)
    }

    fn start_source(source: Source, options: &Options, viewport: Rect) -> Player {
        let (tx_controls, rx_controls) = unbounded::<MediaControl>();
        let (tx_commands, rx_commands) = unbounded::<terminal::Command>();
        let output_lock = Arc::new(Mutex::new(()));
        let layout = Arc::new(Mutex::new(terminal::Layout {
            version: 0,
            viewport,
            overlays: Vec::new(),
            stopped: false,
        }));
        let status = Arc::new(PlaybackStatus::default());
        let lifecycle = Arc::new(Lifecycle::default());
        let cancel = Cancel::default();
        // Start in the requested mode, as if its key had been pressed.
        if let Some(mode) = options.start_mode {
            let _ = tx_controls.send(MediaControl::SetCharMap(mode));
        }
        let wiring = Wiring {
            tx_controls: tx_controls.clone(),
            rx_controls,
            embed: terminal::Embed {
                layout: Arc::clone(&layout),
                commands: rx_commands,
                output_lock: Arc::clone(&output_lock),
            },
            status: Arc::clone(&status),
            cancel: cancel.clone(),
        };
        let thread = {
            let options = options.clone();
            let lifecycle = Arc::clone(&lifecycle);
            thread::spawn(move || {
                let lifecycle = Finish(lifecycle);
                if let Err(error) = run_playback(source, &options, wiring) {
                    lifecycle.0.fail(error);
                }
            })
        };
        Player {
            controls: tx_controls,
            commands: tx_commands,
            output_lock,
            layout,
            status,
            lifecycle,
            cancel,
            thread: Some(thread),
        }
    }

    fn send(&self, control: MediaControl) {
        let _ = self.controls.send(control);
    }

    fn command(&self, command: terminal::Command) {
        let _ = self.commands.send(command);
    }

    /// Pauses, or resumes if paused.
    pub fn toggle_pause(&self) {
        self.send(MediaControl::PauseContinue);
    }
    /// Pauses (does nothing when already paused).
    pub fn pause(&self) {
        self.send(MediaControl::SetPaused(true));
    }
    /// Resumes (does nothing when already playing).
    pub fn resume(&self) {
        self.send(MediaControl::SetPaused(false));
    }
    /// Seeks forward (positive) or back (negative) by `seconds`.
    pub fn seek_by(&self, seconds: f64) {
        if seconds.is_finite() {
            self.send(MediaControl::Seek(seconds));
        }
    }
    /// Seeks to `seconds` from the start.
    pub fn seek_to(&self, seconds: f64) {
        if seconds.is_finite() {
            self.send(MediaControl::SeekAbsolute(seconds.max(0.0)));
        }
    }
    /// Seeks to a fraction of the length (0.0 start, 1.0 end): for a scrub bar.
    pub fn seek_to_fraction(&self, fraction: f64) {
        if fraction.is_nan() {
            return;
        }
        let fraction = fraction.clamp(0.0, 1.0);
        // One position in seconds for both picture and sound: a percentage
        // each of its own length (mpv's and the video stream's differ a
        // little) put them seconds apart.
        match self.status.duration() {
            Some(d) => self.send(MediaControl::SeekAbsolute(d.as_secs_f64() * fraction)),
            None => self.send(MediaControl::SeekPercent(fraction)),
        }
    }
    /// Sets the volume in percent (100: the media's own level).
    pub fn set_volume(&self, percent: f64) {
        if percent.is_finite() {
            self.send(MediaControl::SetVolume(percent));
        }
    }
    /// Raises the volume a step.
    pub fn volume_up(&self) {
        self.send(MediaControl::VolumeUp);
    }
    /// Lowers the volume a step.
    pub fn volume_down(&self) {
        self.send(MediaControl::VolumeDown);
    }
    /// Mutes, or unmutes.
    pub fn toggle_mute(&self) {
        self.send(MediaControl::MuteUnmute);
    }
    /// Changes the speed by `delta` (for example 0.25 faster, -0.1 slower).
    pub fn adjust_speed(&self, delta: f64) {
        if delta.is_finite() {
            self.send(MediaControl::AdjustSpeed(delta));
        }
    }
    /// Plays at normal speed again.
    pub fn reset_speed(&self) {
        self.send(MediaControl::ResetSpeed);
    }
    /// Switches display mode, as keys 0-9 do (see [`modes`]).
    pub fn set_mode(&self, mode: u32) {
        self.send(MediaControl::SetCharMap(mode));
    }
    /// Draws in grayscale, or in color.
    pub fn set_gray(&self, gray: bool) {
        self.command(terminal::Command::SetGrayscale(gray));
    }
    /// Shows or hides subtitles.
    pub fn toggle_subtitles(&self) {
        self.command(terminal::Command::ToggleSubtitles);
    }
    /// Switches to the next subtitle track.
    pub fn cycle_subtitles(&self) {
        self.command(terminal::Command::CycleSubtitles);
    }
    /// Changes the layout; takes effect at once: no frame made for the old
    /// layout is written afterwards, so the host can draw straight away.
    ///
    /// Takes the output lock first: a frame being written right now
    /// finishes before the change, and any frame written after checks the
    /// new version, so nothing made for the old layout lands later (not
    /// even after `stop`). So don't call this while holding the output
    /// lock yourself.
    fn update_layout(&self, change: impl FnOnce(&mut terminal::Layout)) {
        let _output = self.output_lock();
        let mut layout = self
            .layout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        change(&mut layout);
        layout.version += 1;
    }
    /// Moves or resizes the video (a terminal resize, a layout change,
    /// fullscreen). Clearing cells the video no longer covers is up to the
    /// host; the video draws in full into the new rectangle.
    pub fn set_viewport(&self, viewport: Rect) {
        self.update_layout(|layout| layout.viewport = viewport);
    }
    /// Draws the next frame in full: call it after clearing or repainting
    /// the screen yourself (the video otherwise sends only what changed).
    pub fn redraw(&self) {
        self.update_layout(|_| {});
    }
    /// Declares the areas the host draws over the video (menus, popups);
    /// the video leaves those cells alone. Replaces the previous set; pass
    /// an empty slice when they close.
    pub fn set_overlays(&self, overlays: &[Rect]) {
        self.update_layout(|layout| layout.overlays = overlays.to_vec());
    }
    /// Hold this while writing to the terminal yourself, so your output and
    /// the video's never interleave. Keep it short: frames wait meanwhile.
    /// Don't call the layout methods (`set_viewport`, `set_overlays`,
    /// `redraw`, `stop`) while holding it: they take it too.
    pub fn output_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.output_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    /// The same lock as a handle the host can keep, for when it needs to
    /// hold the lock while borrowing its own state mutably to draw.
    pub fn output_lock_handle(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.output_lock)
    }

    /// Where playback is: state, position and length (for a scrub bar).
    pub fn status(&self) -> Status {
        let finished = self.lifecycle.finished.load(Ordering::Acquire);
        let error = self.lifecycle.error.lock().ok().and_then(|e| e.clone());
        let state = if let Some(error) = error {
            State::Failed(error.to_string())
        } else if finished {
            State::Finished
        } else if self.status.has_ended() {
            State::Ended
        } else if !self.status.has_started() {
            State::Loading
        } else if self.status.is_paused() {
            State::Paused
        } else {
            State::Playing
        };
        let duration = self.status.duration();
        // The clock can run a little past the end.
        let position = self.status.position();
        Status {
            state,
            position: duration.map_or(position, |end| position.min(end)),
            duration,
        }
    }

    /// Whether playback has finished (stopped, ended with `auto_exit`, or failed).
    pub fn is_finished(&self) -> bool {
        self.lifecycle.finished.load(Ordering::Acquire)
    }

    /// Stops playback. Returns at once, and nothing more is drawn after it
    /// returns, so the host can reuse the screen (or start another player)
    /// straight away; [`Player::wait`] waits for the threads to end. While the
    /// media is still opening, it gives that up (and ends yt-dlp).
    pub fn stop(&self) {
        self.cancel.cancel();
        self.update_layout(|layout| layout.stopped = true);
        self.send(MediaControl::Exit);
    }

    /// Waits until playback has finished; returns why it failed, if it did.
    pub fn wait(mut self) -> Result<(), MyError> {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        match self.lifecycle.error.lock().ok().and_then(|e| e.clone()) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_invalid_frame_rate_fails() {
        for fps in [0.0, -5.0, f64::NAN, f64::INFINITY] {
            let options = Options {
                fps: Some(fps),
                ..Default::default()
            };
            let player = Player::start("video.mp4", &options, Rect::default());
            let error = player.wait().unwrap_err().to_string();
            assert!(error.contains("invalid frame rate"), "{error}");
        }
    }

    #[test]
    fn test_panic_finishes_playback_with_an_error() {
        let lifecycle = Arc::new(Lifecycle::default());
        let finish = Finish(Arc::clone(&lifecycle));
        let thread = thread::spawn(move || {
            let _finish = finish;
            panic!("on purpose");
        });
        assert!(thread.join().is_err());
        assert!(lifecycle.finished.load(Ordering::Acquire));
        assert!(lifecycle.error.lock().unwrap().is_some());
    }

    #[test]
    fn test_sound_that_never_closes_is_left_behind() {
        let mut threads = MediaProcessor::new(2, &Cancel::default());
        threads.handles.push(thread::spawn(|| Ok(())));
        threads.audio = Some(thread::spawn(|| {
            thread::sleep(Duration::from_secs(60));
            Ok(())
        }));
        let started = std::time::Instant::now();
        assert!(threads.join_threads().is_ok());
        assert!(started.elapsed() < Duration::from_secs(10));

        let mut threads = MediaProcessor::new(1, &Cancel::default());
        threads.audio = Some(thread::spawn(|| Err(MyError::Audio("no sound".into()))));
        assert!(threads.join_threads().is_err());
    }

    #[test]
    fn test_missing_file_fails_once() {
        let player = Player::start("/no/such/file.mp4", &Options::default(), Rect::default());
        while !player.is_finished() {
            thread::sleep(Duration::from_millis(5));
        }
        let State::Failed(message) = player.status().state else {
            panic!("{:?}", player.status());
        };
        // The reason, without the kind of error repeated in front of it.
        assert_eq!(message.matches("Application error").count(), 1, "{message}");
        assert_eq!(player.wait().unwrap_err().to_string(), message);
    }
}
