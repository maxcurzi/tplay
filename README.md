<p align="center">
  <img src="https://user-images.githubusercontent.com/30084738/231727365-defc7606-59aa-48f5-b8c4-b7ec4664eac1.jpeg" alt="tplay logo" width="120" height="120">
</p>

# Terminal Media Player

[![Crates.io](https://img.shields.io/crates/v/tplay)](https://crates.io/crates/tplay)
[![Crates.io](https://img.shields.io/crates/d/tplay)](https://crates.io/crates/tplay)
[![License](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![Tests](https://github.com/maxcurzi/tplay/actions/workflows/test.yml/badge.svg?branch=main)](https://github.com/maxcurzi/tplay/actions/workflows/test.yml)
[![Aur](https://img.shields.io/aur/version/tplay-git)](https://aur.archlinux.org/packages/tplay-git)
[![CodeRabbit Pull Request Reviews](https://img.shields.io/coderabbit/prs/github/maxcurzi/tplay?utm_source=oss&utm_medium=github&utm_campaign=maxcurzi%2Ftplay&labelColor=171717&color=FF570A&link=https%3A%2F%2Fcoderabbit.ai&label=CodeRabbit+Reviews)](https://coderabbit.ai)

View images, videos (files or YouTube links), webcam, etc directly in the terminal, as ASCII art or as colored blocks that come close to real video. All images you see [below](#features) are just made by characters on the terminal command line, drawn really fast (but for the [real pixels](#real-pixels)).

<details>
  <summary><b>Table of Contents</b></summary>
  <p>

- [Terminal Media Player](#terminal-media-player)
- [Who is it for?](#who-is-it-for)
- [Features](#features)
  - [Sharper and sharper picture modes](#sharper-and-sharper-picture-modes)
  - [Real pixels](#real-pixels)
  - [Subtitles](#subtitles)
  - [Music bars](#music-bars)
  - [Play what other programs supply](#play-what-other-programs-supply)
  - [Video inside your own program](#video-inside-your-own-program)
  - [RGB Colors](#rgb-colors)
  - [Live update when updating character size](#live-update-when-updating-character-size)
  - [On-the-fly character map selection](#on-the-fly-character-map-selection)
  - [Dynamic resize](#dynamic-resize)
  - [Emojis](#emojis)
  - [Webcam support](#webcam-support)
- [Getting Started](#getting-started)
- [Prerequisites](#prerequisites)
  - [Prerequisites Installation on Ubuntu Linux](#prerequisites-installation-on-ubuntu-linux)
  - [Prerequisites Installation on macOS (Homebrew)](#prerequisites-installation-on-macos-homebrew)
  - [Prerequisites installation on Windows](#prerequisites-installation-on-windows)
- [Installation](#installation)
  - [For users](#for-users)
    - [Windows](#windows)
    - [Arch Linux](#arch-linux)
    - [NixOS](#nixos)
    - [Other Distros](#other-distros)
    - [Install Using Cargo](#install-using-cargo)
  - [For developers](#for-developers)
  - [Feature flags](#feature-flags)
- [Usage](#usage)
  - [Music](#music)
  - [Pipes](#pipes)
- [Playback commands](#playback-commands)
  - [Picture modes](#picture-modes)
- [Sound](#sound)
- [Playback Speed Control](#playback-speed-control)
- [Subtitle Support](#subtitle-support)
- [Use as a library](#use-as-a-library)
- [Known Issues](#known-issues)
- [Alternatives](#alternatives)
- [Contributing](#contributing)
- [License](#license)
- [Why?](#why)
- [Credits](#credits)
</details>

# Who is it for?
- You _really_ don't like graphical applications or work on a computer without graphical capabilities.
- You are looking for a quick way to convert visual media to ASCII art.
- You want to watch a video in the terminal, but you don't want to use `mpv` or `vlc` because they're too mainstream.
- You want to show off your terminal skills to your friends and make them think you're a hacker.

# Features
Here's a list of what it can or can't do:
- [x] Converts and shows any media to ASCII art in the terminal
- [x] Supports images/gifs/videos/webcam, music, **YouTube** links, and **streaming protocols** (RTSP, RTMP, SRT, UDP, TCP, RTP, MMS, HLS)
- [x] Any resolution, aspect ratio, and framerate
- [x] Use any character set as supported by your terminal
- [x] Color blocks with up to six pixels per character ([picture modes](#picture-modes))
- [x] Real pixels, in terminals that can show pictures (experimental)
- [x] Handy pause/unpause and char map selection [controls](#playback-commands)
- [x] RGB Colors (on terminals that support RGB colors)
- [x] Play sounds
- [x] Play music, with bars that follow it (or its cover)
- [x] Play what is [piped in](#pipes)
- [x] Spark joy
- [x] Full media controls (forward, backwards, speed, volume, etc)
- [x] Subtitles
- [x] Play inside your own program ([library](#use-as-a-library))
- [ ] Replace a fully-fledged media player

## Sharper and sharper picture modes
From ASCII characters to blocks with six pixels each, with the number keys, and real pixels with `v` (here `0`, `6`, `3`, `4`, `5` and `v`; see [all of them](#picture-modes)).
![picture_modes](docs/gifs/picture-modes.gif)
## Real pixels
In terminals that can show pictures (kitty, Ghostty and WezTerm), `v` switches from characters to the video as it is.
![real_pixels](docs/gifs/real-pixels.gif)
## Subtitles
`Shift+C` shows them. If there are several languages, `c` goes to the next one.
![subtitles](docs/gifs/subtitles.gif)
## Music bars
[Music](#music) without a cover gets bars that follow it.
![music](docs/gifs/music.gif)
## Play what other programs supply
See [Pipes](#pipes).
![pipes](docs/gifs/pipes.gif)
## Video inside your own program
tplay is a [Rust library](#use-as-a-library) too: here, the scrub bar and the popup are drawn by the program that uses it.
![library](docs/gifs/library.gif)
## RGB Colors
![colors](https://user-images.githubusercontent.com/30084738/232452938-06de4ce6-343d-44de-85d9-5f0c99ab4f27.gif)
## Live update when updating character size
![font_size](https://user-images.githubusercontent.com/30084738/231709636-f764862a-d826-4a2e-b54d-6623d145ef41.gif)
## On-the-fly character map selection
![char_maps](https://user-images.githubusercontent.com/30084738/231709640-496b84ed-3807-4f62-b6b7-ebf9dcbb7bba.gif)
## Dynamic resize
![resize](https://user-images.githubusercontent.com/30084738/231709632-25af0fde-928e-46c2-bf42-f78a439e6594.gif)
## Emojis
![emojis](https://user-images.githubusercontent.com/30084738/231709625-084a496c-6557-4398-9361-0ba6ab41a02d.gif)
## Webcam support
![webcam](https://user-images.githubusercontent.com/30084738/231712280-d1fe42ae-f430-48f8-a561-83f5609357ee.gif)


# Getting Started

These instructions will get you a copy of the project up and running on your local machine for development and testing purposes.

# Prerequisites
Being a Rust crate, you will need to have Rust 1.88 or later installed on your system. You can find the installation instructions [here](https://www.rust-lang.org/tools/install).

The following dependencies are also required:
- [FFmpeg](https://ffmpeg.org/download.html) (development libraries) — Tested with FFmpeg 6.1, 7.1 and 8.x (Linux) and 9.x (macOS/Homebrew, Windows/MSYS2). YouTube videos play without stalling in fast-motion scenes with FFmpeg 8.1 or later; older versions play them, but YouTube's throttling can pause playback in places
- Optional dependency for YouTube playback support: [yt-dlp](https://github.com/yt-dlp/yt-dlp/wiki/installation), which itself needs [Deno](https://docs.deno.com/runtime/getting_started/installation/) for YouTube. Keep it up to date: YouTube changes often, and an old version stops working

They can all be installed with a package manager; see below for Ubuntu, macOS and Windows.

## Prerequisites Installation on Ubuntu Linux
If you're on Linux (Ubuntu), you can install all dependencies with your package manager. First install Rust:

```bash
sudo apt install curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Then install `tplay`'s prerequisite dependencies:

```bash
sudo apt install libssl-dev ffmpeg libavfilter-dev libavdevice-dev libavformat-dev libavcodec-dev libswscale-dev libswresample-dev libasound2-dev clang
```

For YouTube, install the current `yt-dlp` (Ubuntu's own package is usually too old for YouTube):

```bash
sudo curl -L https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp -o /usr/local/bin/yt-dlp
sudo chmod a+rx /usr/local/bin/yt-dlp
```

## Prerequisites Installation on macOS (Homebrew)

Minimal setup on macOS using Homebrew. Commands below set the needed env vars, run quick checks, then install.

```bash
# 1) Install dependencies
xcode-select -p >/dev/null 2>&1 || xcode-select --install
brew update
brew install pkg-config cmake ffmpeg yt-dlp
```

```bash
# 2) Session-only exports so pkg-config can find FFmpeg
export PKG_CONFIG_PATH="$(brew --prefix)/lib/pkgconfig:$(brew --prefix)/share/pkgconfig:$(brew --prefix ffmpeg)/lib/pkgconfig:${PKG_CONFIG_PATH:-}"
```

```bash
# 3) Quick checks (should print versions)
pkg-config --modversion libavutil
```

```bash
# 4) Install / update
cargo install tplay         # fresh install
# or
cargo install tplay --force # update existing
```

**Troubleshooting (one-off FFmpeg selection):**
If the FFmpeg check fails, point `pkg-config` at a specific Homebrew formula for this command only:

```bash
brew install ffmpeg@7
PKG_CONFIG_PATH="$(brew --prefix ffmpeg@7)/lib/pkgconfig:$PKG_CONFIG_PATH" cargo install tplay
```

## Prerequisites installation on Windows
To just use `tplay`, download the [ready-made version](#windows) instead. This is for building it, or using it as a library.

[MSYS2](https://www.msys2.org) has everything ready-made (Rust, FFmpeg and yt-dlp), so nothing has to be compiled but `tplay` itself. Install it, open **MSYS2 UCRT64** from the Start menu, and run:

```bash
# 1) Update MSYS2 (if it closes the window, open it and run this again)
pacman -Syu
```

```bash
# 2) Install dependencies
pacman -S --needed mingw-w64-ucrt-x86_64-{gcc,rust,clang,pkgconf,ffmpeg,yt-dlp}
```

```bash
# 3) Session-only settings for the FFmpeg bindings: where Clang is, and headers it can't handle
export LIBCLANG_PATH="$(cygpath -m /ucrt64/bin)"
export BINDGEN_EXTRA_CLANG_ARGS="-D__IMMINTRIN_H -D__X86INTRIN_H"
```

```bash
# 4) Install / update
cargo install tplay         # fresh install
# or
cargo install tplay --force # update existing
```

`tplay` needs the MSYS2 libraries when it runs. Add them, and Cargo's programs, to your `Path` once, in PowerShell:

```powershell
$dirs = "C:\msys64\ucrt64\bin;$HOME\.cargo\bin"
[Environment]::SetEnvironmentVariable("Path", [Environment]::GetEnvironmentVariable("Path", "User") + ";$dirs", "User")
```

Then open a new [Windows Terminal](https://learn.microsoft.com/windows/terminal/install) window and run `tplay <media>` there (not in the MSYS2 window).

Using WSL with the [Linux instructions](#prerequisites-installation-on-ubuntu-linux) works as well.

# Installation

## For users
### Windows

Download **[tplay-windows-x64.zip](https://github.com/maxcurzi/tplay/releases/latest/download/tplay-windows-x64.zip)**, unpack it, open [Windows Terminal](https://learn.microsoft.com/windows/terminal/install) in that folder and run:

```powershell
.\tplay.exe <media> [options]
```

It brings its own FFmpeg, so there is nothing else to install. For YouTube, run `get-youtube.cmd` in that folder once: it downloads the current yt-dlp and Deno into it. Run it again when YouTube stops working. Windows may warn that it doesn't know the publisher (the program isn't signed): choose "More info", then "Run anyway".

### Arch Linux

You can install it on Arch Linux using [aur](https://aur.archlinux.org/packages/tplay-git) by running the following commands (using [paru](https://github.com/Morganamilo/paru)):

``` bash
paru -S tplay-git
```
### NixOS

`tplay` is in [nixpkgs](https://search.nixos.org/packages?channel=unstable&query=tplay):

```bash
nix-shell -p tplay
```

### Other Distros

With your contribution and support it can be made available on other distros as well :).

### Install Using Cargo

With the [prerequisites](#prerequisites) in place, you can install the `tplay` command line tool by running the following command:

```bash
# Install the tplay command line tool
cargo install tplay
```
So that you can run it from anywhere as
```bash
tplay <media> [options]
```

## For developers

```bash
# Clone the repository
git clone https://github.com/maxcurzi/tplay.git

# Change to the project directory
cd tplay

# (optional) Build the project
cargo build --release

# (optional) Run the tests
cargo test

# (optional) Play test clips in a real terminal, and check what they show
cargo build --release && python3 tests/playback.py target/release/tplay

# (optional) Play hundreds of files, and compare with an older version: see tests/regression/README.md

# Run the project (use --release for faster performance)
cargo run --release -- <media> [options]
```

## Feature flags
`cli` (on by default) builds the `tplay` command; programs using tplay as a library can leave
it out (see [Use as a library](#use-as-a-library)).

# Usage
`tplay <media> [options]`

| Argument | Description |
|--------|-------------|
| `media` | The file, link or stream to play: a video, music or an image. `-` or nothing plays what is [piped in](#pipes). |
| `-f`, `--fps` | Forces a specific frame rate (`--fps 23.976`). |
| `-c`, `--char-map` | Custom characters to draw with, from darkest to brightest. |
| `-m`, `--mode` | [Picture mode](#picture-modes) to start in, `0` to `9` (default: `0`, ASCII), or `10` for real pixels. `--mode 5` is the sharpest that works in most terminals. |
| `-g`, `--gray` | Start in grayscale mode |
| `-w`, `--w-mod` | Columns per character of `--char-map` (default: 1). Use a value of 2 if it is composed of emojis. |
| `-a`, `--allow-frame-skip` | Experimental frame skip flag. Try to use it if the playback is too slow. |
| `-n`, `--new-lines` | No longer needed: text copied from the terminal has its line breaks with or without it. |
| `-l`, `--loop-playback` | Start over when the media ends (default: play once) |
| `-x`, `--auto-exit` | Exit automatically when the media ends (default: keep displaying the last frame) |
| `-s`, `--stretch` | Stretch video to fill terminal (ignore aspect ratio) |
| `--smooth` | Smoother scaling (bicubic) |
| `--exact-colors` | Send every change of color to the terminal. By default, changes too small to see (up to 4 of 255) are left out, which about halves the output: good for slow terminals and over SSH. |
| `-b`, `--browser` | Browser whose cookies yt-dlp uses for YouTube, for videos that need you to be signed in (default: `firefox`; use `none` to disable). If they can't be read, the video is opened without them. Supported browsers are: brave, chrome, chromium, edge, firefox, opera, safari, vivaldi, whale |

Substitute `tplay` with `cargo run --release --` if you plan to run from source.

```bash
# Run it
tplay <media> [options]

# Example: local image
tplay ./image.png

# Example: local gif
tplay ./image.gif

# Example: local video
tplay ./video.mp4

# Example: music
tplay ./song.mp3

# Example: what another program supplies
curl -s https://example.com/video.mp4 | tplay -

# Example: remote video (YouTube)
tplay https://www.youtube.com/watch?v=dQw4w9WgXcQ

# Example: remote video (Other)
tplay https://media.developer.dolby.com/Atmos/MP4/shattered-3Mb.mp4

# Example: YouTube video, as sharp as it gets
tplay https://www.youtube.com/watch?v=aqz-KE-bpKQ --mode 5

# Example: YouTube video, with different char maps
tplay https://www.youtube.com/watch?v=fShlVhCfHig --char-map " ░▒▓█"

# Example: YouTube video, with different char maps (use w-mod to adjust width when using emoji-based char maps)
tplay https://www.youtube.com/watch?v=FtutLA63Cp8 --char-map "🌑🌒🌓🌔🌕" --w-mod 2

# Example: webcam on Linux (YMMV on other OSes)
tplay /dev/video0

# Example: RTSP stream (e.g. IP camera)
tplay rtsp://192.168.1.100:554/live

# Example: UDP multicast stream
tplay udp://239.0.0.1:1234

# Example: SRT stream
tplay srt://192.168.1.100:9000

# Example: RTMP stream
tplay rtmp://live.server.com/app/stream_key
```

## Music
Music is shown as bars that follow it, from the low notes on the left to the high ones on the right. If the file has a cover, you see that instead. All [controls](#playback-commands) and [picture modes](#picture-modes) work.

## Pipes
tplay plays the video, music or image that is piped into it. It starts while the rest is still arriving, so live sources work too:

```bash
# An image from the clipboard (Wayland)
wl-paste | tplay

# A video from another program
yt-dlp -o - <link> | tplay -

# A video on another computer
ssh <computer> cat video.mp4 | tplay -
```

What arrives is kept in a temporary file until tplay quits, so that you can skip back. For a live source that runs for hours, that needs a lot of disk space. On Windows, pipe in `cmd` or in PowerShell 7.4 or later: older versions damage what goes through a pipe.

# Playback commands
- `0-9` - change the [picture mode](#picture-modes)
- `v` - real pixels on/off, in terminals that can show them
- `space` - toggle pause/unpause
- `g` - toggle grayscale/color
- `m` - toggle mute/unmute
- `←` / `→` - seek backward/forward 5 seconds
- `↑` / `↓` - increase/decrease the audio volume
- `j` / `l` - seek backward/forward 10 seconds
- `Shift+1` to `Shift+9` - jump to 10% to 90% (US keyboard layout)
- `[` / `]` - decrease/increase playback speed by 0.25x
- `,` / `.` - decrease/increase playback speed by 0.1x (fine control)
- `\` - reset playback speed to 1.0x
- `c` - cycle through subtitle tracks
- `C` (Shift+c) - toggle subtitles on/off
- `q`, `Esc` or `Ctrl+C` - quit

## Picture modes
Press a key to switch, or start in one with `--mode`.

| Key | Picture |
|-----|---------|
| `0` | The characters of `--char-map` (default: 92 ASCII characters) |
| `1`, `2` | 10 or 67 ASCII characters |
| `3` | Color blocks, one pixel per character |
| `4` | Half blocks, two pixels per character |
| `5` | Sextants, six pixels per character: the sharpest. Needs a terminal or font with the Unicode sextant glyphs (kitty, Ghostty, iTerm2, Alacritty and Windows Terminal have them) |
| `6` | Shaded blocks (`░▒▓█`) |
| `7`, `8` | Black and white, in blocks or in dots |
| `9` | Braille patterns |
| `v` | Real pixels, whatever the size of the font (experimental; `--mode 10`). Needs a terminal with the kitty graphics protocol: kitty, Ghostty or WezTerm (not Windows Terminal) |

The smaller the font, the finer the picture. In mode `5` and with small characters it comes close to real video.

Real pixels reach the terminal through shared memory, or over ssh through the connection, which is slower. To choose yourself, set `TPLAY_PIXELS_VIA` to `shm`, `file` (a temporary file) or `direct` (through the connection). On Windows, that also skips asking whether the terminal can show them.

# Sound
On Linux, sound goes to ALSA's default device. That is also how it gets to PipeWire and PulseAudio: if there is no sound, check that `pipewire-alsa` (or `pulseaudio-alsa`, or on Debian and Ubuntu `libasound2-plugins`) is installed, as it is on most desktops. Without any sound device, tplay plays on in silence.

# Playback Speed Control
Speed range: 0.5x to 2.0x with pitch-preserving audio (built-in WSOLA time-stretching).
- `[` / `]` - 0.25x adjustments
- `,` / `.` - 0.1x fine adjustments  
- `\` - reset to 1.0x

# Subtitle Support
Subtitles appear at the bottom of the terminal. Use `c` to cycle tracks and `Shift+C` to toggle visibility. Text subtitles (such as SRT and ASS) are decoded in-process from local files, pipes, and network streams.

# Use as a library
tplay is also a Rust library, so a TUI can play media in part of its screen and drive it.
Add it without the command-line parts (the `cli` feature, on by default for `cargo install`):

```toml
[dependencies]
tplay = { version = "0.14", default-features = false }
```

It needs the same FFmpeg development libraries as the command (see Prerequisites), and yt-dlp for YouTube.

```rust
use tplay::{Options, Player, Rect, modes};

let options = Options { start_mode: Some(modes::SEXTANT), ..Default::default() };
let player = Player::start("video.mp4", &options, Rect { x: 0, y: 0, width: 120, height: 40 });
player.toggle_pause();
player.seek_by(10.0);
let status = player.status(); // state, position and duration, for a scrub bar
```

Before switching to `modes::PIXELS`, ask `pixels_supported()`: other terminals show nothing in that mode.

`Player::start_reader` plays what any `Read` supplies instead of a file or a link.

The host owns the terminal and the keyboard: it draws everything outside the video's
rectangle (holding `player.output_lock()` while it writes), declares popups drawn over the
video with `set_overlays`, and calls `set_viewport` (then `redraw` after repainting) when its
layout changes. The `tplay` command itself is such a host. See the crate docs and `examples/play.rs`, which draws a
scrub bar and a help popup around the video:

```bash
cargo run --release --example play -- <file or URL>
```

# Known Issues
- Videos played through the Konsole terminal may have reduced performance. This is due to the way Konsole handles terminal output. If you experience this issue, try using a different terminal emulator. I recommend [Alacritty](https://alacritty.org/) for great performance.
- A very large picture (a small font in a big window) can be too much for some terminals, which then skip frames. To improve performance, increase the font size, reduce the terminal window size, or run with the `-a` / `--allow-frame-skip` flag.

# Alternatives
This is my ASCII media player: _there are many like it, but this one is mine._

For other ASCII media players, check out:
https://github.com/search?q=ascii+player&type=repositories

# Contributing
Contributions are welcome! Please open an issue or submit a pull request.
Every pull request is built and tested on Linux, macOS and Windows automatically.
Some ideas:
- Reduce external dependencies and streamline the installation process.
- Testing and feedback on installing and running it on other OSes.
- Let me know if you have any other ideas!

# License
This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.

# Why?
_Your Scientists Were So Preoccupied With Whether Or Not They Could, They Didn’t Stop To Think If They Should_

Mostly did it for fun while learning Rust. I also wanted to see if it was possible to make a video player that could run in the terminal. I think it's pretty cool that you can play videos in the terminal now. I hope you enjoy it too!

# Credits

The film in the first six GIFs is [Big Buck Bunny](https://peach.blender.org), (c) copyright 2008, Blender Foundation, licensed under [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/). It is shown as `tplay` draws it, with subtitles made up for it. [How they are made](docs/gifs/README.md).

Thanks to the following people for their contributions and support:

<a href="https://github.com/maxcurzi/tplay/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=maxcurzi/tplay" />
</a>
