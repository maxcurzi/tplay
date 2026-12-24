//! The `terminal` module draws frames into a rectangle of the terminal that a
//! host program (the `tplay` command, or a TUI) gives it, and takes the
//! host's commands (resize, grayscale, subtitles, overlays).
use crate::{
    StringInfo, TimedFrame,
    common::{errors::*, sync::PlaybackClock},
    msg::broker::Control as MediaControl,
    subtitle::SubtitleManager,
};
use crossbeam_channel::{Receiver, Sender};
use crossterm::{
    cursor::MoveTo,
    execute,
    style::{
        Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
    },
};
use std::{
    io::{Result as IOResult, Write, stdout},
    sync::{Arc, Mutex, MutexGuard, RwLock},
    time::Duration,
};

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
    subtitle_text: Option<Arc<RwLock<String>>>,
    subtitles_enabled: bool,
    terminal_width: u16,
    terminal_height: u16,
    local_subtitles: Option<SubtitleManager>,
    playback_clock: Option<Arc<PlaybackClock>>,
    /// Previous frame's RGB data for delta rendering (only redraw changed cells)
    prev_rgb: Vec<u8>,
    /// Embedded in a host program, drawing at `origin` (column, row).
    embed: Option<Embed>,
    origin: (u16, u16),
    /// Version of the host's layout applied (see `Layout`).
    layout_version: u64,
    /// Host rectangles on top of the video, and the cells they cover.
    overlays: Vec<Viewport>,
    mask: Vec<bool>,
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
}

