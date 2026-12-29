#!/usr/bin/env python3
"""Checks the suite itself: does it notice when tplay breaks?

    python3 tests/regression/selftest.py

Takes what 0.14 did (baseline.json.xz), changes it as a broken tplay would, and lets
compare.py judge that. Every break has to be found, with all that accepted.json lets
through. It plays nothing, and takes about a minute.
"""

import contextlib
import copy
import io
import json
import pathlib
import sys
import tempfile

import cases
import compare
import run

BASE = compare.load(run.BASELINE)
CASES = {case.name: case for case in cases.all_cases()}
SILENT = [None, None, -120.0, -120.0, None]
GRID = [i / 4 for i in range(2, 80)]
JUMPS = {cases.RIGHT, cases.LEFT, b"j", b"l", b"%", b"(", b"!"}


def found(name, seen):
    """What the suite says about a case that went like this."""
    return [finding.what for finding in compare.failures(CASES[name], BASE, {name: seen}, ffmpeg=True)]


def plays(name):
    return name in BASE and not compare.failed(BASE[name])


def heard(name):
    return sum(max(entry[3:5]) > -50 for entry in BASE[name]["sound"]) > 40


def silent(seen):
    seen["sound"] = [[entry[0], *SILENT] for entry in seen["sound"]]


def straight_on(name):
    """As if no key did anything."""
    case, seen = CASES[name], copy.deepcopy(BASE[name])
    end, length = min(case.seconds, case.clip.length), case.clip.length
    # (Once it is over, it stands still.)
    if any(told is not None for _, told in seen["pictures"]):
        seen["pictures"] = [[i / 25, i / 25] for i in range(int(end * 25))]
    level = max((max(entry[3:5]) for entry in seen["sound"]), default=-120.0)
    seen["sound"] = [
        [i / 20, *([i / 20, 3000, level, level, 100] if i / 20 < length and level > -50 else SILENT)] for i in range(int(case.seconds * 20))
    ]
    seen.update(ended=case.seconds, exit=None)
    return seen


BREAKS = {}


def breaks(what):
    """Registers something that breaks: a function that yields (case, the broken run)."""

    def register(make):
        BREAKS[what] = make
        return make

    return register


def each(names, change):
    """Breaks what 0.14 did, and also what is accepted instead."""
    for name in names:
        for which in (name, compare.accepted_run(name)):
            if which in BASE:
                seen = copy.deepcopy(BASE[which])
                change(seen)
                yield name, seen


@breaks("No sound")
def _():
    return each([name for name in CASES if plays(name) and heard(name)], silent)


@breaks("The picture stands still")
def _():
    def change(seen):
        first = next(told for _, told in seen["pictures"] if told is not None)
        seen["pictures"] = [[at, first] for at, _ in seen["pictures"]]

    names = [name for name in CASES if plays(name) and len({told for _, told in BASE[name]["pictures"] if told is not None}) > 30]
    return each(names, change)


@breaks("No sound and no picture that moves, and no word of when it ended")
def _():
    def change(seen):
        silent(seen)
        seen["pictures"], seen["ended"] = [[at, 0.0] for at, _ in seen["pictures"]], None

    return each([name for name in CASES if name.startswith("jumps/") and plays(name) and heard(name)], change)


@breaks("It crashes at the end")
def _():
    return each([name for name in CASES if name in BASE], lambda seen: seen.update(exit=-11))


@breaks("The sound comes 0.4 s late")
def _():
    def change(seen):
        seen["sound"] = [[round(entry[0] + 0.4, 2), *entry[1:]] for entry in seen["sound"]]

    names = [name for name in CASES if plays(name) and name.split("/")[0] in ("h264", "h265", "vp9", "sound", "container", "size")]
    return each(
        [
            name
            for name in names
            if CASES[name].source == "file" and compare.lateness(compare.Timeline(BASE[name]), [i / 4 for i in range(4, 20)]) is not None
        ],
        change,
    )


@breaks("With a slow server, sound and picture drift 0.8 s further apart")
def _():
    def change(seen):
        # (Half of it each, so that neither is far from where it should be.)
        by = 0.4 if compare.lateness(compare.Timeline(seen), GRID) > 0 else -0.4
        seen["pictures"] = [[at, told and told + by] for at, told in seen["pictures"]]
        seen["sound"] = [[at, where and where - by, *rest] for at, where, *rest in seen["sound"]]

    return each(slow_videos(), change)


