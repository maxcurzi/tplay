#!/usr/bin/env python3
"""Makes a page that plays two versions of tplay side by side: what they really showed
and played in the cases of examples.json, and a map of all cases.

    python3 tests/regression/show.py OLD_TPLAY NEW_TPLAY OLD.json NEW.json REPORT.html
        [--with-ffmpeg NEW.json] [--old-name "0.14"] [--new-name "PR 87"] [--note "..."]

OLD.json and NEW.json are results of `run.py play` (baseline.json.xz will do as the old
one). The page is one file that needs nothing else. Text modes need python3-pil.
"""

import argparse
import base64
import json
import pathlib
import subprocess
import tempfile

import cases
import compare
import corpus
import numpy as np
import pattern
import run
import sources
import watch

HERE = pathlib.Path(__file__).parent
FPS = 25
WIDTH, HEIGHT = 320, 180
RESULTS = ("same", "worse", "missing", "better", "both", "unchecked")
AREAS = {
    "H.264": ["h264"], "H.265": ["h265"], "VP8, VP9 and AV1": ["vp8", "vp9", "av1"],
    "Older video formats": ["mpeg1", "mpeg2", "mpeg4", "msmpeg4", "wmv", "h263", "mjpeg", "theora", "prores", "dnxhd",
                            "lossless", "old", "other"],
    "Kinds of files": ["container"], "Sizes, frame rates, colors, times": ["size", "rate", "color", "time"],
    "Sound in videos": ["sound", "sound-tracks", "sound-delay"], "Music files": ["music"],
    "Subtitles": ["subtitles", "subtitles-and-jumps", "subtitles-jump-into-a-line"], "Images": ["image"],
    "Damaged files, odd names": ["broken", "name"], "Jumps": ["jumps", "held-key"],
    "Speed, volume, pauses": ["speed-and-volume", "pauses-and-end", "speed", "volume"],
    "Loops, the end, quitting": ["loop", "loop-after-a-jump", "stays-at-the-end", "quit"],
    "Text modes and options": ["mode", "option", "key", "terminal"], "Live streams and YouTube": ["live", "youtube"],
}  # fmt: skip


def area(name):
    first = name.split("/")[0]
    return next((title for title, names in AREAS.items() if first in names), "Links and pipes")


def result(old, new, problems, case, ffmpeg=False):
    """One of RESULTS, and what to say about it."""
    entries = compare.judged(compare.accepted(ffmpeg), case.name, problems, new)
    entries.sort(key=lambda entry: entry[2] != "new")
    sections = {section for _, _, section, _ in entries}
    said = [f"{what[0].upper()}{what[1:]}: {details}"[:300] for what, details, _, _ in entries]
    said += sorted({why[0].upper() + why[1:] for *_, why in entries if why})
    if "ffmpeg" in sections:
        return "missing", said
    if "new" in sections:
        return "worse", said
    if compare.failed(old) and compare.failed(new):
        return "both", [new["message"][:200]]
    if compare.failed(old):
        return "better", ["Didn't play before"]
    better = [f"{what[0].upper()}{what[1:]} before: {details}"[:300] for what, details in compare.gains(case, old, new, problems)]
    return ("better" if entries or better else "same"), said + better


def draw(cells):
    """A screen full of characters, as a picture."""
    from PIL import Image, ImageDraw, ImageFont

    font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf", 13)
    image = Image.new("RGB", (max(map(len, cells)) * 8, len(cells) * 18))
    pen = ImageDraw.Draw(image)
    for y, row in enumerate(cells):
        for x, (character, fg, bg) in enumerate(row):
            if bg:
                pen.rectangle((x * 8, y * 18, x * 8 + 7, y * 18 + 17), fill=tuple(bg))
            if character.strip():
                pen.text((x * 8, y * 18 + 1), character, font=font, fill=tuple(fg or (220, 220, 220)))
    return np.asarray(image)


def is_text(seen):
    return any(isinstance(kept["pictures"][0], list) for _, kept in seen if kept.get("pictures"))


def both_sounds(seen, seconds, channel):
    """The sound of the old version left, and that of the new one right."""
    sound = np.zeros((round(seconds * pattern.RATE), 2), np.float32)
    for side, (_, kept) in enumerate(seen):
        starts, samples = kept["sound"]
        first = round(starts * pattern.RATE)
        samples = samples[max(-first, 0) :, channel][: len(sound) - max(first, 0)]
        sound[max(first, 0) :][: len(samples), side] = samples
    return sound


def both_pictures(seen, seconds, width, height):
    """What the old version shows left and the new one right, FPS times a second."""
    black = np.zeros((height, width, 3), np.uint8)
    shown, index = [black, black], [-1, -1]
    for number in range(int(seconds * FPS + 0.001)):
        for side, (told, kept) in enumerate(seen):
            times, i = told["pictures"], index[side]
            while i + 1 < len(times) and times[i + 1][0] <= number / FPS + 0.001:
                i += 1
            if i != index[side]:
                index[side], picture = i, kept["pictures"][i]
                shown[side] = fitted(draw(picture) if isinstance(picture, list) else picture, width, height)
            if told["exit"] is not None and number / FPS > told["ended"]:
                shown[side] = black
        yield np.concatenate(shown, 1).tobytes()


