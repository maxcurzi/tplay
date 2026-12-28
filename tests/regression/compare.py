"""Compares what was seen and heard with two versions of tplay."""

import bisect
import fnmatch
import json
import lzma
import math
import pathlib
import statistics
import typing

import cases
import watch

ACCEPTED = pathlib.Path(__file__).parent / "accepted.json"
SETTLES = 0.9  # seconds after a key that are not compared: it takes effect then
STEP = 0.25
# What says that the other version is wrong, when the roles are swapped.
GAINS = ("picture is elsewhere", "sound is elsewhere", "shows fewer pictures", "out of sync", "ends at another time",
         "sound is garbled", "crashes")  # fmt: skip


# Characters from dark to bright (src/pipeline/char_maps.rs): neighbours look the same.
RAMPS = [{character: i / len(ramp) for i, character in enumerate(ramp)} for ramp in (
    " .:-=+*#%@",
    r""" .'`^",:;Il!i~+_-?][}{1)(|/tfjrxnuvczXYUJCLQ0OZmwqpdbkhao*#MW&8%B@$""",
    r""" `.-':_,^=;><+!rc*/z?sLTv)J7(|Fi{C}fI31tlu[neoZ5Yxjya]2ESwqkP6h9d4VpOGbUAKXHm8RD#$Bg0MNWQ%&@""",
)]  # fmt: skip


def unlike(a, b):
    """Whether two characters look different."""
    return a != b and not any(a in ramp and b in ramp and abs(ramp[a] - ramp[b]) < 0.11 for ramp in RAMPS)


class Finding(typing.NamedTuple):
    """Something that the new version does differently."""

    what: str
    details: str
    amount: float = 0  # how far apart: in seconds (positions, and how much more out of sync), in dB (sharpness)
    why: str = ""  # it is known and accepted, if there is a reason


class Timeline:
    """Where picture and sound are at a time."""

    def __init__(self, seen):
        self.seen = seen
        told = [(at, where) for at, where in seen["pictures"] if where is not None]
        self.times, self.places = [at for at, _ in told], [where for _, where in told]
        self.sound_times = [entry[0] for entry in seen["sound"]]
        self.end = seen["ended"] or max([entry[0] for entry in seen["pictures"] + seen["sound"]], default=0)

    def picture(self, at):
        i = bisect.bisect_right(self.times, at)
        return self.places[i - 1] if i else None

    def sound(self, at):
        """(position, steady pitch, left, right, how far left and right are apart), the last three in dB."""
        i = bisect.bisect_left(self.sound_times, at)
        return self.seen["sound"][i][1:] if i < len(self.sound_times) else (None, None, -120.0, -120.0, None)


def plays(seen):
    return len(seen["pictures"]) > 1 or any(entry[1] is not None for entry in seen["sound"])


def crashed(seen):
    return "harness" not in seen and ("panicked" in seen["message"] or (seen["exit"] or 0) < 0)


def failed(seen):
    return seen["exit"] not in (0, None) or not seen["pictures"]


def spans(times):
    """`2.5-4.0 s` for times that follow each other."""
    out = []
    for at in times:
        if out and at - out[-1][1] <= STEP * 1.5:
            out[-1][1] = at
        else:
            out.append([at, at])
    return ", ".join(f"{a:.1f}-{b:.1f} s" for a, b in out if b > a) or f"{times[0]:.1f} s"


def is_gray(colors):
    return all(max(color) - min(color) < 12 for color in colors)


