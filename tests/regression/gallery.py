#!/usr/bin/env python3
"""Makes a page with a recording and measurements of every case, for two versions of tplay.

    python3 tests/regression/gallery.py record OLD_TPLAY NEW_TPLAY FOLDER [PART...]
    python3 tests/regression/gallery.py page FOLDER REPORT --title "..." [--old-name ...]
        [--new-name ...] [--note ...] [--notes NOTES.json]
    python3 tests/regression/gallery.py summary REPORT --title "..." [--old-name ...]
        [--new-name ...] [--note ...]

`record` plays every case with both versions, one right after the other, and keeps in
FOLDER what they showed and played. What differs is played again, up to two more times:
only what stays different counts (or a crash). It takes about 50 minutes, and goes on where it was if
FOLDER has recordings already; with PARTs (as for `run.py play`), it records those again.

`page` makes the folder REPORT: index.html, cases.json, and in media/ the recordings of
about 25 cases per file, which the page loads when one of them is opened. The page must
be served (`python3 -m http.server`), as browsers don't let it load files from a disk.
NOTES.json is a list of {"cases", "why", "how"}: what a person found out about cases, and
the result if it is another one than the measurements say (see pr-91.json). "mixed" is
for what is different, but neither better nor worse.

`summary` prints the results of such a REPORT as a short page of Markdown, for the
repository: the recordings are too big for it.
"""

import argparse
import concurrent.futures
import hashlib
import html
import json
import pathlib
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading

import cases
import compare
import corpus
import numpy as np
import pattern
import run
import show
import sources
import watch

HERE = pathlib.Path(__file__).parent
WORKERS = 6
PER_FILE = 25  # cases in one video
SUMMED = {"same": "The same", "worse": "Worse", "missing": "Missing", "mixed": "Neither better nor worse", "both": "Fails in both",
          "better": "Better", "unchecked": "Not checked"}  # fmt: skip
ENCODER = threading.Semaphore(1)
WHO = "old", "new"


def slug(name):
    """The name of a case for its files. (FFmpeg's lists don't take every character.)"""
    return re.sub(r"[^\w.-]", "+", name)


def play_both(case, clip, players, server):
    seen = []
    for player in players:
        kept = {}
        with sources.offer(case.source, clip) as (what, piped, env):
            one = watch.watch(player, [*case.arguments, *what], server, keys=case.keys, seconds=case.seconds,
                              length=case.clip.length, piped=piped, env=env, keep=kept,
                              pattern_shown=not case.clip.about.get("look") if case.clip.kind == "image"
                              else case.clip.kind != "music" or case.clip.about.get("cover", False), **case.watching)  # fmt: skip
        one["message"] = one["message"].replace(f"{run.FOLDER.absolute()}/", "")
        seen.append((one, kept))
    return seen


def save(case, seen, folder):
    """The recording: a video without sound, the sound, and what was measured."""
    last = [entry[0] for one, _ in seen for entry in one["pictures"]]
    ends = [one["ended"] if one["ended"] is not None else min(case.seconds, max(last, default=0) + 1) for one, _ in seen]
    frames = max(int(max(*ends, 1) * show.FPS), show.FPS)
    seconds = frames / show.FPS
    big = show.area(case.name) == "Text modes and options"
    width, height = (show.WIDTH * 2, show.HEIGHT * 2) if big else (show.WIDTH, show.HEIGHT)
    file = folder / slug(case.name)
    channel = 0 if any((kept["sound"][1][:, 0] ** 2).mean() > 1e-6 for _, kept in seen if len(kept["sound"][1])) else 1
    sound = show.both_sounds(seen, seconds, channel)
    (np.clip(sound, -1, 1) * 32767).astype(np.int16).tofile(file.with_name(file.name + ".pcm"))
    with ENCODER:
        encoder = subprocess.Popen(
            ["nice", "-n", "19", "ffmpeg", "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{width * 2}x{height}",
             "-r", str(show.FPS), "-i", "-", "-c:v", "libx264", "-preset", "medium", "-crf", "36" if big else "31", "-g", "25",
             "-bf", "0", "-pix_fmt", "yuv420p", "-threads", "1", file.with_name(file.name + ".mp4")], stdin=subprocess.PIPE)  # fmt: skip
        try:
            for picture in show.both_pictures(seen, seconds, width, height):
                encoder.stdin.write(picture)
            encoder.stdin.close()
        except BaseException:
            encoder.kill()
            encoder.wait()
            raise
        if encoder.wait():
            raise RuntimeError(f"FFmpeg could not record {case.name}")
    data = {"frames": frames, **{who: one for who, (one, _) in zip(WHO, seen)}}
    file.with_name(file.name + ".json").write_text(json.dumps(data, default=float))
    return data


