# Parity of the pure-Rust player with tplay 0.14

PR 87 replaces mpv and FFmpeg with a player written in Rust. It is paused (26 December 2026), and it
isn't merged unless it is on par with tplay 0.14, the version with mpv and FFmpeg. A build with FFmpeg
doesn't count for that: parity is measured with the standard build. This is what it would take.

On par means that this passes, without new entries in `accepted.json` that hide a loss:

```bash
cargo build --release
python3 tests/regression/run.py check target/release/tplay report.md
```

## Where it stands

Tested on 26 December 2026: PR 87 at 249e914, against main at f6d0ce3 (0.14), on Linux.

| | Standard build | With FFmpeg |
| --- | --- | --- |
| Checks | 577 | 577 |
| Worse or different | 91 | 118 |
| Missing: plays only with FFmpeg | 118 | 0 |
| The same | 313 | 403 |
| Better, or changed on purpose | 45 | 45 |
| Fails in both | 10 | 11 |

[report.html](report.html) shows it: recordings of both versions side by side, to play and to listen
to, and a map of all checks with what differs in each. It is one file. Download it and open it in a
browser, as GitHub shows only its source.

To make it again for a newer version (with Pillow, `sudo apt install python3-pil`, on top of what
the [suite](../README.md) needs):

```bash
python3 tests/regression/run.py play path/to/new/tplay /tmp/new.json
python3 tests/regression/show.py path/to/old/tplay path/to/new/tplay \
    tests/regression/baseline.json.xz /tmp/new.json tests/regression/parity/report.html \
    --old-name "0.14 with mpv" --new-name "pure Rust, PR 87" --note "Tested on ... at commit ..."
```

It is about 6 MB, so replace it only when there is something to show.

# What is missing

