//! A small host for the tplay library: the video plays in the top of the
//! screen, with a scrub bar this program draws on the bottom line.
//!
//! `cargo run --release --example play -- <file or URL>`
//!
//! Keys: space pause, ←/→ seek 5 s, n/v volume up/down, 3/4/5 display
//! mode, p real pixels (if the terminal can show them), f fullscreen on/off, h help popup (drawn over the video), q quit.
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, Event, KeyCode, KeyEventKind},
    execute, queue,
    style::{Print, ResetColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::io::{Write, stdout};
use std::time::Duration;
use tplay::{MyError, Options, Player, Rect, State, Status, modes};

fn main() -> Result<(), MyError> {
    let input = std::env::args()
        .nth(1)
        .ok_or_else(|| MyError::Application("usage: play <file or URL>".into()))?;
    execute!(stdout(), EnterAlternateScreen, Hide, Clear(ClearType::All))?;
    terminal::enable_raw_mode()?;
    let result = run(&input);
    let _ = terminal::disable_raw_mode();
    let _ = execute!(stdout(), ResetColor, Show, LeaveAlternateScreen);
    result
}

/// The video's rectangle: the whole screen, or all but the bottom line.
fn video_area(fullscreen: bool) -> Result<Rect, MyError> {
    let (width, height) = terminal::size()?;
    let height = if fullscreen {
        height
    } else {
        height.saturating_sub(1)
    };
    Ok(Rect {
        x: 0,
        y: 0,
        width,
        height,
    })
}

fn run(input: &str) -> Result<(), MyError> {
    let options = Options {
        start_mode: Some(modes::SEXTANT),
        ..Default::default()
    };
    let mut fullscreen = false;
    let mut help = false;
    let mut volume = 100.0;
    let player = Player::start(input, &options, video_area(fullscreen)?);
    while !player.is_finished() {
        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Char(' ') => player.toggle_pause(),
                    KeyCode::Right => player.seek_by(5.0),
                    KeyCode::Left => player.seek_by(-5.0),
                    KeyCode::Char('n') => {
                        volume = f64::min(volume + 10.0, 150.0);
                        player.set_volume(volume);
                    }
                    KeyCode::Char('v') => {
                        volume = f64::max(volume - 10.0, 0.0);
                        player.set_volume(volume);
                    }
                    KeyCode::Char(c @ ('3' | '4' | '5')) => player.set_mode(c as u32 - '0' as u32),
                    KeyCode::Char('p') if tplay::pixels_supported() => {
                        player.set_mode(modes::PIXELS);
                    }
                    KeyCode::Char('h') => {
                        help = !help;
                        // Tell the player which cells the popup covers, so the
                        // video leaves them alone; none once it closes.
                        let covered = if help { vec![help_area()?] } else { vec![] };
                        player.set_overlays(&covered);
                    }
                    KeyCode::Char('f') => {
                        fullscreen = !fullscreen;
                        player.set_viewport(video_area(fullscreen)?);
                    }
                    _ => {}
                },
                Event::Resize(..) => player.set_viewport(video_area(fullscreen)?),
                _ => {}
            }
        }
        if !fullscreen {
            draw_scrub_bar(&player, &player.status(), volume)?;
        }
        if help {
            draw_help(&player)?;
        }
    }
    player.stop();
    player.wait()
}

const HELP: [&str; 5] = [
    "  space  pause      ←/→  seek 5 s  ",
    "  n/v    volume     3/4/5/p mode   ",
    "  f      fullscreen h      help    ",
    "  q      quit                      ",
    "",
];

/// Where the help popup goes: centered on the screen.
fn help_area() -> Result<Rect, MyError> {
    let (width, height) = terminal::size()?;
    let (w, h) = (HELP[0].chars().count() as u16, HELP.len() as u16);
    Ok(Rect {
        x: width.saturating_sub(w) / 2,
        y: height.saturating_sub(h) / 2,
        width: w,
        height: h,
    })
}

fn draw_help(player: &Player) -> Result<(), MyError> {
    let area = help_area()?;
    let _lock = player.output_lock();
    let mut out = stdout();
    for (i, line) in HELP.iter().enumerate() {
        let line = format!("{line:<width$}", width = area.width as usize);
        queue!(
            out,
            MoveTo(area.x, area.y + i as u16),
            ResetColor,
            Print(line)
        )?;
    }
    out.flush()?;
    Ok(())
}

/// Draws "▶ 1:02 ━━━━━━────── 3:45  vol 100%" on the bottom line.
fn draw_scrub_bar(player: &Player, status: &Status, volume: f64) -> Result<(), MyError> {
    let (width, height) = terminal::size()?;
    let icon = match status.state {
        State::Loading => "…",
        State::Paused => "⏸",
        State::Ended | State::Finished => "■",
        _ => "▶",
    };
    let clock = |d: Duration| format!("{}:{:02}", d.as_secs() / 60, d.as_secs() % 60);
    let left = format!(" {icon} {} ", clock(status.position));
    let right = format!(
        " {}  vol {volume:.0}% ",
        status.duration.map_or("--:--".into(), clock)
    );
    let bar_width = (width as usize).saturating_sub(left.chars().count() + right.chars().count());
    let fraction = match status.duration {
        Some(d) if !d.is_zero() => status.position.as_secs_f64() / d.as_secs_f64(),
        _ => 0.0,
    };
    let filled = ((bar_width as f64 * fraction.clamp(0.0, 1.0)) as usize).min(bar_width);
    let bar = "━".repeat(filled) + &"─".repeat(bar_width - filled);

    // Hold the player's output lock while writing, so this and the video's
    // output never interleave.
    let _lock = player.output_lock();
    let mut out = stdout();
    queue!(
        out,
        MoveTo(0, height.saturating_sub(1)),
        ResetColor,
        Print(left + &bar + &right)
    )?;
    out.flush()?;
    Ok(())
}
