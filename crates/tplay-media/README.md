# tplay-media

Pure-Rust media backend extracted as a workspace crate from [`tplay`](https://github.com/maxcurzi/tplay):

- **Containers:** streaming-aware MKV/WebM and MP4/MOV/fMP4 demuxers (no `SeekFrom::End`, works over pipes and chunked HTTP `Range` requests).
- **Video codecs:** H.264 (`rusty_h264-decoder`), HEVC (`rust_h265`), VP9 (`rusty_vp9`), AV1 (`rusty_av1d`, pure Rust without asm), and MJPEG (`image`), plus YUV-to-RGB conversion (`yuv` + `fast_image_resize`).
- **Audio:** decoding with Symphonia 0.6, `symphonia-opus` and `rusty_aac`, WSOLA pitch-preserving time-stretching (`0.5x..=2.0x`), visualization tap (`AudioTap`), and `cpal` output with a silent wall-clock fallback.
- **Capture (Linux):** pure-Rust V4L2 webcam capture (`MJPG` / `YUYV`) via `libc::ioctl` + `mmap`.

What it can't play fails with `MediaError::Unsupported`, which tells whether it is the kind of file, the video codec or the sound codec, and names it. `tplay` built with [its `ffmpeg` feature](https://github.com/maxcurzi/tplay/blob/main/docs/ffmpeg.md) plays most of that.

Licensed under the [MIT License](LICENSE).
