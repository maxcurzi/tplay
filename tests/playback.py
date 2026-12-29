#!/usr/bin/env python3
"""Plays short clips with tplay in a real (pseudo) terminal, presses keys, and
checks what ends up on the screen.

    python3 tests/playback.py target/release/tplay [check ...]

Needs ffmpeg with libx264 (the one on the PATH, or the one that the environment
variable TPLAY_TEST_FFMPEG names); on Windows also `pip install pywinpty`. Works
without a sound card and without a network. The clips are generated, nothing is
downloaded.
"""

import codecs
import concurrent.futures
import contextlib
import http.server
import itertools
import json
import os
import pathlib
import queue
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unicodedata

WINDOWS = os.name == "nt"
WIDTH, HEIGHT = 80, 24
RIGHT = b"\x1b[C"
EMOJI = "\U0001f311\U0001f312\U0001f313\U0001f314\U0001f315"


# ---------------------------------------------------------------- the terminal


class UnixTerminal:
    def __init__(self, command, env):
        import pty

        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            time.sleep(0.2)  # until the size is set
            os.execve(command[0], command, env)
        self.resize(WIDTH, HEIGHT)

    def resize(self, width, height):
        import fcntl
        import struct
        import termios

        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))

    def read(self):
        try:
            return os.read(self.fd, 65536)
        except OSError:
            return b""

    def write(self, data):
        os.write(self.fd, data)

    def exit_code(self):
        pid, status = os.waitpid(self.pid, os.WNOHANG)
        return os.waitstatus_to_exitcode(status) if pid else None

    def kill(self):
        os.kill(self.pid, signal.SIGKILL)
        os.waitpid(self.pid, 0)


class WindowsTerminal:
    def __init__(self, command, env):
        import winpty

        self.process = winpty.PtyProcess.spawn(command, env=env, dimensions=(HEIGHT, WIDTH))

    def resize(self, width, height):
        self.process.setwinsize(height, width)

    def read(self):
        try:
            return self.process.read(65536).encode()
        except EOFError:
            return b""

    def write(self, data):
        self.process.write(data.decode())

    def exit_code(self):
        return None if self.process.isalive() else self.process.exitstatus

    def kill(self):
        # Not `terminate`: that fails if the process is just ending by itself.
        subprocess.run(["taskkill", "/F", "/T", "/PID", str(self.process.pid)], capture_output=True)


SEQUENCE = re.compile(r"\x1b\[([?0-9;]*)([A-Za-z])|\x1b\][^\x07]*\x07|\x1b_[^\x1b]*\x1b\\|([^\x1b])", re.S)
COMPLETE = re.compile(r"\x1b(\[[?0-9;]*[A-Za-z]|\][^\x07]*\x07|\\)")