def verdict(case, data, baseline):
    """How the new version did, compared with the old one's run right before it, or with the
    one of the baseline that is the closest, as some cases don't always go the same way.
    That is only asked if the old version here does what the baseline's did: it may be another
    one. (Both are taken to have FFmpeg.)"""
    entries = compare.accepted(ffmpeg=True)
    number = next(i for i in range(1, 99) if i == 1 or f"{case.name}~{i}" not in baseline)
    runs = {name: seen for name, seen in baseline.items() if name.split("~")[0] == case.name}
    runs[f"{case.name}~{number}" if case.name in runs else case.name] = data["old"]
    here = {name: seen for name, seen in baseline.items() if name == compare.accepted_run(case.name)} | {case.name: data["old"]}
    alike = case.name in baseline and not compare.closest(case, baseline, {case.name: data["old"]}, [])[1]
    found = [compare.closest(case, some, {case.name: data["new"]}, entries) for some in ([here, runs] if alike else [here])]
    x, problems = min(found, key=lambda pair: sum(compare.reason(entries, case.name, finding) is None for finding in pair[1]))
    how, said = show.result(x, data["new"], problems, case, ffmpeg=True)
    # (What is accepted doesn't explain what isn't.)
    why = "" if how == "worse" else next((why for finding in problems if (why := compare.reason(entries, case.name, finding))), "")
    return how, [line for line in said if line.lower() != why.lower()], why, x is not data["old"]


def same_players(players, folder):
    """Stops when the folder has recordings of other builds."""
    now = "".join(f"{hashlib.sha256(player.read_bytes()).hexdigest()}\n" for player in players)
    file = folder / "players.txt"
    if any(folder.glob("*.json")) and (not file.exists() or file.read_text() != now):
        sys.exit(f"{folder} has recordings of other builds. Take another folder.")
    with corpus.whole(file) as part:
        part.write_text(now)


def record(players, folder, parts):
    folder.mkdir(parents=True, exist_ok=True)
    same_players(players, folder)
    baseline = compare.load(run.BASELINE)
    chosen = run.selected(parts)
    paths, problems = corpus.make(run.FOLDER.absolute(), sorted({case.clip.name for case in chosen}))
    for name, why in problems.items():
        print(f"not made: {name}: {why}")
    chosen = [case for case in chosen if case.clip.name in paths]
    server = watch.SoundServer()

    def done(case):
        file = folder / f"{slug(case.name)}.json"
        return json.loads(file.read_text()) if file.exists() else None

    def is_worse(case):
        data = done(case)
        return data is not None and not compare.crashed(data["new"]) and verdict(case, data, baseline)[0] == "worse"

    def one(case, again=False):
        """Records a case. What is there already stays until the new recording is
        complete, and also after it if this was only to see `again` and it is still worse."""
        for attempt in range(3):
            try:
                seen = play_both(case, paths[case.clip.name], players, server)
                break
            except Exception as error:  # noqa: BLE001  (a port was taken, or such)
                print(f"{case.name}: {error!r}", flush=True)
        else:
            return
        with tempfile.TemporaryDirectory(prefix="new-", dir=folder) as new:
            data = save(case, seen, pathlib.Path(new))
            how = verdict(case, data, baseline)[0]
            print(f"{case.name}: {how}", flush=True)
            if not (again and how == "worse") or compare.crashed(data["new"]):
                name = slug(case.name)
                (folder / f"{name}.json").unlink(missing_ok=True)  # (Last: without it, there is no recording.)
                for ending in ("mp4", "pcm", "json"):
                    (pathlib.Path(new) / f"{name}.{ending}").replace(folder / f"{name}.{ending}")

    def several(some, workers):
        with concurrent.futures.ThreadPoolExecutor(workers) as pool:
            list(pool.map(one, some))

    try:
        left = [case for case in chosen if parts or not done(case)]
        several([case for case in left if not case.alone], WORKERS)
        several([case for case in left if case.alone], 1)
        if not parts:
            for _ in range(2):  # what differs only once was the computer being busy
                again = [case for case in chosen if is_worse(case)]
                print(f"again: {len(again)} cases")
                for case in again:
                    one(case, again=True)
    finally:
        server.close()
    if missing := [case.name for case in chosen if not done(case)]:
        print(f"not recorded, run this again: {', '.join(missing)}")


