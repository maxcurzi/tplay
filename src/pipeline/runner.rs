//! The `runner` module contains the Runner struct and related functionality to control and run
//! ASCII animations.
//!
//! The `Runner` struct is responsible for handling the image pipeline, processing frames, managing
//! playback state, and controlling the frame rate. It also handles commands for pausing/continuing,
//! resizing, and changing character maps during playback.
use super::{
    frames::FrameIterator,
    image_pipeline::{BlockMode, ImagePipeline},
};
use crate::{
    DEFAULT_TERMINAL_SIZE, Frame, Picture, StringInfo, TimedFrame,
    common::{
        errors::MyError,
        sync::{PlaybackClock, PlaybackStatus, duration_from_secs},
    },
    msg::broker::Control as MediaControl,
    pipeline::char_maps::*,
};
use crossbeam_channel::{Receiver, SendTimeoutError, Sender};
use crossterm::terminal;
use image::DynamicImage;
use std::{sync::Arc, thread, time::Duration};

/// How long the clock can take to follow a jump.
const CLOCK_FOLLOWS: Duration = Duration::from_millis(250);

/// Represents the playback state of the Runner.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum State {
    /// The Runner is currently reading and processing new  frames.
    Running,
    /// The Runner does not process new frames, but can update the terminal by processing the last
    /// frame again if charset or dimension change.
    Paused,
    /// The Runner was stopped by a command and will cease processing frames, and eventually exit.
    Stopped,
}

/// The `Runner` struct handles the image pipeline, processing frames, managing playback state, and
/// controlling the frame rate. It also handles commands for pausing/continuing, resizing, and
/// changing character maps during playback.
pub struct Runner {
    /// The image pipeline responsible for processing images.
    pipeline: ImagePipeline,
    /// The FrameIterator that handles iterating through frames.
    media: FrameIterator,
    /// The current playback state of the Runner.
    state: State,
    /// A channel for receiving processed frames as strings.
    tx_frames: Sender<Option<TimedFrame>>,
    /// A channel for sending control commands to the Runner.
    /// A channel for sending control events to the media processing thread.
    rx_controls: Receiver<Control>,
    /// A collection of character maps available for the image pipeline.
    tx_control: Sender<MediaControl>,
    char_maps: Vec<Vec<char>>,
    /// The last frame that was processed by the Runner.
    last_frame: Option<DynamicImage>,
    /// Runner options
    runner_options: RunnerOptions,
    playback_clock: Option<Arc<PlaybackClock>>,
    /// The picture was far ahead of the sound, and has been taken back.
    sought_back: bool,
    /// The last picture has been shown.
    ended: bool,
    /// Where the sound was, after that. (A jump concerns both. When this runner gets to
    /// it, the clock may have been moved already.)
    sound_at: Option<Duration>,
    /// When the last jump was done.
    jumped_at: Option<std::time::Instant>,
    /// Source media dimensions for aspect ratio preservation
    source_dimensions: Option<(u32, u32)>,
    /// Whether the source is a network stream (affects sync behavior)
    is_streaming: bool,
    /// When the audio clock was last pulled back to the video position, so a
    /// stream that can't keep up doesn't stutter the audio every iteration.
    last_audio_resync: Option<std::time::Instant>,
    /// Where playback is, for a host program (see `set_status`).
    status: Option<Arc<PlaybackStatus>>,
    /// Cells a picture covers in pixel mode (columns, rows).
    picture_cells: (u16, u16),
    /// Size of the area to draw into, in columns and rows.
    area: (u16, u16),
    /// Its size in characters (for padding output): fewer than its columns with
    /// a custom char map of wide characters (`w_mod`).
    terminal_cols: u32,
    terminal_rows: u32,
    /// Index of the char map in use (0: the custom one).
    char_map_index: usize,
}

pub struct RunnerOptions {
    /// The target frames per second (frame rate) for the Runner.
    pub fps: f64,
    /// The width modifier (use 2 for emojis).
    pub w_mod: u32,
    /// loop_playback back to the first frame after iterating through frames.
    pub loop_playback: bool,
    /// Exit automatically when the media ends
    pub auto_exit: bool,
    /// Preserve source aspect ratio (accounting for terminal character shape)
    pub preserve_aspect_ratio: bool,
}
/// Enum representing the different control commands that can be sent to the Runner.
#[derive(Debug, PartialEq)]
pub enum Control {
    /// Command to toggle between pause and continue playback.
    PauseContinue,
    /// Command to pause (true) or resume (false), whatever the state is now.
    SetPaused(bool),
    /// Replay the image pipeline
    Replay,
    /// Command to stop the playback and exit the Runner.
    Exit,
    /// Command to set the character map used by the image pipeline.
    /// The argument represents the index of the desired character map.
    SetCharMap(u32),
    /// Command to resize the target resolution of the image pipeline.
    /// The arguments represent the new target width and height, respectively.
    Resize(u16, u16),
    /// Command to seek forward or backward by the specified number of seconds.
    /// Positive values seek forward, negative values seek backward.
    Seek(f64),
    /// Command to seek to an absolute position in seconds.
    SeekAbsolute(f64),
    /// Command to seek to a percentage of the total duration (0.0 to 1.0).
    SeekPercent(f64),
}

impl Runner {
    /// Initializes a new Runner instance.
    ///
    /// # Arguments
    ///
    /// * `pipeline` - The image pipeline responsible for processing images.
    /// * `media` - The FrameIterator that handles iterating through frames.
    /// * `fps` - The target frames per second (frame rate) for the Runner.
    /// * `tx_frames` - A channel for receiving processed frames as strings.
    /// * `rx_controls` - A channel for sending control commands to the Runner.
    /// * `tx_controls` - A channel for sending control events to the media processing thread.
    /// * `w_mod` - The width modifier (use 2 for emojis).
    /// * `loop_playback` - Flags whether the runner will loop round after processing all frames.
    pub fn new(
        pipeline: ImagePipeline,
        media: FrameIterator,
        tx_frames: Sender<Option<TimedFrame>>,
        rx_controls: Receiver<Control>,
        tx_control: Sender<MediaControl>,
        runner_options: RunnerOptions,
        playback_clock: Option<Arc<PlaybackClock>>,
    ) -> Self {
        let source_dimensions = media.dimensions();
        let is_streaming = media.is_streaming();
        let char_maps: Vec<Vec<char>> = vec![
            pipeline.char_map.clone(),
            CHARS1.to_string().chars().collect(),
            CHARS2.to_string().chars().collect(),
            // 3-5: block modes of rising resolution: one, two and six pixels per cell.
            SOLID.to_string().chars().collect(), // 3: full block
            HALFBLOCK.to_string().chars().collect(), // 4: half blocks (1x2 pixels per cell)
            SEXTANT.to_string().chars().collect(), // 5: sextants (2x3 pixels per cell)
            GRADIENT.to_string().chars().collect(),
            BLACKWHITE.to_string().chars().collect(),
            BW_DOTTED.to_string().chars().collect(),
            BRAILLE.to_string().chars().collect(),
        ];
        Self {
            pipeline,
            media,
            state: State::Running,
            tx_frames,
            rx_controls,
            tx_control,
            char_maps,
            last_frame: None,
            runner_options,
            playback_clock,
            sought_back: false,
            ended: false,
            sound_at: None,
            jumped_at: None,
            source_dimensions,
            is_streaming,
            last_audio_resync: None,
            status: None,
            picture_cells: (1, 1),
            area: (
                DEFAULT_TERMINAL_SIZE.0 as u16,
                DEFAULT_TERMINAL_SIZE.1 as u16,
            ),
            terminal_cols: DEFAULT_TERMINAL_SIZE.0,
            terminal_rows: DEFAULT_TERMINAL_SIZE.1,
            char_map_index: 0,
        }
    }

