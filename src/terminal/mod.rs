//! The `terminal` module provides functionality for displaying an animation in
//! the terminal and handling user input events such as pausing/continuing,
//! resizing, and changing character maps.
use crate::{
    StringInfo, TimedFrame,
    common::{errors::*, sync::PlaybackClock},
    msg::broker::Control as MediaControl,
    subtitle::SubtitleManager,
};
use crossbeam_channel::{Receiver, Sender};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute,
    style::{
        Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
    },
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, SetTitle},
};
use std::{
    io::{Result as IOResult, Write, stdout},
    sync::{Arc, RwLock},
    time::Duration,
};

/// Represents the playback state of the Terminal.
#[derive(PartialEq)]
enum State {
    /// The Terminal is currently playing the animation.
    Running,
    /// The Terminal has paused the animation.
    Paused,
    /// The Terminal has stopped the animation.
    Stopped,
}

/// Default seek step in seconds for arrow key navigation.
const SEEK_STEP_SECONDS: f64 = 5.0;
/// Larger seek step in seconds for j/l navigation (YouTube-style).
const SEEK_STEP_LARGE_SECONDS: f64 = 10.0;
/// Number of lines reserved at the bottom for subtitles.
const SUBTITLE_LINES: u16 = 1;
/// Default modest size scaling factor (1.0 = ~60% of width)
const SUBTITLE_SIZE: f64 = 1.0;
/// Base percentage of screen width used for subtitles at size 1.0
const SUBTITLE_BASE_WIDTH_PERCENT: f64 = 0.6;

/// The `Terminal` struct handles the display of the animation in the terminal and
/// user input events.
pub struct Terminal {
    /// The foreground color for the terminal display.
    fg_color: Color,
    /// The background color for the terminal display.
    bg_color: Color,
    /// The title of the terminal window.
    title: String,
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
    /// Constructs a new Terminal with the specified title.
    ///
    /// # Arguments
    ///
    /// * `title` - The title for the terminal window.
    /// * `use_grayscale` - Whether to use grayscale colors.
    /// * `rx_buffer` - The channel for receiving the processed frames from the media processing
    ///   thread.
    /// * `tx_control` - The channel for sending control events to the media processing thread.
    /// * `barrier` - The barrier for synchronizing the media processing thread and the terminal
    ///   thread.
    pub fn new(
        title: String,
        use_grayscale: bool,
        rx_buffer: Receiver<Option<TimedFrame>>,
        tx_control: Sender<MediaControl>,
        subtitle_text: Option<Arc<RwLock<String>>>,
        local_subtitles: Option<SubtitleManager>,
        playback_clock: Option<Arc<PlaybackClock>>,
    ) -> Self {
        Self {
            fg_color: Color::White,
            bg_color: Color::Black,
            title,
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
            due: None,
            write_time: 0.0,
            prev_chars: Vec::new(),
            cells: Vec::new(),
            out_buf: Vec::new(),
            subtitle_rows: 0,
        }
    }

    pub fn run(&mut self, barrier: std::sync::Arc<std::sync::Barrier>) -> Result<(), MyError> {
        execute!(stdout(), EnterAlternateScreen, SetTitle(&self.title))?;
        terminal::enable_raw_mode()?;

        // Clear screen
        self.clear()?;

        // Initialize terminal size and pass adjusted size to pipeline
        // Only reserve SUBTITLE_LINES at the bottom if subtitles are enabled
        let (width, height) = terminal::size()?;
        self.terminal_width = width;
        self.terminal_height = height;
        let video_height = if self.subtitles_enabled {
            height.saturating_sub(SUBTITLE_LINES)
        } else {
            height
        };
        self.send_control(MediaControl::Resize(width, video_height))?;

        barrier.wait();
        // Begin drawing and event loop
        while self.state != State::Stopped {
            // Poll and handle events
            if event::poll(Duration::ZERO)? {
                let ev = event::read()?;
                self.handle_event(ev)?;
            }

            // Wait briefly for the next frame (returns as soon as one arrives)
            // instead of spinning a core at 100%.
            match self.rx_buffer.recv_timeout(Duration::from_millis(4)) {
                Ok(Some((s, due))) => {
                    self.due = due;
                    self.draw(&s)?;
                    self.draw_subtitle()?;
                }
                Ok(None) => {
                    // Pipeline heartbeat: nothing to draw.
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    // No frame available right now.
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    // Producer dropped: exit gracefully.
                    self.state = State::Stopped;
                }
            }
        }

        self.cleanup()?;
        Ok(())
    }

