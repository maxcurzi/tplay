# Regression suite

Plays about 380 media files in 577 ways, and compares what is seen and heard with an
older version of tplay. It answers one question: does a change make anything worse for
someone who watches and listens?

```bash
cargo build --release
python3 tests/regression/run.py check target/release/tplay report.md --ffmpeg --without=he-aac
```

`--ffmpeg` says that this tplay has FFmpeg built in, so every format has to play. `report.md` lists every case that differs, and how. The first run makes the clips
(in `target/corpus`, about 5 minutes). Playing them takes about 12 minutes with four
processor cores. Parts of it can be played too:

```bash
python3 tests/regression/run.py play target/release/tplay /tmp/new.json 'jumps/*'
python3 tests/regression/run.py compare tests/regression/baseline.json.xz /tmp/new.json
```

Where the pure-Rust player stands is in [parity/](parity/README.md), with a page that plays
both versions side by side. How PR 91 (mpv removed, FFmpeg kept) compares with 0.14 is in
[pr-91.md](pr-91.md).

## What it needs

Linux, and on Ubuntu 24.04:

```bash
sudo apt-get install -y ffmpeg pulseaudio pulseaudio-utils libasound2-plugins python3-numpy mkvtoolnix \
    gpac mencoder mjpegtools fdkaac webp libavif-bin libjxl-tools imagemagick lame vorbis-tools opus-tools flac
```

`check` fails if a clip can't be made, as its cases would go unnoticed otherwise. Where that
is to be expected, name them: the HE-AAC clips need an fdk-aac that can make them, and Ubuntu's
can't, so there it takes `--without=he-aac`.

## How it knows

- The picture of each clip says its own time, in black and white blocks, next to
  colors and grays that are known (`pattern.py`). The sound does the same: a tone on
  the left rises with the time, and a steady one on the right tells the tracks apart.
- `watch.py` runs tplay in a terminal of its own, with a sound device of its own. It
  reads the pictures that tplay hands to the terminal (pixel mode), or what the
  characters on the screen show (the other modes), and it records the sound. So
  nothing depends on what tplay says about itself, or on how it is built.
- `compare.py` puts two runs side by side: is picture and sound there, at the right
  time, in step with each other, as sharp, in the same colors, as loud, and with the
  same subtitles? Where the right answer is known, being closer to it is never worse.

| | Counts as different |
| --- | --- |
| Position of picture or sound | 0.3 s, or 0.45 s when keys are pressed |
| Sound against picture | 0.1 s more than before |
| Sharpness (PSNR) | 3 dB, 1.5 dB for very clean pictures, 5 dB for characters |
| Colors | 6 of 255, on average |
| Loudness | 2 dB |
| Characters, in text modes | 35 % that look different |

## The files

| | |
| --- | --- |
| `corpus.py` | The clips, and how to make them. |
| `cases.py` | What is played, with which options and keys. |
| `sources.py` | Links, pipes, live streams, and a stand-in for yt-dlp. |
| `show.py`, `show.html`, `examples.json` | A page with recordings of two versions, side by side. |
| `gallery.py`, `gallery.html` | A page with a recording and measurements of every case, for two versions. |
| `pr-91.json` | What was found out about the cases that differ in PR 91 (mpv removed, FFmpeg kept), for its page. |
| `pr-91.md` | The results of PR 91, made by `gallery.py summary`. |
| `parity/` | How far the pure-Rust player is from 0.14. |
| `baseline.json.xz` | What tplay 0.14 with mpv and FFmpeg showed and played (commit f6d0ce3). |
| `accepted.json` | Differences that are known, and why. |

An entry with `"needs ffmpeg": true` in `accepted.json` is something that only a tplay
with FFmpeg built in can play. These are gaps, and `check` fails as long as there are any;
the report lists them apart from the bugs. Until they are filled, tplay has to say that
it needs FFmpeg. With `check … --ffmpeg` they have to play.

After a change that is meant to be seen or heard, name it in `accepted.json`. New cases
have to be played with the old version too, to add them to the baseline:

```bash
python3 -c "import lzma; print(lzma.open('tests/regression/baseline.json.xz').read().decode())" > /tmp/old.json
python3 tests/regression/run.py play path/to/old/tplay /tmp/old.json 'new-case*'
python3 tests/regression/run.py baseline /tmp/old.json
```

0.14 played against its own baseline comes out the same, here and on GitHub's computers. A
case that doesn't always go the same way (jumps with a slow server) has both ways in the
baseline. Where 0.14 lands after a jump in a .ts is different each time, so that isn't
compared: only that it plays, with sound. `check` plays what differs up to three times
before it reports it.

## What it can't tell

- Whether a real sound card, Bluetooth headphones or a webcam work.
- How a real terminal draws what tplay sends.
- Whether YouTube works today: a stand-in for yt-dlp gives the links.
- Anything about macOS and Windows. (`tests/playback.py` runs there.)
- What only shows with heavy footage. The clips are simple, so that they can be read.
- A single bad picture between two looks: how a picture looks is checked once a second.
