# The GIFs of the README

`record.py` makes them. It plays short clips with `tplay` in a real terminal (kitty, on a screen that isn't shown),
types the keys, and records what is on the screen. Run it again when something in them looks different in a new version:

```bash
cargo build --release && cargo build --release --example play
python3 docs/gifs/record.py target/release <folder with the films>            # all of them
python3 docs/gifs/record.py target/release <folder with the films> subtitles  # or only some
```

It needs Linux with `kitty`, `xvfb`, `ffmpeg` (with its `drawtext` filter) and `gifsicle`, and these files in the folder with the films:

- `big-buck-bunny-1080p-30sec.mp4`, from the npm package `video-media-samples` 1.0.0
- `bigbuckbunny.mp4`, from the Python package `scikit-video` 1.1.11 (in `skvideo/datasets/data`)
- `sintel.mp4`, from the npm package `digital-stream` 0.1.3 (in `dist/browser/samples`): the trailer of Sintel

Which parts of the films are played is in `CLIPS`: change that to show another film. Which keys are typed, and when, is in
`SCENES`. The names of the picture modes in the corner are not tplay's: they are written on the recording (`LABELS`).

Big Buck Bunny is (c) copyright 2008, Blender Foundation, and Sintel (c) copyright Blender Foundation, both
[CC BY 3.0](https://creativecommons.org/licenses/by/3.0/). The clips are cut from them, scaled down and cropped, and the
music got back some high notes. The subtitles are those of Sintel, at the times of the trailer.
