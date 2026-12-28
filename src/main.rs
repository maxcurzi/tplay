//! The `tplay` command: parses the command line and plays with the library.
use clap::{CommandFactory, Parser, error::ErrorKind};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    style::{Print, ResetColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, SetTitle},
};
use std::io::{IsTerminal, Read, stdin, stdout};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use tplay::{DEFAULT_CHAR_MAP, MyError, Options, Player, Rect, State, modes};

/// Seek steps: arrow keys, and j/l (as on YouTube).
const SEEK_STEP_SECONDS: f64 = 5.0;
const SEEK_STEP_LARGE_SECONDS: f64 = 10.0;

const AFTER_HELP: &str = "\
\x1b[1;4mPlayback controls:\x1b[0m
  0-9           Change picture mode (3, 4, 5: ever sharper color blocks)
  v             Real pixels on/off (kitty graphics terminals)
  space         Toggle pause/unpause
  g             Toggle grayscale/color
  m             Toggle mute/unmute
  ← / →         Seek backward/forward 5 seconds
  j / l         Seek backward/forward 10 seconds
  Shift+1-9     Jump to 10%-90%
  ↑ / ↓         Volume up/down
  q, Esc        Quit

\x1b[1;4mSubtitle controls:\x1b[0m
  c             Cycle through subtitle tracks
  C (Shift+c)   Toggle subtitles on/off

\x1b[1;4mPlayback Speed Control:\x1b[0m
  [ / ]         Decrease/increase speed by 0.25x
  , / .         Decrease/increase speed by 0.1x
  \\             Reset speed to 1.0x";

/// Command line arguments structure.
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None, after_help = AFTER_HELP)]
struct Args {
    /// Video, music or image to play: a file, a link, or "-" for what is piped in
    #[arg(index = 1)]
    input: Option<String>,
    /// Force a user-specified FPS
    #[arg(short, long)]
    fps: Option<String>,
    /// import YT cookies from browser (default: firefox; use "none" to disable)
    #[arg(short, long, default_value = DEFAULT_BROWSER)]
    browser: String,
    /// Start over when it ends
    #[arg(short, long, default_value = "false")]
    loop_playback: bool,
    /// Custom characters to draw with, from darkest to brightest
    #[arg(short, long, default_value = DEFAULT_CHAR_MAP)]
    char_map: String,
    /// Picture mode to start in, as the keys 0-9 (5: sharpest), or 10: real pixels, as the key v [default: 0, ASCII]
    #[arg(short, long, value_name = "0-10", value_parser = clap::value_parser!(u32).range(0..=10))]
    mode: Option<u32>,
    /// Grayscale mode
    #[arg(short, long, default_value = "false")]
    gray: bool,
    /// Columns per character of the char map (2 for emojis)
    #[arg(short, long, default_value = "1")]
    w_mod: u32,
    /// Experimental frame skip flag
    #[arg(short, long, default_value = "false")]
    allow_frame_skip: bool,
    /// No longer needed: copied text has its line breaks without it
    #[arg(short, long, default_value = "false")]
    new_lines: bool,
    /// Exit automatically when the media ends
    #[arg(long, short = 'x', default_value = "false")]
    auto_exit: bool,
    /// Stretch video to fill terminal (ignore aspect ratio)
    #[arg(short, long, default_value = "false")]
    stretch: bool,
    /// Use smooth (bicubic) scaling
    #[arg(long, default_value = "false")]
    smooth: bool,
    /// Send every change of color, even too small to see (about twice the output)
    #[arg(long, default_value = "false")]
    exact_colors: bool,
}

const DEFAULT_BROWSER: &str = "firefox";

fn main() -> ExitCode {
    match play() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {}", printable(error.message()));
            ExitCode::FAILURE
        }
    }
}

/// `text` without what could command the terminal: errors quote file names and
/// what yt-dlp heard from a server.
fn printable(text: &str) -> String {
    let allowed = |c: &char| !c.is_control() || *c == '\n';
    text.chars().filter(allowed).collect()
}

