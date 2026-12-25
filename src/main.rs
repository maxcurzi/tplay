//! The `tplay` command: parses the command line and plays with the library.
use clap::Parser;
use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    style::ResetColor,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, SetTitle},
};
use std::io::stdout;
use std::time::Duration;
use tplay::{DEFAULT_CHAR_MAP, MyError, Options, Player, Rect};

/// Seek steps: arrow keys, and j/l (as on YouTube).
const SEEK_STEP_SECONDS: f64 = 5.0;
const SEEK_STEP_LARGE_SECONDS: f64 = 10.0;

const AFTER_HELP: &str = "\
\x1b[1;4mPlayback controls:\x1b[0m
  0-9           Change picture mode (3, 4, 5: ever sharper color blocks)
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
    /// Name of the file/stream to process
    #[arg(required = true, index = 1)]
    input: String,
    /// Force a user-specified FPS
    #[arg(short, long)]
    fps: Option<String>,
    /// import YT cookies from browser (default: firefox; use "none" to disable)
    #[arg(short, long, default_value = DEFAULT_BROWSER)]
    browser: String,
    /// Loop playing of video/gif
    #[arg(short, long, default_value = "false")]
    loop_playback: bool,
    /// Custom characters to draw with, from darkest to brightest
    #[arg(short, long, default_value = DEFAULT_CHAR_MAP)]
    char_map: String,
    /// Picture mode to start in, as the keys 0-9 (5: sharpest) [default: 0, ASCII]
    #[arg(short, long, value_name = "0-9", value_parser = clap::value_parser!(u32).range(0..=9))]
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
}

const DEFAULT_BROWSER: &str = "firefox";

fn main() -> Result<(), MyError> {
    let args = Args::parse();
    let fps = args
        .fps
        .as_deref()
        .map(|fps| {
            fps.parse::<f64>()
                .map_err(|err| MyError::Application(format!("invalid --fps {fps:?}: {err}")))
        })
        .transpose()?;
    let options = Options {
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
    };

    // The command is a host like any TUI: it owns the screen and the
    // keyboard, plays into the whole screen, and turns keys into player calls.
    execute!(
        stdout(),
        EnterAlternateScreen,
        SetTitle(&args.input),
        Hide,
        Clear(ClearType::All)
    )?;
    terminal::enable_raw_mode()?;
    let result = play_fullscreen(&args.input, &options);
    let _ = terminal::disable_raw_mode();
    let _ = execute!(
        stdout(),
        ResetColor,
        Clear(ClearType::All),
        Show,
        LeaveAlternateScreen
    );
    result
}

/// Plays into the whole screen until the viewer quits or playback ends.
fn play_fullscreen(input: &str, options: &Options) -> Result<(), MyError> {
    let (width, height) = terminal::size()?;
    let player = Player::start(
        input,
        options,
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
    );
    let mut gray = options.gray;
    while !player.is_finished() {
        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        match event::read()? {
            Event::Key(key)
                if key.kind == KeyEventKind::Press && !handle_key(&player, key, &mut gray) =>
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
fn handle_key(player: &Player, key: KeyEvent, gray: &mut bool) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('q' | 'Q') | KeyCode::Esc => return false,
        KeyCode::Char('c') if ctrl => return false,
        KeyCode::Char(' ') => player.toggle_pause(),
        KeyCode::Char(digit @ '0'..='9') => player.set_mode(digit as u32 - '0' as u32),
        KeyCode::Char('g' | 'G') => {
            *gray = !*gray;
            player.set_gray(*gray);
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
