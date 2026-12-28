"""Plays something with tplay as a viewer would, and writes down what is seen and heard.

tplay runs in a pseudo terminal that shows real pixels (or characters), and its sound
goes to a PulseAudio device of its own that is recorded. No sound card is needed.
"""

import base64
import contextlib
import os
import pathlib
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

import numpy as np

import pattern

sys.path.insert(0, str(pathlib.Path(__file__).parent.parent))
import playback  # noqa: E402  (the terminal emulator)

COLUMNS, ROWS = 80, 20
CELL = 4, 9  # pixels; so the terminal has 320 x 180
SHOWS_PIXELS = b"\x1b_Gi=1;OK\x1b\\\x1b_Gi=2;OK\x1b\\\x1b[?62;c"
PICTURE = re.compile(rb"\x1b_G([^;\x1b]*);([^\x1b]*)\x1b\\")
GRAPHICS = re.compile(rb"\x1b_G[^\x1b]*\x1b\\")
FRAME_END = b"\x1b[?2026l"


class SoundServer:
    """A PulseAudio of our own, with nothing but the devices that we add."""

    def __init__(self):
        self.folder = pathlib.Path(tempfile.mkdtemp(prefix="tplay-sound-"))
        self.address = f"unix:{self.folder}/socket"
        self.env = {**os.environ, "PULSE_SERVER": self.address, "HOME": str(self.folder),
                    "XDG_RUNTIME_DIR": str(self.folder), "PULSE_STATE_PATH": str(self.folder),
                    "PIPEWIRE_DEBUG": "0"}  # fmt: skip  (mpv tries PipeWire first, which writes its errors on the screen)
        self.process = subprocess.Popen(
            ["pulseaudio", "-n", "--daemonize=no", "--exit-idle-time=-1", "--use-pid-file=no", "--disable-shm=yes",
             "-L", f"module-native-protocol-unix socket={self.folder}/socket auth-anonymous=1"],
            env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)  # fmt: skip
        for _ in range(100):
            if subprocess.run(["pactl", "info"], env=self.env, capture_output=True).returncode == 0:
                break
            time.sleep(0.1)
        else:
            self.close()
            raise RuntimeError("PulseAudio doesn't start")
        # Programs that use ALSA play through it, too.
        self.alsa = self.folder / "alsa.conf"
        self.alsa.write_text("pcm.!default { type pulse }\nctl.!default { type pulse }\n"
                             "pcm.pulse { type pulse }\nctl.pulse { type pulse }\n")  # fmt: skip

    def close(self):
        self.process.terminate()
        self.process.wait()
        shutil.rmtree(self.folder, ignore_errors=True)