/// Plays what the command line asks for, until it ends or the user quits.
fn play() -> Result<(), MyError> {
    let args = Args::parse();
    let input = match args.input.as_deref() {
        Some("-" | "/dev/stdin" | "pipe:" | "pipe:0") | None => None,
        Some(input) => Some(input),
    };
    // Checked before the screen is taken over.
    let piped = if input.is_some() {
        None
    } else if stdin().is_terminal() {
        let what = match args.input {
            Some(_) => "nothing is piped in",
            None => "name a file or a link to play, or pipe one in",
        };
        Args::command()
            .error(ErrorKind::MissingRequiredArgument, what)
            .exit();
    } else {
        Some(take_piped_input()?)
    };
    let fps = args
        .fps
        .as_deref()
        .map(|fps| {
            fps.parse::<f64>()
                .map_err(|err| MyError::Application(format!("invalid --fps {fps:?}: {err}")))
        })
        .transpose()?;
    let mut options = Options {
        browser: (args.browser != "none").then(|| args.browser.clone()),
        fps,
        loop_playback: args.loop_playback,
        char_map: args.char_map,
        start_mode: args.mode,
        start_at: None,
        gray: args.gray,
        w_mod: args.w_mod,
        allow_frame_skip: args.allow_frame_skip,
        new_lines: args.new_lines,
        auto_exit: args.auto_exit,
        stretch: args.stretch,
        smooth: args.smooth,
        exact_colors: args.exact_colors,
    };

    // The command is a host like any TUI: it owns the screen and the
    // keyboard, plays into the whole screen, and turns keys into player calls.
    execute!(
        stdout(),
        EnterAlternateScreen,
        SetTitle(input.unwrap_or("tplay")),
        Hide,
        Clear(ClearType::All)
    )?;
    terminal::enable_raw_mode()?;
    let mut controls = Controls::new(options.gray, options.start_mode);
    options.start_mode = Some(controls.mode);
    let result = play_fullscreen(
        |screen| match piped {
            Some(piped) => Player::start_reader(piped, &options, screen),
            None => Player::start(input.unwrap_or_default(), &options, screen),
        },
        &mut controls,
    );
    let _ = terminal::disable_raw_mode();
    let _ = execute!(
        stdout(),
        ResetColor,
        Clear(ClearType::All),
        Show,
        LeaveAlternateScreen
    );
    if std::env::var_os("TPLAY_PIXEL_STATS").is_some()
        && let Some(stats) = tplay::pixel_stats()
    {
        eprintln!("tplay: {stats}");
    }
    result
}

/// What is piped in. The terminal takes its place as the standard input: the keys
/// are read from there. (They would be read from `/dev/tty` instead, but macOS
/// can't wait for input on that.)
#[cfg(unix)]
fn take_piped_input() -> std::io::Result<Box<dyn Read + Send>> {
    use std::os::fd::{AsFd, AsRawFd};
    let piped = std::fs::File::from(stdin().as_fd().try_clone_to_owned()?);
    let terminal = [libc::STDOUT_FILENO, libc::STDERR_FILENO];
    let terminal = terminal.into_iter().find_map(|fd| {
        let mut name = [0; 256];
        // SAFETY: `name` has the given length; on success it holds a C string.
        let name = unsafe {
            (libc::ttyname_r(fd, name.as_mut_ptr(), name.len()) == 0)
                .then(|| std::ffi::CStr::from_ptr(name.as_ptr()))?
        };
        let mut options = std::fs::OpenOptions::new();
        (options.read(true).write(true))
            .open(name.to_str().ok()?)
            .ok()
    });
    if let Some(terminal) = terminal {
        // SAFETY: both are open, and nothing has read the standard input yet.
        unsafe { libc::dup2(terminal.as_raw_fd(), libc::STDIN_FILENO) };
    }
    Ok(Box::new(piped))
}