    /// Clears the terminal screen and sets the initial terminal state.
    ///
    /// # Errors
    ///
    /// Returns an error if there is an issue with the terminal operations.
    fn clear(&self) -> IOResult<()> {
        execute!(
            stdout(),
            Clear(ClearType::All),
            Hide,
            SetForegroundColor(self.fg_color),
            SetBackgroundColor(self.bg_color),
            MoveTo(0, 0),
            ResetColor,
        )?;
        stdout().flush()?;
        Ok(())
    }

    /// Restores the terminal to its original state after the animation has stopped.
    ///
    /// # Errors
    ///
    /// Returns an error if there is an issue with the terminal operations.
    fn cleanup(&self) -> IOResult<()> {
        // Restore terminal state
        execute!(
            stdout(),
            ResetColor,
            Clear(ClearType::All),
            Show,
            LeaveAlternateScreen
        )?;
        terminal::disable_raw_mode()?;
        Ok(())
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
        use std::fmt::Write;

        // Detect half-block mode: 6 bytes per character instead of 3
        let char_count = string.chars().filter(|c| *c != '\r' && *c != '\n').count();
        let is_halfblock = char_count > 0 && rgb_data.len() == char_count * 6;

        if is_halfblock {
            return self.draw_two_color(string, rgb_data);
        }
        self.wait_until_due();

        let can_delta = self.prev_rgb.len() == rgb_data.len() && !rgb_data.is_empty();

        if can_delta {
            // Delta render: only emit cells whose RGB changed since last frame
            let term_w = self.terminal_width as usize;
            let use_color = !self.use_grayscale;
            let mut buf = String::with_capacity(string.len() * if use_color { 4 } else { 2 });
            let mut last_color: Option<[u8; 3]> = None;
            let mut cursor_at: Option<usize> = None;

            for (i, (c, (rgb, prev))) in string
                .chars()
                .zip(rgb_data.chunks(3).zip(self.prev_rgb.chunks(3)))
                .enumerate()
            {
                if rgb == prev {
                    continue;
                }

                // Position cursor if not already there, or at row boundary
                // (row boundaries need explicit positioning for terminal auto-wrap safety)
                if cursor_at != Some(i) || (term_w > 0 && i % term_w == 0) {
                    let _ = write!(buf, "\x1b[{};{}H", i / term_w + 1, i % term_w + 1);
                    last_color = None;
                }

                if use_color {
                    let color = [rgb[0], rgb[1], rgb[2]];
                    if last_color != Some(color) {
                        let _ = write!(buf, "\x1b[38;2;{};{};{}m{}", rgb[0], rgb[1], rgb[2], c);
                        last_color = Some(color);
                    } else {
                        buf.push(c);
                    }
                } else {
                    buf.push(c);
                }

                cursor_at = Some(i + 1);
            }

            if !buf.is_empty() {
                if use_color {
                    buf.push_str("\x1b[0m");
                }
                let mut out = stdout().lock();
                out.write_all(SYNC_BEGIN)?;
                out.write_all(buf.as_bytes())?;
                out.write_all(SYNC_END)?;
                out.flush()?;
            }
        } else if self.use_grayscale {
            // Full grayscale redraw (first frame or after invalidation)
            let mut out = stdout();
            out.write_all(SYNC_BEGIN)?;
            execute!(out, MoveTo(0, 0), Print(string), MoveTo(0, 0))?;
            out.write_all(SYNC_END)?;
            out.flush()?;
        } else {
            // Full color redraw with adjacent-color dedup
            let mut colored_string = String::with_capacity(string.len() * 22);
            let mut prev: [u8; 3] = [0, 0, 0];
            let mut first = true;
            for (c, rgb) in string.chars().zip(rgb_data.chunks(3)) {
                if first || rgb[0] != prev[0] || rgb[1] != prev[1] || rgb[2] != prev[2] {
                    let _ = write!(
                        colored_string,
                        "\x1b[38;2;{};{};{}m{}",
                        rgb[0], rgb[1], rgb[2], c
                    );
                    prev = [rgb[0], rgb[1], rgb[2]];
                    first = false;
                } else {
                    colored_string.push(c);
                }
            }
            colored_string.push_str("\x1b[0m");
            let mut out = stdout();
            out.write_all(SYNC_BEGIN)?;
            execute!(out, MoveTo(0, 0), Print(&colored_string), MoveTo(0, 0))?;
            out.write_all(SYNC_END)?;
            out.flush()?;
        }

        // Save current frame for next delta comparison (reuses allocation)
        self.prev_rgb.clear();
        self.prev_rgb.extend_from_slice(rgb_data);

        Ok(())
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
    fn draw_two_color(&mut self, string: &str, rgb_data: &[u8]) -> IOResult<()> {
        self.cells.clear();
        self.cells
            .extend(string.chars().filter(|c| *c != '\r' && *c != '\n'));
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
            let write_started = std::time::Instant::now();
            let mut out = stdout().lock();
            out.write_all(&buf)?;
            out.flush()?;
            drop(out);
            let took = write_started.elapsed().as_secs_f64();
            self.write_time = self.write_time * 0.8 + took * 0.2;
        }
        self.out_buf = buf;
        Ok(())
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
                let (row, col) = (i / term_w, i % term_w);
                match cursor {
                    // Same row, not waiting to wrap: a short relative move.
                    Some(p) if p < i && p / term_w == row && p % term_w != 0 => {
                        push_cursor_forward(buf, i - p);
                    }
                    _ => push_cursor_to(buf, row + 1, col + 1),
                }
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

        let subtitle = self.get_current_subtitle();
        if subtitle.is_empty() {
            self.subtitle_box_covers(SUBTITLE_LINES as usize);
            let subtitle_y = self.terminal_height.saturating_sub(SUBTITLE_LINES);
            let full_width = self.terminal_width as usize;
            let mut out = stdout();
            for y in subtitle_y..self.terminal_height {
                execute!(
                    out,
                    MoveTo(0, y),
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
                MoveTo(0, y),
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
                MoveTo(0, y),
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

    /// Handles user input events such as pausing/continuing, resizing, and
    /// changing character maps.
    ///
    /// # Arguments
    ///
    /// * `event` - The event received from the terminal.
    ///
    /// # Errors
    ///
    /// Returns an error if there is an issue with the terminal operations.
    fn handle_event(&mut self, event: Event) -> IOResult<()> {
        match event {
            // Quit
            Event::Key(KeyEvent {
                code: KeyCode::Char('q') | KeyCode::Char('Q'),
                ..
            })
            | Event::Key(KeyEvent {
                code: KeyCode::Char('c') | KeyCode::Char('C'),
                modifiers: event::KeyModifiers::CONTROL,
                ..
            })
            | Event::Key(KeyEvent {
                code: KeyCode::Esc, ..
            }) => {
                self.state = State::Stopped;
                self.send_control(MediaControl::Exit)?;
            }

            // Pause/Continue
            Event::Key(KeyEvent {
                code: KeyCode::Char(' '),
                ..
            }) => {
                self.send_control(MediaControl::PauseContinue)?;
                self.state = match self.state {
                    State::Running => State::Paused,
                    State::Paused => State::Running,
                    State::Stopped => State::Stopped,
                };
            }

            // Resize
            Event::Resize(width, height) => {
                self.terminal_width = width;
                self.terminal_height = height;
                // Only reserve SUBTITLE_LINES at the bottom if subtitles are enabled
                let video_height = if self.subtitles_enabled {
                    height.saturating_sub(SUBTITLE_LINES)
                } else {
                    height
                };
                self.send_control(MediaControl::Resize(width, video_height))?;
                // Drain buffer
                while self
                    .rx_buffer
                    .recv_timeout(Duration::from_millis(1))
                    .is_ok()
                { /* Do nothing */ }
            }

            // Change character map
            Event::Key(KeyEvent {
                code: KeyCode::Char(digit),
                ..
            }) if digit.is_ascii_digit() => {
                self.prev_rgb.clear(); // force full redraw on char map change
                self.send_control(MediaControl::SetCharMap(digit.to_digit(10).unwrap_or_else(
                    || panic!("{error}: {digit:?}", error = ERROR_PARSE_DIGIT_FAILED),
                )))?;
            }

            // Toggle grayscale mode
            Event::Key(KeyEvent {
                code: KeyCode::Char('g') | KeyCode::Char('G'),
                ..
            }) => {
                self.use_grayscale = !self.use_grayscale;
                self.prev_rgb.clear(); // force full redraw on mode change
                self.send_control(MediaControl::SetGrayscale(self.use_grayscale))?;
            }

            // Mute/unmute
            Event::Key(KeyEvent {
                code: KeyCode::Char('m') | KeyCode::Char('M'),
                ..
            }) => {
                self.send_control(MediaControl::MuteUnmute)?;
            }
            Event::Key(KeyEvent {
                code: KeyCode::Up, ..
            }) => {
                self.send_control(MediaControl::VolumeUp)?;
            }
            Event::Key(KeyEvent {
                code: KeyCode::Down,
                ..
            }) => {
                self.send_control(MediaControl::VolumeDown)?;
            }
            // Seek forward (right arrow)
            Event::Key(KeyEvent {
                code: KeyCode::Right,
                ..
            }) => {
                self.send_control(MediaControl::Seek(SEEK_STEP_SECONDS))?;
            }

            // Seek backward (left arrow)
            Event::Key(KeyEvent {
                code: KeyCode::Left,
                ..
            }) => {
                self.send_control(MediaControl::Seek(-SEEK_STEP_SECONDS))?;
            }

            // Seek forward 10s (l key, YouTube-style)
            Event::Key(KeyEvent {
                code: KeyCode::Char('l'),
                ..
            }) => {
                self.send_control(MediaControl::Seek(SEEK_STEP_LARGE_SECONDS))?;
            }

            // Seek backward 10s (j key, YouTube-style)
            Event::Key(KeyEvent {
                code: KeyCode::Char('j'),
                ..
            }) => {
                self.send_control(MediaControl::Seek(-SEEK_STEP_LARGE_SECONDS))?;
            }

            // Toggle subtitles on/off (Shift+C)
            Event::Key(KeyEvent {
                code: KeyCode::Char('C'),
                modifiers: KeyModifiers::SHIFT,
                ..
            }) => {
                self.subtitles_enabled = !self.subtitles_enabled;

                if let Some(ref mut manager) = self.local_subtitles {
                    manager.set_enabled(self.subtitles_enabled);
                }

                self.send_control(MediaControl::ToggleSubtitle)?;

                let video_height = if self.subtitles_enabled {
                    self.terminal_height.saturating_sub(SUBTITLE_LINES)
                } else {
                    self.terminal_height
                };
                self.send_control(MediaControl::Resize(self.terminal_width, video_height))?;

                if !self.subtitles_enabled {
                    let subtitle_y = self.terminal_height.saturating_sub(SUBTITLE_LINES);
                    let clear_line = " ".repeat(self.terminal_width as usize);
                    let mut out = stdout();
                    for y in subtitle_y..self.terminal_height {
                        let _ = execute!(out, MoveTo(0, y), Print(&clear_line));
                    }
                    let _ = out.flush();
                }

                while self
                    .rx_buffer
                    .recv_timeout(Duration::from_millis(1))
                    .is_ok()
                { /* Do nothing */ }
            }

            // Cycle subtitle tracks (lowercase 'c')
            Event::Key(KeyEvent {
                code: KeyCode::Char('c'),
                modifiers: KeyModifiers::NONE,
                ..
            }) => {
                if let Some(ref mut manager) = self.local_subtitles {
                    manager.cycle_track();
                }
                self.send_control(MediaControl::CycleSubtitle)?;
            }

            // Speed control: decrease by 0.25x
            Event::Key(KeyEvent {
                code: KeyCode::Char('['),
                ..
            }) => {
                self.send_control(MediaControl::AdjustSpeed(-0.25))?;
            }

            // Speed control: increase by 0.25x
            Event::Key(KeyEvent {
                code: KeyCode::Char(']'),
                ..
            }) => {
                self.send_control(MediaControl::AdjustSpeed(0.25))?;
            }

            // Speed control: decrease by 0.1x
            Event::Key(KeyEvent {
                code: KeyCode::Char(','),
                ..
            }) => {
                self.send_control(MediaControl::AdjustSpeed(-0.1))?;
            }

            // Speed control: increase by 0.1x
            Event::Key(KeyEvent {
                code: KeyCode::Char('.'),
                ..
            }) => {
                self.send_control(MediaControl::AdjustSpeed(0.1))?;
            }

            // Speed control: reset to 1.0x
            Event::Key(KeyEvent {
                code: KeyCode::Char('\\'),
                ..
            }) => {
                self.send_control(MediaControl::ResetSpeed)?;
            }

            // Percentage seek: Shift+1 through Shift+9 (!, @, #, $, %, ^, &, *, ()
            Event::Key(KeyEvent {
                code: KeyCode::Char(c @ ('!' | '@' | '#' | '$' | '%' | '^' | '&' | '*' | '(')),
                ..
            }) => {
                let pct = match c {
                    '!' => 0.1,
                    '@' => 0.2,
                    '#' => 0.3,
                    '$' => 0.4,
                    '%' => 0.5,
                    '^' => 0.6,
                    '&' => 0.7,
                    '*' => 0.8,
                    '(' => 0.9,
                    _ => unreachable!(),
                };
                self.send_control(MediaControl::SeekPercent(pct))?;
            }

            _ => {}
        }
        Ok(())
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
        let mut terminal = Terminal::new(
            String::new(),
            false,
            rx_frames,
            tx_control,
            None,
            None,
            None,
        );

        terminal.prev_rgb = vec![1; 6];
        terminal.subtitle_box_covers(4);
        terminal.subtitle_box_covers(4);
        assert!(!terminal.prev_rgb.is_empty()); // same size: nothing uncovered
        terminal.subtitle_box_covers(1);
        assert!(terminal.prev_rgb.is_empty());
    }
}