class Screen:
    """What the terminal shows: a (character, foreground, background) per cell."""

    def __init__(self, width=WIDTH, height=HEIGHT):
        self.width, self.height = width, height
        self.x = self.y = 0
        self.fg = self.bg = None
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.rest = ""
        self.clear()

    def clear(self):
        self.cells = [[(" ", None, None)] * self.width for _ in range(self.height)]

    def feed(self, data):
        text, self.rest = self.rest + self.decoder.decode(data), ""
        last = text.rfind("\x1b")
        if text.rfind("\x1b_") > text.rfind("\x1b\\"):
            last = text.rfind("\x1b_")  # a picture that isn't complete yet
        if last >= 0 and not COMPLETE.match(text[last:]):
            text, self.rest = text[:last], text[last:]
        for match in SEQUENCE.finditer(text):
            parameters, command, character = match.groups()
            if character is not None:
                self.put(character)
            elif command == "H":
                row, column = ((parameters or "1;1").split(";") + ["1"])[:2]
                self.y, self.x = int(row or 1) - 1, int(column or 1) - 1
            elif command and command in "ABCDG":
                self.move(command, int(parameters or 1))
            elif command == "J":
                if parameters in ("2", "3"):
                    self.clear()
                else:
                    self.erase_row(self.y, self.x)
                    for y in range(self.y + 1, self.height):
                        self.erase_row(y, 0)
            elif command == "K":
                self.erase_row(self.y, self.x)
            elif command == "m":
                self.style([int(n or 0) for n in parameters.split(";")])

    def move(self, direction, by):
        if direction == "G":
            self.x = by - 1
        elif direction in "CD":
            self.x = max(self.x + (by if direction == "C" else -by), 0)
        else:
            self.y = min(max(self.y + (by if direction == "B" else -by), 0), self.height - 1)

    def erase_row(self, y, start):
        if y < self.height:
            for x in range(min(start, self.width), self.width):
                self.cells[y][x] = (" ", None, self.bg)

    def put(self, character):
        if character == "\r":
            self.x = 0
        elif character == "\n":
            self.y = min(self.y + 1, self.height - 1)
        elif character >= " ":
            columns = 2 if unicodedata.east_asian_width(character) in "WF" else 1
            if self.x + columns > self.width:
                self.x, self.y = 0, min(self.y + 1, self.height - 1)
            if self.y < self.height:
                # The second half of a wide character shows nothing of its own.
                for i, half in enumerate((character, "")[:columns]):
                    self.cells[self.y][self.x + i] = (half, self.fg, self.bg)
            self.x += columns

    def style(self, codes):
        i = 0
        while i < len(codes):
            if codes[i] == 0:
                self.fg = self.bg = None
            elif codes[i] in (38, 48) and codes[i + 1 : i + 2] == [2]:
                color = tuple(codes[i + 2 : i + 5])
                if codes[i] == 38:
                    self.fg = color
                else:
                    self.bg = color
                i += 4
            i += 1

    def filled(self):
        """Share of the cells that show something."""
        shown = sum(1 for row in self.cells for c, fg, bg in row if c != " " or fg or bg)
        return shown / (self.width * self.height)

    def colors(self):
        return [color for row in self.cells for cell in row for color in cell[1:] if color]

    def row(self, y):
        return "".join(cell[0] for cell in self.cells[y]).strip()


class Run:
    """tplay, run to its end or for `seconds`. `keys` are (time, bytes to type or
    (width, height) to resize to); times count from the first picture, or with
    `from_start` from the first output (a busy computer can take a while to start
    it). `piped` is a file to pipe into it. `answer` is what the terminal says when
    it is asked what it can show."""

    def __init__(self, arguments, keys=(), seconds=8, from_start=False, env=None, piped=None, answer=None):
        command = [str(TPLAY), *(str(a) for a in arguments)]
        if piped:
            command = [sys.executable, __file__, "--feed", str(piped), *command]
        terminal = (WindowsTerminal if WINDOWS else UnixTerminal)(
            command, {**os.environ, "TERM": "xterm-256color", **(env or {})}
        )
        output = queue.Queue()

        def read():
            while data := terminal.read():
                output.put((time.monotonic(), data))

        threading.Thread(target=read, daemon=True).start()
        started = time.monotonic()
        zero = None
        received = 0
        self.chunks, self.exit, self.ended = [], None, None
        keys = sorted(keys, key=lambda key: key[0])
        while True:
            now = time.monotonic()
            if zero is None and now - started > 40:
                break  # no picture
            if zero is not None and now - zero > seconds:
                break
            while zero is not None and keys and now - zero >= keys[0][0]:
                key = keys.pop(0)[1]
                if isinstance(key, tuple):
                    terminal.resize(*key)
                else:
                    terminal.write(key)
            try:
                at, data = output.get(timeout=0.01)
                self.chunks.append([at, data])
                received += len(data)
                # (Windows' console may answer the last request itself, and not pass it on.)
                if answer and (b"a=q,f=24,s=1,v=1,i=2" if WINDOWS else b"\x1b[c") in data:
                    terminal.write(answer)
                if zero is None and (from_start or received > 1500):  # more than preparing the screen takes
                    zero = at
            except queue.Empty:
                self.exit = terminal.exit_code()
                if self.exit is not None:
                    self.ended = now
                    break
        if self.exit is None:
            terminal.kill()
        else:
            time.sleep(0.2)
            while not output.empty():
                self.chunks.append(list(output.get()))
        zero = zero or started
        self.ended = self.ended and self.ended - zero
        for chunk in self.chunks:
            chunk[0] -= zero

    def screen(self, until=1e9, width=WIDTH, height=HEIGHT):
        screen = Screen(width, height)
        for at, data in self.chunks:
            if at <= until:
                screen.feed(data)
        return screen

    def updates(self, start, end):
        """How many times a second the picture changes, up to 20. Without the last
        row, which subtitles use."""
        screen, changes, shown, slice_ = Screen(), 0, None, None
        for at, data in [*self.chunks, (end, b"")]:
            if at > end:
                break
            if int(at * 20) != slice_:
                slice_ = int(at * 20)
                now = [list(row) for row in screen.cells[:-1]]
                changes += at > start and now != shown
                shown = now
            screen.feed(data)
        return changes / (end - start)

    def drawn(self, start, end=1e9):
        """Bytes sent to the terminal."""
        return sum(len(data) for at, data in self.chunks if start <= at < end)

    def text(self):
        output = b"".join(data for _, data in self.chunks)
        return re.sub(rb"\x1b\[[?0-9;]*[A-Za-z]|\x1b\][^\x07]*\x07", b"", output).decode("utf-8", "replace")


