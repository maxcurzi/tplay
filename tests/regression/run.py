#!/usr/bin/env python3
"""Plays hundreds of files with tplay, and compares what is seen and heard with an older version.

    python3 tests/regression/run.py check TPLAY [REPORT.md] [--ffmpeg] [--without=PART]
    python3 tests/regression/run.py play TPLAY RESULTS.json [case ...]
    python3 tests/regression/run.py compare OLD.json NEW.json [REPORT.md] [--ffmpeg]
    python3 tests/regression/run.py baseline RESULTS.json [MORE.json ...]
    python3 tests/regression/run.py accept RESULTS.json "why" case ...
    python3 tests/regression/run.py list [case ...]

`check` plays everything, plays what differs from baseline.json.xz again, and fails if
it is still worse in a way that accepted.json doesn't name. `--ffmpeg` is for a tplay
that has FFmpeg built in. It also fails if a case could not be played as its clip could
not be made, unless PART chooses the case (like `case`). `baseline` replaces
baseline.json.xz. MORE.json are other runs of the same version: where one went
differently, both ways count as right. `accept` is for differences that are meant: what
the cases did in RESULTS.json counts as right from then on, next to what the old version
did. `case` is a part of a name, or a pattern with `*`.
See README.md in this folder.
"""

import concurrent.futures
import fnmatch
import json
import lzma
import os
import pathlib
import sys
import tempfile
import time

import cases
import corpus

HERE = pathlib.Path(__file__).parent
BASELINE = HERE / "baseline.json.xz"
FOLDER = pathlib.Path(os.environ.get("TPLAY_CORPUS", HERE.parent.parent / "target" / "corpus"))


def fits(name, part):
    return fnmatch.fnmatchcase(name, part) if "*" in part else part in name


def selected(parts):
    every = cases.all_cases()
    names = {case.name for case in every}  # (A whole name chooses only that one.)
    return [case for case in every if not parts or any(case.name == part if part in names else fits(case.name, part) for part in parts)]


def play(tplay, results_file, parts=(), names=None, workers=None):
    """Plays the cases that `parts` or `names` choose. Returns the results: those in the
    file, and the new ones."""
    import sources
    import watch

    chosen = selected(parts) if names is None else [case for case in cases.all_cases() if case.name in names]
    paths, problems = corpus.make(FOLDER.absolute(), sorted({case.clip.name for case in chosen}))
    for name, why in problems.items():
        print(f"not made: {name}: {why}")
    chosen = [case for case in chosen if case.clip.name in paths]
    results_file = pathlib.Path(results_file)
    results = json.loads(results_file.read_text()) if results_file.exists() else {}
    server = watch.SoundServer()
    tplay = pathlib.Path(tplay).resolve()
    started = time.monotonic()

    def one(case):
        clip = case.clip
        image = clip.kind == "image"
        shown = clip.kind != "music" or clip.about.get("cover", False)
        try:
            with sources.offer(case.source, paths[clip.name]) as (what, piped, env):
                return watch.watch(tplay, [*case.arguments, *what], server, keys=case.keys,
                                   seconds=case.seconds, length=clip.length, piped=piped, env=env,
                                   pattern_shown=shown and not (image and clip.about.get("look")),
                                   **case.watching)  # fmt: skip
        except Exception as error:  # noqa: BLE001  (goes into the report)
            return {"harness": repr(error)}

    def note(case, result):
        results[case.name] = result
        done = len(noted) + 1
        noted.append(case.name)
        if done % 25 == 0 or done == len(chosen):
            results_file.write_text(json.dumps(results, default=float))
            print(f"{done} of {len(chosen)} ({time.monotonic() - started:.0f} s)", flush=True)

    noted = []
    try:
        workers = workers or int(os.environ.get("TPLAY_WORKERS", 2 * (os.cpu_count() or 2)))
        with concurrent.futures.ThreadPoolExecutor(workers) as pool:
            together = [case for case in chosen if not case.alone]
            for case, result in zip(together, pool.map(one, together)):
                note(case, result)
        for case in chosen:
            if case.alone:  # heavy: what counts is whether it keeps up
                note(case, one(case))
    finally:
        server.close()
    broken = [name for name in noted if "harness" in results[name]]
    for name in broken:
        print(f"could not be played here: {name}: {results[name]['harness']}")
    return results