    /// The main function responsible for running the animation.
    ///
    /// It processes control commands, updates the state of the Runner, processes frames, and sends
    /// the resulting ASCII strings to the string buffer.
    ///
    /// # Returns
    ///
    /// An empty Result.
    pub fn run(
        &mut self,
        barrier: std::sync::Arc<std::sync::Barrier>,
        allow_frame_skip: bool,
    ) -> Result<(), MyError> {
        barrier.wait();
        let mut time_count = std::time::Instant::now();
        // make sure the first frame is shown immediately
        time_count -= self.target_frame_duration();

        // The picture has to be redrawn (for a new size or mode), also when it
        // stands still: paused, ended, or an image.
        let mut refresh_pending = false;

        while self.state != State::Stopped {
            let frame_needs_refresh = self.process_control_commands();
            refresh_pending |= frame_needs_refresh;
            refresh_pending &= self.last_frame.is_some();
            self.publish_status();

            // While paused, draw only when asked to (a resize, a mode change, a
            // seek): the picture doesn't change, so sending it again each frame
            // only costs (in pixel mode, a whole picture to the terminal each
            // time). The pacing clock waits too, so resuming doesn't count the
            // paused time as frames to skip.
            let (should_process_frame, frames_to_skip) = if self.state == State::Paused {
                time_count = std::time::Instant::now();
                (frame_needs_refresh, 0)
            } else if self.playback_clock.is_some() {
                self.should_process_frame_synced()
            } else {
                self.should_process_frame(&mut time_count)
            };

            // Paused, the picture can be a frame ahead of the audio for good, so
            // don't leave the redraw to the clock.
            if should_process_frame || (refresh_pending && self.state == State::Paused) {
                if frames_to_skip > 0 && allow_frame_skip {
                    self.media.skip_frames(frames_to_skip);
                }
                let frame = self.get_current_frame();
                if let Some(status) = self.status.as_ref().filter(|_| frame.is_some()) {
                    status.set_started();
                }
                if self.state == State::Running {
                    self.ended = frame.is_none();
                }
                if let Some(status) = self
                    .status
                    .as_ref()
                    .filter(|_| self.state == State::Running)
                {
                    status.set_ended(frame.is_none() && self.media.is_at_end());
                }

                if self.runner_options.loop_playback && frame.is_none() {
                    // make sure the first frame on replay is shown immediately
                    time_count -= self.target_frame_duration();
                    // send command to broker to replay
                    self.send_control(MediaControl::Replay)?;
                } else if frame.is_none() && self.runner_options.auto_exit {
                    // end of media: ask broker to exit and stop this runner.
                    let _ = self.send_control(MediaControl::Exit);
                    self.state = State::Stopped;
                    // non inviare altri frame
                    continue;
                }

                // Hand the frame over, waiting for the terminal to take it.
                // (Dropping it whenever the terminal was still busy with the
                // previous one made frames go missing at random: visible
                // judder.) Wait at most two frames, so a terminal that can't
                // keep up doesn't hold up pause, seek or quit for long.
                if let Some(string_info) =
                    self.process_current_frame(frame.as_ref(), refresh_pending)
                {
                    let due = self.frame_due();
                    // Behind the audio: don't wait for a busy terminal, drop the
                    // frame so the picture can catch up.
                    let wait = if self.state == State::Running && self.frames_behind() > 1 {
                        Duration::ZERO
                    } else {
                        self.frame_handoff_wait()
                    };
                    let sent = self.tx_frames.send_timeout(Some((string_info, due)), wait);
                    // The terminal was busy: try again. (Not if it is gone.)
                    refresh_pending &= matches!(sent, Err(SendTimeoutError::Timeout(_)));
                } else {
                    refresh_pending = false;
                }
            } else {
                thread::yield_now();
            }
        }
        Ok(())
    }

    /// How many frames the picture is behind the audio clock (0 without audio).
    fn frames_behind(&self) -> i64 {
        self.playback_clock.as_ref().map_or(0, |clock| {
            // In seconds first, as `should_process_frame_synced` does.
            let behind = clock.get_position().as_secs_f64()
                - self.media.position_secs(self.runner_options.fps);
            (behind * self.runner_options.fps).max(0.0) as i64
        })
    }

    /// How long to wait for the terminal to take a frame: two frame periods,
    /// between 20 and 100 ms.
    fn frame_handoff_wait(&self) -> Duration {
        let two_frames = 2.0 / self.runner_options.fps.max(1.0);
        Duration::from_secs_f64(two_frames.clamp(0.020, 0.100))
    }

    /// Processes the given frame using the image pipeline and converts the processed image to an
    /// ASCII string representation.
    ///
    /// # Arguments
    ///
    /// * `frame` - A reference to the DynamicImage to be processed.
    ///
    /// # Returns
    ///
    /// A Result containing a tuple of the ASCII string representation of the processed image and
    /// the RGB data of the processed image.
    fn process_frame(&mut self, frame: &DynamicImage) -> Result<Frame, MyError> {
        let procimage = self.pipeline.resize(frame)?;
        let rgb_image = procimage.into_rgb8();
        let (width, height) = (rgb_image.width(), rgb_image.height());
        let rgb_info = rgb_image.into_raw();

        if self.pipeline.block_mode == BlockMode::Pixels {
            let (cols, rows) = self.picture_cells;
            return Ok(Frame::Pixels(Picture {
                width,
                height,
                rgb: rgb_info,
                cols,
                rows,
            }));
        }
        Ok(Frame::Cells(self.cells_from_rgb(rgb_info, width, height)))
    }

    /// Turns a resized frame into character cells for the current mode.
    fn cells_from_rgb(&mut self, rgb_info: Vec<u8>, width: u32, height: u32) -> StringInfo {
        match self.pipeline.block_mode {
            BlockMode::Half => {
                let (ascii, rgb_data) = self
                    .pipeline
                    .to_half_blocks_from_rgb(&rgb_info, width, height);
                let (ascii, rgb_data) =
                    self.pad_to_terminal_halfblock(ascii, rgb_data, width, height / 2);
                return (ascii, rgb_data);
            }
            BlockMode::Sextant => {
                let (ascii, rgb_data) =
                    self.pipeline.to_sextants_from_rgb(&rgb_info, width, height);
                let (ascii, rgb_data) =
                    self.pad_to_terminal_halfblock(ascii, rgb_data, width / 2, height / 3);
                return (ascii, rgb_data);
            }
            BlockMode::None | BlockMode::Pixels => {}
        }

        let ascii = self.pipeline.to_ascii_from_rgb(&rgb_info, width, height);

        let (ascii, rgb_info) = self.pad_to_terminal(ascii, rgb_info);
        (ascii, rgb_info)
    }