# ------------------------------------------------------------------- the checks

CHECKS = {}


class Skipped(Exception):
    pass


def check(function):
    CHECKS[function.__name__] = function
    return function


def moving(run, start, end, what):
    rate = run.updates(start, end)
    assert rate >= 5, f"{what}: the picture changed {rate:.1f} times a second"


def full(screen, what, share=0.9):
    assert screen.filled() >= share, f"{what}: only {screen.filled():.0%} of the screen is filled"


def every_mode(modes):
    for mode in modes:
        run = Run(["-s", CLIP], [(0.5, mode.encode())], 3)
        moving(run, 1, 3, f"mode {mode}")
        full(run.screen(), f"mode {mode}")


@check
def modes_0_to_4():
    every_mode("01234")


@check
def modes_5_to_9():
    every_mode("56789")


@check
def starts_in_a_mode():
    shown = Run(["-s", "--mode", "5", CLIP], seconds=2).screen()
    sextants = sum(1 for row in shown.cells for cell in row if "\U0001fb00" <= cell[0] <= "\U0001fb3b")
    assert sextants > 100, f"--mode 5: {sextants} sextants on the screen"
    shown = Run(["-s", CLIP], seconds=2).screen()
    letters = sum(1 for row in shown.cells for cell in row if cell[0].isascii() and cell[0].strip())
    assert letters > 1000, f"by default: {letters} ASCII characters on the screen"
    run = Run(["--mode", "11", CLIP], seconds=5, from_start=True)
    assert run.exit == 2, f"--mode 11: exit code {run.exit}"


@check
def options_that_change_the_picture():
    for options in (["-s"], ["-s", "-n"], ["-n"], ["-s", "--smooth"], ["-s", "-a"], ["-s", "-c", " .:#"]):
        run = Run([*options, CLIP], seconds=3)
        moving(run, 1, 3, " ".join(options))
        full(run.screen(), " ".join(options), 0.9 if "-s" in options else 0.8)


@check
def wide_characters():
    run = Run(["-s", "-w", "2", "-c", EMOJI, CLIP], seconds=3)
    moving(run, 1, 3, "--w-mod 2")
    full(run.screen(), "--w-mod 2")
    # The same shape as with narrow characters (16:9: most of the rows).
    shown = Run(["-w", "2", "-c", EMOJI, CLIP], seconds=2).screen()
    rows = sum(1 for y in range(HEIGHT) if shown.row(y))
    assert rows >= 18, f"the picture is only {rows} rows high"


@check
def subtitles():
    run = Run(["-s", CLIP], [(0.5, b"4"), (2, b"C"), (5, b"c"), (7, b"C")], 9)
    moving(run, 1, 2, "before")
    moving(run, 3, 7, "with subtitles")
    moving(run, 7.5, 9, "after")
    first, second = (run.screen(at).row(HEIGHT - 1) for at in (4.8, 6.8))
    assert first == "First track", f"the subtitle line says {first!r}"
    assert second == "Second track", f"after `c`, the subtitle line says {second!r}"


