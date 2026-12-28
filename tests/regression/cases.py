"""What is played, and which keys are pressed: a list of cases.

Every clip of corpus.py is played from start to end. Longer ones are played again
with keys pressed at set times, and some as links, live streams and pipes.
"""

import corpus

RIGHT, LEFT, UP, DOWN = b"\x1b[C", b"\x1b[D", b"\x1b[A", b"\x1b[B"


class Case:
    def __init__(self, name, clip, arguments=(), keys=(), seconds=None, source="file", alone=False, **watching):
        self.name, self.clip, self.source, self.alone = name, corpus.CLIPS[clip], source, alone
        self.arguments, self.keys, self.watching = list(arguments), list(keys), watching
        self.seconds = seconds or self.clip.length + 4


def every_clip():
    for name, clip in corpus.CLIPS.items():
        if name.startswith("long/"):
            continue
        keys, arguments = [], ["-x"]
        if name.startswith("subtitles/"):
            keys = [(0.1, b"C")]
            if clip.about.get("subtitles", 1) > 1:  # to the next track, and on
                keys += [(clip.length * at, b"c") for at in (0.38, 0.72)]
        if clip.kind == "image":
            arguments = []
        yield Case(name, name, arguments, keys, seconds=3 if clip.kind == "image" else None,
                   alone=clip.about.get("alone", False))  # fmt: skip


# For clips of 60 seconds. Between the keys there is time to see what they did.
JUMPS = [(2, RIGHT), (4, b"l"), (6, LEFT), (8, b"j"), (10, b"%"), (12, b"("), (14, b"!"), (16, LEFT), (16.1, LEFT),
         (16.2, LEFT), (18, RIGHT), (18.1, RIGHT), (18.2, RIGHT)]  # fmt: skip
SOUND = [(2, DOWN), (2.05, DOWN), (2.1, DOWN), (2.15, DOWN), (4, UP), (4.05, UP), (6, b"m"), (7.5, b"m"), (9, b"]"),
         (11, b"]"), (13, b"\\"), (15, b"["), (17, b"["), (19, b"\\"), (20.5, b"."), (22, b","), (22.05, b",")]  # fmt: skip
PAUSES = [(2, b" "), (3.5, RIGHT), (5, b" "), (7, b"("), (9, b"l"), (12, LEFT), (15, b"q")]


def controls():
    for name, clip in corpus.CLIPS.items():
        if name.startswith("long/"):
            yield Case(f"jumps/{name[5:]}", name, keys=JUMPS, seconds=20.5)
            yield Case(f"speed-and-volume/{name[5:]}", name, keys=SOUND, seconds=24)
            yield Case(f"pauses-and-end/{name[5:]}", name, keys=PAUSES, seconds=20)
    h264, mkv, webm = "container/mp4-index-last.mp4", "container/matroska.mkv", "vp9/profile0.webm"
    music = "music/mp3-cbr.mp3"
    for name in (h264, mkv, webm, "container/transport.ts", "container/mp4-fragmented.mp4", music, "music/flac.flac",
                 "image/gif-moving.gif", "time/video-only.mp4"):  # fmt: skip
        yield Case(f"loop/{name}", name, ["-l"], seconds=14)
    for name in (h264, webm, music):
        yield Case(f"stays-at-the-end/{name}", name, keys=[(8, LEFT)], seconds=12)
        yield Case(f"loop-after-a-jump/{name}", name, ["-l"], keys=[(1, RIGHT)], seconds=7)
    for name in ("long/h264.mp4", "long/h264.mkv", "long/mp3.mp3"):
        # As the keyboard repeats it: to the middle, and past the end.
        for times in (6, 14):
            yield Case(f"held-key/{times}-times/{name}", name, keys=[(2 + i * 0.033, RIGHT) for i in range(times)], seconds=6)
    # Headphones that play the sound late, and say so: the picture has to wait for it.
    for name in (h264, mkv, webm):
        yield Case(f"sound-delay/400-ms/{name}", name, ["-x"], delay=0.4)
    yield Case("sound-delay/200-ms-and-jumps", "long/h264.mp4", keys=[(3, RIGHT), (6, LEFT)], seconds=10, delay=0.2)
    # Speeds beyond the limits, and the volume at its limits.
    yield Case("speed/fastest", "long/h264.mp4", keys=[(1 + i / 20, b"]") for i in range(8)], seconds=8)
    yield Case("speed/slowest", "long/h264.mp4", keys=[(1 + i / 20, b"[") for i in range(8)], seconds=8)
    yield Case("speed/jump-at-double-speed", "long/h264.mp4", keys=[(1 + i / 20, b"]") for i in range(4)] + [(4, b"l")], seconds=8)
    yield Case("volume/silent", "long/h264.mp4", keys=[(1 + i / 30, DOWN) for i in range(25)] + [(4, UP), (4.1, UP)], seconds=7)
    yield Case("volume/loudest", "long/h264.mp4", keys=[(1 + i / 30, UP) for i in range(15)], seconds=5)
    yield Case("volume/muted-and-jump", "long/h264.mp4", keys=[(1, b"m"), (2, b"l"), (4, b"m")], seconds=6)
    for name in ("subtitles/long.mkv", "subtitles/long.mp4"):
        # (The last one well between two lines: which of them it hides must not depend on where a jump lands.)
        yield Case(f"subtitles-and-jumps/{name[10:]}", name, seconds=18, keys=[
            (1, b"C"), (4.6, b"c"), (6.2, RIGHT), (8.2, LEFT), (10.4, b"l"), (13.4, b" "), (13.8, b"c"), (14.8, b" "),
            (15.5, b"C")])  # fmt: skip
        # In the middle of a line that is shown.
        yield Case(f"subtitles-jump-into-a-line/{name[10:]}", name, keys=[(0.5, b"C"), (3.4, b"l")], seconds=6)