def film(seen, seconds, channel, out):
    """Both versions in one video: the old one left, the new one right, and so is their sound."""
    text = is_text(seen)
    width, height = (WIDTH * 2, HEIGHT * 2) if text else (WIDTH, HEIGHT)
    raw = out.with_suffix(".raw")
    both_sounds(seen, seconds, channel).tofile(raw)
    encoder = subprocess.Popen(
        ["ffmpeg", "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{width * 2}x{height}", "-r", str(FPS),
         "-i", "-", "-f", "f32le", "-ar", str(pattern.RATE), "-ac", "2", "-i", raw, "-c:v", "libx264", "-preset", "slow",
         "-crf", "36" if text else "30", "-g", "12", "-bf", "0", "-pix_fmt", "yuv420p", "-c:a", "libmp3lame", "-b:a", "64k", "-movflags",
         "+faststart", "-shortest", out], stdin=subprocess.PIPE)  # fmt: skip
    for picture in both_pictures(seen, seconds, width, height):
        encoder.stdin.write(picture)
    encoder.stdin.close()
    if encoder.wait():
        raise RuntimeError(f"FFmpeg could not make {out}")


def fitted(picture, width, height):
    """The picture as large as it fits, with black around it."""
    scale = min(width / picture.shape[1], height / picture.shape[0])
    w, h = (max(round(side * scale), 1) for side in (picture.shape[1], picture.shape[0]))
    x, y = (width - w) // 2, (height - h) // 2
    out = np.zeros((height, width, 3), np.uint8)
    out[y : y + h, x : x + w] = picture[np.arange(h) * picture.shape[0] // h][:, np.arange(w) * picture.shape[1] // w]
    return out


def told(seen):
    """What the page needs of a run."""
    pictures = seen["pictures"]
    return {"exit": seen["exit"], "ended": seen["ended"], "message": seen["message"],
            "pictures": [[round(at, 2), where] for at, where in pictures[:: 3 if len(pictures) > 160 else 1]],
            "sound": [entry for entry in seen["sound"] if entry[0] > -0.2][::2],
            "subtitles": seen["subtitles"]}  # fmt: skip


def record(example, players, server, folder, baseline):
    case = next(case for case in cases.all_cases() if case.name == example["case"])
    clip = case.clip
    paths, problems = corpus.make(run.FOLDER.absolute(), [clip.name])
    if problems:
        raise RuntimeError(f"{clip.name}: {problems}")
    seen = []
    for player in players:
        kept = {}
        with sources.offer(case.source, paths[clip.name]) as (what, piped, env):
            one = watch.watch(pathlib.Path(player).resolve(), [*case.arguments, *what], server, keys=case.keys,
                              seconds=case.seconds, length=clip.length, piped=piped, env=env, keep=kept, **case.watching)  # fmt: skip
        one["message"] = one["message"].replace(f"{run.FOLDER.absolute()}/", "")
        seen.append((one, kept))
    (old, _), (new, _) = seen
    seconds = max(one["ended"] or max([entry[0] for entry in one["pictures"] + one["sound"]], default=0) for one in (old, new))
    video = folder / "both.mp4"
    film(seen, seconds, example.get("channel", 0), video)
    # (Next to what the old version does here, what is accepted instead counts.)
    runs = {name: one for name, one in baseline.items() if name == compare.accepted_run(case.name)} | {case.name: old}
    how, said = result(old, new, compare.closest(case, runs, {case.name: new}, compare.accepted())[1], case)
    print(f"{case.name}: {how}, {video.stat().st_size // 1024} KB", flush=True)
    return {
        "title": example["title"], "start": example["start"], "how": how, "said": said,
        "why": example.get(how) or example["good" if how in ("same", "better") else "bad"], "seconds": round(seconds, 2),
        "command": " ".join(["tplay", *map(str, case.arguments), clip.name.split("/")[-1]]),
        "keys": [[at, key.decode("latin1")] for at, key in case.keys], "old": told(old), "new": told(new),
        "video": base64.b64encode(video.read_bytes()).decode(),
    }  # fmt: skip


def everything(old, new, ffmpeg):
    out = []
    for case in cases.all_cases():
        if compare.usable(old, new, case):
            x, problems = compare.closest(case, old, new, compare.accepted(ffmpeg))
            how, said = result(x, new[case.name], problems, case, ffmpeg)
            said = [line.replace(f"{run.FOLDER.absolute()}/", "") for line in said]
        else:
            how, said = "unchecked", [compare.unplayed(new, case) or compare.unplayed(old, case) or "Not played"]
        out.append([case.name, area(case.name), how, said])
    return out


def main():
    parser = argparse.ArgumentParser()
    for name in ("old_tplay", "new_tplay", "old", "new", "report"):
        parser.add_argument(name)
    parser.add_argument("--with-ffmpeg")
    parser.add_argument("--old-name", default="old")
    parser.add_argument("--new-name", default="new")
    parser.add_argument("--note", default="")
    asked = parser.parse_args()
    old = compare.load(asked.old)
    builds = {"Standard build": everything(old, compare.load(asked.new), False)}
    if asked.with_ffmpeg:
        builds["Build with FFmpeg"] = everything(old, compare.load(asked.with_ffmpeg), True)
    server = watch.SoundServer()
    try:
        with tempfile.TemporaryDirectory() as folder:
            examples = [record(example, (asked.old_tplay, asked.new_tplay), server, pathlib.Path(folder), old)
                        for example in json.loads((HERE / "examples.json").read_text())]  # fmt: skip
    finally:
        server.close()
    data = {"old": asked.old_name, "new": asked.new_name, "note": asked.note, "examples": examples, "builds": builds}
    text = json.dumps(data, ensure_ascii=False, separators=(",", ":"), default=float).replace("<", "\\u003c")
    page = (HERE / "show.html").read_text().replace("{{data}}", text)
    pathlib.Path(asked.report).write_text(page)
    print(f"{asked.report}: {len(page) / 1e6:.1f} MB")


if __name__ == "__main__":
    main()