impl Terminal {
    /// Constructs a new Terminal.
    ///
    /// # Arguments
    ///
    /// * `use_grayscale` - Whether to use grayscale colors.
    /// * `rx_buffer` - The channel for receiving the processed frames from the media processing
    ///   thread.
    /// * `tx_control` - The channel for sending control events to the media processing thread.
    /// * `barrier` - The barrier for synchronizing the media processing thread and the terminal
    ///   thread.
    pub fn new(
        use_grayscale: bool,
        rx_buffer: Receiver<Option<TimedFrame>>,
        tx_control: Sender<MediaControl>,
        subtitle_text: Option<Arc<RwLock<String>>>,
        local_subtitles: Option<SubtitleManager>,
        playback_clock: Option<Arc<PlaybackClock>>,
    ) -> Self {
        Self {
            state: State::Running,
            rx_buffer,
            tx_control,
            use_grayscale,
            subtitle_text,
            subtitles_enabled: false,
            terminal_width: 80,
            terminal_height: 24,
            local_subtitles,
            playback_clock,
            prev_rgb: Vec::new(),
            embed: None,
            origin: (0, 0),
            layout_version: 0,
            overlays: Vec::new(),
            mask: Vec::new(),
            due: None,
            write_time: 0.0,
            prev_chars: Vec::new(),
            cells: Vec::new(),
            out_buf: Vec::new(),
            subtitle_rows: 0,
        }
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
        self.prev_rgb.clear();
        self.prev_chars.clear();
        resized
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
                    self.draw(&s)?;
                }
                Ok(None) | Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    self.state = State::Stopped;
                }
            }
        }
        Ok(())
    }

    fn handle_command(&mut self, command: Command) -> Result<(), MyError> {
        match command {
            Command::SetGrayscale(gray) => {
                self.use_grayscale = gray;
                self.prev_rgb.clear();
                self.prev_chars.clear();
            }
            Command::ToggleSubtitles => {
                self.subtitles_enabled = !self.subtitles_enabled;
                if let Some(manager) = self.local_subtitles.as_mut() {
                    manager.set_enabled(self.subtitles_enabled);
                }
                self.send_control(MediaControl::ToggleSubtitle)?;
                if !self.subtitles_enabled {
                    // Blank the subtitle area; the video takes it back.
                    let rows = SUBTITLE_LINES.min(self.terminal_height);
                    let origin = (self.origin.0, self.origin.1 + self.terminal_height - rows);
                    self.blank(origin, self.terminal_width, rows)?;
                }
                self.prev_rgb.clear();
                self.prev_chars.clear();
                self.send_control(MediaControl::Resize(
                    self.terminal_width,
                    self.video_height(),
                ))?;
            }
            Command::CycleSubtitles => {
                if let Some(manager) = self.local_subtitles.as_mut() {
                    manager.cycle_track();
                }
                self.send_control(MediaControl::CycleSubtitle)?;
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

    /// Marks the cells of the rectangle that overlays cover (`mask[i]`:
    /// cell `i`, row by row), so drawing can skip them cheaply.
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

    /// Whether an overlay covers cell `i` of the rectangle.
    fn covered(&self, i: usize) -> bool {
        self.mask.get(i).copied().unwrap_or(false)
    }

    /// Blanks a rectangle of the screen (the subtitle line, when hidden).
    fn blank(&self, (x, y): (u16, u16), width: u16, height: u16) -> IOResult<()> {
        let lock = self.output_lock();
        let _guard = Self::output_guard(&lock);
        let mut buf = Vec::new();
        buf.extend_from_slice(b"\x1b[0m");
        let spaces = " ".repeat(width as usize);
        for row in 0..height {
            push_cursor_to(&mut buf, (y + row) as usize + 1, x as usize + 1);
            buf.extend_from_slice(spaces.as_bytes());
        }
        let mut out = stdout().lock();
        out.write_all(&buf)?;
        out.flush()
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
    /// # Errors
    ///
    /// Returns an error if there is an issue with the terminal operations.
    fn draw(&mut self, (string, rgb_data): &StringInfo) -> IOResult<()> {
        // Two-color frames (half blocks, sextants) have 6 bytes per character
        // instead of 3.
        self.cells.clear();
        self.cells
            .extend(string.chars().filter(|c| *c != '\r' && *c != '\n'));
        let n = self.cells.len();
        let is_two_color = n > 0 && rgb_data.len() == n * 6;

        // A frame made for the previous size (a resize is in flight) would
        // spill outside the rectangle: skip it, the next one will fit.
        if n != self.terminal_width as usize * self.terminal_height as usize {
            return Ok(());
        }
        if is_two_color {
            return self.draw_two_color(rgb_data);
        }
        self.draw_characters(string, rgb_data)
    }

    /// Draws a frame of one-color characters (3 bytes of RGB per character),
    /// sending only the characters that changed since the last frame.
    fn draw_characters(&mut self, string: &str, rgb_data: &[u8]) -> IOResult<()> {
        self.wait_until_due();
        let n = self.cells.len();
        // Newlines (`new_lines`) carry two pixels of RGB padding each: skip
        // them, cells are positioned explicitly.
        let pixels = string
            .chars()
            .zip(rgb_data.chunks(3))
            .filter(|(c, _)| *c != '\r' && *c != '\n')
            .map(|(_, rgb)| rgb);
        let full = self.prev_rgb.len() != n * 3 || self.prev_chars.len() != n;
        if full {
            self.prev_rgb.clear();
            self.prev_rgb.resize(n * 3, 0);
            self.prev_chars.clear();
            self.prev_chars.resize(n, '\0');
        }
        let term_w = (self.terminal_width as usize).max(1);
        let use_color = !self.use_grayscale;
        let mut buf = std::mem::take(&mut self.out_buf);
        buf.clear();
        let mut last_color: Option<[u8; 3]> = None;
        let mut cursor: Option<usize> = None;

        for (i, rgb) in pixels.enumerate().take(n) {
            let c = self.cells[i];
            let color = [rgb[0], rgb[1], rgb[2]];
            let off = i * 3;
            if self.covered(i)
                || (!full
                    && self.prev_chars[i] == c
                    && (!use_color || self.prev_rgb[off..off + 3] == color))
            {
                continue;
            }
            if cursor != Some(i) || i % term_w == 0 {
                self.push_cell_position(&mut buf, i, term_w, cursor);
            }
            if use_color && last_color != Some(color) {
                push_sgr(&mut buf, Some(&color), None);
                last_color = Some(color);
            }
            let mut utf8 = [0u8; 4];
            buf.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
            cursor = Some(i + 1);
            self.prev_chars[i] = c;
            self.prev_rgb[off..off + 3].copy_from_slice(&color);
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

    /// Moves the cursor to cell `i` of the rectangle: a short relative move
    /// along the same row when possible, else an absolute one.
    fn push_cell_position(
        &self,
        buf: &mut Vec<u8>,
        i: usize,
        term_w: usize,
        cursor: Option<usize>,
    ) {
        let (row, col) = (i / term_w, i % term_w);
        match cursor {
            // Same row, not waiting to wrap: a short relative move.
            Some(p) if p < i && p / term_w == row && p % term_w != 0 => {
                push_cursor_forward(buf, i - p);
            }
            _ => push_cursor_to(
                buf,
                row + 1 + self.origin.1 as usize,
                col + 1 + self.origin.0 as usize,
            ),
        }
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
        self.encode_cells(rgb_data, n, full, COLOR_TOLERANCE, &mut buf);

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
        let term_w = (self.terminal_width as usize).max(1);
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

            if cursor != Some(i) || i % term_w == 0 {
                self.push_cell_position(buf, i, term_w, cursor);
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
            cursor = Some(i + 1);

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
        let (ox, oy) = self.origin;

        let subtitle = self.get_current_subtitle();
        if subtitle.is_empty() {
            self.subtitle_box_covers(SUBTITLE_LINES as usize);
            let subtitle_y = self.terminal_height.saturating_sub(SUBTITLE_LINES);
            let full_width = self.terminal_width as usize;
            let mut out = stdout();
            for y in subtitle_y..self.terminal_height {
                execute!(
                    out,
                    MoveTo(ox, oy + y),
                    SetBackgroundColor(Color::Rgb {
                        r: 40,
                        g: 40,
                        b: 40
                    }),
                    Print(" ".repeat(full_width)),
                    ResetColor
                )?;
            }
            out.flush()?;
            return Ok(());
        }

        let full_width = self.terminal_width as usize;
        // Calculate dynamic width based on terminal size and preference
        // 1.0 size = 60% of screen width, scaling with terminal
        // Minimum 40 chars to ensure readability on very small screens
        let target_width =
            (full_width as f64 * SUBTITLE_BASE_WIDTH_PERCENT * SUBTITLE_SIZE) as usize;
        let max_width = target_width.max(40).min(full_width.saturating_sub(4));

        let wrapped_lines = self.wrap_text(&subtitle, max_width);

        // Dynamic height: Allow up to 1/4 of screen, minimum 3 lines
        // This ensures the box grows to fit text but doesn't take over whole screen
        let lines_count = wrapped_lines.len();
        let max_visual_lines = (self.terminal_height as usize / 4).max(3);
        let lines_to_draw = lines_count.min(max_visual_lines);
        self.subtitle_box_covers(lines_to_draw);

        // Calculate Y start based on lines to draw
        let subtitle_y = self.terminal_height.saturating_sub(lines_to_draw as u16);
        let mut out = stdout();

        // Fill background for the dynamic height area
        for i in 0..lines_to_draw {
            let y = subtitle_y + i as u16;
            execute!(
                out,
                MoveTo(ox, oy + y),
                SetBackgroundColor(Color::Rgb {
                    r: 40,
                    g: 40,
                    b: 40
                }),
                Print(" ".repeat(full_width)),
                ResetColor
            )?;
        }

        for (i, line) in wrapped_lines.iter().take(lines_to_draw).enumerate() {
            let y = subtitle_y + i as u16;
            let padding = full_width.saturating_sub(line.len()) / 2;
            let padded_line = format!("{:>width$}", line, width = padding + line.len());
            let fill_spaces = full_width.saturating_sub(padded_line.len());

            execute!(
                out,
                MoveTo(ox, oy + y),
                SetBackgroundColor(Color::Rgb {
                    r: 40,
                    g: 40,
                    b: 40
                }),
                SetForegroundColor(Color::Rgb {
                    r: 255,
                    g: 255,
                    b: 255
                }),
                SetAttribute(Attribute::Bold),
                Print(&padded_line),
                Print(" ".repeat(fill_spaces)),
                SetAttribute(Attribute::Reset),
                ResetColor
            )?;
        }

        out.flush()?;
        Ok(())
    }

    /// Records how many rows the subtitle box covers now. If it got smaller, the
    /// rows it gave back still show the old box: the picture is redrawn in full,
    /// as delta rendering would skip every cell that hasn't changed underneath.
    fn subtitle_box_covers(&mut self, rows: usize) {
        if rows < self.subtitle_rows {
            self.prev_rgb.clear();
        }
        self.subtitle_rows = rows;
    }

    fn get_current_subtitle(&self) -> String {
        if let Some(ref manager) = self.local_subtitles {
            if let Some(ref clock) = self.playback_clock {
                let pos = clock.get_position();
                if let Some(text) = manager.get_subtitle_at(pos) {
                    return text.to_string();
                }
            }
        }

        if let Some(ref lock) = self.subtitle_text {
            if let Ok(text) = lock.read() {
                return text.clone();
            }
        }

        String::new()
    }

    fn wrap_text(&self, text: &str, max_width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        let mut current_line = String::new();

        for word in text.split_whitespace() {
            if current_line.is_empty() {
                current_line = word.to_string();
            } else if current_line.len() + 1 + word.len() <= max_width {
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

    #[test]
    fn test_smaller_subtitle_box_redraws_the_picture() {
        let (_tx_frames, rx_frames) = bounded::<Option<TimedFrame>>(1);
        let (tx_control, _rx_control) = unbounded::<MediaControl>();
        let mut terminal = Terminal::new(false, rx_frames, tx_control, None, None, None);

        terminal.prev_rgb = vec![1; 6];
        terminal.subtitle_box_covers(4);
        terminal.subtitle_box_covers(4);
        assert!(!terminal.prev_rgb.is_empty()); // same size: nothing uncovered
        terminal.subtitle_box_covers(1);
        assert!(terminal.prev_rgb.is_empty());
    }
}