def check(tplay, report=None, ffmpeg=False, without=()):
    import compare

    old = compare.load(BASELINE)
    FOLDER.parent.mkdir(parents=True, exist_ok=True)
    by_name = {case.name: case for case in cases.all_cases()}
    once = []
    # (Its own while it runs: another check may be playing another tplay.)
    with tempfile.TemporaryDirectory(prefix="regression-", dir=FOLDER.parent) as folder:
        results_file = pathlib.Path(folder) / "regression.json"
        new = play(tplay, results_file)
        # What differs only once was the computer being busy. (But that is no reason to crash.)
        for _ in range(2):
            suspects = [name for name in compare.unexpected(old, new, ffmpeg) if not compare.crashed(new[name])]
            if not suspects:
                break
            print(f"again, on their own: {len(suspects)} cases")
            first = {name: new[name] for name in suspects}
            again = play(tplay, results_file, names=suspects, workers=2)
            still = set(compare.unexpected(old, again, ffmpeg))
            new = again | {name: first[name] for name in still & set(first) if not compare.crashed(again[name])}
            for name in suspects:
                if name not in still:
                    once += [(name, finding) for finding in compare.failures(by_name[name], old, first, ffmpeg)]
        results_file.write_text(json.dumps(new, default=float))
        results_file.replace(FOLDER.parent / "regression.json")
    missing = [name for name in by_name if name not in new and not any(fits(name, part) for part in without)]
    return compare.main(old, new, report, ffmpeg, missing, once)


def save_baseline(kept):
    data = json.dumps(kept, separators=(",", ":"), default=float).encode()
    with corpus.whole(BASELINE) as part:
        part.write_bytes(lzma.compress(data, preset=9 | lzma.PRESET_EXTREME))


def accept(results, why, parts):
    import compare

    old, new, entries = compare.load(BASELINE), compare.load(results), json.loads(compare.ACCEPTED.read_text())
    names = [case.name for case in selected(parts) if case.name in new]
    if not parts or not names:
        sys.exit("Which cases?")
    for name in names:
        if "harness" in new[name] or compare.failed(new[name]):
            sys.exit(f"{name} did not play")
        old[compare.accepted_run(name)] = new[name]
    for entry in entries:
        if "recorded" in entry:
            entry["recorded"] = [name for name in entry["recorded"] if name not in names]
    entries = [entry for entry in entries if entry.get("recorded") != []]
    same = next((entry for entry in entries if entry["why"] == why and "recorded" in entry), None)
    if same:
        same["recorded"] = sorted({*same["recorded"], *names})
    else:
        entries.append({"why": why, "recorded": names})
    save_baseline(old)
    # (One line for each part of an entry.)
    parts = [
        ",\n".join(f"    {json.dumps(key)}: {json.dumps(value, ensure_ascii=False)}" for key, value in entry.items()) for entry in entries
    ]
    compare.ACCEPTED.write_text("[\n" + ",\n".join(f"  {{\n{part}\n  }}" for part in parts) + "\n]\n")
    print(f"accepted: {', '.join(names)}")


def baseline(results, more):
    import compare

    names = {case.name for case in cases.all_cases()}
    loaded = [compare.load(file) for file in (results, *more)]
    for file, seen in zip((results, *more), loaded):
        if broken := [name for name, one in seen.items() if "harness" in one]:
            sys.exit(f"{file}: these could not be checked, play them again: {', '.join(broken)}")
    kept = {name: seen for name, seen in loaded[0].items() if name.split("~")[0] in names}
    for other in loaded[1:]:
        for name in compare.unexpected(kept, other):
            number = next(i for i in range(2, 9) if f"{name}~{i}" not in kept)
            kept[f"{name}~{number}"] = other[name]
            print(f"goes more than one way: {name}")
    before = compare.load(BASELINE) if BASELINE.exists() else {}
    if lost := [name for name in before if name in names and name not in kept]:
        sys.exit(f"The baseline has these, and the new one would not: {', '.join(lost)}")
    kept |= {name: seen for name, seen in before.items() if name.endswith("~accepted") and name.split("~")[0] in names}
    if unknown := sorted(names - set(kept)):
        print(f"without a result: {', '.join(unknown)}")
    save_baseline(kept)


if __name__ == "__main__":
    with_ffmpeg = "--ffmpeg" in sys.argv
    left_out = [argument.removeprefix("--without=") for argument in sys.argv[1:] if argument.startswith("--without=")]
    match [argument for argument in sys.argv[1:] if argument != "--ffmpeg" and not argument.startswith("--without=")]:
        case ["check", tplay, *report]:
            sys.exit(check(tplay, *report, ffmpeg=with_ffmpeg, without=left_out))
        case ["play", tplay, results, *parts]:
            if not parts:  # (Parts are added to what is there.)
                pathlib.Path(results).unlink(missing_ok=True)
            play(tplay, results, parts)
        case ["compare", old, new, *report]:
            import compare

            sys.exit(compare.main(compare.load(old), compare.load(new), *report, ffmpeg=with_ffmpeg))
        case ["baseline", results, *more]:
            baseline(results, more)
        case ["accept", results, why, *parts]:
            accept(results, why, parts)
        case ["list", *parts]:
            for case_ in selected(parts):
                print(case_.name)
        case _:
            sys.exit(__doc__)