    /// Pads each row of the ASCII output to the terminal width with spaces,
    /// and adds blank rows to fill the terminal height. This is necessary when
    /// preserving aspect ratio produces an image smaller than the terminal,
    /// because the terminal draw relies on line-wrapping at exactly the
    /// terminal width.
    fn pad_to_terminal(&self, ascii: String, rgb: Vec<u8>) -> (String, Vec<u8>) {
        let img_w = self.pipeline.target_resolution.0 as usize;
        let img_h = self.pipeline.target_resolution.1 as usize;
        let term_w = self.terminal_cols as usize;
        let term_h = self.terminal_rows as usize;

        if img_w == term_w && img_h == term_h {
            return (ascii, rgb);
        }

        let x_offset = (term_w.saturating_sub(img_w)) / 2;
        let y_offset = (term_h.saturating_sub(img_h)) / 2;

        let mut padded_ascii = String::with_capacity(term_w * term_h);
        let mut padded_rgb = Vec::with_capacity(term_w * term_h * 3);
        // Rows are cut at fixed widths, so drop any line breaks (--new-lines);
        // they have no colors of their own.
        let ascii_chars: Vec<char> = ascii.chars().filter(|c| *c != '\r' && *c != '\n').collect();

        for row in 0..term_h {
            let img_row = row.wrapping_sub(y_offset);
            if row >= y_offset && img_row < img_h {
                let start = img_row * img_w;
                let end = (start + img_w).min(ascii_chars.len());
                let written = end - start;
                // Left padding
                for _ in 0..x_offset {
                    padded_ascii.push(' ');
                    padded_rgb.extend_from_slice(&[0, 0, 0]);
                }
                // Image content
                padded_ascii.extend(&ascii_chars[start..end]);
                padded_rgb.extend_from_slice(&rgb[start * 3..end * 3]);
                // Right padding
                for _ in (x_offset + written)..term_w {
                    padded_ascii.push(' ');
                    padded_rgb.extend_from_slice(&[0, 0, 0]);
                }
            } else {
                // Blank row
                for _ in 0..term_w {
                    padded_ascii.push(' ');
                    padded_rgb.extend_from_slice(&[0, 0, 0]);
                }
            }
        }

        (padded_ascii, padded_rgb)
    }

    /// Pads half-block output to the terminal dimensions.
    /// Half-block RGB data uses 6 bytes per cell (fg_rgb + bg_rgb).
    fn pad_to_terminal_halfblock(
        &self,
        ascii: String,
        rgb: Vec<u8>,
        img_w: u32,
        img_h: u32,
    ) -> (String, Vec<u8>) {
        let img_w = img_w as usize;
        let img_h = img_h as usize;
        let term_w = self.terminal_cols as usize;
        let term_h = self.terminal_rows as usize;

        if img_w == term_w && img_h == term_h {
            return (ascii, rgb);
        }

        let x_offset = (term_w.saturating_sub(img_w)) / 2;
        let y_offset = (term_h.saturating_sub(img_h)) / 2;

        let mut padded_ascii = String::with_capacity(term_w * term_h);
        let mut padded_rgb = Vec::with_capacity(term_w * term_h * 6);
        // Rows are cut at fixed widths, so drop any line breaks (--new-lines);
        // they have no colors of their own.
        let ascii_chars: Vec<char> = ascii.chars().filter(|c| *c != '\r' && *c != '\n').collect();

        for row in 0..term_h {
            let img_row = row.wrapping_sub(y_offset);
            if row >= y_offset && img_row < img_h {
                let start = img_row * img_w;
                let end = (start + img_w).min(ascii_chars.len());
                let written = end - start;
                // Left padding
                for _ in 0..x_offset {
                    padded_ascii.push(' ');
                    padded_rgb.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
                }
                // Image content
                padded_ascii.extend(&ascii_chars[start..end]);
                padded_rgb.extend_from_slice(&rgb[start * 6..end * 6]);
                // Right padding
                for _ in (x_offset + written)..term_w {
                    padded_ascii.push(' ');
                    padded_rgb.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
                }
            } else {
                // Blank row
                for _ in 0..term_w {
                    padded_ascii.push(' ');
                    padded_rgb.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
                }
            }
        }

        (padded_ascii, padded_rgb)
    }

    /// Processes control commands from the commands buffer and updates the Runner state and
    /// other properties accordingly.
    ///
    /// # Returns
    ///
    /// A boolean indicating if the frame needs to be refreshed.
    fn process_control_commands(&mut self) -> bool {
        let mut needs_refresh = false;

        // If we have control events, process them
        while let Ok(control) = self.rx_controls.recv_timeout(Duration::from_millis(1)) {
            // Starting over brings new frames by itself. (An image that loops does
            // so all the time, and would be drawn again each time.)
            needs_refresh |= !matches!(control, Control::Replay);
            let is_jump = matches!(
                control,
                Control::Seek(_) | Control::SeekAbsolute(_) | Control::SeekPercent(_)
            );
            match control {
                Control::PauseContinue => self.set_paused(self.state == State::Running),
                Control::SetPaused(paused) => self.set_paused(paused),
                Control::Exit => self.state = State::Stopped,
                Control::Resize(width, height) => {
                    self.resize_pipeline(width, height);
                }
                Control::Replay => {
                    self.replay_pipeline();
                }
                Control::SetCharMap(char_map) => {
                    self.set_char_map(char_map);
                }
                Control::Seek(seconds) => {
                    self.seek_media(seconds);
                }
                Control::SeekAbsolute(seconds) => {
                    self.seek_media_absolute(seconds);
                }
                Control::SeekPercent(pct) => {
                    if let Some(duration) = self.media.duration_secs() {
                        self.seek_media_absolute(duration * pct);
                    }
                }
            }
            if is_jump {
                // (Only now: from a slow server, the jump itself can take longer than the
                // clock.)
                self.jumped_at = Some(std::time::Instant::now());
            }
        }
        needs_refresh
    }

    /// Pauses or resumes, unless stopped.
    fn set_paused(&mut self, paused: bool) {
        if self.state != State::Stopped {
            self.state = if paused {
                State::Paused
            } else {
                State::Running
            };
        }
    }

    /// The terminal's character size in pixels (8x16 if it doesn't say).
    fn font_pixels() -> (u32, u32) {
        if let Ok(ws) = terminal::window_size()
            && ws.width > 0
            && ws.height > 0
            && ws.columns > 0
            && ws.rows > 0
        {
            return (
                (ws.width / ws.columns).max(1) as u32,
                (ws.height / ws.rows).max(1) as u32,
            );
        }
        (8, 16)
    }