def measured(case, seen):
    """What the page shows about one version in a case."""
    line = compare.Timeline(seen)
    end = seen["ended"] or case.seconds
    grid = [i * 0.25 for i in range(2, int(max(end - 0.3, 0) / 0.25))]
    grid = [at for at in grid if not any(at - compare.SETTLES < key <= at for key, _ in case.keys)]
    late = compare.lateness(line, grid)
    sharp = [look[2] for look in seen["looks"] if look[2] is not None]
    levels = [level for entry in seen["sound"] if (level := max(entry[3:5])) > -55]
    size = next((look[4:6] for look in seen["looks"]), None)
    return {
        "late": None if late is None else round(late * 1000), "sharp": round(statistics.median(sharp), 1) if sharp else None,
        "loud": round(statistics.median(levels), 1) if levels else None, "shown": len(seen["pictures"]),
        "different": len({where for _, where in seen["pictures"] if where is not None}), "size": size,
        "starts": seen["opened"], "ends": seen["ended"], "exit": seen["exit"], "cpu": seen["cpu"], "message": seen["message"],
        "words": sum(bool(text) for _, text in seen["subtitles"]),
    }  # fmt: skip


def thinned(seen):
    """The course of a run, small enough for a page: [ms, place in ms or null] for
    pictures, [ms, place in ms or null, dB] for the sound."""

    def ms(value):
        return None if value is None else round(value * 1000)

    # (Where the sound begins and ends, a window is only partly full, and its pitch is wrong.)
    levels = [max(entry[3:5]) for entry in seen["sound"] if max(entry[3:5]) > -55]
    least = statistics.median(levels) - 10 if levels else 0
    pictures = seen["pictures"][:: len(seen["pictures"]) // 150 + 1]
    return {"pictures": [[ms(at), ms(where)] for at, where in pictures],
            "sound": [[ms(at), ms(where) if max(left, right) > least else None, round(max(left, right))] for at, where, _, left, right, *_ in seen["sound"][::2] if at > -0.2],
            "subtitles": [[ms(at), text] for at, text in seen["subtitles"]]}  # fmt: skip


def frames_in(video):
    asked = ["ffprobe", "-v", "error", "-show_entries", "stream=nb_frames", "-select_streams", "v", "-of", "csv=p=0", video]
    return int(subprocess.run(asked, check=True, capture_output=True, text=True).stdout)


def join(some, folder, out):
    """Many recordings as one video. Returns when each starts."""
    starts, at, sound = [], 0, []
    listing, raw = out.with_suffix(".txt"), out.with_suffix(".raw")
    for case, _ in some:
        file = folder / slug(case.name)
        starts.append(at / show.FPS)
        frames = frames_in(file.with_name(file.name + ".mp4"))
        samples = np.fromfile(file.with_name(file.name + ".pcm"), np.int16).reshape(-1, 2)
        whole = np.zeros((frames * pattern.RATE // show.FPS, 2), np.int16)
        whole[: len(samples)] = samples[: len(whole)]
        sound.append(whole)
        at += frames
    quoted = str(folder.absolute()).replace("'", "'\\''")
    listing.write_text("".join(f"file '{quoted}/{slug(case.name)}.mp4'\n" for case, _ in some))
    np.concatenate(sound).tofile(raw)
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "concat", "-safe", "0", "-i", listing, "-f", "s16le", "-ar", str(pattern.RATE),
                    "-ac", "2", "-i", raw, "-map", "0:v", "-map", "1:a", "-c:v", "copy", "-c:a", "libmp3lame", "-joint_stereo", "0",
                    "-ar", "24000", "-b:a", "40k", "-movflags", "+faststart", out], check=True)  # fmt: skip
    listing.unlink()
    raw.unlink()
    if frames_in(out) != at:
        raise RuntimeError(f"{out} has {frames_in(out)} pictures instead of {at}")
    return starts


def page(folder, finished, asked):
    if folder.resolve().is_relative_to(finished.resolve()):
        sys.exit("The page can't take the place of the recordings.")
    baseline = compare.load(run.BASELINE)
    notes = json.loads(pathlib.Path(asked.notes).read_text()) if asked.notes else []
    recorded = [(case, json.loads(file.read_text())) for case in cases.all_cases()
                if (file := folder / f"{slug(case.name)}.json").exists()]  # fmt: skip
    finished.parent.mkdir(parents=True, exist_ok=True)
    report = pathlib.Path(tempfile.mkdtemp(prefix=f"{finished.name}-", dir=finished.parent))  # until it is complete
    report.chmod(0o755)
    (report / "media").mkdir(parents=True)
    out, number = {}, 0
    there = {case.name for case, _ in recorded}
    missing = [case.name for case in cases.all_cases() if case.name not in there]
    for title in dict.fromkeys(show.area(case.name) for case, _ in recorded):
        group = [(case, data) for case, data in recorded if show.area(case.name) == title]
        parts = -(-len(group) // PER_FILE)
        for some in (group[len(group) * i // parts : len(group) * (i + 1) // parts] for i in range(parts)):
            number += 1
            starts = join(some, folder, report / "media" / f"{number}.mp4")
            course = {}
            for (case, data), start in zip(some, starts):
                how, said, why, varies = verdict(case, data, baseline)
                entry = compare.known(notes, case.name, None) or {}
                out[case.name] = {
                    "name": case.name, "area": title, "how": entry.get("how", how), "said": said, "why": entry.get("why", why), "varies": varies, "file": number, "start": start,
                    "seconds": data["frames"] / show.FPS, "command": " ".join(["tplay", *map(str, case.arguments), case.clip.name.split("/")[-1]]),
                    "keys": [[at, "resize" if isinstance(key, tuple) else key.decode("latin1")] for at, key in case.keys],
                    "video": case.clip.kind != "music", "sync": not case.keys and case.source == "file" and case.clip.kind != "music",
                    **{who: measured(case, data[who]) for who in WHO},
                }  # fmt: skip
                course[case.name] = {who: thinned(data[who]) for who in WHO}
            (report / "media" / f"{number}.json").write_text(json.dumps(course, ensure_ascii=False, separators=(",", ":")))
    rows = [json.dumps(out[case.name], ensure_ascii=False, separators=(",", ":"), default=float) for case, _ in recorded]
    (report / "cases.json").write_text("[\n" + ",\n".join(rows) + "\n]\n")
    text = (HERE / "gallery.html").read_text()
    text = text.replace("{{title}}", html.escape(asked.title)).replace("{{note}}", html.escape(asked.note))
    text = text.replace("{{missing}}", json.dumps(missing, ensure_ascii=False).replace("<", "\\u003c"))
    text = text.replace("{{names}}", json.dumps({"old": asked.old_name, "new": asked.new_name}).replace("<", "\\u003c"))
    (report / "index.html").write_text(text)
    counts = {how: sum(entry["how"] == how for entry in out.values()) for how in (*show.RESULTS, "mixed")}
    size = sum(file.stat().st_size for file in report.rglob("*") if file.is_file())
    if finished.exists():
        shutil.rmtree(finished)
    report.rename(finished)
    print(f"{finished}: {len(out)} cases, {counts}, {size / 1e6:.0f} MB, not recorded: {len(missing)}")


def summary(report, asked):
    """The results as Markdown: numbers, results by format, and what differs."""
    everything = json.loads((report / "cases.json").read_text())
    # (What doesn't occur gets no column. "Missing" and "unchecked" only do if something went wrong.)
    results = [(how, name) for how, name in SUMMED.items() if any(case["how"] == how for case in everything)]

    def numbers(some):
        return " | ".join(str(sum(case["how"] == how for case in some)) for how, _ in results)

    def middle(measure, some):
        both = [case for case in some if all(case[who][measure] is not None for who in WHO)]
        return [statistics.median(case[who][measure] for case in both) for who in WHO] if both else []

    def row(name, values, text):
        if values:  # (Nothing to say if no case was measured in both.)
            print(f"| {name} | " + " | ".join(map(text, values)) + " |")

    print(f"# {asked.title}\n")
    if asked.note:
        print(f"{asked.note}\n")
    print(f"| {len(everything)} cases | |\n| --- | --- |")
    for how, name in results:
        print(f"| {name} | {sum(case['how'] == how for case in everything)} |")
    print(f"\n| | {asked.old_name} | {asked.new_name} |\n| --- | --- | --- |")
    row("Sound against picture, median", middle("late", [case for case in everything if case["sync"]]),
        lambda late: f"{abs(late):.0f} ms {'behind' if late > 0 else 'ahead'}")  # fmt: skip
    row("Sharpness (PSNR), median", middle("sharp", everything), "{:.1f} dB".format)
    row("Loudness, median", middle("loud", everything), "{:.1f} dB".format)
    print("| Processor time, all cases | " + " | ".join(f"{sum(case[who]['cpu'] or 0 for case in everything):.0f} s" for who in WHO) + " |")
    print("\n## By format\n\n| | Cases | " + " | ".join(name for _, name in results) + " |\n" + "| --- " * (len(results) + 2) + "|")
    for area in dict.fromkeys(case["area"] for case in everything):
        some = [case for case in everything if case["area"] == area]
        print(f"| {area} | {len(some)} | {numbers(some)} |")
    print("\n## What differs, and what fails")
    for how, name in results:
        if how == "same":
            continue
        print(f"\n### {name}\n")
        reasons = {}
        for case in everything:
            if case["how"] == how:
                reasons.setdefault(case["why"] or "; ".join(case["said"]) or "no reason noted", []).append(case["name"])
        for why, names in reasons.items():
            shown = names if len(names) <= 6 else names[:3]
            more = f" and {len(names) - len(shown)} more" if len(shown) < len(names) else ""
            print(f"- {why[0].upper()}{why[1:]}. ({', '.join(f'`{name}`' for name in shown)}{more})")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    recording = commands.add_parser("record")
    for name in ("old_tplay", "new_tplay", "folder"):
        recording.add_argument(name)
    recording.add_argument("parts", nargs="*")
    paging = commands.add_parser("page")
    for name in ("folder", "report"):
        paging.add_argument(name)
    paging.add_argument("--notes")
    summing = commands.add_parser("summary")
    summing.add_argument("report")
    for part in (paging, summing):
        part.add_argument("--title", default="tplay, old and new")
        part.add_argument("--old-name", default="old")
        part.add_argument("--new-name", default="new")
        part.add_argument("--note", default="")
    asked = parser.parse_args()
    if asked.command == "summary":
        return summary(pathlib.Path(asked.report), asked)
    folder = pathlib.Path(asked.folder)
    if asked.command == "record":
        record([pathlib.Path(player).resolve() for player in (asked.old_tplay, asked.new_tplay)], folder, asked.parts)
    else:
        page(folder, pathlib.Path(asked.report), asked)


if __name__ == "__main__":
    main()