@check
def youtube_captions():
    def track(name, language, more=""):
        url = f"http://127.0.0.1:{server.server_port}/{language}?lang={language}{more}"
        return [{"ext": "vtt", "url": "http://127.0.0.1:1/"}, {"ext": "json3", "url": url, "name": name}]

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), YouTube) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        manual = {"de": track("German", "de"), "it": track("Italian", "it")}
        automatic = {
            "en-orig": track("English (Original)", "en", "&kind=asr"),
            "en": track("English", "en", "&kind=asr"),
            "fr": track("French", "fr", "&kind=asr&tlang=fr"),
        }
        listing = (
            f"tplay-manual-captions {json.dumps(manual)}\ntplay-automatic-captions {json.dumps(automatic)}\n"
            f"http://127.0.0.1:{server.server_port}/video"
        )
        env = {**yt_dlp_that(f"cat <<'END'\n{listing}\nEND\n"), "LC_ALL": "it_IT.UTF-8"}
        link = ["-s", "-b", "none", "https://www.youtube.com/watch?v=x"]
        keys = [(3, b"C"), (6, b"c"), (9, b"c"), (12, b" "), (12.5, b"c"), (15, b"c"), (18, b"C")]
        run = Run(link, keys, 19, from_start=True, env=env)
        nothing = {**yt_dlp_that(f"echo http://127.0.0.1:{server.server_port}/video\n")}
        none = Run(link, [(3, b"C")], 6, from_start=True, env=nothing)
        server.shutdown()
    line = lambda run, at: run.screen(at).row(HEIGHT - 1)
    for at, expected in (
        (3.8, "Subtitles: Italian"),
        (5.8, "Captions in it"),
        (6.8, "Subtitles: English (auto-generated)"),
        (8.8, "Captions in en"),
        (9.8, "Subtitles: German could not be loaded"),
        # Paused: nothing but the captions changes on the screen.
        (13.3, "Subtitles: Italian"),
        (14.8, "Captions in it"),
        (17.8, "Captions in en"),
    ):
        assert line(run, at) == expected, f"after {at} s, the subtitle line says {line(run, at)!r}, not {expected!r}"
    assert "Captions" not in line(run, 18.9), "the captions stay when they are turned off"
    assert (line(none, 4), line(none, 5.9)) == ("No subtitles found", ""), f"without any: {line(none, 4)!r}"


@check
def redraws_while_paused():
    for key, what in ((b"g", "g"), (b"5", "5"), (RIGHT, "a seek")):
        for mode in b"1", b"4":
            if (key, mode) != (b"5", b"5"):
                run = Run(["-s", CLIP], [(0.5, mode), (1.5, b" "), (2.5, key)], 4)
                still = run.drawn(2.1, 2.5)
                assert still < 200, f"it isn't paused: {still} bytes drawn"
                changed = run.drawn(2.5)
                assert changed > 500, f"{what} in mode {mode.decode()}: {changed} bytes drawn"


@check
def resizes_while_paused():
    run = Run(["-s", CLIP], [(0.5, b"4"), (1.5, b" "), (2.5, (60, 20))], 4.5)
    # Only what was drawn for the new size.
    screen = Screen(60, 20)
    for at, data in run.chunks:
        if at >= 2.5:
            screen.feed(data)
    full(screen, "after resizing")


@check
def grayscale():
    for mode in "345":
        run = Run(["-s", CLIP], [(0.5, mode.encode()), (1.5, b"g")], 3.5)
        colors = run.screen().colors()
        colored = sum(1 for color in colors if max(color) - min(color) > 8)
        assert not colored, f"mode {mode}: {colored} of {len(colors)} cells are still in color"
        assert len(set(colors)) >= 5, f"mode {mode}: only {len(set(colors))} shades"


def pictures_sent(run, start, end=1e9):
    return sum(data.count(b"\x1b_Ga=T") for at, data in run.chunks if start <= at < end)


@check
def real_pixels():
    if WINDOWS:
        run = Run([CLIP], [(1, b"v")], 3, env={"TPLAY_PIXELS_VIA": "direct"})
        if pictures_sent(run, 1.5) == 0:
            raise Skipped("this console doesn't pass pictures on")
    # As over ssh: it can't open what is on this computer, but shows pictures.
    remote = b"\x1b_Gi=1;EBADF:no\x1b\\\x1b_Gi=2;OK\x1b\\\x1b[?62;c"
    run = Run([CLIP], [(1, b"v"), (3, b"5")], 5, answer=remote)
    assert pictures_sent(run, 1.5, 3) > 10, "v: no pictures"
    assert run.screen(2.8).filled() < 0.1, "v: characters cover the picture"
    assert pictures_sent(run, 4) == 0, "5: still sends pictures"
    full(run.screen(), "5, after v")
    run = Run(["--mode", "10", CLIP], seconds=3, answer=remote)
    assert pictures_sent(run, 0) > 10, "--mode 10: no pictures"


