# Playing more formats with FFmpeg

`tplay` reads and decodes the common formats itself, in Rust. For the rest it can use
[FFmpeg](https://ffmpeg.org). That is decided when `tplay` is built: **installing FFmpeg
alone changes nothing. `tplay` has to be installed again with the `ffmpeg` feature.**

You need this if `tplay` says that something "needs tplay with FFmpeg":

| | Plays by itself | Needs FFmpeg |
|---|---|---|
| Files | MP4, MOV, MKV, WebM, Ogg, MP3, AAC, FLAC, WAV, AIFF, CAF, GIF, WebP, common images | AVI, MPEG-TS, MPEG, VOB, FLV, WMV, WMA, MXF, RealMedia, AU, raw AC-3 and DTS, less common images (AVIF, JPEG 2000, TGA, ...) |
| Video | H.264, H.265, VP9, AV1, MJPEG | MPEG-1, MPEG-2, MPEG-4 (DivX, Xvid), VP8, Theora, ProRes, DNxHD, Windows Media, 4:2:2, 4:4:4 and lossless H.264, 4:2:2 H.265 |
| Sound | AAC, MP3, MP2, Opus, Vorbis, FLAC, ALAC, PCM, ADPCM | AC-3, E-AC-3, DTS, TrueHD, WMA, WavPack, Speex, AMR |
| Streams | HTTP(S) | HLS (`.m3u8`), DASH (`.mpd`), RTSP, RTMP, SRT, UDP, TCP, RTP, MMS |

What `tplay` can play by itself is still played without FFmpeg.

## Linux (Debian, Ubuntu)

```bash
sudo apt install libssl-dev libasound2-dev pkg-config clang ffmpeg libavfilter-dev libavdevice-dev libavformat-dev libavcodec-dev libswscale-dev libswresample-dev
cargo install tplay --features ffmpeg --force
```

Other distributions need the same: `clang`, `pkg-config`, and the development files of
FFmpeg, OpenSSL and ALSA.

## macOS (Homebrew)

```bash
brew install pkg-config cmake ffmpeg
export PKG_CONFIG_PATH="$(brew --prefix)/lib/pkgconfig:$(brew --prefix)/share/pkgconfig:$(brew --prefix ffmpeg)/lib/pkgconfig:${PKG_CONFIG_PATH:-}"
cargo install tplay --features ffmpeg --force
```

## Windows

The ready-made `tplay-windows-x64.zip` doesn't have it. Install
[MSYS2](https://www.msys2.org), open **MSYS2 UCRT64**, and run:

```bash
pacman -Syu
pacman -S --needed mingw-w64-ucrt-x86_64-{gcc,rust,clang,pkgconf,ffmpeg,yt-dlp}
export LIBCLANG_PATH="$(cygpath -m /ucrt64/bin)"
export BINDGEN_EXTRA_CLANG_ARGS="-D__IMMINTRIN_H -D__X86INTRIN_H"
cargo install tplay --features ffmpeg --force
```

Then add `C:\msys64\ucrt64\bin` to your Windows `Path`, so that the FFmpeg DLLs are found.
Using WSL with the Linux instructions works as well.

## From a copy of the repository

```bash
cargo build --release --features ffmpeg
```

## In your own program

```toml
[dependencies]
tplay = { version = "*", default-features = false, features = ["ffmpeg"] }
```

Without the feature, `tplay` fails with `MyError::NeedsFfmpeg`. The crate underneath,
`tplay-media`, never uses FFmpeg: it returns `MediaError::Unsupported`, which tells
whether it is the kind of file, the video or the sound that it can't play.

Tested with FFmpeg 6.1, 7.1 and 8.x on Linux, and 9.x on macOS and Windows.
