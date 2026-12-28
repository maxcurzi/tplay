# The GIFs of the README

`record.py` makes them. It plays short clips with `tplay` in a real terminal (kitty, on a screen that isn't shown),
types the keys, and records what is on the screen. Run it again when something in them looks different in a new version:

```bash
cargo build --release && cargo build --release --example play
python3 docs/gifs/record.py target/release <folder with the film>            # all of them
python3 docs/gifs/record.py target/release <folder with the film> subtitles  # or only some
```

It needs Linux with `kitty`, `xvfb`, `ffmpeg` and `gifsicle`, and these two files in the folder with the film:

- `big-buck-bunny-1080p-30sec.mp4`, from the npm package `video-media-samples` 1.0.0
- `bigbuckbunny.mp4`, from the Python package `scikit-video` 1.1.11 (in `skvideo/datasets/data`)

What is played, which keys are typed and when is in `SCENES`. The names of the picture modes in the corner are not
tplay's: they are written on the recording (`LABELS`).

Big Buck Bunny is (c) copyright 2008, Blender Foundation, [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/).
The clips are cut from it, scaled down and, for the music, given back some high notes. The subtitles are made up.
