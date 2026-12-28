#!/usr/bin/env python3
"""Records the GIFs of the README: tplay itself, in a real terminal (kitty).

    python3 docs/gifs/record.py <folder with tplay> <folder with the films> [<name>...]

See README.md in this folder for what it needs.
"""

import concurrent.futures
import contextlib
import json
import pathlib
import socket
import subprocess
import sys
import tempfile
import time

HERE = pathlib.Path(__file__).parent
WIDTH, HEIGHT = 800, 450
FPS = 12  # (half of what the clips have, so that they move evenly)

# What is played: parts of these files (name, first second, seconds), one after the other.
# To show another film, change these.
BUNNY, WAKING, SINTEL = "big-buck-bunny-1080p-30sec.mp4", "bigbuckbunny.mp4", "sintel.mp4"
CLIPS = {
    "modes.mp4": [(BUNNY, 16.1, 4.8), (WAKING, 0, 5.2)],
    "library.mp4": [(BUNNY, 5, 25)],
    "dialogue.mp4": [(SINTEL, 12.0, 4.3)],
}
MUSIC = BUNNY, 6, 24
# This copy of Big Buck Bunny has lost its highest notes: without some, the bars on the right stay empty.
MUSIC_FILTER = "aexciter=freq=3500:ceil=16000:amount=16:drive=9"
# The film's own subtitles, at the times of the trailer.
SUBTITLES = """1
00:00:00,000 --> 00:00:02,050
What brings you to the land of the gatekeepers?

2
00:00:02,350 --> 00:00:04,300
I'm searching for someone.
"""

# name: command, size of the font, seconds to leave out at the start, seconds
# to record after that, and what is typed when (in seconds of the GIF).
SCENES = {
    "picture-modes": ("tplay modes.mp4 --mode 0", 7, 0.6, 9.4,
                      [(1.7, "6"), (3.3, "3"), (4.8, "4"), (6.2, "5"), (7.7, "v")]),
    "subtitles": ("tplay dialogue.mkv --mode 5", 11, 0.6, 3.7, [(-0.3, "C")]),
    "music": ("tplay music.mp3 --mode 5", 9, 3.0, 6.0, []),
    "library": ("play library.mp4", 12, 0.6, 9.0,
                [(1.5, "h"), (3.8, "h"), (4.8, "\x1b[C"), (6.3, " "), (7.3, " ")]),
}  # fmt: skip

# What is written in the corner from when on (in seconds of the GIF).
LABELS = {
    "picture-modes": [(0, "ASCII chars"), (1.7, "Shaded blocks"), (3.3, "Color blocks"), (4.8, "Half blocks"),
                      (6.2, "Sextants"), (7.8, "Real pixels")],
}  # fmt: skip


def ffmpeg(*arguments):
    subprocess.run(["ffmpeg", "-v", "error", "-y", *map(str, arguments)], check=True)


def make_clips(films, folder):
    # Without the black bars of a wide film, and all of one size.
    fill = "scale=960:540:force_original_aspect_ratio=increase,crop=960:540,fps=24,setsar=1,format=yuv420p"
    for name, parts in CLIPS.items():
        inputs, filters, joined = [], "", ""
        for i, (film, start, seconds) in enumerate(parts):
            inputs += ["-ss", start, "-t", seconds, "-i", films / film]
            bars = "crop=iw:iw*0.425," if film == SINTEL else ""
            filters += f"[{i}:v]{bars}{fill}[v{i}];[{i}:a]aresample=48000[a{i}];"
            joined += f"[v{i}][a{i}]"
        ffmpeg(*inputs, "-filter_complex", f"{filters}{joined}concat=n={len(parts)}:v=1:a=1",
               "-c:v", "libx264", "-crf", 14, "-preset", "veryfast", "-g", 12, folder / name)  # fmt: skip
    film, start, seconds = MUSIC
    ffmpeg("-ss", start, "-t", seconds, "-i", films / film, "-vn", "-af", MUSIC_FILTER, "-b:a", "256k",
           folder / "music.mp3")  # fmt: skip
    (folder / "dialogue.srt").write_text(SUBTITLES)
    ffmpeg("-i", folder / "dialogue.mp4", "-i", folder / "dialogue.srt", "-map", 0, "-map", 1, "-c", "copy",
           "-c:s", "srt", folder / "dialogue.mkv")  # fmt: skip


def send(address, text):
    """Types something, through kitty's remote control."""
    command = {"cmd": "send-text", "version": [0, 26, 0], "no_response": True,
               "payload": {"data": "text:" + text, "match": "all"}}  # fmt: skip
    with socket.socket(socket.AF_UNIX) as kitty:
        kitty.connect(address)
        kitty.sendall(b"\x1bP@kitty-cmd" + json.dumps(command).encode() + b"\x1b\\")