/// What is piped in. (On Windows, keys come from the console in any case.)
#[cfg(not(unix))]
fn take_piped_input() -> std::io::Result<Box<dyn Read + Send>> {
    Ok(Box::new(stdin()))
}

/// Said when the terminal can't show real pixels, and for how long.
const NO_PIXELS: &str = if cfg!(windows) {
    " No real pixels: this terminal can't show them. The sharpest here is 5 "
} else {
    " No real pixels in this terminal: they need kitty, Ghostty or WezTerm "
};
const NOTICE_TIME: Duration = Duration::from_secs(4);

/// What the keys have set, as far as the player doesn't keep track of it.
struct Controls {
    gray: bool,
    mode: u32,
    /// The mode to go back to from real pixels.
    text_mode: u32,
    /// Say that there are no real pixels.
    notice_due: bool,
    /// The notice is on the screen until then.
    notice_until: Option<Instant>,
}

impl Controls {
    /// Needs raw mode: starting with real pixels asks the terminal about them.
    fn new(gray: bool, start_mode: Option<u32>) -> Self {
        let wanted = start_mode.unwrap_or(modes::CUSTOM);
        let text_mode = if wanted == modes::PIXELS {
            modes::SEXTANT
        } else {
            wanted
        };
        let mut controls = Self {
            gray,
            mode: text_mode,
            text_mode,
            notice_due: false,
            notice_until: None,
        };
        if wanted == modes::PIXELS {
            controls.toggle_pixels();
        }
        controls
    }

    /// Real pixels and back, if the terminal can show them.
    fn toggle_pixels(&mut self) {
        if self.mode == modes::PIXELS {
            self.mode = self.text_mode;
        } else if tplay::pixels_supported() {
            self.mode = modes::PIXELS;
        } else {
            self.notice_due = true;
        }
    }

    /// Shows the notice on the first line, and takes it away when its time is up.
    fn update_notice(&mut self, player: &Player) -> Result<(), MyError> {
        if std::mem::take(&mut self.notice_due) {
            let (width, _) = terminal::size()?;
            let text: String = NO_PIXELS.chars().take(width as usize).collect();
            player.set_overlays(&[Rect {
                x: 0,
                y: 0,
                width: text.len() as u16,
                height: 1,
            }]);
            let _lock = player.output_lock();
            execute!(stdout(), MoveTo(0, 0), ResetColor, Print(text))?;
            self.notice_until = Some(Instant::now() + NOTICE_TIME);
        } else if self
            .notice_until
            .is_some_and(|until| Instant::now() >= until)
        {
            self.notice_until = None;
            player.set_overlays(&[]);
        }
        Ok(())
    }
}

/// The spinner in the middle of the screen until the first picture comes.
struct Spinner {
    since: Instant,
    /// What is on the screen: the turn of the spinner, and the screen's size.
    shown: Option<(usize, (u16, u16))>,
    finished: bool,
}

impl Spinner {
    const TURNS: [char; 4] = ['|', '/', '-', '\\'];
    const TURN_TIME: Duration = Duration::from_millis(120);
    /// What opens sooner, as most files do, comes without a spinner.
    const PATIENCE: Duration = Duration::from_millis(400);

    fn new() -> Self {
        Self {
            since: Instant::now(),
            shown: None,
            finished: false,
        }
    }

    /// Turns the spinner, as long as nothing plays yet.
    fn update(&mut self, player: &Player) -> Result<(), MyError> {
        let waited = self.since.elapsed();
        if self.finished || waited < Self::PATIENCE {
            return Ok(());
        }
        // The first picture covers the spinner. With the lock held it can't come
        // between looking at the state and drawing.
        let lock = player.output_lock();
        let state = player.status().state;
        if state != State::Loading {
            self.finished = true;
            // It can also end without any picture, if the file is damaged.
            if state == State::Ended && self.shown.is_some() {
                Self::clear()?;
                drop(lock);
                player.redraw(); // there may have been one after all
            }
            return Ok(());
        }
        let turn = (waited.as_millis() / Self::TURN_TIME.as_millis()) as usize;
        let size = terminal::size()?;
        // (On a single row there is only room for the notice.)
        if self.shown == Some((turn, size)) || size.1 < 2 {
            return Ok(());
        }
        if self.shown.is_some_and(|(_, before)| before != size) {
            Self::clear()?;
        }
        let text = format!("{} Loading", Self::TURNS[turn % Self::TURNS.len()]);
        let (width, height) = size;
        let left = width.saturating_sub(text.len() as u16) / 2;
        let text: String = text.chars().take(width as usize).collect();
        execute!(stdout(), MoveTo(left, height / 2), ResetColor, Print(text))?;
        self.shown = Some((turn, size));
        Ok(())
    }