@breaks("With a slow server, the picture stops a second earlier")
def _():
    return each(slow_videos(), lambda seen: seen.update(pictures=[[at, told and told - 1] for at, told in seen["pictures"]]))


def slow_videos():
    return [name for name in CASES if name.startswith("http-slow-jumps/") and plays(name) and CASES[name].clip.kind == "video"]


@breaks("Left and right are swapped")
def _():
    def change(seen):
        seen["sound"] = [[at, *([None, None, left, right, None] if apart is not None else [where, steady, left, right, None])]
                         for at, where, steady, left, right, apart in seen["sound"]]  # fmt: skip

    return each([name for name in CASES if plays(name) and is_stereo(name)], change)


@breaks("Left and right are mixed")
def _():
    return each([name for name in CASES if plays(name) and is_stereo(name)],
                lambda seen: seen.update(sound=[[*entry[:5], entry[5] and 0] for entry in seen["sound"]]))  # fmt: skip


def is_stereo(name):
    return name.startswith("sound/") and sum((entry[5] or 0) > 12 for entry in BASE[name]["sound"]) > 40


@breaks("Keys that jump or pause do nothing")
def _():
    for name, case in CASES.items():
        if plays(name) and case.watching.get("pixels", True) and {key for _, key in case.keys} & {*JUMPS, b" "}:
            if not name.startswith("quit/"):
                yield name, straight_on(name)


@breaks("Music shows a black picture")
def _():
    return each(music(), lambda seen: seen.update(lit=[[at, 0.0] for at, _ in seen["lit"]]))


@breaks("Music shows a picture that stands still")
def _():
    return each(music(), lambda seen: seen.update(lit=[[at, seen["lit"][0][1]] for at, _ in seen["lit"]]))


def music():
    return [name for name, case in CASES.items() if case.clip.kind == "music" and plays(name) and len(BASE[name]["lit"]) > 20]


@breaks("The subtitles don't show")
def _():
    return each([name for name in CASES if plays(name) and compare.lines(BASE[name])], lambda seen: seen.update(subtitles=[]))


@breaks("The subtitles come a second late")
def _():
    def change(seen):
        seen["subtitles"] = [[at + 1, text] for at, text in seen["subtitles"]]

    return each([name for name in CASES if plays(name) and compare.lines(BASE[name])], change)


@breaks("An error isn't noticed, and it hangs")
def _():
    return each([name for name in CASES if name in BASE and compare.failed(BASE[name]) and BASE[name]["exit"] is not None],
                lambda seen: seen.update(exit=None, ended=25.0, message=""))  # fmt: skip


@breaks("It never ends")
def _():
    names = [name for name, case in CASES.items() if plays(name) and "-x" in case.arguments and BASE[name]["exit"] is not None]
    return each(names, lambda seen: seen.update(exit=None, ended=seen["ended"] + 4))


@breaks("Wrong characters, one picture later")
def _():
    def change(seen):
        for look in seen["looks"]:
            look[1] = look[1] and round(look[1] + 0.04, 2)
            look[6:] = ["X" * len(row) for row in look[6:]]

    return each([name for name in CASES if name.startswith(("mode/", "terminal/", "option/")) and plays(name)], change)


@breaks("Red and blue are swapped")
def _():
    def change(seen):
        for look in seen["looks"]:
            look[2] = look[2] and look[2] - 1
            look[3] = [color[::-1] for color in look[3]]

    names = [name for name, case in CASES.items() if plays(name) and case.clip.kind == "video" and len(BASE[name]["looks"]) > 2]
    return each([name for name in names if any(not compare.is_gray(look[3]) for look in BASE[name]["looks"])], change)


@breaks("Red and blue are swapped once it begins again")
def _():
    def change(seen):
        for look in copy.deepcopy(seen["looks"]):
            seen["looks"].append([round(look[0] + 7, 2), look[1], look[2] and look[2] - 1, [color[::-1] for color in look[3]], *look[4:]])

    names = [name for name, case in CASES.items() if name.startswith("loop/") and plays(name) and case.clip.kind == "video"]
    return each([name for name in names if any(not compare.is_gray(look[3]) for look in BASE[name]["looks"])], change)