    /// Resizes the image pipeline's target resolution based on the provided width and height.
    ///
    /// # Arguments
    ///
    /// * `width` - The new target width.
    /// * `height` - The new target height.
    /// Detect the actual character cell aspect ratio from the terminal's pixel
    /// dimensions. Falls back to 2.0 (a typical monospace default) when pixel
    /// info is unavailable.
    fn char_aspect_ratio() -> f64 {
        if let Ok(ws) = terminal::window_size() {
            if ws.width > 0 && ws.height > 0 && ws.columns > 0 && ws.rows > 0 {
                let cell_w = ws.width as f64 / ws.columns as f64;
                let cell_h = ws.height as f64 / ws.rows as f64;
                if cell_w > 0.0 {
                    return cell_h / cell_w;
                }
            }
        }
        2.0
    }

    fn resize_pipeline(&mut self, width: u16, height: u16) {
        self.area = (width, height);
        // The width modifier is for the custom char map; the built-in ones are
        // all one column wide.
        let char_width =
            if self.char_map_index == 0 && self.pipeline.block_mode != BlockMode::Pixels {
                self.runner_options.w_mod.max(1)
            } else {
                1
            };
        let term_w = width as u32 / char_width;
        let term_h = height as u32;
        self.terminal_cols = term_w;
        self.terminal_rows = term_h;

        let (target_w, target_h) = if self.runner_options.preserve_aspect_ratio {
            if let Some((src_w, src_h)) = self.source_dimensions {
                // Wide characters are less tall for their width.
                let char_ar = Self::char_aspect_ratio() / char_width as f64;
                let src_w = src_w as f64;
                let src_h = src_h as f64;
                let tw = term_w as f64;
                let th = term_h as f64;

                let scale_w = tw / src_w;
                let scale_h = (th * char_ar) / src_h;
                let scale = scale_w.min(scale_h);

                let display_w = (src_w * scale).round().max(1.0) as u32;
                let display_h = (src_h * scale / char_ar).round().max(1.0) as u32;

                (display_w.min(term_w), display_h.min(term_h))
            } else {
                (term_w, term_h)
            }
        } else {
            (term_w, term_h)
        };

        if self.pipeline.block_mode == BlockMode::Pixels {
            // A real picture: as many pixels as the cells hold (the terminal
            // scales it to them), up to 1280x720 and the source's own size.
            self.picture_cells = (target_w as u16, target_h as u16);
            let (font_w, font_h) = Self::font_pixels();
            let (mut w, mut h) = (target_w * font_w, target_h * font_h);
            let (max_w, max_h) = match self.source_dimensions {
                Some((sw, sh)) => (sw.min(1280), sh.min(720)),
                None => (1280, 720),
            };
            let scale = (max_w as f64 / w as f64)
                .min(max_h as f64 / h as f64)
                .min(1.0);
            w = ((w as f64 * scale) as u32).max(2) & !1;
            h = ((h as f64 * scale) as u32).max(2) & !1;
            let _ = self.pipeline.set_target_resolution(w, h);
            self.media
                .set_output_size(w, h, self.pipeline.smooth_resize);
            if self.last_frame.is_some() {
                self.last_frame = self.media.reconvert_last().or(self.last_frame.take());
            }
            return;
        }

        // Block modes draw several pixels per cell (1x2 half blocks, 2x3 sextants).
        let (px_w, px_h) = self.pipeline.block_mode.cell_pixels();
        let (target_w, target_h) = (target_w * px_w, target_h * px_h);
        let _ = self.pipeline.set_target_resolution(target_w, target_h);
        // Have the decoder produce frames at exactly this size.
        self.media
            .set_output_size(target_w, target_h, self.pipeline.smooth_resize);
        // The last frame (shown again while paused) was scaled for the old size.
        if self.last_frame.is_some() {
            self.last_frame = self.media.reconvert_last().or(self.last_frame.take());
        }
    }

    /// Sets the character map for the image pipeline based on the provided index.
    ///
    /// # Arguments
    ///
    /// * `char_map` - The index of the character map to use.
    fn set_char_map(&mut self, char_map: u32) {
        if char_map == crate::modes::PIXELS {
            self.pipeline.block_mode = BlockMode::Pixels;
            self.resize_pipeline(self.area.0, self.area.1);
            return;
        }
        let idx = (char_map % self.char_maps.len() as u32) as usize;
        self.char_map_index = idx;
        self.pipeline.char_map = self.char_maps[idx].clone();
        self.pipeline.block_mode = match idx {
            4 => BlockMode::Half,
            5 => BlockMode::Sextant,
            _ => BlockMode::None,
        };
        // With only two characters, dark scenes would be all black.
        self.pipeline.follow_brightness = matches!(idx, 7 | 8);
        self.pipeline.rebuild_lut();

        // Re-trigger resize so the block mode's pixels per cell are applied (or reverted)
        self.resize_pipeline(self.area.0, self.area.1);
    }

    /// Determines if a frame should be processed based on the current time and the Runner's state.
    ///
    /// # Arguments
    ///
    /// * `time_count` - A mutable reference to the time counter used for frame rate control.
    ///
    /// # Returns
    ///
    /// A tuple containing a boolean indicating whether a frame should be processed, and the number
    /// of frames to skip if we are behind schedule.
    fn should_process_frame(&self, time_count: &mut std::time::Instant) -> (bool, usize) {
        let (time_to_send_next_frame, frames_to_skip) = self.time_to_send_next_frame(time_count);

        if time_to_send_next_frame && (self.state == State::Running || self.state == State::Paused)
        {
            (true, frames_to_skip)
        } else {
            (false, 0)
        }
    }

