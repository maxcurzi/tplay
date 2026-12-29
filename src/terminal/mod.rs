//! The `terminal` module draws frames into a rectangle of the terminal that a
//! host program (the `tplay` command, or a TUI) gives it, and takes the
//! host's commands (resize, grayscale, subtitles, overlays).
pub mod pixels;

use crate::{
    Frame, Picture, StringInfo, TimedFrame,
    common::{
        errors::*,
        sync::{PlaybackClock, PlaybackStatus},
    },
    msg::broker::Control as MediaControl,
    subtitle::SubtitleStore,
};
use crossbeam_channel::{Receiver, Sender};
use std::{
    io::{Result as IOResult, Write, stdout},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Where on the screen to draw, in character cells (0-based).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Viewport {
    /// Column of the left edge.
    pub x: u16,
    /// Row of the top edge.
    pub y: u16,
    /// Width in columns.
    pub width: u16,
    /// Height in rows.
    pub height: u16,
}

/// Commands from a host program that embeds the player.
#[derive(Debug)]
pub enum Command {
    /// Draw in grayscale or color.
    SetGrayscale(bool),
    /// Show or hide subtitles (a line at the bottom is kept for them).
    ToggleSubtitles,
    /// Switch to the next subtitle track.
    CycleSubtitles,
}

/// Embedded playback: a host program owns the screen and the keyboard. The
/// video goes into a rectangle of the screen; the host sends commands
/// instead of key presses, and holds `output_lock` while it draws, so the
/// two never interleave output.
pub struct Embed {
    pub layout: Arc<Mutex<Layout>>,
    pub commands: Receiver<Command>,
    pub output_lock: Arc<Mutex<()>>,
}

/// Where the host wants the video, and what it draws over it. The host
/// changes it directly and bumps `version`; a frame made for an older
/// version is dropped rather than written, so after changing the layout the
/// host can draw at once without a stale frame landing on top.
#[derive(Debug, Default)]
pub struct Layout {
    pub version: u64,
    pub viewport: Viewport,
    /// Areas the host draws over the video (menus, popups): left alone.
    pub overlays: Vec<Viewport>,
    /// Playback was stopped: draw nothing more.
    pub stopped: bool,
}

/// Represents the playback state of the Terminal.
#[derive(PartialEq)]
enum State {
    /// The Terminal is currently playing the animation.
    Running,
    /// The Terminal has stopped the animation.
    Stopped,
}

/// Number of lines reserved at the bottom for subtitles.
const SUBTITLE_LINES: u16 = 1;
/// Default modest size scaling factor (1.0 = ~60% of width)
const SUBTITLE_SIZE: f64 = 1.0;
/// Base percentage of screen width used for subtitles at size 1.0
const SUBTITLE_BASE_WIDTH_PERCENT: f64 = 0.6;

/// The `Terminal` struct draws frames into the host's rectangle.
pub struct Terminal {
    /// The current playback state of the Terminal.
    state: State,
    /// The channel for receiving the processed frames from the media processing thread.
    rx_buffer: Receiver<Option<TimedFrame>>,
    /// The channel for sending control events to the media processing thread.
    tx_control: Sender<MediaControl>,
    /// Whether to use grayscale colors.
    use_grayscale: bool,
    subtitles: Option<Arc<SubtitleStore>>,
    subtitles_enabled: bool,
    terminal_width: u16,
    terminal_height: u16,
    playback_clock: Option<Arc<PlaybackClock>>,
    status: Arc<PlaybackStatus>,
    /// Previous frame's RGB data for delta rendering (only redraw changed cells)
    prev_rgb: Vec<u8>,
    /// Embedded in a host program, drawing at `origin` (column, row).
    embed: Option<Embed>,
    origin: (u16, u16),
    /// Version of the host's layout applied (see `Layout`).
    layout_version: u64,
    /// Pixel mode: encodes pictures; whether one is on screen.
    pixel_encoder: pixels::Encoder,
    pixels_shown: bool,
    /// Text may cover the picture (a closed popup's): blank its cells.
    uncover_picture: bool,
    /// Host rectangles on top of the video, and which positions of the
    /// rectangle (row by row) they cover.
    overlays: Vec<Viewport>,
    mask: Vec<bool>,
    /// Columns per character of the custom char map.
    w_mod: usize,
    /// The frame being drawn: characters per row, and columns per character.
    frame_cols: usize,
    char_width: usize,
    /// The last frame, to draw again when the picture has to be redrawn and no
    /// new frame comes (paused, or at the end).
    last_frame: Option<Frame>,
    redraw_pending: bool,
    /// When the frame being drawn should appear.
    due: Option<std::time::Instant>,
    /// How long writes take (s, smoothed).
    write_time: f64,
    /// Glyph shown in each cell, for two-color delta rendering.
    prev_chars: Vec<char>,
    /// Scratch: the frame's glyphs, reused between frames.
    cells: Vec<char>,
    /// Output buffer, reused between frames.
    out_buf: Vec<u8>,
    /// Rows the subtitle box covered when it was last drawn.
    subtitle_rows: usize,
    /// What it said.
    subtitle_shown: String,
    /// Changes of color up to this much per channel (0-255) are left out.
    color_tolerance: i16,
}

impl Terminal {
    /// Constructs a new Terminal.
    ///
    /// # Arguments
    ///
    /// * `use_grayscale` - Whether to use grayscale colors.
    /// * `w_mod` - Columns per character of the custom char map.
    /// * `rx_buffer` - The channel for receiving the processed frames from the media processing
    ///   thread.
    /// * `tx_control` - The channel for sending control events to the media processing thread.
    /// * `barrier` - The barrier for synchronizing the media processing thread and the terminal
    ///   thread.
    pub fn new(
        use_grayscale: bool,
        w_mod: u32,
        rx_buffer: Receiver<Option<TimedFrame>>,
        tx_control: Sender<MediaControl>,
        subtitles: Option<Arc<SubtitleStore>>,
        playback_clock: Option<Arc<PlaybackClock>>,
        status: Arc<PlaybackStatus>,
    ) -> Self {
        Self {
            state: State::Running,
            rx_buffer,
            tx_control,
            use_grayscale,
            subtitles,
            subtitles_enabled: false,
            terminal_width: 80,
            terminal_height: 24,
            playback_clock,
            status,
            prev_rgb: Vec::new(),
            embed: None,
            origin: (0, 0),
            layout_version: 0,
            overlays: Vec::new(),
            mask: Vec::new(),
            pixel_encoder: pixels::Encoder::new(),
            pixels_shown: false,
            uncover_picture: false,
            w_mod: w_mod.max(1) as usize,
            frame_cols: 0,
            char_width: 1,
            last_frame: None,
            redraw_pending: false,
            due: None,
            write_time: 0.0,
            prev_chars: Vec::new(),
            cells: Vec::new(),
            out_buf: Vec::new(),
            subtitle_rows: 0,
            subtitle_shown: String::new(),
            color_tolerance: COLOR_TOLERANCE,
        }
    }

    /// Whether to send changes of color that are too small to see, too.
    pub fn set_exact_colors(&mut self, exact: bool) {
        self.color_tolerance = if exact { 0 } else { COLOR_TOLERANCE };
    }

    /// Plays inside a host program instead of taking over the terminal.
    pub fn embed(&mut self, embed: Embed) {
        self.embed = Some(embed);
        self.layout_version = u64::MAX;
        self.sync_layout();
    }

    /// Applies the host's layout if it changed: the rectangle, the overlays,
    /// and a full redraw. Returns whether the size changed.
    fn sync_layout(&mut self) -> bool {
        let Some(layout) = self.embed.as_ref().map(|e| Arc::clone(&e.layout)) else {
            return false;
        };
        let layout = layout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if layout.version == self.layout_version {
            return false;
        }
        self.layout_version = layout.version;
        if layout.stopped {
            self.state = State::Stopped;
            return false;
        }
        let v = layout.viewport;
        let resized = (v.width, v.height) != (self.terminal_width, self.terminal_height);
        self.origin = (v.x, v.y);
        self.terminal_width = v.width;
        self.terminal_height = v.height;
        self.overlays = layout.overlays.clone();
        drop(layout);
        self.rebuild_mask();
        // Draw everything again: the host may have cleared or drawn over it.
        self.redraw_all();
        resized
    }

    /// Has the whole picture drawn again, with the next frame or, if none comes
    /// (paused, or at the end), with the last one.
    fn redraw_all(&mut self) {
        self.prev_rgb.clear();
        self.prev_chars.clear();
        self.uncover_picture = true;
        self.redraw_pending = true;
    }

    /// Whether the layout is still the one the current frame was made for
    /// (checked while holding the output lock, just before writing).
    fn layout_is_current(&self) -> bool {
        self.embed.as_ref().is_none_or(|e| {
            e.layout
                .lock()
                .map(|l| l.version == self.layout_version)
                .unwrap_or(true)
        })
    }

    /// Holds the host's output lock, when embedded, while writing.
    fn output_guard(lock: &Option<Arc<Mutex<()>>>) -> Option<MutexGuard<'_, ()>> {
        lock.as_ref()
            .map(|l| l.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    fn output_lock(&self) -> Option<Arc<Mutex<()>>> {
        self.embed.as_ref().map(|e| Arc::clone(&e.output_lock))
    }

    /// Draws frames into the host's rectangle until playback ends. The host
    /// owns the screen and the keyboard (alternate screen, raw mode, keys);
    /// it sends commands instead.
    pub fn run(&mut self, barrier: std::sync::Arc<std::sync::Barrier>) -> Result<(), MyError> {
        self.rebuild_mask();
        self.send_control(MediaControl::Resize(
            self.terminal_width,
            self.video_height(),
        ))?;
        barrier.wait();
        while self.state != State::Stopped {
            while let Some(command) = self.embed.as_ref().and_then(|e| e.commands.try_recv().ok()) {
                self.handle_command(command)?;
            }
            if self.sync_layout() {
                self.send_control(MediaControl::Resize(
                    self.terminal_width,
                    self.video_height(),
                ))?;
            }
            match self.rx_buffer.recv_timeout(Duration::from_millis(4)) {
                Ok(Some((s, due))) => {
                    self.due = due;
                    self.show(s)?;
                }
                Ok(None) | Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    if self.redraw_pending || self.subtitle_came() {
                        self.show_last_again()?;
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    self.state = State::Stopped;
                }
            }
        }
        if self.pixels_shown {
            // Take the picture down (the host may reuse the screen at once).
            let lock = self.output_lock();
            let _guard = Self::output_guard(&lock);
            let mut buf = Vec::new();
            pixels::delete(&mut buf);
            let mut out = stdout().lock();
            let _ = out.write_all(&buf);
            let _ = out.flush();
        }
        Ok(())
    }

    fn handle_command(&mut self, command: Command) -> Result<(), MyError> {
        match command {
            Command::SetGrayscale(gray) => {
                self.use_grayscale = gray;
                self.redraw_all();
            }
            Command::ToggleSubtitles => {
                self.subtitles_enabled = !self.subtitles_enabled;
                if let Some(store) = self.subtitles.as_ref() {
                    store.set_enabled(self.subtitles_enabled);
                }
                if !self.subtitles_enabled {
                    self.blank_subtitles()?;
                }
                self.redraw_all();
                self.send_control(MediaControl::Resize(
                    self.terminal_width,
                    self.video_height(),
                ))?;
            }
            Command::CycleSubtitles => {
                if let Some(store) = self.subtitles.as_ref() {
                    store.cycle_track();
                }
                self.redraw_all();
            }
        }
        Ok(())
    }

    /// Rows for the video: all of them, less one for subtitles when shown.
    fn video_height(&self) -> u16 {
        if self.subtitles_enabled {
            self.terminal_height.saturating_sub(SUBTITLE_LINES)
        } else {
            self.terminal_height
        }
    }

    /// Marks the positions of the rectangle that overlays cover (`mask[i]`:
    /// position `i`, row by row), so drawing can skip them cheaply.
    fn rebuild_mask(&mut self) {
        let (w, h) = (self.terminal_width as usize, self.terminal_height as usize);
        self.mask.clear();
        if self.overlays.is_empty() {
            return;
        }
        self.mask.resize(w * h, false);
        let (ox, oy) = (self.origin.0 as usize, self.origin.1 as usize);
        for o in &self.overlays {
            let (x0, y0) = (o.x as usize, o.y as usize);
            let (x1, y1) = (x0 + o.width as usize, y0 + o.height as usize);
            for row in y0.max(oy)..y1.min(oy + h) {
                for col in x0.max(ox)..x1.min(ox + w) {
                    self.mask[(row - oy) * w + (col - ox)] = true;
                }
            }
        }
    }

    /// Whether an overlay covers cell `i` of the frame, or part of it.
    fn covered(&self, i: usize) -> bool {
        if self.mask.is_empty() {
            return false;
        }
        let (row, col) = (i / self.frame_cols, i % self.frame_cols);
        let at = row * self.terminal_width as usize + col * self.char_width;
        self.mask[at..at + self.char_width].contains(&true)
    }

    /// Blanks the subtitle line, when subtitles are hidden; the video takes it
    /// back.
    fn blank_subtitles(&self) -> IOResult<()> {
        let lock = self.output_lock();
        let _guard = Self::output_guard(&lock);
        // The host changed the layout: the line may be elsewhere now, and
        // everything is drawn again anyway.
        if !self.layout_is_current() {
            return Ok(());
        }
        let mut buf = b"\x1b[0m".to_vec();
        let spaces = " ".repeat(self.terminal_width as usize);
        let rows = (self.subtitle_rows as u16)
            .max(SUBTITLE_LINES)
            .min(self.terminal_height);
        for row in self.terminal_height - rows..self.terminal_height {
            self.push_text(&mut buf, row as usize, 0, &spaces);
        }
        let mut out = stdout().lock();
        out.write_all(&buf)?;
        out.flush()
    }

    /// Appends `text` at a position of the rectangle, leaving out the characters
    /// that overlays cover, even in part, and what doesn't fit in the row.
    fn push_text(&self, buf: &mut Vec<u8>, row: usize, col: usize, text: &str) {
        let width = self.terminal_width as usize;
        let mut in_place = false;
        let mut next = col;
        for c in text.chars() {
            let col = next;
            next += c.width().unwrap_or(0);
            if next > width {
                break;
            }
            let covers = row * width + col..row * width + next;
            if (self.mask.get(covers)).is_some_and(|cells| cells.contains(&true)) {
                in_place = false;
                continue;
            }
            if !in_place {
                let (x, y) = (self.origin.0 as usize, self.origin.1 as usize);
                push_cursor_to(buf, y + row + 1, x + col + 1);
                in_place = true;
            }
            let mut utf8 = [0u8; 4];
            buf.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
        }
    }

    /// Draws a new frame, and keeps it to draw again if need be. One that doesn't
    /// fit (made for the previous size) changes nothing.
    fn show(&mut self, frame: Frame) -> IOResult<()> {
        // Drawing can ask for another redraw, so clear this first.
        let was_pending = std::mem::replace(&mut self.redraw_pending, false);
        if self.draw(&frame)? {
            self.last_frame = Some(frame);
        } else {
            self.redraw_pending = was_pending;
        }
        Ok(())
    }

    /// Draws the last frame again. If it doesn't fit any more, one for the new
    /// size is on its way.
    fn show_last_again(&mut self) -> IOResult<()> {
        self.redraw_pending = false;
        if let Some(frame) = self.last_frame.take() {
            let drawn = self.draw(&frame);
            self.last_frame = Some(frame);
            drawn?;
        }
        Ok(())
    }

    /// The characters per row, and columns per character, of a frame of `n`
    /// characters: it fills the video's area, with the built-in char maps' narrow
    /// characters or the custom one's (`w_mod`). `None` if it does neither.
    fn frame_layout(&self, n: usize) -> Option<(usize, usize)> {
        let (width, height) = (self.terminal_width as usize, self.video_height() as usize);
        [1, self.w_mod]
            .into_iter()
            .map(|char_width| (width / char_width, char_width))
            .find(|(cols, _)| n > 0 && n == cols * height)
    }

    /// Draws the current frame of the animation in the terminal.
    ///
    /// This function takes a reference to a `StringInfo` tuple containing the string representation
    /// of the current frame and its associated RGB data. It either prints the string as-is (in grayscale)
    /// or generates a colored string based on the RGB data and then prints it to the terminal.
    ///
    /// # Arguments
    ///
    /// * `string_info` - A reference to the `StringInfo` tuple containing the string representation
    ///                   of the current frame and its associated RGB data.
    ///
    /// # Returns
    ///
    /// Whether the frame fits the video's area; if not, nothing is drawn.
    ///
    /// # Errors
    ///
    /// Returns an error if there is an issue with the terminal operations.
    fn draw(&mut self, frame: &Frame) -> IOResult<bool> {
        match frame {
            Frame::Pixels(picture) => self.draw_picture(picture),
            Frame::Cells(cells) => {
                if self.pixels_shown {
                    // Leaving pixel mode: remove the picture, draw all cells.
                    self.pixels_shown = false;
                    let mut buf = Vec::new();
                    pixels::delete(&mut buf);
                    self.write_out(&buf)?;
                    self.prev_rgb.clear();
                    self.prev_chars.clear();
                }
                self.draw_cells(cells)
            }
        }
    }

    /// Appends spaces for the video's cells, except where overlays are. (Text is
    /// shown on top of the picture, so what is left of it has to go.)
    fn blank_video(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(b"\x1b[0m");
        let spaces = " ".repeat(self.terminal_width as usize);
        for row in 0..self.video_height() {
            self.push_text(buf, row as usize, 0, &spaces);
        }
    }

    /// Writes `buf` under the host's output lock (unless the layout changed).
    fn write_out(&self, buf: &[u8]) -> IOResult<()> {
        let lock = self.output_lock();
        let _guard = Self::output_guard(&lock);
        if !self.layout_is_current() {
            return Ok(());
        }
        let mut out = stdout().lock();
        out.write_all(buf)?;
        out.flush()
    }

    /// Draws a frame as a picture (kitty graphics protocol), centered in
    /// the video's rectangle. Whether it fits; if not, nothing is drawn.
    fn draw_picture(&mut self, picture: &Picture) -> IOResult<bool> {
        let rows_for_video = self.video_height();
        if picture.cols > self.terminal_width || picture.rows > rows_for_video {
            // Made for a bigger rectangle (a resize is in flight): skip it.
            return Ok(false);
        }
        self.wait_until_due();
        let started = std::time::Instant::now();
        let x = self.origin.0 + (self.terminal_width - picture.cols) / 2;
        let y = self.origin.1 + (rows_for_video - picture.rows) / 2;
        let mut buf = std::mem::take(&mut self.out_buf);
        buf.clear();
        if !self.pixels_shown || self.uncover_picture {
            // Entering pixel mode, or drawing everything again.
            self.blank_video(&mut buf);
            self.pixels_shown = true;
            self.uncover_picture = false;
            self.prev_rgb.clear();
            self.prev_chars.clear();
            self.pixel_encoder.choose_medium();
        }
        push_cursor_to(&mut buf, y as usize + 1, x as usize + 1);
        let gray = self.use_grayscale.then(|| to_gray(&picture.rgb));
        let rgb = gray.as_deref().unwrap_or(&picture.rgb);
        self.pixel_encoder.encode(picture, rgb, &mut buf)?;
        self.write_out(&buf)?;
        pixels::record(
            self.pixel_encoder.medium,
            picture.rgb.len(),
            buf.len(),
            started.elapsed(),
        );
        self.out_buf = buf;
        self.draw_subtitle()?;
        Ok(true)
    }

    fn draw_cells(&mut self, (string, rgb_data): &StringInfo) -> IOResult<bool> {
        // Two-color frames (half blocks, sextants) have 6 bytes per character
        // instead of 3.
        self.cells.clear();
        self.cells
            .extend(string.chars().filter(|c| *c != '\r' && *c != '\n'));
        let n = self.cells.len();
        let is_two_color = n > 0 && rgb_data.len() == n * 6;

        // A frame made for the previous size (a resize is in flight) would
        // spill outside the rectangle: skip it, the next one will fit.
        let Some((frame_cols, char_width)) = self.frame_layout(n) else {
            return Ok(false);
        };
        self.frame_cols = frame_cols;
        self.char_width = char_width;
        // Blocks show nothing but their color, so in grayscale they need shades of
        // gray. Characters go without color: they shade by themselves.
        let blocks = is_two_color || self.cells.iter().all(|c| matches!(c, ' ' | '█'));
        let gray;
        let (rgb_data, use_color) = if self.use_grayscale && blocks {
            gray = to_gray(rgb_data);
            (gray.as_slice(), true)
        } else {
            (rgb_data.as_slice(), !self.use_grayscale)
        };
        if is_two_color {
            self.draw_two_color(rgb_data)?;
        } else {
            self.draw_characters(rgb_data, use_color)?;
        }
        Ok(true)
    }

    /// Draws a frame of one-color characters (3 bytes of RGB per character),
    /// sending only the characters that changed since the last frame.
    /// Without `use_color`, in the terminal's own color.
    fn draw_characters(&mut self, rgb_data: &[u8], use_color: bool) -> IOResult<()> {
        self.wait_until_due();
        let n = self.cells.len().min(rgb_data.len() / 3);
        let full = self.prev_rgb.len() != n * 3 || self.prev_chars.len() != n;
        if full {
            self.prev_rgb.clear();
            self.prev_rgb.resize(n * 3, 0);
            self.prev_chars.clear();
            self.prev_chars.resize(n, '\0');
        }
        let mut buf = std::mem::take(&mut self.out_buf);
        buf.clear();
        if full && self.char_width > 1 {
            // Narrow characters among the wide ones leave gaps, where what was on
            // the screen before would stay.
            self.blank_video(&mut buf);
        }
        let mut last_color: Option<[u8; 3]> = None;
        let mut cursor: Option<usize> = None;

        for (i, rgb) in rgb_data.chunks_exact(3).enumerate().take(n) {
            let c = self.cells[i];
            let color = [rgb[0], rgb[1], rgb[2]];
            let off = i * 3;
            if self.covered(i)
                || (!full
                    && self.prev_chars[i] == c
                    && (!use_color
                        || c == ' '
                        || close(&color, &self.prev_rgb[off..off + 3], self.color_tolerance)))
            {
                continue;
            }
            if cursor != Some(i) || i % self.frame_cols == 0 {
                self.push_cell_position(&mut buf, i, cursor);
            }
            // (A space has no color to show.)
            let in_effect = last_color.is_some_and(|l| close(&color, &l, self.color_tolerance));
            if use_color && c != ' ' && !in_effect {
                push_sgr(&mut buf, Some(&color), None);
                last_color = Some(color);
            }
            let mut utf8 = [0u8; 4];
            buf.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
            cursor = self.cursor_after(i);
            // Remember what the terminal now shows in this cell.
            self.prev_chars[i] = c;
            self.prev_rgb[off..off + 3].copy_from_slice(&last_color.unwrap_or(color));
        }

        if !buf.is_empty() {
            buf.extend_from_slice(b"\x1b[0m");
            let lock = self.output_lock();
            let _guard = Self::output_guard(&lock);
            // The host changed the layout since this frame was made: drop it;
            // the next one is drawn in full for the new layout.
            if !self.layout_is_current() {
                return Ok(());
            }
            let mut out = stdout().lock();
            out.write_all(SYNC_BEGIN)?;
            out.write_all(&buf)?;
            out.write_all(SYNC_END)?;
            out.flush()?;
        }
        self.out_buf = buf;
        self.draw_subtitle()
    }

    /// Moves the cursor to cell `i` of the frame: a short relative move along the
    /// same row when possible, else an absolute one.
    fn push_cell_position(&self, buf: &mut Vec<u8>, i: usize, cursor: Option<usize>) {
        let cols = self.frame_cols;
        let (row, col) = (i / cols, i % cols);
        match cursor {
            // Same row, not waiting to wrap: a short relative move.
            Some(p) if p < i && p / cols == row && p % cols != 0 => {
                push_cursor_forward(buf, i - p);
            }
            _ => push_cursor_to(
                buf,
                row + 1 + self.origin.1 as usize,
                col * self.char_width + 1 + self.origin.0 as usize,
            ),
        }
    }

    /// The cell the cursor is at after writing cell `i`. Not known with wide
    /// characters: a char map can mix them with narrow ones, such as a space.
    fn cursor_after(&self, i: usize) -> Option<usize> {
        (self.char_width == 1).then_some(i + 1)
    }

    /// Draws a frame of two-color cells (half blocks or sextants): each cell is
    /// a glyph with a foreground and a background color.
    /// RGB data format: 6 bytes per cell (fg_r, fg_g, fg_b, bg_r, bg_g, bg_b).
    ///
    /// The terminal's parsing speed limits the frame rate (iTerm2 in
    /// particular), so this sends as few bytes as it can: cells that barely
    /// changed are left alone, a color close to the one in effect is reused,
    /// only colors a glyph shows are compared and sent, and the cursor jumps
    /// over unchanged runs with short relative moves.
    fn draw_two_color(&mut self, rgb_data: &[u8]) -> IOResult<()> {
        let n = self.cells.len().min(rgb_data.len() / 6);
        let full = self.prev_rgb.len() != n * 6 || self.prev_chars.len() != n;
        if full {
            self.prev_rgb.clear();
            self.prev_rgb.resize(n * 6, 0);
            self.prev_chars.clear();
            self.prev_chars.resize(n, '\0');
        }

        let mut buf = std::mem::take(&mut self.out_buf);
        buf.clear();
        buf.extend_from_slice(SYNC_BEGIN);
        let header = buf.len();
        self.encode_cells(rgb_data, n, full, self.color_tolerance, &mut buf);

        if buf.len() > header {
            buf.extend_from_slice(b"\x1b[0m");
            buf.extend_from_slice(SYNC_END);
            // The frame is ready. The terminal shows it once it has read all
            // of it, and that takes a while: start early by about as long as
            // recent writes took, so it *finishes* arriving when it is due.
            self.wait_until_due_minus(Duration::from_secs_f64(self.write_time));
            let lock = self.output_lock();
            let _guard = Self::output_guard(&lock);
            // The host changed the layout since this frame was made: drop it;
            // the next one is drawn in full for the new layout.
            if !self.layout_is_current() {
                return Ok(());
            }
            let write_started = std::time::Instant::now();
            let mut out = stdout().lock();
            out.write_all(&buf)?;
            out.flush()?;
            drop(out);
            let took = write_started.elapsed().as_secs_f64();
            self.write_time = self.write_time * 0.8 + took * 0.2;
        }
        self.out_buf = buf;
        self.draw_subtitle()
    }

    /// Appends the escape sequences for the cells that differ (by more than
    /// `tol` per channel) from what the terminal shows, and records the new
    /// state in `prev_rgb` / `prev_chars`.
    fn encode_cells(&mut self, rgb_data: &[u8], n: usize, full: bool, tol: i16, buf: &mut Vec<u8>) {
        // Where the cursor is (cell index), and the colors in effect.
        let mut cursor: Option<usize> = None;
        let mut cur_fg: Option<[u8; 3]> = None;
        let mut cur_bg: Option<[u8; 3]> = None;

        for i in 0..n {
            let c = self.cells[i];
            let off = i * 6;
            let fg = [rgb_data[off], rgb_data[off + 1], rgb_data[off + 2]];
            let bg = [rgb_data[off + 3], rgb_data[off + 4], rgb_data[off + 5]];
            if self.covered(i) {
                continue;
            }
            // A space shows only its background, a full block only its foreground.
            let shows_fg = c != ' ';
            let shows_bg = c != '█';

            if !full && self.prev_chars[i] == c {
                let p = &self.prev_rgb[off..off + 6];
                let same_fg = !shows_fg || close(&fg, &p[0..3], tol);
                let same_bg = !shows_bg || close(&bg, &p[3..6], tol);
                if same_fg && same_bg {
                    continue;
                }
            }

            if cursor != Some(i) || i % self.frame_cols == 0 {
                self.push_cell_position(buf, i, cursor);
            }

            let need_fg = shows_fg && !cur_fg.is_some_and(|f| close(&fg, &f, tol));
            let need_bg = shows_bg && !cur_bg.is_some_and(|b| close(&bg, &b, tol));
            if need_fg || need_bg {
                push_sgr(buf, need_fg.then_some(&fg), need_bg.then_some(&bg));
                if need_fg {
                    cur_fg = Some(fg);
                }
                if need_bg {
                    cur_bg = Some(bg);
                }
            }

            let mut utf8 = [0u8; 4];
            buf.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
            cursor = self.cursor_after(i);

            // Remember what the terminal now shows in this cell.
            self.prev_chars[i] = c;
            self.prev_rgb[off..off + 3].copy_from_slice(&cur_fg.unwrap_or(fg));
            self.prev_rgb[off + 3..off + 6].copy_from_slice(&cur_bg.unwrap_or(bg));
        }
    }

    /// Sleeps until the current frame is due, if it is.
    fn wait_until_due(&mut self) {
        self.wait_until_due_minus(Duration::ZERO);
    }

    /// Sleeps until `lead` before the current frame is due.
    fn wait_until_due_minus(&mut self, lead: Duration) {
        if let Some(due) = self.due.take() {
            let start = due.checked_sub(lead).unwrap_or(due);
            let wait = start.saturating_duration_since(std::time::Instant::now());
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
    }

    fn draw_subtitle(&mut self) -> IOResult<()> {
        if !self.subtitles_enabled {
            self.subtitle_box_covers(0);
            return Ok(());
        }
        let lock = self.output_lock();
        let _guard = Self::output_guard(&lock);
        // The host changed the layout since this frame was made: drop it;
        // the next one is drawn in full for the new layout.
        if !self.layout_is_current() {
            return Ok(());
        }

        let full_width = self.terminal_width as usize;
        // Calculate dynamic width based on terminal size and preference
        // 1.0 size = 60% of screen width, scaling with terminal
        // Minimum 40 chars to ensure readability on very small screens
        let target_width =
            (full_width as f64 * SUBTITLE_BASE_WIDTH_PERCENT * SUBTITLE_SIZE) as usize;
        let max_width = target_width.max(40).min(full_width.saturating_sub(4));
        self.subtitle_shown = self.get_current_subtitle();
        let lines = self.wrap_text(&self.subtitle_shown, max_width);

        // Dynamic height: Allow up to 1/4 of screen, minimum 3 lines
        // This ensures the box grows to fit text but doesn't take over whole
        // screen. Without a subtitle, the line kept for them stays blank.
        let height = self.terminal_height as usize;
        let rows = lines
            .len()
            .min((height / 4).max(3))
            .max(SUBTITLE_LINES as usize)
            .min(height);
        self.subtitle_box_covers(rows);

        let mut buf = b"\x1b[0;48;2;40;40;40;38;2;255;255;255;1m".to_vec();
        let blank = " ".repeat(full_width);
        for i in 0..rows {
            let row = height - rows + i;
            self.push_text(&mut buf, row, 0, &blank);
            if let Some(line) = lines.get(i) {
                let left = full_width.saturating_sub(line.width()) / 2;
                self.push_text(&mut buf, row, left, line);
            }
        }
        buf.extend_from_slice(b"\x1b[0m");
        let mut out = stdout().lock();
        out.write_all(&buf)?;
        out.flush()
    }

    /// Records how many rows the subtitle box covers now. If it got smaller, the
    /// rows it gave back still show the old box: the picture is redrawn in full,
    /// as delta rendering would skip every cell that hasn't changed underneath.
    fn subtitle_box_covers(&mut self, rows: usize) {
        if rows < self.subtitle_rows {
            self.redraw_all();
        }
        self.subtitle_rows = rows;
    }

    /// Whether another subtitle is due although no new frame is: one that has just been
    /// downloaded, while paused.
    fn subtitle_came(&self) -> bool {
        let downloads = |store: &Arc<SubtitleStore>| store.downloads();
        self.subtitles_enabled
            && self.subtitles.as_ref().is_some_and(downloads)
            && self.get_current_subtitle() != self.subtitle_shown
    }

    fn get_current_subtitle(&self) -> String {
        let Some(store) = &self.subtitles else {
            return String::new();
        };
        let pos = self
            .playback_clock
            .as_ref()
            .map_or_else(|| self.status.position(), |clock| clock.get_position());
        store.get_subtitle_at(pos).unwrap_or_default()
    }

    fn wrap_text(&self, text: &str, max_width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        let mut current_line = String::new();

        for word in text.split_whitespace().flat_map(|w| pieces(w, max_width)) {
            if current_line.is_empty() {
                current_line = word.to_string();
            } else if current_line.width() + 1 + word.width() <= max_width {
                current_line.push(' ');
                current_line.push_str(word);
            } else {
                lines.push(current_line);
                current_line = word.to_string();
            }
        }

        if !current_line.is_empty() {
            lines.push(current_line);
        }

        lines
    }

    /// Sends a control command to the media processing thread.
    ///
    /// # Arguments
    ///
    /// * `control` - The control command to send.
    ///
    /// # Errors
    ///
    /// Returns an error if there is an issue with the terminal operations.
    /// or communication with the pipeline.
    fn send_control(&self, control: MediaControl) -> Result<(), MyError> {
        self.tx_control
            .send(control)
            .map_err(|e| MyError::Terminal(format!("{error}: {e:?}", error = ERROR_CHANNEL, e = e)))
    }
}

/// `word` in pieces that fit into `max_width`. (Chinese and Japanese are written
/// without spaces, so a "word" can be a whole sentence.)
fn pieces(word: &str, max_width: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let (mut start, mut width) = (0, 0);
    for (at, character) in word.char_indices() {
        let wide = character.width().unwrap_or(0);
        // (An emoji can be several, joined.)
        let joined = word[..at].ends_with('\u{200d}');
        if width + wide > max_width && at > start && !joined {
            pieces.push(&word[start..at]);
            (start, width) = (at, 0);
        }
        width += wide;
    }
    pieces.push(&word[start..]);
    pieces
}

/// Start and end of a synchronized update (DEC mode 2026): the terminal shows
/// the frame once it is complete, so it never tears. Terminals without it
/// ignore the sequence.
const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";

/// How far each channel may drift before a cell or color counts as changed.
/// Video noise changes nearly every cell a little every frame; ignoring
/// changes this small cuts the bytes sent several times over with no visible
/// difference.
const COLOR_TOLERANCE: i16 = 4;

/// The colors (RGB bytes) in shades of gray, as bright as they look (BT.601).
fn to_gray(rgb: &[u8]) -> Vec<u8> {
    rgb.chunks_exact(3)
        .flat_map(|c| {
            let luma = 299 * c[0] as u32 + 587 * c[1] as u32 + 114 * c[2] as u32;
            [((luma + 500) / 1000) as u8; 3]
        })
        .collect()
}

fn close(a: &[u8], b: &[u8], tolerance: i16) -> bool {
    (0..3).all(|c| (a[c] as i16 - b[c] as i16).abs() <= tolerance)
}

fn push_num(buf: &mut Vec<u8>, n: usize) {
    if n >= 10 {
        push_num(buf, n / 10);
    }
    buf.push(b'0' + (n % 10) as u8);
}

/// Cursor to (row, col), both 1-based.
fn push_cursor_to(buf: &mut Vec<u8>, row: usize, col: usize) {
    buf.extend_from_slice(b"\x1b[");
    push_num(buf, row);
    buf.push(b';');
    push_num(buf, col);
    buf.push(b'H');
}

fn push_cursor_forward(buf: &mut Vec<u8>, n: usize) {
    buf.extend_from_slice(b"\x1b[");
    if n > 1 {
        push_num(buf, n);
    }
    buf.push(b'C');
}

/// One SGR sequence setting the given 24-bit foreground and/or background.
fn push_sgr(buf: &mut Vec<u8>, fg: Option<&[u8; 3]>, bg: Option<&[u8; 3]>) {
    buf.extend_from_slice(b"\x1b[");
    let mut first = true;
    for (code, color) in [(b"38;2;", fg), (b"48;2;", bg)] {
        let Some(color) = color else { continue };
        if !first {
            buf.push(b';');
        }
        first = false;
        buf.extend_from_slice(code);
        push_num(buf, color[0] as usize);
        buf.push(b';');
        push_num(buf, color[1] as usize);
        buf.push(b';');
        push_num(buf, color[2] as usize);
    }
    buf.push(b'm');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::{bounded, unbounded};

    fn test_terminal(w_mod: u32) -> Terminal {
        let (_tx_frames, rx_frames) = bounded::<Option<TimedFrame>>(1);
        let (tx_control, _rx_control) = unbounded::<MediaControl>();
        Terminal::new(
            false,
            w_mod,
            rx_frames,
            tx_control,
            None,
            None,
            Arc::new(PlaybackStatus::default()),
        )
    }

    #[test]
    fn test_text_without_spaces_is_wrapped() {
        assert_eq!(pieces("word", 10), ["word"]);
        assert_eq!(pieces("字幕がある", 4), ["字幕", "があ", "る"]);
        assert_eq!(pieces("字幕", 1), ["字", "幕"]);
        let coder = "\u{1f469}\u{200d}\u{1f4bb}";
        assert_eq!(
            pieces(&format!("xx{coder}x"), 4),
            [&format!("xx{coder}"), "x"]
        );
    }

    #[test]
    fn test_smaller_subtitle_box_redraws_the_picture() {
        let mut terminal = test_terminal(1);
        terminal.prev_rgb = vec![1; 6];
        terminal.subtitle_box_covers(4);
        terminal.subtitle_box_covers(4);
        assert!(!terminal.prev_rgb.is_empty()); // same size: nothing uncovered
        terminal.subtitle_box_covers(1);
        assert!(terminal.prev_rgb.is_empty());
        assert!(terminal.redraw_pending);
    }

    #[test]
    fn test_blanks_the_picture_around_popups() {
        let mut terminal = test_terminal(1);
        (terminal.terminal_width, terminal.terminal_height) = (4, 2);
        terminal.overlays = vec![Viewport {
            x: 1,
            y: 1,
            width: 2,
            height: 1,
        }];
        terminal.rebuild_mask();
        let mut buf = Vec::new();
        terminal.blank_video(&mut buf);
        assert_eq!(buf, b"\x1b[0m\x1b[1;1H    \x1b[2;1H \x1b[2;4H ");
    }

    #[test]
    fn test_gray_is_as_bright_as_the_color() {
        let rgb = [255, 255, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 10, 10, 10];
        assert_eq!(
            to_gray(&rgb),
            [
                255, 255, 255, 0, 0, 0, 76, 76, 76, 150, 150, 150, 10, 10, 10
            ]
        );
    }

    #[test]
    fn test_frames_of_every_kind_fit() {
        let mut terminal = test_terminal(2);
        (terminal.terminal_width, terminal.terminal_height) = (81, 24);
        assert_eq!(terminal.frame_layout(81 * 24), Some((81, 1)));
        assert_eq!(terminal.frame_layout(40 * 24), Some((40, 2))); // wide characters
        assert_eq!(terminal.frame_layout(80 * 24), None); // made for another size
        terminal.subtitles_enabled = true; // a line less for the video
        assert_eq!(terminal.frame_layout(81 * 23), Some((81, 1)));
        assert_eq!(terminal.frame_layout(81 * 24), None);
        terminal.terminal_height = 0;
        assert_eq!(terminal.frame_layout(0), None);
    }

    #[test]
    fn test_overlays_cover_wide_characters_and_text() {
        let mut terminal = test_terminal(2);
        (terminal.terminal_width, terminal.terminal_height) = (8, 2);
        terminal.origin = (10, 5);
        terminal.overlays = vec![Viewport {
            x: 13,
            y: 6,
            width: 2,
            height: 1,
        }];
        terminal.rebuild_mask();
        (terminal.frame_cols, terminal.char_width) = (4, 2);
        let covered: Vec<usize> = (0..8).filter(|i| terminal.covered(*i)).collect();
        assert_eq!(covered, [5, 6]); // second row, columns 2-3 and 4-5

        let mut buf = Vec::new();
        terminal.push_text(&mut buf, 1, 1, "abcdefghijk");
        // Around the overlay, and no further than the edge.
        assert_eq!(buf, b"\x1b[7;12Hab\x1b[7;16Hefg");
        // Wide characters: not when they would reach into it, or over the edge.
        buf.clear();
        terminal.push_text(&mut buf, 1, 0, "日本語字");
        assert_eq!(String::from_utf8(buf).unwrap(), "\x1b[7;11H日\x1b[7;17H字");
    }

    #[test]
    fn test_frames_that_do_not_fit_change_nothing() {
        let mut terminal = test_terminal(1);
        terminal.last_frame = Some(Frame::Cells(("last".into(), Vec::new())));
        terminal
            .handle_command(Command::SetGrayscale(true))
            .unwrap();
        assert!(terminal.redraw_pending);
        terminal
            .show(Frame::Cells(("x".into(), vec![0; 3])))
            .unwrap(); // made for another size
        assert!(terminal.redraw_pending);
        assert!(matches!(terminal.last_frame.as_ref(), Some(Frame::Cells((s, _))) if s == "last"));
        // The last one doesn't fit either: don't try it over and over.
        terminal.show_last_again().unwrap();
        assert!(!terminal.redraw_pending && terminal.last_frame.is_some());
    }
}