@breaks("Gray does nothing")
def _():
    yield "option/gray", copy.deepcopy(BASE["mode/3"])
    for name, key in (("key/gray-on-and-off", 1.5), ("key/mode-while-paused", 3)):
        seen = copy.deepcopy(BASE[name])
        color = next(look for look in seen["looks"] if not compare.is_gray(look[3]))
        for look in seen["looks"]:
            if look[0] > key:
                look[2:4] = color[2:4]
        yield name, seen


@breaks("Stretching does nothing")
def _():
    yield "option/stretched", copy.deepcopy(BASE["terminal/tall-video"])


@breaks("The first, or the second, new size of the terminal is ignored")
def _():
    keys = [at for at, _ in CASES["terminal/resized"].keys]
    for ignored in (1, 2):
        seen = copy.deepcopy(BASE["terminal/resized"])
        stages = [compare.watch.stage(keys, look[0]) for look in seen["looks"]]
        before = seen["looks"][stages.index(ignored - 1)]
        for look, stage in zip(seen["looks"], stages):
            if stage == ignored:
                look[2:] = before[2:]
        yield "terminal/resized", seen


@breaks("The part that an edit list has cut away is played")
def _():
    yield "time/cut-with-edit-list.mp4", copy.deepcopy(BASE["container/mp4-index-last.mp4"])


@breaks("Damaged files look much worse")
def _():
    def change(seen):
        for look in seen["looks"]:
            look[2] = look[2] and 3.0

    return each(["broken/wrong-bits.mp4", "broken/wrong-bits.mkv", "broken/wrong-bits.webm"], change)


# What can't be told: 0.14 itself does nothing when a key is pressed at the end.
EXCUSED = {"Keys that jump or pause do nothing": [name for name in CASES if name.startswith("stays-at-the-end/")]}


def retries():
    """`check` with a stand-in for tplay: what does it say about something that happens once?"""

    def check(first, then=lambda new: None, without=()):
        runs, new = iter([first, then, then]), {}

        def play(tplay, file, names=None, workers=None):
            # (With what was played before, as in the file.)
            new.update({name: copy.deepcopy(BASE[name]) for name in names or CASES if name in BASE})
            next(runs)(new)
            return dict(new)

        said, real = io.StringIO(), (run.play, run.FOLDER)
        with tempfile.TemporaryDirectory() as folder, contextlib.redirect_stdout(said):
            run.play, run.FOLDER = play, pathlib.Path(folder) / "corpus"
            try:
                return run.check("tplay", ffmpeg=True, without=without), said.getvalue()
            finally:
                run.play, run.FOLDER = real

    name = "h264/main.mp4"
    code, said = check(lambda new: None)
    yield "nothing is wrong", code == 0
    code, said = check(lambda new: new[name].update(exit=-11))
    yield "a crash that happens once", code == 1 and name in said
    code, said = check(lambda new: silent(new[name]))
    yield "no sound, once: it passes, but the report says so", code == 0 and f"`{name}` is silent" in said
    code, said = check(lambda new: silent(new[name]), lambda new: name in new and silent(new[name]))
    yield "no sound, each time", code == 1
    code, said = check(lambda new: new.pop(name))
    yield "a clip that could not be made", code == 1 and name in said
    code, said = check(lambda new: new.pop(name), without=["h264/main"])
    yield "a clip that could not be made, which is known", code == 0
    real = run.BASELINE
    with tempfile.TemporaryDirectory() as folder:
        run.BASELINE = pathlib.Path(folder) / "baseline.json"
        run.BASELINE.write_text(json.dumps({case: seen for case, seen in BASE.items() if case != name}))
        try:
            code, said = check(lambda new: new.pop(name))
        finally:
            run.BASELINE = real
    yield "a clip of a new case that could not be made", code == 1 and name in said


def main():
    bad = 0
    changed = [name for name in CASES if name in BASE and found(name, BASE[name])]
    print(f"{'ok' if not changed else 'WRONG':6} unchanged, all are the same {changed or ''}")
    bad += bool(changed)
    for what, make in BREAKS.items():
        missed, count = [], 0
        for name, seen in make():
            count += 1
            if not found(name, seen) and name not in EXCUSED.get(what, ()):
                missed.append(name)
        print(
            f"{'ok' if count and not missed else 'MISSED':6} {what}: found in {count - len(missed)} of {count} cases {missed or ''}",
            flush=True,
        )
        bad += bool(missed) or not count
    for what, good in retries():
        print(f"{'ok' if good else 'WRONG':6} {what}", flush=True)
        bad += not good
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