    fn should_process_frame_synced(&mut self) -> (bool, usize) {
        let clock = match &self.playback_clock {
            Some(c) => c,
            None => return (false, 0),
        };

        if clock.is_paused() && self.state == State::Running {
            return (false, 0);
        }

        // The sound can go on. There is nothing to look for further on.
        if self.ended && self.media.is_at_end() {
            let sound_at = clock.get_position();
            // A jump that waits here may have moved the sound already: it counts from
            // where the sound was before. (This hears of it first.)
            // And the clock follows a jump only a little later.
            let follows = self
                .jumped_at
                .is_some_and(|at| at.elapsed() < CLOCK_FOLLOWS);
            if self.rx_controls.is_empty() && !follows {
                self.sound_at = Some(sound_at);
            }
            thread::sleep(Duration::from_millis(5));
            return (true, 0);
        }

        let audio_pos = clock.get_position();
        let target_frame = (audio_pos.as_secs_f64() * self.runner_options.fps) as i64;

        // Get actual current frame position from the media decoder
        // In seconds, then this runner's frames: the decoder's frame count
        // can use another rate than this runner's (a file's average and
        // nominal frame rates differ), which drifts apart further in.
        let current_frame = (self.media.position_secs(self.runner_options.fps)
            * self.runner_options.fps)
            .round() as i64;

        // Calculate diff: Target - Current
        // If diff > 0: We are BEHIND (Audio is at 100, Video at 90) -> Need to catch up
        // If diff < 0: We are AHEAD (Audio at 90, Video at 100) -> Need to wait
        let frame_diff = target_frame - current_frame;

        // Video is AHEAD of Audio (frame_diff < 0)
        if frame_diff < 0 {
            let max_lead_frames = (2.0 * self.runner_options.fps) as i64;
            // Once: it may be that there is no picture that early.
            if frame_diff < -max_lead_frames && !std::mem::replace(&mut self.sought_back, true) {
                self.media.seek_to_seconds(
                    target_frame.max(0) as f64 / self.runner_options.fps,
                    self.runner_options.fps,
                );
                return (true, 0);
            }
            // Just wait for audio to catch up, if there is more to come.
            return (self.media.ends_before_next(), 0);
        }

        self.sought_back = false;

        // Video is BEHIND Audio (frame_diff > 0)
        if frame_diff == 0 {
            // Perfect sync, process 1 frame (which advances us to +1)
            return (true, 0);
        }

        // If we are behind...

        // Threshold for using "skip" (grab without decode) vs "seek"
        // skip is fast for small gaps. seek is constant time but imprecise/heavy.
        // For streams, always skip (seeking doesn't work on HLS).
        let skip_limit = if self.is_streaming {
            i64::MAX
        } else {
            (2.0 * self.runner_options.fps) as i64
        };

        if frame_diff > skip_limit {
            // Too far behind, use seek
            self.media.seek_to_seconds(
                target_frame.max(0) as f64 / self.runner_options.fps,
                self.runner_options.fps,
            );
            return (true, 0);
        }

        if self.is_streaming && frame_diff > 1 {
            // A rate-limited stream can't be decoded much faster than
            // realtime, so a large gap will never close by skipping. Pull the
            // audio back to the video instead of freezing the picture.
            if frame_diff > (2.0 * self.runner_options.fps) as i64 {
                self.resync_audio_to_video(Duration::from_secs(2));
                return (true, 0);
            }
            // For streams, skip frames directly here (not gated by the
            // allow_frame_skip CLI flag) so we discard them silently
            // instead of playing them in fast-forward. Cap per iteration
            // to avoid blocking too long on network reads.
            let skip = ((frame_diff as usize) - 1).min((self.runner_options.fps as usize).max(1));
            self.media.skip_frames(skip);
            // Display the frame we landed on: showing nothing while catching
            // up leaves the picture frozen with the audio still playing.
            return (true, 0);
        }

        // Small gap: Skip 'frame_diff' frames.
        (true, frame_diff as usize)
    }

    /// After a seek, forgets the last frame. While paused, decodes the frame
    /// there instead, so the picture shows the new position (otherwise it stays
    /// as it was until playback resumes). Past the end there is none: the old one
    /// stays, to be drawn again after a resize.
    fn show_seek_target_if_paused(&mut self) {
        let previous = self.last_frame.take();
        if self.state == State::Paused {
            self.last_frame = self.media.next().or(previous);
        }
    }

    /// Publishes playback state for a host program (scrub bar, play/pause).
    pub fn set_status(&mut self, status: Arc<PlaybackStatus>) {
        status.set_duration(self.media.duration_secs());
        self.status = Some(status);
    }

    fn publish_status(&self) {
        let Some(status) = &self.status else {
            return;
        };
        let position = match &self.playback_clock {
            Some(clock) => clock.get_position(),
            None => duration_from_secs(self.media.position_secs(self.runner_options.fps)),
        };
        status.set_position(position);
        status.set_paused(self.state == State::Paused);
    }

    /// When the frame just decoded should appear, by the audio clock.
    ///
    /// Frames are decoded a little ahead; showing each one the moment it is
    /// ready would put the varying processing time into the frame timing
    /// (measured: 27-41 ms between frames at 30 fps), which on a 60 Hz screen
    /// shows some frames for one refresh and others for three: judder.
    fn frame_due(&self) -> Option<std::time::Instant> {
        let clock = self.playback_clock.as_ref()?;
        if clock.is_paused() || self.state != State::Running {
            return None;
        }
        let shown_at = self.media.position_secs(self.runner_options.fps);
        let speed = (clock.get_speed() as f64).max(0.01);
        let ahead = (shown_at - clock.get_position().as_secs_f64()) / speed;
        (ahead > 0.0 && ahead < 0.25)
            .then(|| std::time::Instant::now() + Duration::from_secs_f64(ahead))
    }

    fn target_frame_duration(&self) -> Duration {
        let adjusted_fps = self.runner_options.fps;
        Duration::from_nanos((1_000_000_000_f64 / adjusted_fps) as u64)
    }

    /// Determines if the next frame should be sent based on the current time and the Runner's
    /// frame rate.
    ///
    /// # Arguments
    ///
    /// * `time_count` - A mutable reference to the time counter used for frame rate control.
    ///
    /// # Returns
    ///
    /// A tuple containing a boolean indicating whether the next frame should be sent, and the
    /// number of frames to skip if we are behind schedule.
    fn time_to_send_next_frame(&self, time_count: &mut std::time::Instant) -> (bool, usize) {
        let elapsed_time = time_count.elapsed();
        let target_frame_duration = self.target_frame_duration();

        if elapsed_time >= target_frame_duration {
            let frames_to_skip =
                (elapsed_time.as_nanos() / target_frame_duration.as_nanos()) as usize - 1;
            *time_count += target_frame_duration * (frames_to_skip as u32 + 1);
            (true, frames_to_skip)
        } else {
            (false, 0)
        }
    }

    /// Retrieves the current frame based on the Runner's state.
    ///
    /// # Returns
    ///
    /// The next frame, or while paused the last one again. If it was paused before there
    /// was any, that is the first one.
    fn get_current_frame(&mut self) -> Option<DynamicImage> {
        match self.state {
            State::Running => self.media.next(),
            State::Paused => self.last_frame.clone().or_else(|| self.media.next()),
            State::Stopped => self.last_frame.clone(),
        }
    }

    /// Replays the pipeline. What can't be started over can't loop either: that
    /// would ask for a replay forever.
    fn replay_pipeline(&mut self) {
        self.runner_options.loop_playback &= self.media.reset();
    }

    /// Seeks the media to an absolute position in seconds.
    fn seek_media_absolute(&mut self, seconds: f64) {
        self.media.seek_to_seconds(seconds, self.runner_options.fps);
        self.sought_back = false;
        self.sound_at = Some(duration_from_secs(seconds));
        self.show_seek_target_if_paused();
        if self.is_streaming {
            self.resync_audio_to_video(Duration::ZERO);
        }
    }

    /// Seeks the media forward or backward by the specified number of seconds.
    fn seek_media(&mut self, seconds: f64) {
        if let Some(sound_at) = self.sound_at.take().filter(|_| self.media.is_at_end()) {
            // The sound has gone on without a picture, and the clock without either.
            let from = (self.media.duration_secs())
                .map_or(sound_at, |end| sound_at.min(duration_from_secs(end)));
            let target = (from.as_secs_f64() + seconds).max(0.0);
            self.media.seek_to_seconds(target, self.runner_options.fps);
            self.sought_back = false;
            self.show_seek_target_if_paused();
            if self.media.is_at_end() {
                self.sound_at = Some(duration_from_secs(target));
                let _ = self.send_control(MediaControl::ResyncAudio(target));
            } else {
                self.resync_audio_to_video(Duration::ZERO);
            }
            return;
        }
        self.media.seek_seconds(seconds, self.runner_options.fps);
        self.sought_back = false;
        self.show_seek_target_if_paused();
        if self.is_streaming {
            self.resync_audio_to_video(Duration::ZERO);
        }
    }