118 checks play only with FFmpeg built in. (An error message has to name FFmpeg as long as that is so.
At 249e914, 84 of these checks don't get such a message.)

- **No decoder for this video without FFmpeg:** `h264/lossless.mp4`, `h264/high422.mkv`, `h264/high422-10bit.mkv`, `h264/high444.mkv`, `h264/rgb.mkv`, `h264/gray.mkv`, `h265/422.mkv`, `vp8/*`, `mpeg1/*`, `mpeg2/*`, `mpeg4/*`, `msmpeg4/*`, `wmv/*`, `h263/*`, `prores/*`, `dnxhd/*`, `lossless/*`, `old/*`, `other/jpeg2000.mkv`, `other/dirac.mkv`, `other/cineform.mov`, `other/hap.mov`, `other/snow.mkv`, `size/odd.mkv`, `*/mpeg4/xvid.avi`, `*/mpeg4.avi`.
- **Can't read this kind of file without FFmpeg:** `h264/annexb.ts`, `h264/raw.h264`, `h265/raw.h265`, `mjpeg/camera.avi`, `container/transport.ts`, `*/container/transport.ts`, `container/bluray.m2ts`, `container/h265.ts`, `container/program.vob`, `container/flash-h264.flv`, `container/h264.avi`, `container/openDML.avi`, `container/by-mencoder.avi`, `container/h264.asf`, `container/broadcast.mxf`, `container/edit.nut`, `container/tivo.wtv`, `container/*.ivf`, `container/real.rm`, `size/changes-midway.ts`, `time/starts-late.ts`, `*/h264.ts`.
- **No decoder for this sound without FFmpeg:** `sound/ac3.mkv`, `sound/ac3-5.1.mp4`, `sound/eac3.*`, `sound/dts.mkv`, `sound/truehd.mkv`, `sound/wavpack.mkv`, `sound/tta.mkv`, `container/by-mkvmerge-header-stripping.mkv`.
- **Plays the next track, as there is no AC-3 decoder without FFmpeg:** `sound-tracks/ac3-then-aac.mkv`.
- **Can't read this kind of music without FFmpeg:** `music/speex.spx`, `music/wave64.w64`, `music/sun.au`, `music/wma-*`, `music/wavpack.wv`, `music/true-audio.tta`, `music/ac3.ac3`, `music/eac3.eac3`, `music/dts.dts`, `music/truehd.thd`, `music/gsm.gsm`, `music/g722.g722`, `music/real.ra`.
- **Can't read this kind of image without FFmpeg:** `image/tga.tga`, `image/jpeg2000.jp2`, `image/jpeg-xl.jxl`, `image/dpx.dpx`, `image/pcx.pcx`, `image/sun.ras`, `image/svg.svg`.
- **Live streams need FFmpeg:** `live/*`, `youtube/live`.

# What is worse

23 problems are behind the 91 and 118 checks. The clip of each case is made by `corpus.py`, and its keys are in
`cases.py`. Below, `V` stands for `-c:v libx264 -preset veryfast -pix_fmt yuv420p`, and `A` for `-c:a aac -b:a 128k`.

## A. Playback stops, or there is no sound

1. **MP4 with AAC exits with an error when the sound is rewound after its end.**
   `audio read error: malformed stream: isomp4: no atom pending read`, exit code 1.
   Clip: 6 s, `V A` to .mp4 (also fragmented: `-g 25 -movflags +frag_keyframe+empty_moov+default_base_moof`).
   `tplay -l clip.mp4`: dies when the second round starts. `tplay clip.mp4`, then ← after the end: the same.
   tplay 0.14: loops, and stays at the end. Both builds.
   Cases: `loop/container/mp4-index-last.mp4`, `loop/container/mp4-fragmented.mp4`,
   `stays-at-the-end/container/mp4-index-last.mp4`, `pauses-and-end/h264-fragmented.mp4`.
2. **MKV and WebM: silence after a jump**, for up to 2.5 s when there is a keyframe every 5 s. The picture is right.
   The sound seems to start only at the next cue or cluster.
   Clip: 60 s, `V A` to .mkv. Keys: → at 2 s, l at 4 s, ← at 6 s, and so on. H.265, VP9, FLAC, Vorbis and Opus
   do the same, over http and a pipe too, and after a jump while paused. Both builds. tplay 0.14: sound right after the jump.
   Cases: `jumps/*.mkv`, `jumps/vp9.webm`, `http-jumps/*`, `pipe-jumps/*`, `subtitles-and-jumps/long.mkv`.
   Without cues (`-live 1`, `jumps/h264-no-cues.mkv`) the sound never comes back after the first jump backwards.
3. **`-l` with WebM: silent from the second round on.** `loop/vp9/profile0.webm`. Both builds.
4. **5.1 and 7.1 AAC have no sound** in the default build ("aac too complex"). `-ac 6 -c:a aac`, .mp4 and .mkv.
   Cases: `sound/aac-5.1.mp4`, `sound/aac-7.1.mkv`. This is common in films.
5. **One damaged spot ends playback.** `audio decode error: unexpected end of bitstream`: errors other than
   `DecodeError` in `decode_one_packet` (audio/player.rs) are fatal at once. tplay 0.14: goes on after a glitch.
   Cases: `broken/wrong-bits.mp4`, `broken/wrong-bits.mkv`, `broken/zeros-in-the-middle.mkv` (both builds),
   `broken/cut-off.mp4` (exits after 0.2 s; before 3.5 s were played). `broken/cut-off.mkv` and `.webm` play
   without sound in the default build ("mkv: missing segment element"). A sound error shouldn't end the video either.
6. **The FFmpeg build still can't play many AVI, MPG, VOB, FLV and TS files that it should.** The sound is probed
   first, something in the file passes for MP3, and it ends with `too many corrupt audio packets`,
   `unexpected end of bitstream`, or exits with 0 and shows nothing. It depends on the data, so
   `container/transport.ts` plays and `jumps/h264.ts` doesn't.
   Cases: `mpeg4/xvid.avi`, `mpeg4/divx-b-frames.avi`, `msmpeg4/*`, `old/dv.avi`, `container/h264.avi`,
   `container/by-mencoder.avi`, `lossless/utvideo.avi`, `mpeg1/plain.mpg`, `mpeg2/broadcast.ts`,
   `container/program.vob`, `h263/flash.flv`, `jumps/h264.ts`, `jumps/mpeg4.avi`, `music/sun.au`, `music/dts.dts`.
   The default build shows the same misleading errors instead of naming the kind of file.
7. **MP4 fragments without `tfdt`: ends after 1.2 s of 6 s.** `V -g 25 A`, then `MP4Box -frag 1000 -add in.mp4 -new out.mp4`.
   Their time should go on from the fragment before. `container/by-mp4box-fragments.mp4`. Both builds.
8. **MKV with zlib-compressed tracks is refused.** `mkvmerge --compression 0:zlib --compression 1:zlib`.
   Default build: "unsupported video codec"; FFmpeg build: "aac: predictor data". `container/by-mkvmerge-zlib.mkv`.
9. **Theora (.ogv, .ogg): sound with moving bars, and no picture and no message.** Both builds, so the FFmpeg one
   doesn't get to it. `theora/plain.ogv`, `container/theora.ogg`.

## B. Something wrong is shown or played

10. **MP4 with a fragment for each frame: the picture runs at half speed**, the sound doesn't.
    `V A -movflags +frag_every_frame+empty_moov`. `container/mp4-fragmented-each-frame.mp4`: ends at 9.2 s instead of
    6 s. (0.14 was wrong as well: twice as fast.)
11. **WebVTT subtitles in MKV and WebM don't show.** `-c:s webvtt`. `subtitles/webvtt.mkv`, `.webm`. Both builds.
12. **The default sound track is ignored.** `-disposition:a:0 0 -disposition:a:1 default`: plays the first one.
    `sound-tracks/second-is-default.mkv`. The FFmpeg build also skips a first AC-3 track that it could play
    (`sound-tracks/ac3-then-aac.mkv`).
13. **24-bit big-endian PCM in .mov is noise.** `-c:a pcm_s24be`. `sound/pcm-24-big-endian.mov`. Both builds.
14. **VP9 stored as RGB has wrong colors.** `-c:v libvpx-vp9` from RGB frames without `-pix_fmt` (gbrp).
    `sound/opus-mono.webm`: off by 73 of 255 on average. Both builds.
15. **No sound for ALAC, mu-law and IMA ADPCM in .mov, and MP3 in .wav is refused** (default build).
    `sound/alac.mov`, `sound/mu-law.mov`, `sound/adpcm-ima.mov`, `music/wav-mp3-inside.wav`.

## C. Slow or broken connections, and pipes

16. **Jumps don't work in piped MP3**: each goes on 0.3 s later instead. tplay 0.14: → from 2 s went to 7 s.
    `pipe-jumps/mp3.mp3`.
17. **The jump keys for a part of the film (`%`, `(`, `!`) do nothing in a fragmented MP4 over http or a pipe.**
    `http-jumps/h264-fragmented.mp4`, `pipe-jumps/h264-fragmented.mp4`. Probably the length isn't known.
18. **Slow server (`http-slow-jumps/h264.mkv`): about 2 s to a new picture after a jump, and mostly no sound.** tplay 0.14: under 1 s
    with sound.
19. **The server is gone for 5 s (`http-breaks-off/h264.mp4`): stands still for about 6 s at 4 s.** tplay 0.14: the
    buffer covered it, nothing was noticed.

## D. Sounds or looks different

20. **5.1 sound is 4 to 6 dB louder** when mixed down to stereo (Opus, Vorbis, FLAC, WAV, and AAC and AC-3 with FFmpeg), which can clip.
21. **The volume keys work on another scale**: 80 % is 3.9 dB louder than before, the most (150 %) is 7 dB quieter, and
    the lowest steps can be heard. mpv used a cubic scale.
22. **HD pictures are less sharp when made smaller** (30 against 34 dB, from 720p up, all codecs).
23. **The delay of the sound device is ignored.** On a device that takes 0.4 s to play what it gets, sound comes 0.35 s after
    the picture; before 0.06 s ahead of it. Without a delay it is 0.06 s late, before 0.08 s ahead. Bluetooth headphones
    often take 0.15 to 0.3 s, so speech would be visibly late. mpv asked the device; audio/output.rs doesn't (cpal gives
    `OutputCallbackInfo::timestamp()`: playback minus callback). New cases: `sound-delay/*`.

## Better than before (no need to do anything)

Subtitles over http, from pipes, in fragmented MP4 and in files without sound; sound that starts late or ends early;
looping after a jump; ← after the end (except for item 1); full-range VP9 colors.