@contextlib.contextmanager
def running(command, **options):
    process = subprocess.Popen(command, stderr=subprocess.DEVNULL, **options)
    try:
        yield process
    finally:
        process.terminate()
        process.wait()


@contextlib.contextmanager
def screen():
    """A screen that isn't shown, with a number that is free."""
    command = ["Xvfb", "-displayfd", "1", "-screen", "0", f"{WIDTH}x{HEIGHT}x24"]
    with running(command, stdout=subprocess.PIPE, text=True) as x:
        number = x.stdout.readline().strip()
        if not number:
            raise RuntimeError("Xvfb doesn't start")
        yield f":{number}"


def record(name, programs, clips, display, folder):
    command, font, skip, seconds, keys = SCENES[name]
    env = {"PATH": f"{programs}:{programs}/examples:/usr/local/bin:/usr/bin:/bin", "HOME": str(folder),
           "DISPLAY": display, "LANG": "C.UTF-8", "LIBGL_ALWAYS_SOFTWARE": "1", "PS1": r"\[\e[1;32m\]$\[\e[0m\] "}  # fmt: skip
    address = str(folder / "kitty")
    shell = ["bash", "--norc", "--noprofile", "-i"]
    if command:  # It starts once the recording runs.
        shell = ["bash", "-c", f"tput civis; read -s; exec {command}"]
    options = {"allow_remote_control": "yes", "font_family": "DejaVu Sans Mono", "font_size": font,
               "window_padding_width": 0, "placement_strategy": "center", "background": "#000000",
               "initial_window_width": WIDTH, "initial_window_height": HEIGHT, "remember_window_size": "no",
               "enable_audio_bell": "no", "cursor_blink_interval": 0, "update_check_interval": 0,
               "shell_integration": "disabled", "repaint_delay": 10, "sync_to_monitor": "no"}  # fmt: skip
    window = ["kitty", "--config", "NONE", "--listen-on", f"unix:{address}", "--directory", clips,
              *(f"--override={k}={v}" for k, v in options.items()), *shell]  # fmt: skip
    video, lead = folder / "video.mkv", 1.0
    with running(window, env=env) as kitty:
        while kitty.poll() is None and not pathlib.Path(address).exists():
            time.sleep(0.1)
        time.sleep(1.5)
        camera = subprocess.Popen(
            ["ffmpeg", "-v", "error", "-y", "-f", "x11grab", "-draw_mouse", "0", "-framerate", "30",
             "-video_size", f"{WIDTH}x{HEIGHT}", "-i", display, "-t", str(lead + skip + seconds),
             "-c:v", "libx264rgb", "-qp", "0", "-preset", "ultrafast", str(video)])  # fmt: skip
        time.sleep(lead)
        start = time.monotonic() + skip
        if command:
            send(address, "\r")
        for at, text in keys:
            for i, key in enumerate(text if len(text) > 3 else [text]):
                time.sleep(max(0, start + at + i * 0.06 - time.monotonic()))
                send(address, key)
        if camera.wait() != 0 or kitty.poll() is not None:
            raise RuntimeError(f"{name}: kitty, or what it plays, ended too early")
    return video, lead + skip, seconds


def labels(name):
    """The filters that write them."""
    shown = LABELS.get(name, [])
    ends = [start for start, _ in shown[1:]] + [1000]
    return "".join(
        f"drawtext=font=DejaVu Sans Mono:text='{text}':enable='gte(t,{start})*lt(t,{end})'"
        ":x=12:y=h-32:fontsize=18:fontcolor=white:box=1:boxcolor=black@0.7:boxborderw=6,"
        for (start, text), end in zip(shown, ends)
    )


def make(name, programs, clips):
    with tempfile.TemporaryDirectory(prefix="tplay-gif-") as folder, screen() as display:
        video, start, seconds = record(name, programs, clips, display, pathlib.Path(folder))
        gif = HERE / f"{name}.gif"
        colors = "split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=none:diff_mode=rectangle"
        ffmpeg("-ss", start, "-t", seconds, "-i", video, "-vf", f"fps={FPS},{labels(name)}{colors}", gif)
        subprocess.run(["gifsicle", "-O3", "--lossy=30", "-b", str(gif)], check=True, stderr=subprocess.DEVNULL)
        return f"{gif}: {gif.stat().st_size / 1e6:.1f} MB"


def main():
    programs, films = (pathlib.Path(p).resolve() for p in sys.argv[1:3])
    names = dict.fromkeys(sys.argv[3:] or SCENES)
    with tempfile.TemporaryDirectory(prefix="tplay-clips-") as clips:
        make_clips(films, pathlib.Path(clips))
        with concurrent.futures.ThreadPoolExecutor(3) as at_once:
            for made in at_once.map(lambda name: make(name, programs, clips), names):
                print(made, flush=True)


if __name__ == "__main__":
    main()