@check
def no_real_pixels():
    run = Run([CLIP], [(1, b"v")], 7, answer=b"\x1b[?62;c")
    assert pictures_sent(run, 0) == 0, "sent pictures to a terminal that can't show them"
    assert "No real pixels" in run.screen(3).row(0), "doesn't say why there are no pictures"
    assert "No real pixels" not in run.screen().row(0), "the notice stays"
    moving(run, 2, 6, "after v")
    run = Run(["--mode", "10", CLIP], seconds=3)  # doesn't answer at all
    full(run.screen(), "--mode 10")


@check
def quits():
    for key in b"q", b"\x03", b"\x1b":
        run = Run(["-s", CLIP], [(1, key)], 6)
        assert run.exit == 0, f"{key!r}: exit code {run.exit}"
        assert run.ended < 3, f"{key!r}: took {run.ended - 1:.1f} s"


@check
def ends_by_itself():
    run = Run(["-s", "-x", SHORT], seconds=15)
    assert run.exit == 0, f"exit code {run.exit}"
    assert run.ended < 8, f"a 3 s clip took {run.ended:.1f} s"


@check
def loops():
    run = Run(["-s", "-l", SHORT], seconds=7)
    moving(run, 5, 7, "after the end of the clip")


@check
def music():
    run = Run(["-x", MUSIC], seconds=20)
    moving(run, 1, 5, "bars")
    assert len(set(run.screen(3).colors())) > 20, "the bars have hardly any colors"
    assert run.exit == 0 and 5 < run.ended < 9, f"6 s of music ended after {run.ended} s with {run.exit}"
    run = Run([MUSIC], [(1, b"0"), (1.5, b" "), (2, (100, 30))], seconds=4)
    assert run.drawn(3) == 0, "the bars move while paused"
    assert run.screen(width=100, height=30).colors(), "nothing is drawn after a resize while paused"


@check
def music_with_a_cover():
    run = Run(["-x", COVER], seconds=20)
    full(run.screen(1), "the cover", 0.8)
    assert run.exit == 0 and 5 < run.ended < 9, f"6 s of music ended after {run.ended} s with {run.exit}"


@check
def piped_in():
    kept = FOLDER / "kept"
    kept.mkdir(exist_ok=True)
    keeps_it_there = dict.fromkeys(("TMPDIR", "TMP", "TEMP"), str(kept))
    for media, how in ((CLIP, ["-"]), (SHORT, []), (MUSIC, ["-"])):
        run = Run(["-s", *how], [(3, b" "), (5, b"q")], 9, piped=media, env=keeps_it_there)
        moving(run, 0.5, 2.5, f"{media.name} through a pipe")
        assert run.drawn(3.7, 5) == 0, f"{media.name}: the space bar doesn't pause it"
        assert run.exit == 0, f"{media.name}: exit code {run.exit}"
        left = [file.name for file in kept.iterdir()]
        assert not left, f"{media.name}: {left} left behind"
    for media in (PICTURE, GIF):
        full(Run(["-s", "-"], seconds=2, piped=media).screen(), f"{media.name} through a pipe")
    run = Run(["-"], seconds=5, from_start=True)
    assert run.exit == 2, f"nothing piped in: exit code {run.exit}"
    run = Run([], seconds=5, from_start=True)
    assert run.exit == 2, f"nothing to play: exit code {run.exit}"


@check
def named_pipe():
    if WINDOWS:
        raise Skipped("needs a named pipe that is a file")
    pipe = FOLDER / "pipe"
    pipe.unlink(missing_ok=True)
    os.mkfifo(pipe)
    threading.Thread(target=lambda: pipe.write_bytes(MUSIC.read_bytes()), daemon=True).start()
    run = Run(["-x", pipe], seconds=20)
    moving(run, 1, 5, "music from a named pipe")
    assert run.exit == 0 and 5 < run.ended < 9, f"6 s of music ended after {run.ended} s with {run.exit}"