    /// Moves the audio clock to the video's current position.
    ///
    /// Audio is the master clock, but it can't always be followed: seeking a
    /// slow network stream can stop short of the target, and a
    /// rate-limited source can't be decoded faster than realtime, so a video
    /// that falls behind can never catch up by skipping. In both cases the
    /// audio is moved to the video instead. Rate-limited so repeated calls
    /// don't chop up playback.
    fn resync_audio_to_video(&mut self, min_interval: Duration) {
        if self.playback_clock.is_none() {
            return;
        }
        let now = std::time::Instant::now();
        if let Some(last) = self.last_audio_resync {
            if now.duration_since(last) < min_interval {
                return;
            }
        }
        self.last_audio_resync = Some(now);
        let secs = self.media.position_secs(self.runner_options.fps);
        let _ = self.send_control(MediaControl::ResyncAudio(secs.max(0.0)));
    }

    /// Sends a control command to the media processing thread.
    ///
    /// # Arguments
    ///
    /// * `control` - The control command to send.
    ///
    /// # Errors
    ///
    /// Returns an error if there is an issue with send.
    fn send_control(&self, control: MediaControl) -> Result<(), MyError> {
        self.tx_control.send(control).map_err(|e| {
            MyError::Audio(format!(
                "{error}: {e:?}",
                error = "audio control feedback",
                e = e
            ))
        })
    }

