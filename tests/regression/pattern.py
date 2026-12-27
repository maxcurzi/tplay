"""The test pattern: a picture and a sound that say what time it is.

The picture carries its own time as blocks of black and white, so what is on the
screen can be read back, whatever the size and the codec. The sound is a tone that
rises steadily (left) and a steady one (right): the pitch of the first says what
time it is, and the second shows whether the speed control changes the pitch.
"""

import subprocess

import numpy as np

UNITS = 50  # the picture's clock ticks 50 times a second
COLUMNS, ROWS = 16, 12  # the picture is laid out in this grid
BARS = [(200, 200, 200), (200, 200, 40), (40, 200, 200), (40, 200, 40),
        (200, 40, 200), (200, 40, 40), (40, 40, 200), (40, 40, 40)]  # fmt: skip
RATE = 48000
LOW, SPAN = 400.0, 2000.0  # the rising tone, in Hz: from LOW to LOW + SPAN
STEADY = 3000.0


def code(ticks):
    """16 bits: the time, and a check."""
    ticks &= 0xFFF
    check = (ticks ^ ticks >> 4 ^ ticks >> 8 ^ 0b1010) & 0xF
    return ticks << 4 | check


def frame(seconds, width, height, noise=None):
    """The picture at a time, as RGB."""
    y, x = np.arange(height) * ROWS / height, np.arange(width) * COLUMNS / width
    row, column = y.astype(int), x.astype(int)
    out = np.empty((height, width, 3), np.uint8)
    bits = np.array([code(round(seconds * UNITS)) >> 15 - i & 1 for i in range(16)], np.uint8)
    for r in (0, 2):
        out[(row == r) | (row == r + 1)] = (bits[r // 2 * 8 + column // 2] * 200 + 28)[:, None]
    out[(row >= 4) & (row < 7)] = np.array(BARS, np.uint8)[column // 2]
    out[row == 7] = (column * 17).astype(np.uint8)[:, None]
    # What moves: a gradient that scrolls, detail, and a ball that bounces.
    lines = np.flatnonzero((row >= 8) & (row < 11))
    if len(lines):
        across = np.arange(width)[None, :] / width
        down = np.arange(len(lines))[:, None] / len(lines)
        shift = seconds * 0.25
        area = np.stack(
            np.broadcast_arrays(
                128 + 90 * np.sin(6.3 * (across * 2 + shift)),
                128 + 90 * np.sin(6.3 * (across - shift + down / 2)),
                128 + 60 * np.cos(6.3 * (down + shift)),
            ),
            -1,
        ).astype(np.uint8)
        if noise is not None:
            detail = np.roll(noise[: len(lines), :width], int(seconds * 40), axis=1)
            area = np.where(detail[..., None], area // 2 + 60, area)
        ball_x = abs((seconds * 0.4) % 2 - 1)
        near = ((across - 0.05 - 0.9 * ball_x) * width) ** 2 + ((down - 0.5) * len(lines)) ** 2
        area[np.broadcast_to(near < (len(lines) * 0.3) ** 2, area.shape[:2])] = (230, 90, 30)
        out[lines] = area
    out[row == 11] = (90, 120, 150)
    return out


def write_video(ffmpeg, path, width, height, fps, seconds):
    """A lossless master."""
    noise = np.random.default_rng(1).random((height, width)) < 0.1
    command = [ffmpeg, "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{width}x{height}",
               "-r", str(fps), "-i", "-", "-c:v", "ffv1", "-pix_fmt", "bgr0", str(path)]  # fmt: skip
    with subprocess.Popen(command, stdin=subprocess.PIPE) as process:
        for i in range(round(fps * seconds)):
            process.stdin.write(frame(i / fps, width, height, noise).tobytes())
    if process.returncode:
        raise RuntimeError(f"making {path} failed")


def write_sound(path, seconds, steady=STEADY):
    """Stereo, 16 bits: the rising tone left, the steady one right."""
    import wave

    t = np.arange(round(RATE * seconds)) / RATE
    rising = np.sin(2 * np.pi * (LOW * t + SPAN / seconds * t * t / 2))
    both = np.stack([rising, np.sin(2 * np.pi * steady * t)], 1) * 0.25
    with wave.open(str(path), "wb") as out:
        out.setparams((2, 2, RATE, 0, "NONE", ""))
        out.writeframes((both * 32767).astype("<i2").tobytes())


def read_picture(rgb):
    """What a picture (height x width x 3) says: its time in seconds (None if it can't
    be read), and the colors of its bars and grays."""
    height, width = rgb.shape[:2]

    def patch(column, row, columns, rows):
        # The middle of an area, away from its edges.
        y0, y1 = (row + rows * 0.3) * height / ROWS, (row + rows * 0.7) * height / ROWS
        x0, x1 = (column + columns * 0.3) * width / COLUMNS, (column + columns * 0.7) * width / COLUMNS
        area = rgb[int(y0) : max(int(y1), int(y0) + 1), int(x0) : max(int(x1), int(x0) + 1)]
        return area.reshape(-1, 3).mean(0)

    value = 0
    for i in range(16):
        value = value << 1 | int(patch(i % 8 * 2, i // 8 * 2, 2, 2).mean() > 128)
    ticks = value >> 4
    seconds = ticks / UNITS if code(ticks) == value else None
    colors = [patch(i * 2, 4, 2, 3) for i in range(8)] + [patch(i, 7, 1, 1) for i in range(16)]
    return seconds, np.array(colors).round().astype(int)


def read_sound(samples, seconds, rate=RATE, window=4800, step=2400):
    """What stereo samples (n x 2, floats) say, 20 times a second: a list of
    (time in the recording, time in the media or None, steady pitch or None,
    level left, level right, how much louder the rising tone is on the left than on
    the right), levels in dB."""
    out = []
    shape = np.hanning(window)
    size = window * 4
    hz = rate / size
    # (The masters rise from LOW to LOW + SPAN over their whole length.)
    low, high = int((LOW - 60) / hz), int((LOW + SPAN + 60) / hz)
    steady_low, steady_high = int(2550 / hz), int(6200 / hz)

    def peak(spectrum, first, last):
        at = first + int(spectrum[first:last].argmax())
        a, b, c = np.log(spectrum[at - 1 : at + 2] + 1e-9)
        bend = a - 2 * b + c
        return (at + (0.5 * (a - c) / bend if bend else 0)) * hz, spectrum[at]

    for start in range(0, len(samples) - window + 1, step):
        part = samples[start : start + window]
        level = 20 * np.log10(np.sqrt((part**2).mean(0)) + 1e-6)
        position = steady = apart = None
        if level.max() > -60:
            left, right = np.abs(np.fft.rfft(part * shape[:, None], size, axis=0)).T
            pitch, strength = peak(left, low, high)
            if strength > 0.1 * max(left.max(), right.max()):
                position = (pitch - LOW) * seconds / SPAN
                apart = float(20 * np.log10(strength / (right[round(pitch / hz)] + 1e-3)))
            pitch, strength = peak(right, steady_low, steady_high)
            if strength > 0.1 * max(left.max(), right.max()):
                steady = pitch
        out.append(((start + window / 2) / rate, position, steady, float(level[0]), float(level[1]), apart))
    return out