@check
def leaves_out_small_changes_of_color():
    default, exact = (Run(["-s", *options, FADE], seconds=6) for options in ([], ["--exact-colors"]))
    sent, all_of_it = default.drawn(1, 5), exact.drawn(1, 5)
    assert sent < 0.7 * all_of_it, f"{sent} bytes, and {all_of_it} with --exact-colors"
    pairs = zip(default.screen().cells, exact.screen().cells)
    off = [abs(a - b) for x, y in pairs for c, d in zip(x, y) if c[1] and d[1] for a, b in zip(c[1], d[1])]
    assert off and max(off) <= 4, f"a color is off by {off and max(off)}"


@check
def pictures():
    for file in PICTURE, GIF:
        run = Run(["-s", file], [(2, b"q")], 6, from_start=False)
        full(run.screen(1.9), file.name)
        assert run.exit == 0, f"{file.name}: exit code {run.exit}"
    run = Run(["-s", PICTURE], [(1, b"5")], 2)
    assert run.drawn(1) > 500, "a picture stays as it is in another mode"


@check
def errors():
    for arguments, message in (
        (["no-such-file.mp4"], "no-such-file.mp4"),
        (["--fps=0", CLIP], "invalid frame rate"),
        ([NOT_A_VIDEO], "Error"),
    ):
        run = Run(arguments, seconds=10, from_start=True)
        assert run.exit == 1, f"{arguments[0]}: exit code {run.exit}"
        assert message in re.sub(r"\s+", " ", run.text()), f"{arguments[0]}: said {run.text()[-200:]!r}"


def yt_dlp_that(does):
    """The environment in which yt-dlp is a shell script."""
    if WINDOWS:
        raise Skipped("needs a program to stand in for yt-dlp")
    folder = pathlib.Path(tempfile.mkdtemp(dir=FOLDER))
    (folder / "yt-dlp").write_text(f"#!/bin/sh\n{does}")
    (folder / "yt-dlp").chmod(0o755)
    return {"PATH": f"{folder}{os.pathsep}{os.environ['PATH']}"}


class SlowServer(http.server.BaseHTTPRequestHandler):
    """Lets every download wait for 3 seconds."""

    def do_GET(self):
        time.sleep(3)
        self.send_response(200)
        self.end_headers()
        with contextlib.suppress(ConnectionError):
            self.wfile.write(SHORT.read_bytes())

    def log_message(self, *_):
        pass


class YouTube(http.server.BaseHTTPRequestHandler):
    """Serves the clip, and captions in all languages but German."""

    def do_GET(self):
        path = self.path.split("?")[0]
        first, last = 0, None
        if path == "/video":
            body = CLIP_WITHOUT_SUBTITLES.read_bytes()
            if asked := re.fullmatch(r"bytes=(\d+)-(\d*)", self.headers.get("Range", "")):
                first, last = int(asked[1]), int(asked[2] or len(body) - 1)
        else:
            text = [{"utf8": "Captions"}, {"utf8": f" in\n{path[1:]}"}]
            event = {"tStartMs": 0, "dDurationMs": 60_000, "segs": text}
            body = json.dumps({"events": [{"tStartMs": 0, "id": 1}, event]}).encode()
        self.send_response(404 if path == "/de" else 200 if last is None else 206)
        if last is not None:
            self.send_header("Content-Range", f"bytes {first}-{last}/{len(body)}")
            body = body[first : last + 1]
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        with contextlib.suppress(ConnectionError):
            self.wfile.write(body)

    def log_message(self, *_):
        pass