def differences(case, old, new):
    """What the new version does differently: a list of findings."""
    found = []

    def add(what, details, amount=0):
        found.append(Finding(what, details, amount))

    if crashed(new):
        add("crashes", f"exit {new['exit']}: {new['message']}")
    if failed(new):
        if not failed(old):
            add("doesn't play", new["message"] or f"exit {new['exit']}, no picture within the time")
    if failed(old) and old["exit"] is not None and new["exit"] is None and len(new["pictures"]) < 2 * len(old["pictures"]) + 2:
        add("hangs", f"goes on, but shows nothing; before, it stopped: {old['message']}")
    if failed(old) or failed(new):
        return found
    if new["message"] and not old["message"]:
        add("says", new["message"])

    a, b = Timeline(old), Timeline(new)
    keys = [at for at, _ in case.keys]
    # (Only what both have played: the end is compared on its own.)
    end = min(a.end, b.end) - 0.3
    grid = [i * STEP for i in range(2, int(max(end, 0) / STEP))]
    grid = [at for at in grid if not any(at - SETTLES < key <= at for key in keys)]

    steps = sorted(set(a.places))
    frame = statistics.median(y - x for x, y in zip(steps, steps[1:])) if len(steps) > 1 else 0
    tolerance = max(0.45 if keys else 0.3, 1.2 * frame)

    def is_off(at, before, now):
        """Whether it is at another time than before (and not at the right one, if that is known)."""
        apart = abs(now - before)
        if "-l" in case.arguments:  # the start comes right after the end
            apart = min(apart, abs(case.clip.length - apart))
        right = at + case.clip.about.get("begins", 0)
        return apart > tolerance and (keys or "-l" in case.arguments or abs(now - right) > abs(before - right))

    def distance(apart):
        """How far apart, at three points at least. (One or two can be a jump that lands a moment sooner.)"""
        return sorted(abs(x - y) for _, x, y in apart)[-3]

    # The picture: is it there, does it move, at the right time?
    frames = max(len(set(a.places)), 1)
    if case.clip.kind != "music" and not keys and a.places:
        if len(set(b.places)) < 0.85 * frames:
            add("shows fewer pictures", f"{len(set(b.places))} instead of {frames}")
    elif len(new["pictures"]) < 0.6 * len(old["pictures"]) - 2:
        add("shows fewer pictures", f"{len(new['pictures'])} instead of {len(old['pictures'])}")
    # What moves to the music, and pictures without the pattern: how much of them is lit.
    x, y = ([share for at, share in seen["lit"] if at <= min(a.end, b.end)] for seen in (old, new))
    if len(x) > 2 and y:
        if statistics.mean(y) < statistics.mean(x) / 3:
            add("is dark", f"{statistics.mean(y):.1f} % is lit, before {statistics.mean(x):.1f} %")
        elif len(set(y)) < len(set(x)) / 4:
            add("stands still", f"{len(set(y))} different pictures, before {len(set(x))}")
    places = [(at, a.picture(at), b.picture(at)) for at in grid]
    apart = [(at, x, y) for at, x, y in places if x is not None and y is not None and is_off(at, x, y)]
    if len(apart) >= 3:
        at, x, y = apart[len(apart) // 2]
        add("picture is elsewhere", f"at {spans([at for at, *_ in apart])}; at {at:.1f} s: {y:.1f} s, before {x:.1f} s", distance(apart))

    # The sound.
    heard = [(at, a.sound(at), b.sound(at)) for at in grid]
    audible = -55
    lost = [at for at, x, y in heard if max(x[2:4]) > audible and max(y[2:4]) < audible]
    extra = [at for at, x, y in heard if max(x[2:4]) < audible and max(y[2:4]) > audible]
    if len(lost) >= 3:
        add("is silent", f"at {spans(lost)}")
    if len(extra) >= 3:
        add("isn't silent", f"at {spans(extra)}")
    both = [(at, x, y) for at, x, y in heard if min(max(x[2:4]), max(y[2:4])) > audible]
    apart = [(at, x[0], y[0]) for at, x, y in both if None not in (x[0], y[0]) and is_off(at, x[0], y[0])]
    if len(apart) >= 3:
        at, x, y = apart[len(apart) // 2]
        add("sound is elsewhere", f"at {spans([at for at, *_ in apart])}; at {at:.1f} s: {y:.1f} s, before {x:.1f} s", distance(apart))
    pitch = [(at, x[1], y[1]) for at, x, y in both if x[1] and y[1] and abs(x[1] - y[1]) > 25]
    if len(pitch) >= 3:
        add("sound has another pitch", f"at {spans([p[0] for p in pitch])}: {pitch[0][2]} Hz, before {pitch[0][1]} Hz")
    garbled = [at for at, x, y in both if x[0] is not None and y[0] is None]
    if len(garbled) >= 3:
        add("sound is garbled", f"at {spans(garbled)}")
    mixed = [at for at, x, y in both if None not in (x[4], y[4]) and x[4] > 12 and y[4] < 6]
    if len(mixed) >= 3:
        add("left and right are mixed", f"at {spans(mixed)}")
    louder = [(at, max(((y[i] - x[i]) for i in (2, 3) if max(x[i], y[i]) > audible), key=abs, default=0)) for at, x, y in both]
    loud = [(at, by) for at, by in louder if abs(by) > 2]
    if len(loud) >= 3:
        add("is louder or quieter", f"at {spans([at for at, _ in loud])}: by {statistics.median(by for _, by in loud):+.1f} dB")

    late_before, late_now = lateness(a, grid), lateness(b, grid)
    if late_before is not None and late_now is not None and abs(late_now) > abs(late_before) + 0.1:
        add("out of sync", f"the sound is {beside(late_now)}, before {beside(late_before)}", abs(late_now) - abs(late_before))

    # What the picture looks like.
    def counterpart(at, told):
        """How the old version looked at the same place, after the same keys."""
        if watch.stage(keys, at) is None:
            return None
        near = [(abs(where - told), rest) for then, where, *rest in old["looks"] if None not in (told, where)
                and watch.stage(keys, then) == watch.stage(keys, at)] if told is not None else [
                (abs(then - at), rest) for then, where, *rest in old["looks"] if where is None and int(then) == int(at)]  # fmt: skip
        apart, rest = min(near, key=lambda pair: pair[0], default=(1, None))
        return (apart, *rest) if apart < (0.11 if told is not None else 1) else None

    # Each with whether that one is enough: right after a key, a picture can be on its way.
    worse, colors, characters, sizes = [], [], [], []
    for at, told, *rest in new["looks"]:
        apart, *same = counterpart(at, told) or (1,)
        if not same:
            continue
        settled = not any(0 <= at - key <= SETTLES for key in keys)
        if same[2:4] != rest[2:4]:
            sizes.append((settled, f"{rest[2]}x{rest[3]}, before {same[2]}x{same[3]}"))
        coarse = 5 if same[4:] else 1.5 if (same[0] or 0) > 28 else 3  # (Characters are.)
        if same[0] is not None and rest[0] is not None and rest[0] < same[0] - coarse:
            worse.append((settled, f"{rest[0]:.0f} dB, before {same[0]:.0f} dB", same[0] - rest[0]))
        closer = None not in (same[0], rest[0]) and rest[0] >= same[0]  # to the original
        if len(same[1]) == len(rest[1]) and same[1] and (not closer or is_gray(same[1]) != is_gray(rest[1])):
            off = [max(abs(p - q) for p, q in zip(x, y)) for x, y in zip(same[1], rest[1])]
            # (The bars that show music move all the time.)
            if statistics.mean(off) > (40 if told is None and case.clip.kind != "image" else 6):
                colors.append((settled, f"by {statistics.mean(off):.0f} on average, {max(off)} at most (of 255)"))
        x, y = "".join(same[4:]), "".join(rest[4:])
        # (Up to two pictures apart. Only a part of the picture moves.)
        if x and len(x) == len(y) and (other := sum(map(unlike, x, y)) / len(x)) > 0.35:
            characters.append(other)
    if characters:
        add("characters are different", f"{statistics.median(characters):.0%} of them")
    for what, seen in (("picture has another size", sizes), ("colors are different", colors), ("picture is less exact", worse)):
        if len(seen) >= 2 or any(settled for settled, *_ in seen):
            add(what, seen[len(seen) // 2][1], max((by for *_, by in seen), default=0) if seen is worse else 0)

    # The subtitles.
    if old["subtitles"] or new["subtitles"]:
        x, y = lines(old), lines(new)
        # (Spaces and line breaks aside.)
        if [text for _, text in x] != [text for _, text in y]:
            add("subtitles are different", f"{[f'{at:.1f} {t}' for at, t in y]}, before {[f'{at:.1f} {t}' for at, t in x]}")
        else:
            if any(abs(p[0] - q[0]) > 0.35 for p, q in zip(x, y)):
                add("subtitles come at other times", f"{[p[0] for p in y]}, before {[p[0] for p in x]}")
            if any(abs(p - q) > 0.35 for p, q in zip(ends(old, a.end), ends(new, b.end))):
                add("subtitles go at other times", f"{ends(new, b.end)}, before {ends(old, a.end)}")

    whole = case.clip.about.get("plays", case.clip.length)
    if (old["exit"] is None) != (new["exit"] is None):
        add("ends differently", f"{'goes on' if new['exit'] is None else f'exits after {b.end:.1f} s'}, before: "
                                f"{'went on' if old['exit'] is None else f'exited after {a.end:.1f} s'}")  # fmt: skip
    elif old["exit"] is not None and abs(b.end - a.end) > 0.7 and (keys or abs(b.end - whole) > abs(a.end - whole)):
        add("ends at another time", f"after {b.end:.1f} s, before {a.end:.1f} s")
    if None not in (old["opened"], new["opened"]) and new["opened"] - old["opened"] > 1.5:
        add("starts later", f"after {new['opened']:.1f} s, before {old['opened']:.1f} s")
    return found


def lines(seen):
    return [(at, text) for at, text in seen["subtitles"] if text]


def ends(seen, last):
    """When each line of the subtitles goes."""
    times = [at for at, _ in seen["subtitles"]][1:] + [last]
    return [round(until, 2) for (_, text), until in zip(seen["subtitles"], times) if text]


def beside(late):
    return f"{abs(late) * 1000:.0f} ms {'ahead' if late < 0 else 'behind'}"


def lateness(timeline, grid):
    """How many seconds the sound comes after the picture (None: can't be told)."""
    late = []
    for at in grid:
        x, (y, *_) = timeline.picture(at), timeline.sound(at)
        if x is not None and y is not None:
            # (Between two pictures, the last one counts: half a frame early on average.)
            late.append(x - y)
    return statistics.median(late) if len(late) >= 3 else None


def accepted(ffmpeg=False):
    """What is known to be different, and why: a list of entries with a "why" and

    - "recorded": these cases may also go as they did in the run that `run.py accept` has
      added to the baseline. Anything else is still found.
    - or "cases" and "what": these differences don't count, for what is chance. "up to" says
      how many seconds the positions may be apart, how many seconds more sound and picture may
      be out of sync, or by how many dB the picture may be less exact. With "needs ffmpeg", it
      is only for a tplay without FFmpeg."""
    entries = json.loads(ACCEPTED.read_text()) if ACCEPTED.exists() else []
    return [entry for entry in entries if not (ffmpeg and entry.get("needs ffmpeg"))]


def accepted_run(name):
    """The name that the baseline has for what is accepted in a case."""
    return f"{name}~accepted"


def known(entries, name, what, amount=0):
    for entry in entries:
        if any(fnmatch.fnmatchcase(name, pattern) for pattern in entry.get("cases", ())):
            if (not entry.get("what") or what in entry["what"]) and amount <= entry.get("up to", math.inf):
                return entry
    return None


def reason(entries, name, finding):
    """Why a difference is accepted (None: it isn't)."""
    entry = known(entries, name, finding.what, finding.amount)
    return finding.why or (entry["why"] if entry and not entry.get("needs ffmpeg") else None)


def judged(entries, name, problems, new):
    """Each problem with the section of the report that it belongs in, and why."""
    out = []
    for finding in problems:
        what, details, amount, _ = finding
        if why := reason(entries, name, finding):
            out.append((what, details, "accepted", why))
        else:
            entry = known(entries, name, what, amount)
            out.append((what, details, "ffmpeg" if entry else "new", entry and entry["why"]))
    lost = any(section == "ffmpeg" and what in ("doesn't play", "is silent") for what, _, section, _ in out)
    if lost and "ffmpeg" not in new["message"].lower():
        out.append(("doesn't say that it needs FFmpeg", new["message"] or "no message", "new", None))
    return out


def closest(case, old, new, entries):
    """The run of the old version that the new one differs from the least, and how it
    differs. (Some cases don't always go the same way: see `run.py baseline`.) What
    `entries` accept counts only between runs that are equal otherwise."""
    runs = [old[case.name], *(old[name] for i in range(2, 9) if (name := f"{case.name}~{i}") in old)]
    found = [(run, differences(case, run, new[case.name])) for run in runs]

    def failures(problems):
        return sum(reason(entries, case.name, finding) is None for finding in problems)

    run, problems = min(found, key=lambda pair: (failures(pair[1]), len(pair[1])))
    why = next((entry["why"] for entry in entries if case.name in entry.get("recorded", ())), None)
    other = old.get(accepted_run(case.name))  # (Only the baseline has these.)
    if why and other and failures(problems):
        # It differs from the old version. Does it do what was accepted instead?
        still = differences(case, other, new[case.name])
        if not failures(still):
            return run, [finding._replace(why=why) for finding in problems]
        if failures(still) < failures(problems):
            return other, still
    return run, problems


def gains(case, old, new, problems):
    """What is better than before, though both play."""
    if failed(old) or failed(new):
        return []
    worse = [finding.what for finding in problems]
    return [(finding.what, finding.details.replace("before", "now")) for finding in differences(case, new, old)
            if finding.what in GAINS and finding.what not in worse]  # fmt: skip


def failures(case, old, new, ffmpeg=False):
    """What makes `main` fail in a case."""
    if unplayed(new, case):
        return [Finding("could not be checked", unplayed(new, case))]
    entries = accepted(ffmpeg)
    return [finding for finding in closest(case, old, new, entries)[1] if reason(entries, case.name, finding) is None]


def unexpected(old, new, ffmpeg=False):
    """The names of the cases that make `main` fail."""
    entries = accepted(ffmpeg)
    return [case.name for case in cases.all_cases() if unplayed(new, case) or usable(old, new, case) and any(
        section in ("new", "ffmpeg") for _, _, section, _ in
        judged(entries, case.name, closest(case, old, new, entries)[1], new[case.name]))]  # fmt: skip


def unplayed(new, case):
    """What went wrong in the suite itself, if anything."""
    return new.get(case.name, {}).get("harness")


def usable(old, new, case):
    return all(case.name in results and "harness" not in results[case.name] for results in (old, new))


def load(file):
    file = pathlib.Path(file)
    return json.loads(lzma.decompress(file.read_bytes()) if file.suffix == ".xz" else file.read_text())


SECTIONS = {"new": "Worse or different", "ffmpeg": "Missing: plays only with FFmpeg built in",
            "accepted": "Different on purpose", "better": "Better", "both": "Fail in both",
            "once": "Different only once (a busy computer, or it doesn't always work)"}  # fmt: skip


def main(old, new, report_file=None, ffmpeg=False, missing=(), once=()):
    """Prints how two runs compare, and returns the exit code. `missing` are cases that
    should have been played, but weren't. `once` is what was only different at first:
    pairs of a case's name and a finding."""
    entries = accepted(ffmpeg)
    out, same, compared, left = {key: [] for key in SECTIONS}, 0, 0, []
    late, cpu = [], []
    out["once"] += [(name, finding.what, finding.details, None) for name, finding in once]
    out["new"] += [(name, "wasn't played", "its clip could not be made", None) for name in missing]
    for case in cases.all_cases():
        if unplayed(new, case):
            out["new"].append((case.name, "could not be checked", unplayed(new, case), None))
        if not usable(old, new, case):
            left.append(case.name)
            if case.name in new and case.name not in old:
                out["new"].append((case.name, "isn't in the baseline", "", None))
            continue
        (x, problems), y = closest(case, old, new, entries), new[case.name]
        compared += 1
        for what, details, section, why in judged(entries, case.name, problems, y):
            out[section].append((case.name, what, details, why))
        better = gains(case, x, y, problems)
        out["better"] += [(case.name, what, details, None) for what, details in better]
        if failed(x) and failed(y):
            out["both"].append((case.name, "", y["message"], None))
        elif failed(x):
            out["better"].append((case.name, "plays", f"before: {x['message'] or 'nothing was shown'}", None))
        elif not problems and not better:
            same += 1
        if not failed(x) and not failed(y):
            cpu.append((x["cpu"], y["cpu"]))
            if not case.keys and case.source == "file":
                grid = [i * STEP for i in range(4, 24)]
                pair = lateness(Timeline(x), grid), lateness(Timeline(y), grid)
                if None not in pair:
                    late.append(pair)
    text = [f"# {compared} cases compared", "", f"- The same: {same}"]
    named = {key: {entry[0] for entry in entries} for key, entries in out.items()}
    named["new"] -= named["ffmpeg"]  # (These have a section of their own.)
    text += [f"- {title}: {len(named[key])}" for key, title in SECTIONS.items()]
    if left:
        text.append(f"- Not compared, as they weren't played in both: {len(left)}{' (' + ', '.join(left) + ')' if len(left) <= 20 else ''}")
    if late:
        x, y = (statistics.median(pair[i] for pair in late) * 1000 for i in (0, 1))
        text.append(f"- The sound comes {y:.0f} ms after the picture, before {x:.0f} ms (median)")
    if cpu:
        text.append(f"- Processor time: {sum(c[1] for c in cpu):.0f} s, before {sum(c[0] for c in cpu):.0f} s")
    for key, title in SECTIONS.items():
        if out[key]:
            text += ["", f"## {title}", ""]
            text += [f"- `{name}` {what}{': ' if what and details else ''}{details}{f' ({why})' if why else ''}"
                     for name, what, details, why in out[key]]  # fmt: skip
    text = "\n".join(text) + "\n"
    if report_file:
        pathlib.Path(report_file).write_text(text)
    print(text)
    return 1 if out["new"] or out["ffmpeg"] or not compared else 0