class Recording:
    """A sound device, and what is played on it."""

    count = 0
    lock = threading.Lock()

    def __init__(self, server):
        with Recording.lock:
            Recording.count += 1
            self.name = f"tplay{os.getpid()}n{Recording.count}"
        self.server = server
        load = ["pactl", "load-module", "module-null-sink", f"sink_name={self.name}", f"rate={pattern.RATE}",
                "format=s16le", "channels=2", "channel_map=front-left,front-right"]  # fmt: skip
        for attempt in range(5):  # (With many at once, PulseAudio sometimes refuses one.)
            loaded = subprocess.run(load, env=server.env, capture_output=True, text=True)
            if loaded.returncode == 0:
                break
            time.sleep(0.2 * (attempt + 1))
        else:
            raise RuntimeError(f"no sound device: {loaded.stderr.strip()}")
        self.module = loaded.stdout.strip()
        self.process = subprocess.Popen(
            ["parec", "-d", f"{self.name}.monitor", "--format=s16le", f"--rate={pattern.RATE}", "--channels=2",
             "--latency-msec=20", "--raw"],
            env=server.env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)  # fmt: skip
        self.data, self.start = bytearray(), None
        self.thread = threading.Thread(target=self.read, daemon=True)
        self.thread.start()

    def read(self):
        fd = self.process.stdout.fileno()
        while data := os.read(fd, 65536):
            self.data += data
            # The recording can only be late: the earliest start that fits is right.
            start = time.monotonic() - len(self.data) / 4 / pattern.RATE
            self.start = min(self.start or start, start)

    def finish(self):
        """The time it started at, and the samples."""
        stopped = self.process.poll() is not None
        self.process.terminate()
        self.process.wait()
        self.thread.join(2)
        subprocess.run(["pactl", "unload-module", self.module], env=self.server.env, capture_output=True)
        if stopped or not self.data:  # (Silence is recorded, too.)
            raise RuntimeError("the sound could not be recorded")
        samples = np.frombuffer(bytes(self.data[: len(self.data) // 4 * 4]), "<i2").reshape(-1, 2) / 32768
        return self.start or 0.0, samples


def take_picture(keys, payload):
    """Reads a picture that tplay has handed over in shared memory, as a terminal does."""
    keys = dict(pair.split(b"=", 1) for pair in keys.split(b",") if b"=" in pair)
    if keys.get(b"a") != b"T" or keys.get(b"t") != b"s":
        return None
    path = "/dev/shm" + base64.b64decode(payload).decode()
    try:
        data = np.fromfile(path, np.uint8)
        os.unlink(path)
    except OSError:
        return None
    width, height = int(keys[b"s"]), int(keys[b"v"])
    if len(data) < width * height * 3:
        return None
    return data[: width * height * 3].reshape(height, width, 3)


def without_bars(rgb):
    """A picture without the black bars around it. (Nothing in the pattern is quite black over its whole width.)"""
    lit = rgb.any(2)
    rows, columns = np.flatnonzero(lit.any(1)), np.flatnonzero(lit.any(0))
    return rgb[rows[0] : rows[-1] + 1, columns[0] : columns[-1] + 1] if len(rows) else rgb


def kill(pid, feeds):
    """Ends a program that goes on. Returns what it used of the processor. If it `feeds`
    tplay, tplay goes first: then it ends by itself, and what tplay used counts as its own."""
    with contextlib.suppress(OSError):
        for child in pathlib.Path(f"/proc/{pid}/task/{pid}/children").read_text().split() if feeds else ():
            os.kill(int(child), signal.SIGKILL)
        for _ in range(100 if feeds else 0):
            if (ended := os.wait4(pid, os.WNOHANG))[0]:
                return ended[2]
            time.sleep(0.01)
    with contextlib.suppress(ProcessLookupError):
        os.killpg(pid, signal.SIGKILL)
    return os.wait4(pid, 0)[2]


def stage(pressed, at):
    """How many keys have had their effect at a time (None: one is just having it)."""
    return None if any(0 <= at - key <= 0.4 for key in pressed) else sum(key < at for key in pressed)


EMPTY = (" ", None, None)


def cells_as_picture(screen):
    """The colors of the characters on a screen, two rows of pixels per character, and
    the characters, row by row. First without the empty space around them, then with it:
    in some modes, what is dark in the picture is empty, too."""
    black = (0, 0, 0)
    used = [(x, y) for y, row in enumerate(screen.cells) for x, cell in enumerate(row) if cell != EMPTY]
    left, right = (min(x for x, _ in used), max(x for x, _ in used) + 1) if used else (0, screen.width)
    top, bottom = (min(y for _, y in used), max(y for _, y in used) + 1) if used else (0, screen.height)
    out = np.empty((screen.height * 2, screen.width, 3), np.uint8)
    for y, row in enumerate(screen.cells):
        for x, (character, fg, bg) in enumerate(row):
            fg, bg = fg or black, bg or black
            if character == "▀":
                out[y * 2, x], out[y * 2 + 1, x] = fg, bg
            elif character == "▄":
                out[y * 2, x], out[y * 2 + 1, x] = bg, fg
            else:
                out[y * 2 : y * 2 + 2, x] = bg if character == " " else fg
    return [(out[y0 * 2 : y1 * 2, x0:x1], ["".join(character for character, *_ in row[x0:x1]) for row in screen.cells[y0:y1]])
            for x0, x1, y0, y1 in ((left, right, top, bottom), (0, screen.width, 0, screen.height))]  # fmt: skip


def closeness(rgb, seconds):
    """How close a picture is to the original, in dB (PSNR)."""
    height, width = rgb.shape[:2]
    noise = np.random.default_rng(1).random((height, width)) < 0.1
    error = ((rgb.astype(float) - pattern.frame(seconds, width, height, noise)) ** 2).mean()
    return round(float(10 * np.log10(255**2 / max(error, 0.01))), 1)


def watch(tplay, arguments, server, *, keys=(), seconds=9.0, length=6.0, pixels=True, piped=None, patience=25,
          env=None, size=(COLUMNS, ROWS), pattern_shown=True, cell=CELL, delay=0.0, keep=None):  # fmt: skip
    """Plays for `seconds` from the first picture on, or to the end. `keys` are (time,
    bytes to type or (columns, rows) to resize to). `length` is the length of the media
    (to tell the time from the pitch). `delay` is how many seconds the sound device takes
    to play what it gets, as Bluetooth headphones do. `keep` (a dictionary)
    gets the pictures, or the cells of the screen, and the sound. Returns what was seen and heard, ready for JSON.
    """
    sound = Recording(server)
    time.sleep(2.2)  # a new device plays only what comes after its first two seconds
    command = [str(tplay), *(str(a) for a in arguments)]
    if pixels:
        command[1:1] = ["--mode", "10"]
    if piped:
        command = [sys.executable, playback.__file__, "--feed", str(piped), *command]
    own = server.folder / sound.name  # for its files: if it is ended by force, it leaves them
    own.mkdir()
    environment = {**server.env, "TERM": "xterm-256color", "PULSE_SINK": sound.name, "NO_COLOR": "",
                   "ALSA_CONFIG_PATH": str(server.alsa), "RUST_BACKTRACE": "0", "TMPDIR": str(own), **(env or {})}  # fmt: skip
    if delay:
        environment["PULSE_LATENCY_MSEC"] = str(round(delay * 1000))
    import fcntl
    import pty
    import struct
    import termios

    sizes = []  # (when, columns, rows)

    def set_size(columns, rows):
        sizes.append((time.monotonic(), columns, rows))
        pixels_wide, pixels_high = columns * cell[0], rows * cell[1]
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, pixels_wide, pixels_high))

    pid, fd = pty.fork()
    if pid == 0:
        time.sleep(0.3)  # until the size is set
        os.execve(command[0], command, environment)
    set_size(*size)
    output, ended = [], []

    def read():
        while True:
            try:
                data = os.read(fd, 1 << 20)
            except OSError:
                data = b""
            if not data:
                break
            output.append((time.monotonic(), data))
        ended.append(time.monotonic())

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    launched = time.monotonic() + 0.3
    zero, asked, taken, rest, question = None, False, 0, b"", b""
    text, pictures, shown_seconds = [], [], set()
    keys = sorted(keys, key=lambda key: key[0])
    pressed = [at for at, _ in keys]
    state = {"exit": None}
    turn = {"number": 0, "near the end": False}  # (how often it began again)

    def saw(at, *ways):
        """Notes what a picture says. `ways` are ways to look at it, and the first that can be read counts."""
        rgb, characters = next((way for way in ways if pattern_shown and pattern.read_picture(way[0])[0] is not None), ways[0])
        told, colors = pattern.read_picture(rgb) if pattern_shown else (None, None)
        if pattern_shown and told is None and characters:
            told, colors = pattern.read_picture(rgb := without_bars(rgb))
        if not pattern_shown:
            lit.append([round(at, 2), round(float((rgb.max(2) > 60).mean() * 100), 1)])
        entry = [at, None if told is None else round(told, 2)]
        # Once a second, after each key, and each time that it begins again, how good it is.
        if told is not None:
            # (Not each time that it goes back: the time of a damaged picture can be read wrong.)
            if turn["near the end"] and told < 0.5:
                turn["number"] += 1
            turn["near the end"] = told > length - 1 or (turn["near the end"] and told >= 0.5)
        key = int(told + 0.02) if told is not None else -1 - int(at), stage(pressed, at), turn["number"]
        if key not in shown_seconds:
            shown_seconds.add(key)
            if pattern_shown:
                quality = None if told is None else closeness(rgb, told)
                looks.append([round(at, 2), entry[1], quality, colors.tolist(), rgb.shape[1], rgb.shape[0], *characters])
            else:
                small = rgb[:: max(rgb.shape[0] // 12, 1), :: max(rgb.shape[1] // 16, 1)]
                looks.append([round(at, 2), None, None, small.reshape(-1, 3)[:200].tolist(), *rgb.shape[1::-1]])
        pictures.append(entry)
        if keep is not None:
            keep.setdefault("pictures", []).append([list(row) for row in screen.cells] if characters else rgb.copy())

    looks, lit = [], []
    screen = playback.Screen(*size)
    cells_from = [0]
    while True:
        now = time.monotonic()
        while taken < len(output):
            at, data = output[taken]
            taken += 1
            if not asked and b"\x1b[c" in question + data:
                os.write(fd, SHOWS_PIXELS if pixels else b"\x1b[?62;c")
                asked = True
            question = (question + data)[-2:]
            data, rest = rest + data, b""
            # Keep a picture's sequence that isn't complete for the next time.
            start = data.rfind(b"\x1b_")
            if start < 0 or b"\x1b\\" in data[start:]:
                # Nor the end of a frame. (Both begin with the same character.)
                cut = next((n for n in range(len(FRAME_END) - 1, 0, -1) if data.endswith(FRAME_END[:n])), 0)
                start = len(data) - cut if cut else -1
            if start >= 0:
                data, rest = data[:start], data[start:]
            for keys_, payload in PICTURE.findall(data):
                rgb = take_picture(keys_, payload)
                if rgb is not None:
                    zero = zero or at
                    saw(at - zero, (rgb, ()))
            if not pixels and zero is None and FRAME_END in data:
                zero = at
            text.append((at, GRAPHICS.sub(b"", data)))
        if zero is None and now - launched > patience:
            break
        if zero is not None and now - zero > seconds:
            break
        while zero is not None and keys and now - zero >= keys[0][0]:
            key = keys.pop(0)[1]
            set_size(*key) if isinstance(key, tuple) else os.write(fd, key)
        if ended and taken == len(output):
            break
        time.sleep(0.004)
    if ended:
        _, status, usage = os.wait4(pid, 0)
        state["exit"] = os.waitstatus_to_exitcode(status)
    else:
        usage = kill(pid, feeds=bool(piped))
    reader.join(5)  # (Until it has read the rest, and said when it ended.)
    os.close(fd)
    shutil.rmtree(own, ignore_errors=True)
    began, samples = sound.finish()
    zero_ = zero or launched
    if keep is not None:
        keep["sound"] = began - zero_, samples

    # What the characters on the screen say, after each frame.
    subtitles, last = [], None
    still = [at + 0.95 for at in pressed]  # when a key has had its effect, though no frame may follow (while paused)

    def saw_still(until):
        while still and still[0] <= until:
            then = still.pop(0)
            if not pixels and pictures and pictures[-1][0] < then - 0.5:
                saw(then, *cells_as_picture(screen))

    for at, data in text:
        saw_still(at - zero_)
        while len(sizes) > 1 and at >= sizes[1][0]:
            sizes.pop(0)
            screen = playback.Screen(*sizes[0][1:])
        parts = data.split(FRAME_END) if not pixels else [data]
        for i, part in enumerate(parts):
            screen.feed(part + (FRAME_END if i + 1 < len(parts) else b""))
            if not pixels and i + 1 < len(parts) and at - zero_ - cells_from[0] >= 0.09:
                cells_from[0] = at - zero_
                saw(at - zero_, *cells_as_picture(screen))
        line = screen.row(size[1] - 1) if pixels else ""
        if line != last and (line or subtitles):
            subtitles.append([round(at - zero_, 2), line])
            last = line
    saw_still((ended[0] - zero_ if ended else seconds) - 0.05)
    everything = b"".join(data for _, data in text)
    everything = GRAPHICS.sub(b"", everything)  # (what came in two parts)
    plain = re.sub(rb"\x1b\[[?0-9;]*[A-Za-z]|\x1b\][^\x07]*\x07", b"", everything).decode("utf-8", "replace")
    message = re.search(r"(No sound:|Error|thread '.*panicked).*", plain, re.S)
    heard = [[round(at + began - zero_, 2), None if where is None else round(where, 3),
              None if steady is None else round(steady), round(left, 1), round(right, 1), None if apart is None else round(apart)]
             for at, where, steady, left, right, apart in pattern.read_sound(samples, length)]  # fmt: skip
    return {
        "exit": state["exit"],
        "ended": round(ended[0] - zero_, 2) if ended else None,
        "opened": round(zero - launched, 2) if zero else None,
        "message": " ".join(message[0].split())[:300] if message else "",
        "pictures": [[round(at, 3), told] for at, told in pictures],
        "looks": looks,
        "lit": lit,
        "sound": heard,
        "subtitles": subtitles,
        "cpu": round(usage.ru_utime + usage.ru_stime, 2),
    }