def looks():
    """Every way to draw, with characters."""
    h264, vp9 = "container/mp4-index-last.mp4", "vp9/profile0.webm"
    for mode in range(10):
        yield Case(f"mode/{mode}", h264, ["-m", mode], pixels=False, seconds=4)
    for mode in (3, 5):
        yield Case(f"mode/{mode}-vp9", vp9, ["-m", mode], pixels=False, seconds=4)
        yield Case(f"mode/{mode}-720p", "size/720p-h264.mp4", ["-m", mode], pixels=False, seconds=4)
    for name, options in {"gray": ["-g", "-m", 3], "smooth": ["--smooth", "-m", 4],
                          "frame-skip": ["-a", "-m", 3], "exact-colors": ["--exact-colors", "-m", 3],
                          "own-characters": ["-c", " .:-=+*#%@"], "fps-10": ["--fps", 10, "-m", 3]}.items():  # fmt: skip
        yield Case(f"option/{name}", h264, options, pixels=False, seconds=4)
    yield Case("option/stretched", "size/tall-h264.mp4", ["-s", "-m", 4], pixels=False, seconds=4)
    yield Case("key/modes-in-turn", "long/h264.mp4", keys=[(0.5 + i * 1.5, str(i).encode()) for i in range(10)], pixels=False, seconds=16)
    yield Case("key/gray-on-and-off", h264, ["-m", 4], keys=[(1.5, b"g"), (3.5, b"g")], pixels=False, seconds=5)
    yield Case("key/mode-while-paused", h264, ["-m", 3], keys=[(1, b" "), (2, b"4"), (3, b"g"), (4, b" ")], pixels=False, seconds=6)
    yield Case("terminal/resized", h264, ["-m", 3], keys=[(1.5, (120, 40)), (3, (40, 10))], pixels=False, seconds=5)
    yield Case("terminal/large", h264, ["-m", 5], pixels=False, seconds=4, size=(200, 50))
    yield Case("terminal/tall-video", "size/tall-h264.mp4", ["-m", 4], pixels=False, seconds=4)
    yield Case("terminal/wide-video", "size/wide-h264.mp4", ["-m", 4], pixels=False, seconds=4)
    for key, name in ((b"q", "q"), (b"\x1b", "escape"), (b"\x03", "ctrl-c")):
        yield Case(f"quit/{name}", h264, keys=[(2, key)], seconds=6)
        yield Case(f"quit/{name}-in-music", "music/mp3-cbr.mp3", keys=[(2, key)], seconds=6)
        yield Case(f"quit/{name}-while-paused", h264, keys=[(1, b" "), (2, key)], seconds=6)


def sources():
    for name in ("container/mp4-index-last.mp4", "container/mp4-index-first.mp4", "container/mp4-fragmented.mp4",
                 "container/matroska.mkv", "container/transport.ts", "vp9/profile0.webm", "music/mp3-cbr.mp3",
                 "music/flac.flac", "music/vorbis.ogg", "music/aac.m4a", "image/png.png", "image/gif-moving.gif",
                 "mpeg4/xvid.avi", "subtitles/srt.mkv"):  # fmt: skip
        keys = [(0.1, b"C")] if name.startswith("subtitles") else []
        short = 3 if name.startswith("image") else None
        for source in ("http", "http-no-ranges", "pipe", "named-pipe"):
            arguments = [] if short else ["-x"]
            yield Case(f"{source}/{name}", name, arguments, keys, source=source, seconds=short)
    for name in ("long/h264.mp4", "long/h264.mkv", "long/vp9.webm", "long/h264-fragmented.mp4", "long/mp3.mp3"):
        for source in ("http", "http-slow", "pipe"):
            yield Case(f"{source}-jumps/{name[5:]}", name, keys=JUMPS, seconds=20.5, source=source)
    h264 = "container/mp4-index-last.mp4"
    for source in ("hls", "hls-fmp4", "dash", "udp", "tcp", "srt", "rtmp"):
        yield Case(f"live/{source}", h264, ["-x"], source=source, seconds=12)
    yield Case("http-breaks-off/h264.mp4", "long/h264.mp4", source="http-breaks-off", seconds=15)
    yield Case("http-404/h264.mp4", h264, source="http-404", seconds=6)
    # What yt-dlp makes of a YouTube link (a program that stands in for it here).
    yield Case("youtube/h264-and-aac", h264, ["-x", "-b", "none"], source="youtube", seconds=10)
    yield Case("youtube/vp9-and-opus", "vp9/profile0.webm", ["-x", "-b", "none"], source="youtube", seconds=10)
    yield Case("youtube/muxed", h264, ["-x", "-b", "none"], source="youtube-muxed", seconds=10)
    yield Case("youtube/live", h264, ["-x", "-b", "none"], source="youtube-live", seconds=12)
    yield Case("youtube/jumps", "long/h264.mp4", ["-b", "none"], JUMPS, source="youtube", seconds=20.5)


def all_cases():
    cases = [*every_clip(), *controls(), *looks(), *sources()]
    names = [case.name for case in cases]
    assert len(set(names)) == len(names), [name for name in names if names.count(name) > 1]
    return cases