    /// Clears the screen, except the first row, where the notice is.
    fn clear() -> std::io::Result<()> {
        execute!(
            stdout(),
            ResetColor,
            MoveTo(0, 1),
            Clear(ClearType::FromCursorDown)
        )
    }
}

/// Plays into the whole screen until the viewer quits or playback ends.
fn play_fullscreen(
    start: impl FnOnce(Rect) -> Player,
    controls: &mut Controls,
) -> Result<(), MyError> {
    let (width, height) = terminal::size()?;
    let player = start(Rect {
        x: 0,
        y: 0,
        width,
        height,
    });
    let mut spinner = Spinner::new();
    while !player.is_finished() {
        spinner.update(&player)?;
        controls.update_notice(&player)?;
        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        match event::read()? {
            Event::Key(key)
                if key.kind == KeyEventKind::Press && !handle_key(&player, key, controls) =>
            {
                player.stop();
                break;
            }
            Event::Resize(width, height) => {
                player.set_viewport(Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                });
            }
            _ => {}
        }
    }
    player.wait()
}

/// Applies a key to the player; returns false to quit.
fn handle_key(player: &Player, key: KeyEvent, controls: &mut Controls) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('q' | 'Q') | KeyCode::Esc => return false,
        KeyCode::Char('c') if ctrl => return false,
        KeyCode::Char(' ') => player.toggle_pause(),
        KeyCode::Char(digit @ '0'..='9') => {
            controls.mode = digit as u32 - '0' as u32;
            controls.text_mode = controls.mode;
            player.set_mode(controls.mode);
        }
        // Real pixels (kitty graphics protocol) and back.
        KeyCode::Char('v') => {
            controls.toggle_pixels();
            player.set_mode(controls.mode);
        }
        KeyCode::Char('g' | 'G') => {
            controls.gray = !controls.gray;
            player.set_gray(controls.gray);
        }
        KeyCode::Char('m' | 'M') => player.toggle_mute(),
        KeyCode::Up => player.volume_up(),
        KeyCode::Down => player.volume_down(),
        KeyCode::Right => player.seek_by(SEEK_STEP_SECONDS),
        KeyCode::Left => player.seek_by(-SEEK_STEP_SECONDS),
        KeyCode::Char('l') => player.seek_by(SEEK_STEP_LARGE_SECONDS),
        KeyCode::Char('j') => player.seek_by(-SEEK_STEP_LARGE_SECONDS),
        KeyCode::Char('C') => player.toggle_subtitles(),
        KeyCode::Char('c') => player.cycle_subtitles(),
        KeyCode::Char('[') => player.adjust_speed(-0.25),
        KeyCode::Char(']') => player.adjust_speed(0.25),
        KeyCode::Char(',') => player.adjust_speed(-0.1),
        KeyCode::Char('.') => player.adjust_speed(0.1),
        KeyCode::Char('\\') => player.reset_speed(),
        // Shift+1 to Shift+9: jump to 10% .. 90%.
        KeyCode::Char(c @ ('!' | '@' | '#' | '$' | '%' | '^' | '&' | '*' | '(')) => {
            let tenths = "!@#$%^&*(".find(c).map_or(0, |i| i + 1);
            player.seek_to_fraction(tenths as f64 / 10.0);
        }
        _ => {}
    }
    true
}