@check
def spinner_while_loading():
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), SlowServer) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        link = f"http://127.0.0.1:{server.server_port}/short.mp4"
        run = Run(["-s", link], [(1.5, (60, 20))], 14, from_start=True)
        paused = Run(["-s", link], [(1, b" ")], 14, from_start=True)
        gaps = Run(["-s", "-w", "2", "-c", " .:#", link], seconds=8, from_start=True)
        server.shutdown()
    rows = [run.screen(at / 10).row(HEIGHT // 2) for at in range(5, 15)]
    seen = set([*itertools.dropwhile(lambda row: not row, rows)][-4:])  # blank until it appears
    assert len(seen) > 1 and all(re.fullmatch(r"[|/\\-] Loading", row) for row in seen), f"shows {seen}"
    seen = {y: row for y, row in enumerate(map(run.screen(2.8, 60, 20).row, range(20))) if row}
    assert list(seen) == [10] and "Loading" in seen[10], f"after resizing, shows {seen}"
    for what, screen in ("the video", run.screen(width=60, height=20)), ("the first picture, paused", paused.screen()):
        full(screen, what)
        assert not any("Loading" in screen.row(y) for y in range(screen.height)), f"the spinner covers {what}"
    first = next(at for at, data in paused.chunks if len(data) > 1000)
    assert paused.drawn(first + 1) == 0, "it isn't paused after a pause while loading"
    seen = "".join(map(gaps.screen().row, range(HEIGHT)))
    assert set(seen) <= set(" .:#") and "#" in seen, f"the spinner shows between wide characters: {seen}"
    seen = Run(["-s", CLIP], seconds=1).text()
    assert "Loading" not in seen, "a spinner for a file that opens at once"


@check
def quits_while_opening_youtube():
    seconds = f"97.{os.getpid()}"
    env = yt_dlp_that(f"sleep {seconds} &\nwait\n")
    for key in b"q", b"\x03":
        run = Run(
            ["-b", "none", "https://www.youtube.com/watch?v=x"],
            [(2, key)],
            12,
            from_start=True,
            env=env,
        )
        assert run.exit == 0, f"{key!r}: exit code {run.exit}"
        assert run.ended < 4, f"{key!r}: took {run.ended - 2:.1f} s"
        time.sleep(0.5)
        left = subprocess.run(["pgrep", "-f", f"sleep {seconds}"], capture_output=True, text=True).stdout.split()
        assert not left, f"{key!r}: what yt-dlp started is still running"


@check
def youtube_without_the_browsers_cookies():
    env = yt_dlp_that(
        'case "$*" in\n'
        "*--cookies-from-browser*)\n"
        '    echo "ERROR: could not find firefox cookies database in \'/x\'" >&2; exit 1;;\n'
        "-g*) exit 1;;\n"  # so that tplay downloads it
        f"*) cat '{CLIP}';;\n"
        "esac\n"
    )
    run = Run(["https://www.youtube.com/watch?v=x"], [(5, b"q")], 8, from_start=True, env=env)
    assert run.exit == 0, f"exit code {run.exit}, said {run.text()[-300:]!r}"
    assert run.drawn(0) > 100_000, "nothing was played"
    env = yt_dlp_that(
        'case "$*" in\n'
        "*--cookies-from-browser*) echo 'ERROR: could not find firefox cookies database' >&2;;\n"
        "*) printf 'Traceback:\\nKeyError: formats\\n' >&2;;\n"
        "esac\n"
        "exit 1\n"
    )
    said = Run(["https://www.youtube.com/watch?v=x"], seconds=10, from_start=True, env=env).text()
    assert "yt-dlp says: KeyError: formats" in said, f"said {said[-300:]!r}"


@check
def says_that_yt_dlp_is_old():
    env = yt_dlp_that(
        '[ "$1" = --version ] && echo 2023.03.04 && exit\n'
        "echo 'WARNING: [youtube] HTTP Error 400: Bad Request. Retrying (1/3)...' >&2\n"
        "echo 'ERROR: [youtube] x: \033]0;title\007Requested format is not available. Use --list-formats' >&2\n"
        "exit 1\n"
    )
    run = Run(["https://www.youtube.com/watch?v=x"], seconds=10, from_start=True, env=env)
    said = re.sub(r"\s+", " ", run.text())
    assert run.exit == 1, f"exit code {run.exit}"
    assert "Requested format is not available." in said, f"said {said[-300:]!r}"
    assert "from 2023.03.04, probably too old for YouTube. Update it: yt-dlp -U" in said, f"said {said[-300:]!r}"
    assert "Retrying" not in said, f"said {said[-300:]!r}"
    assert b"\x1b]0;title" not in b"".join(data for _, data in run.chunks), "the error commands the terminal"


# ---------------------------------------------------------------------- running


def make_clips():
    def ffmpeg(*arguments):
        program = os.environ.get("TPLAY_TEST_FFMPEG", "ffmpeg")
        subprocess.run([program, "-v", "error", "-y", *map(str, arguments)], check=True)

    for number, text in enumerate(("First track", "Second track")):
        (FOLDER / f"{number}.srt").write_text(f"1\n00:00:00,000 --> 00:00:30,000\n{text}\n")
    NOT_A_VIDEO.write_text("This is not a video.\n")
    picture = ["-f", "lavfi", "-i", "testsrc2=s=640x360:r=30"]
    sound = ["-f", "lavfi", "-i", "sine=f=440:r=48000"]
    h264 = ["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"]
    tracks = ["-i", FOLDER / "0.srt", "-i", FOLDER / "1.srt"]
    maps = ["-map", "0", "-map", "1", "-map", "2", "-map", "3"]
    ffmpeg(*picture, *sound, *tracks, *maps, "-t", 30, *h264, "-c:a", "aac", "-c:s", "srt", CLIP)
    ffmpeg("-i", CLIP, "-map", "0:v", "-map", "0:a", "-c", "copy", CLIP_WITHOUT_SUBTITLES)
    ffmpeg(*picture, "-t", 3, *h264, SHORT)
    ffmpeg(*picture, "-frames:v", 1, PICTURE)
    ffmpeg(*picture, "-t", 1, "-vf", "fps=10,scale=160:-1", GIF)
    ffmpeg("-f", "lavfi", "-i", "aevalsrc=0.5*sin(2*PI*t*(200+300*t)):s=44100:d=6", "-c:a", "flac", MUSIC)
    cover = ["-map", "0", "-map", "1", "-c", "copy", "-disposition:v", "attached_pic"]
    ffmpeg("-i", MUSIC, "-i", PICTURE, *cover, COVER)
    # Every pixel changes a little all the time, and stops changing before the end.
    fade = "nullsrc=s=320x180:r=30,format=rgb24,geq=r='X/2+20*sin(min(T,4)*2)':g='Y+10':b='90+10*sin(min(T,4)*3)'"
    ffmpeg("-f", "lavfi", "-i", fade, "-t", 8, "-c:v", "libx264rgb", "-qp", 0, "-preset", "ultrafast", FADE)


def attempt(name):
    """How a check went. It has failed if it fails twice: a busy machine can spoil
    one attempt."""
    problem = ""
    for _ in range(2):
        try:
            CHECKS[name]()
            return "ok", problem and f"on the second attempt; the first: {problem}"
        except Skipped as reason:
            return "skip", str(reason)
        except AssertionError as error:
            problem = str(error)
        except Exception as error:  # the terminal can fail as well
            problem = repr(error)
    return "FAIL", problem


def feed(file, command):
    """Runs a command with a file piped into it, as a shell does."""
    with subprocess.Popen(command, stdin=subprocess.PIPE) as process:
        try:
            with open(file, "rb") as source:
                shutil.copyfileobj(source, process.stdin)
            process.stdin.close()
        except OSError:
            pass  # it has quit before the end
    if process.returncode < 0:  # it was ended by a signal: end in the same way, so that it shows
        os.kill(os.getpid(), -process.returncode)
    return process.returncode


if __name__ == "__main__":
    if sys.argv[1:2] == ["--feed"]:
        sys.exit(feed(sys.argv[2], sys.argv[3:]))
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    TPLAY = pathlib.Path(sys.argv[1]).resolve()
    names = sys.argv[2:] or list(CHECKS)
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as folder:
        FOLDER = pathlib.Path(folder)
        CLIP, SHORT = FOLDER / "clip.mkv", FOLDER / "short.mp4"
        CLIP_WITHOUT_SUBTITLES = FOLDER / "clip.mp4"
        PICTURE, GIF, NOT_A_VIDEO = FOLDER / "picture.png", FOLDER / "moving.gif", FOLDER / "text.mp4"
        MUSIC, COVER, FADE = FOLDER / "music.flac", FOLDER / "cover.flac", FOLDER / "fade.mkv"
        make_clips()
        failed = 0
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            for name, (result, why) in zip(names, pool.map(attempt, names)):
                print(f"{result:4} {name.replace('_', ' ')}{why and f': {why}'}", flush=True)
                failed += result == "FAIL"
    sys.exit(f"{failed} of {len(names)} checks failed" if failed else 0)