    /// Processes the current frame, if available, and returns the resulting ASCII string. If the
    /// frame is not available or doesn't need to be processed, it returns None.
    ///
    /// # Arguments
    ///
    /// * `frame` - An Option containing a reference to the current DynamicImage, or None.
    /// * `refresh` - A boolean indicating if the frame needs to be refreshed.
    ///
    /// # Returns
    ///
    /// An Optional StringInfo tuple containing the ASCII representation of the processed frame and
    /// RGB info.
    fn process_current_frame(
        &mut self,
        frame: Option<&DynamicImage>,
        refresh: bool,
    ) -> Option<Frame> {
        match frame {
            Some(frame) => {
                self.last_frame = Some(frame.clone());
                if let Ok(string_info) = self.process_frame(frame) {
                    return Some(string_info);
                }
                None
            }
            None => {
                if self.last_frame.is_some() && refresh {
                    if let Ok(string_info) = self.process_frame(
                        &self
                            .last_frame
                            .clone()
                            .expect("Last frame should be available"),
                    ) {
                        return Some(string_info);
                    }
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TimedFrame;
    use crate::common::sync::Cancel;
    use crate::pipeline::{
        char_maps::CHARS1, frames::open_media, image_pipeline::ImagePipeline,
        runner::Control as PipelineControl,
    };
    use crossbeam_channel::{bounded, unbounded};

    const MEDIA_FILE: &str =
        "https://test-videos.co.uk/vids/bigbuckbunny/mp4/h264/360/Big_Buck_Bunny_360_10s_1MB.mp4";

    #[test]
    fn test_time_to_send_next_frame() {
        let fps = 23.976;
        let loop_playback = false;
        let media_data = open_media(MEDIA_FILE.to_string(), None, &Cancel::default()).unwrap();
        let media = media_data.frame_iter;
        let pipeline = ImagePipeline::new((23, 80), CHARS1.chars().collect(), false);

        let (tx_frames, _rx_frames) = bounded::<Option<TimedFrame>>(1);
        let (_tx_controls_pipeline, rx_controls_pipeline) = unbounded::<PipelineControl>();
        let (tx_control, _rx_controls_media) = unbounded::<MediaControl>();

        let runner = Runner::new(
            pipeline,
            media,
            tx_frames,
            rx_controls_pipeline,
            tx_control,
            RunnerOptions {
                fps,
                w_mod: 1,
                loop_playback,
                auto_exit: false,
                preserve_aspect_ratio: true,
            },
            None,
        );

        // Move the time counter back rather than sleep: a busy machine can sleep
        // much longer than it was asked to.
        let one_frame = Duration::from_nanos((1_000_000_000_f64 / fps) as u64 + 1);
        let mut time_count = std::time::Instant::now();
        time_count -= one_frame;

        // Test that we process the first frame
        let (should_process, frames_to_skip) = runner.time_to_send_next_frame(&mut time_count);
        assert_eq!(should_process, true);
        assert_eq!(frames_to_skip, 0);

        // No time change. Test that we don't process the second frame
        let (should_process, frames_to_skip) = runner.time_to_send_next_frame(&mut time_count);
        assert_eq!(should_process, false);
        assert_eq!(frames_to_skip, 0);

        time_count -= one_frame;

        // Test that we process the third frame
        let (should_process, frames_to_skip) = runner.time_to_send_next_frame(&mut time_count);
        assert_eq!(should_process, true);
        assert_eq!(frames_to_skip, 0);

        // Add enough time to process the next frame but skip two
        time_count -= one_frame * 3;

        // Test that we process the fourth frame
        let (should_process, frames_to_skip) = runner.time_to_send_next_frame(&mut time_count);
        assert_eq!(should_process, true);
        assert_eq!(frames_to_skip, 2);
    }

    /// A runner on the test clip, with the given pipeline and frame rate.
    fn test_runner(pipeline: ImagePipeline, fps: f64) -> Runner {
        let media = open_media(MEDIA_FILE.to_string(), None, &Cancel::default())
            .unwrap()
            .frame_iter;
        let (tx_frames, _rx_frames) = bounded::<Option<TimedFrame>>(1);
        let (_tx_controls_pipeline, rx_controls_pipeline) = unbounded::<PipelineControl>();
        let (tx_control, _rx_controls_media) = unbounded::<MediaControl>();
        Runner::new(
            pipeline,
            media,
            tx_frames,
            rx_controls_pipeline,
            tx_control,
            RunnerOptions {
                fps,
                w_mod: 1,
                loop_playback: false,
                auto_exit: false,
                preserve_aspect_ratio: true,
            },
            None,
        )
    }

    #[test]
    fn test_pad_sextants_with_new_lines() {
        // 2x2 cells of sextants (4x6 pixels), drawn with line breaks, padded
        // into a 4x3 terminal.
        let pipeline = ImagePipeline::new((4, 6), CHARS1.chars().collect(), true);
        let rgb: Vec<u8> = (0..4 * 6 * 3).map(|i| (i * 11 % 256) as u8).collect();
        let (glyphs, colors) = pipeline.to_sextants_from_rgb(&rgb, 4, 6);
        assert!(glyphs.contains("\r\n"));
        let rows: Vec<String> = glyphs.split("\r\n").map(String::from).collect();

        let mut runner = test_runner(pipeline, 30.0);
        runner.terminal_cols = 4;
        runner.terminal_rows = 3;
        let (padded, padded_rgb) = runner.pad_to_terminal_halfblock(glyphs, colors.clone(), 2, 2);

        assert!(!padded.contains(['\r', '\n']));
        assert_eq!(padded.chars().count(), 4 * 3);
        assert_eq!(padded_rgb.len(), 4 * 3 * 6);
        // Centered: one blank column on the left, the image rows unchanged.
        let cells: Vec<char> = padded.chars().collect();
        assert_eq!(cells[1..3].iter().collect::<String>(), rows[0]);
        assert_eq!(cells[5..7].iter().collect::<String>(), rows[1]);
        assert_eq!(&padded_rgb[6..18], &colors[0..12]);
        assert_eq!(&padded_rgb[30..42], &colors[12..24]);
    }

    #[test]
    fn test_paused_frame_follows_the_block_mode() {
        let pipeline = ImagePipeline::new((23, 80), CHARS1.chars().collect(), false);
        let mut runner = test_runner(pipeline, 30.0);
        runner.resize_pipeline(40, 20);
        runner.set_char_map(3); // one pixel per cell
        let frame = runner.get_current_frame().unwrap();
        runner.process_current_frame(Some(&frame), false).unwrap();
        runner.state = State::Paused;
        let before = runner.get_current_frame().unwrap();

        runner.set_char_map(5); // 2x3 pixels per cell
        let after = runner.get_current_frame().unwrap();
        assert_eq!(
            (after.width(), after.height()),
            (before.width() * 2, before.height() * 3)
        );
        assert_eq!(
            (after.width(), after.height()),
            runner.pipeline.target_resolution
        );
    }

    #[test]
    fn test_width_modifier_is_for_the_custom_char_map() {
        let pipeline = ImagePipeline::new((23, 80), CHARS1.chars().collect(), false);
        let mut runner = test_runner(pipeline, 30.0);
        runner.runner_options.w_mod = 2;
        runner.resize_pipeline(80, 24);
        assert_eq!((runner.terminal_cols, runner.terminal_rows), (40, 24));
        runner.set_char_map(4);
        assert_eq!((runner.terminal_cols, runner.terminal_rows), (80, 24));
        // Switching back and forth doesn't shrink it any further.
        runner.set_char_map(0);
        runner.set_char_map(0);
        assert_eq!((runner.terminal_cols, runner.terminal_rows), (40, 24));
        runner.runner_options.w_mod = 0;
        runner.resize_pipeline(80, 24);
        assert_eq!(runner.terminal_cols, 80);
    }

    #[test]
    fn test_wide_characters_keep_the_shape_of_the_picture() {
        let pipeline = ImagePipeline::new((23, 80), CHARS1.chars().collect(), false);
        let mut runner = test_runner(pipeline, 30.0);
        runner.source_dimensions = Some((1600, 900));
        runner.resize_pipeline(80, 60);
        let (narrow_w, narrow_h) = runner.pipeline.target_resolution;
        runner.runner_options.w_mod = 2;
        runner.resize_pipeline(80, 60);
        // Half as many characters across, on as many rows.
        assert_eq!(runner.pipeline.target_resolution, (narrow_w / 2, narrow_h));
    }

    #[test]
    fn test_new_lines_frames_fill_the_area() {
        let pipeline = ImagePipeline::new((23, 80), CHARS1.chars().collect(), true);
        let mut runner = test_runner(pipeline, 30.0);
        for mode in [0, 4, 5] {
            runner.resize_pipeline(50, 24);
            runner.set_char_map(mode);
            let frame = runner.get_current_frame().unwrap();
            let Frame::Cells((text, rgb)) = runner.process_frame(&frame).unwrap() else {
                panic!("mode {mode} made a picture");
            };
            let cells = text.chars().filter(|c| !"\r\n".contains(*c)).count();
            assert_eq!(cells, 50 * 24, "mode {mode}");
            assert_eq!(rgb.len(), cells * if mode == 0 { 3 } else { 6 });
        }
    }

    #[test]
    fn test_paused_picture_is_drawn_only_when_asked() {
        let media = open_media(MEDIA_FILE.to_string(), None, &Cancel::default())
            .unwrap()
            .frame_iter;
        let (tx_frames, rx_frames) = bounded::<Option<TimedFrame>>(4);
        let (tx_controls, rx_controls) = unbounded::<PipelineControl>();
        let (tx_media, _rx_media) = unbounded::<MediaControl>();
        let pipeline = ImagePipeline::new((23, 80), CHARS1.chars().collect(), false);
        let options = RunnerOptions {
            fps: 30.0,
            w_mod: 1,
            loop_playback: true,
            auto_exit: false,
            preserve_aspect_ratio: true,
        };
        let mut runner = Runner::new(
            pipeline,
            media,
            tx_frames,
            rx_controls,
            tx_media,
            options,
            None,
        );
        let barrier = Arc::new(std::sync::Barrier::new(1));
        let thread = std::thread::spawn(move || runner.run(barrier, false));

        // Playing: frames come.
        assert!(rx_frames.recv_timeout(Duration::from_secs(2)).is_ok());
        tx_controls.send(PipelineControl::SetPaused(true)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        while rx_frames.try_recv().is_ok() {} // what was on its way, and the pause's redraw
        // Paused: nothing more, however long it stays paused.
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(rx_frames.try_iter().count(), 0);
        // Asked to (a resize): the picture once more.
        tx_controls.send(PipelineControl::Resize(60, 20)).unwrap();
        assert!(rx_frames.recv_timeout(Duration::from_secs(2)).is_ok());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(rx_frames.try_iter().count(), 0);

        tx_controls.send(PipelineControl::Exit).unwrap();
        thread.join().unwrap().unwrap();
    }

    #[test]
    fn test_an_image_follows_the_mode() {
        let (tx_frames, rx_frames) = bounded::<Option<TimedFrame>>(4);
        let (tx_controls, rx_controls) = unbounded::<PipelineControl>();
        let (tx_media, _rx_media) = unbounded::<MediaControl>();
        let mut runner = Runner::new(
            ImagePipeline::new((23, 80), CHARS1.chars().collect(), false),
            FrameIterator::Image(Some(DynamicImage::new_rgb8(64, 48))),
            tx_frames,
            rx_controls,
            tx_media,
            RunnerOptions {
                fps: 30.0,
                w_mod: 1,
                loop_playback: false,
                auto_exit: false,
                preserve_aspect_ratio: true,
            },
            None,
        );
        let barrier = Arc::new(std::sync::Barrier::new(1));
        let thread = std::thread::spawn(move || runner.run(barrier, false));
        let next = || rx_frames.recv_timeout(Duration::from_secs(2));
        assert!(matches!(next(), Ok(Some((Frame::Cells(_), _)))));
        for _ in 0..3 {
            let mode = PipelineControl::SetCharMap(crate::modes::PIXELS);
            tx_controls.send(mode).unwrap();
            assert!(matches!(next(), Ok(Some((Frame::Pixels(_), _)))));
            tx_controls.send(PipelineControl::SetCharMap(5)).unwrap();
            assert!(matches!(next(), Ok(Some((Frame::Cells(_), _)))));
        }
        // Once each: it doesn't change by itself.
        assert!(rx_frames.recv_timeout(Duration::from_millis(200)).is_err());
        tx_controls.send(PipelineControl::Exit).unwrap();
        thread.join().unwrap().unwrap();
    }

    #[test]
    fn test_a_jump_after_the_picture_counts_from_where_the_sound_was() {
        let (tx_frames, _rx_frames) = bounded::<Option<TimedFrame>>(1);
        let (tx_controls, rx_controls) = unbounded::<PipelineControl>();
        let (tx_media, _rx_media) = unbounded::<MediaControl>();
        let clock = Arc::new(PlaybackClock::new());
        let mut runner = Runner::new(
            ImagePipeline::new((23, 80), CHARS1.chars().collect(), false),
            // (At its end.)
            FrameIterator::AnimatedImage {
                frames: Vec::new(),
                current_frame: 0,
            },
            tx_frames,
            rx_controls,
            tx_media,
            RunnerOptions {
                fps: 30.0,
                w_mod: 1,
                loop_playback: false,
                auto_exit: false,
                preserve_aspect_ratio: true,
            },
            Some(Arc::clone(&clock)),
        );
        runner.ended = true;
        runner.state = State::Running;
        clock.set_paused(false);
        clock.set_position(Duration::from_secs(50));
        runner.should_process_frame_synced();
        let before = runner.sound_at.unwrap();
        assert!(before >= Duration::from_secs(50));

        // A jump that the sound has made already, and the picture is still to make.
        tx_controls.send(PipelineControl::Seek(-5.0)).unwrap();
        clock.set_position(Duration::from_secs(45));
        runner.should_process_frame_synced();
        assert_eq!(runner.sound_at, Some(before));
        runner.process_control_commands();
        let target = before.as_secs_f64() - 5.0;
        assert!((runner.sound_at.unwrap().as_secs_f64() - target).abs() < 0.001);

        // Another one, before the clock has followed.
        clock.set_position(Duration::from_secs(50));
        runner.should_process_frame_synced();
        tx_controls.send(PipelineControl::Seek(-5.0)).unwrap();
        runner.process_control_commands();
        assert!((runner.sound_at.unwrap().as_secs_f64() - (target - 5.0)).abs() < 0.001);
    }

    #[test]
    fn test_pausing_twice_stays_paused() {
        let pipeline = ImagePipeline::new((23, 80), CHARS1.chars().collect(), false);
        let mut runner = test_runner(pipeline, 30.0);
        runner.set_paused(true);
        runner.set_paused(true);
        assert!(runner.state == State::Paused);
        runner.set_paused(false);
        assert!(runner.state == State::Running);
        runner.state = State::Stopped;
        runner.set_paused(false);
        assert!(runner.state == State::Stopped);
    }

    #[test]
    fn test_paused_seek_past_the_end_keeps_a_picture() {
        let pipeline = ImagePipeline::new((23, 80), CHARS1.chars().collect(), false);
        let mut runner = test_runner(pipeline, 30.0);
        runner.last_frame = runner.media.next();
        runner.state = State::Paused;
        runner.seek_media_absolute(1e6);
        assert!(runner.last_frame.is_some());
        runner.state = State::Running;
        runner.seek_media_absolute(0.0);
        assert!(runner.last_frame.is_none());
    }

    #[test]
    fn test_frames_behind_the_audio_clock() {
        let pipeline = ImagePipeline::new((23, 80), CHARS1.chars().collect(), false);
        let mut runner = test_runner(pipeline, 30.0);
        assert_eq!(runner.frames_behind(), 0); // no audio
        let clock = Arc::new(PlaybackClock::new()); // paused, so it stays put
        runner.playback_clock = Some(clock.clone());
        assert_eq!(runner.frames_behind(), 0);
        clock.set_position(Duration::from_secs(1));
        assert_eq!(runner.frames_behind(), 30);
    }

    #[test]
    fn test_frame_handoff_wait() {
        let pipeline = || ImagePipeline::new((23, 80), CHARS1.chars().collect(), false);
        // Two frame periods...
        let wait = test_runner(pipeline(), 30.0).frame_handoff_wait();
        assert!((wait.as_secs_f64() - 2.0 / 30.0).abs() < 1e-6);
        // ...but never more than 100 ms or less than 20 ms.
        assert_eq!(
            test_runner(pipeline(), 5.0).frame_handoff_wait(),
            Duration::from_millis(100)
        );
        assert_eq!(
            test_runner(pipeline(), 240.0).frame_handoff_wait(),
            Duration::from_millis(20)
        );
    }

    #[test]
    fn test_playback_speed_affects_frame_duration() {
        let fps = 30.0;
        let loop_playback = false;
        let media_data = open_media(MEDIA_FILE.to_string(), None, &Cancel::default()).unwrap();
        let media = media_data.frame_iter;
        let pipeline = ImagePipeline::new((23, 80), CHARS1.chars().collect(), false);

        let (tx_frames, _rx_frames) = bounded::<Option<TimedFrame>>(1);
        let (_tx_controls_pipeline, rx_controls_pipeline) = unbounded::<PipelineControl>();
        let (tx_control, _rx_controls_media) = unbounded::<MediaControl>();

        let runner = Runner::new(
            pipeline,
            media,
            tx_frames,
            rx_controls_pipeline,
            tx_control,
            RunnerOptions {
                fps,
                w_mod: 1,
                loop_playback,
                auto_exit: false,
                preserve_aspect_ratio: true,
            },
            None,
        );

        // At normal speed (1.0x), frame duration should be ~33.33ms for 30fps
        let normal_duration = runner.target_frame_duration();
        let expected_normal_nanos = (1_000_000_000_f64 / fps) as u64;
        assert_eq!(normal_duration.as_nanos() as u64, expected_normal_nanos);
    }

    #[test]
    fn test_playback_speed_clamping() {
        let fps = 30.0;
        let loop_playback = false;
        let media_data = open_media(MEDIA_FILE.to_string(), None, &Cancel::default()).unwrap();
        let media = media_data.frame_iter;
        let pipeline = ImagePipeline::new((23, 80), CHARS1.chars().collect(), false);

        let (tx_frames, _rx_frames) = bounded::<Option<TimedFrame>>(1);
        let (_tx_controls_pipeline, rx_controls_pipeline) = unbounded::<PipelineControl>();
        let (tx_control, _rx_controls_media) = unbounded::<MediaControl>();

        let mut _runner = Runner::new(
            pipeline,
            media,
            tx_frames,
            rx_controls_pipeline,
            tx_control,
            RunnerOptions {
                fps,
                w_mod: 1,
                loop_playback,
                auto_exit: false,
                preserve_aspect_ratio: true,
            },
            None,
        );

        // Speed should be clamped to max 4.0
        // runner.set_playback_speed(10.0);
        // assert_eq!(runner.current_speed, 4.0);
    }
}
