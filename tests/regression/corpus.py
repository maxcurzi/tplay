"""The media to play: every kind of file that tplay has been able to play so far.

`python3 tests/regression/corpus.py FOLDER [part of a name ...]` makes them. All of them
show the test pattern (pattern.py). Clips that a program can't make here (it isn't
installed, or lacks an encoder) are left out, and `run.py` says which.
"""

import concurrent.futures
import contextlib
import fcntl
import os
import pathlib
import shutil
import struct
import subprocess
import sys
import threading

import pattern

FFMPEG = os.environ.get("TPLAY_TEST_FFMPEG", "ffmpeg")
SECONDS = 6
CLIPS = {}


@contextlib.contextmanager
def whole(path):
    """Where to write a file, which gets its name only when it is complete."""
    part = path.with_name(f"part-{os.getpid()}-{threading.get_ident()}-{path.name}")
    yield part
    part.replace(path)


class Clip:
    """A file to play. `about` says what matters about it for the comparison:
    kind: video, music, image or broken; length in seconds. If only a part of it is to be
    played, `begins` is where, and `plays` for how long."""

    def __init__(self, name, make, kind="video", length=SECONDS, **about):
        self.name, self.make, self.kind, self.length, self.about = name, make, kind, length, about
        assert name not in CLIPS, name
        CLIPS[name] = self


class Maker:
    """Makes files in a folder."""

    def __init__(self, folder):
        self.folder = pathlib.Path(folder).absolute()
        self.lock = threading.Lock()
        (self.folder / "masters").mkdir(parents=True, exist_ok=True)

    def video(self, width=320, height=180, fps=25, seconds=SECONDS):
        path = self.folder / "masters" / f"{width}x{height}-{fps}-{seconds}.mkv"
        if not path.exists():
            with whole(path) as part:
                pattern.write_video(FFMPEG, part, width, height, fps, seconds)
        return path

    def sound(self, seconds=SECONDS, steady=pattern.STEADY):
        path = self.folder / "masters" / f"{seconds}-{steady:.0f}.wav"
        if not path.exists():
            with whole(path) as part:
                pattern.write_sound(part, seconds, steady)
        return path

    def subtitles(self, kind, name="First", seconds=SECONDS):
        """Texts that say when they are shown: from 1 to 2 s, 3 to 4 s and so on."""
        path = self.folder / "masters" / f"{name}-{seconds}.{kind}"
        lines = []
        for i, start in enumerate(range(1, int(seconds), 2)):
            stop = start + 1
            if kind == "srt":
                lines.append(f"{i + 1}\n{clock(start, ',')} --> {clock(stop, ',')}\n{name} at {start}\n")
            elif kind == "vtt":
                lines.append(f"{clock(start, '.')} --> {clock(stop, '.')}\n{name} at {start}\n")
            else:
                lines.append(f"Dialogue: 0,{clock(start, '.')[1:-1]},{clock(stop, '.')[1:-1]},"
                             f"Default,,0,0,0,,{name} at {start}")  # fmt: skip
        head = {"srt": "", "vtt": "WEBVTT\n\n"}.get(kind, ASS_HEAD)
        with self.lock:  # (Several clips use it.)
            if not path.exists():
                path.write_text(head + "\n".join(lines) + "\n")
        return path

    def run(self, *command):
        subprocess.run([str(part) for part in command], check=True, stdin=subprocess.DEVNULL,
                       stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, cwd=self.folder)  # fmt: skip

    def ffmpeg(self, *arguments):
        self.run(FFMPEG, "-v", "error", "-y", *arguments)


ASS_HEAD = """[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, \
Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, \
MarginV, Encoding
Style: Default,Arial,16,&Hffffff,&Hffffff,&H0,&H0,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,0

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
"""


def clock(seconds, point):
    return f"{int(seconds) // 3600:02}:{int(seconds) // 60 % 60:02}:{int(seconds) % 60:02}{point}{int(seconds * 1000) % 1000:03}"


def clip(name, options="", kind="video", length=SECONDS, sound=True, video=None, **about):
    """One that FFmpeg makes from the masters in one go: `options` come after the inputs
    (0: the picture, 1: the sound)."""
    video = dict(video or {}, seconds=length)

    def make(maker, out):
        inputs = []
        if kind != "music":
            inputs += ["-i", maker.video(**video)]
        if sound:
            inputs += ["-i", maker.sound(length)]
        maker.ffmpeg(*inputs, *options.split(), out)

    Clip(name, make, kind, length, **about)


RECIPE = "2"  # one more whenever a clip that exists is made in another way (and its cases go into the baseline again)
H264 = "-c:v libx264 -preset veryfast -pix_fmt yuv420p"
H265 = "-c:v libx265 -preset ultrafast -x265-params log-level=error -pix_fmt yuv420p"
VP9 = "-c:v libvpx-vp9 -deadline realtime -cpu-used 8 -b:v 1M -pix_fmt yuv420p"
AV1 = "-c:v libsvtav1 -preset 10 -crf 30 -pix_fmt yuv420p"
AAC = "-c:a aac -b:a 128k"

# ------------------------------------------------------------ video: the codecs

clip("h264/baseline.mp4", f"{H264} -profile:v baseline {AAC}")
clip("h264/main.mp4", f"{H264} -profile:v main {AAC}")
clip("h264/high.mp4", f"{H264} -profile:v high {AAC}")
clip("h264/medium-preset.mp4", f"-c:v libx264 -preset medium -pix_fmt yuv420p {AAC}")
clip("h264/slow-many-references.mp4", f"-c:v libx264 -preset slower -refs 16 -bf 8 -b-pyramid normal -pix_fmt yuv420p {AAC}")
clip("h264/cavlc.mp4", f"{H264} -coder 0 {AAC}")
clip("h264/no-deblocking.mp4", f"{H264} -flags -loop {AAC}")
clip("h264/slices.mp4", f"{H264} -x264-params slices=4 {AAC}")
clip("h264/weighted.mp4", f"-c:v libx264 -preset slow -weightp 2 -weightb 1 -vf fade=in:0:50 -pix_fmt yuv420p {AAC}", look="fade")
clip("h264/intra-refresh.mkv", f"{H264} -intra-refresh 1 -g 50 -bf 0 {AAC}")
clip("h264/open-gop.mp4", f"{H264} -g 30 -x264-params open-gop=1:bframes=3 {AAC}")
clip("h264/one-keyframe.mp4", f"{H264} -g 9999 -keyint_min 9999 -sc_threshold 0 {AAC}")
clip("h264/all-keyframes.mp4", f"{H264} -g 1 {AAC}")
clip("h264/constrained-intra.mp4", f"{H264} -x264-params constrained-intra=1 {AAC}")
clip("h264/lossless.mp4", f"-c:v libx264 -qp 0 -preset ultrafast -pix_fmt yuv420p {AAC}")
clip("h264/interlaced.mp4", f"{H264} -flags +ildct+ilme -x264-params tff=1 {AAC}")
clip("h264/interlaced-paff-like.mkv", f"{H264} -flags +ildct+ilme -x264-params bff=1:bframes=0 {AAC}")
clip("h264/pulldown.mkv", f"{H264} -x264-params pic-struct=1:fake-interlaced=1 {AAC}")
clip("h264/high10.mkv", f"-c:v libx264 -preset veryfast -pix_fmt yuv420p10le {AAC}")
clip("h264/high422.mkv", f"-c:v libx264 -preset veryfast -pix_fmt yuv422p {AAC}")
clip("h264/high422-10bit.mkv", f"-c:v libx264 -preset veryfast -pix_fmt yuv422p10le {AAC}")
clip("h264/high444.mkv", f"-c:v libx264 -preset veryfast -pix_fmt yuv444p {AAC}")
clip("h264/rgb.mkv", f"-c:v libx264rgb -preset veryfast {AAC}")
clip("h264/gray.mkv", f"-c:v libx264 -preset veryfast -pix_fmt gray {AAC}")
clip("h264/annexb.ts", f"{H264} {AAC}")
clip("h264/raw.h264", f"-an {H264} -f h264")
clip("h265/main.mp4", f"{H265} {AAC}")
clip("h265/main-hvc1.mp4", f"{H265} -tag:v hvc1 {AAC}")
clip("h265/medium-preset.mkv", f"-c:v libx265 -preset medium -x265-params log-level=error -pix_fmt yuv420p {AAC}")
clip("h265/main10.mp4", f"-c:v libx265 -preset ultrafast -x265-params log-level=error -pix_fmt yuv420p10le {AAC}")
clip("h265/main12.mkv", f"-c:v libx265 -preset ultrafast -x265-params log-level=error -pix_fmt yuv420p12le {AAC}")
clip("h265/422.mkv", f"-c:v libx265 -preset ultrafast -x265-params log-level=error -pix_fmt yuv422p {AAC}")
clip("h265/444.mkv", f"-c:v libx265 -preset ultrafast -x265-params log-level=error -pix_fmt yuv444p {AAC}")
clip("h265/gray.mkv", f"-c:v libx265 -preset ultrafast -x265-params log-level=error -pix_fmt gray {AAC}")
clip("h265/lossless.mkv", f"-c:v libx265 -preset ultrafast -x265-params log-level=error:lossless=1 -pix_fmt yuv420p {AAC}")
clip("h265/slices-wpp.mkv", f"-c:v libx265 -preset fast -x265-params log-level=error:slices=3:wpp=1:pmode=1 -pix_fmt yuv420p {AAC}")
clip("h265/open-gop.mkv", f"-c:v libx265 -preset fast -x265-params log-level=error:open-gop=1:keyint=30:bframes=4 -pix_fmt yuv420p {AAC}")
clip("h265/raw.h265", f"-an {H265} -f hevc")
clip("vp8/plain.webm", "-c:v libvpx -deadline realtime -cpu-used 8 -b:v 1M -c:a libvorbis")
clip("vp8/good.mkv", "-c:v libvpx -deadline good -cpu-used 3 -auto-alt-ref 1 -lag-in-frames 16 -b:v 1M -c:a libopus")
clip("vp8/alpha.webm", "-c:v libvpx -deadline realtime -cpu-used 8 -auto-alt-ref 0 -b:v 1M -pix_fmt yuva420p -c:a libvorbis")
clip("vp9/profile0.webm", f"{VP9} -c:a libopus")
clip("vp9/good-altref.webm", "-c:v libvpx-vp9 -deadline good -cpu-used 4 -auto-alt-ref 1 -lag-in-frames 25 -b:v 1M -pix_fmt yuv420p -c:a libopus")
clip("vp9/tiles.webm", f"{VP9} -tile-columns 2 -frame-parallel 1 -row-mt 1 -c:a libopus", video=dict(width=1024, height=576))
clip("vp9/profile1-444.webm", "-c:v libvpx-vp9 -deadline realtime -cpu-used 8 -b:v 1M -pix_fmt yuv444p -c:a libopus")
clip("vp9/profile1-422.webm", "-c:v libvpx-vp9 -deadline realtime -cpu-used 8 -b:v 1M -pix_fmt yuv422p -c:a libopus")
clip("vp9/profile2-10bit.webm", "-c:v libvpx-vp9 -deadline realtime -cpu-used 8 -b:v 1M -pix_fmt yuv420p10le -c:a libopus")
clip("vp9/profile3.webm", "-c:v libvpx-vp9 -deadline realtime -cpu-used 8 -b:v 1M -pix_fmt yuv444p12le -c:a libopus")
clip("vp9/lossless.webm", "-c:v libvpx-vp9 -lossless 1 -deadline realtime -cpu-used 8 -pix_fmt yuv420p -c:a libopus")
clip("vp9/in-mp4.mp4", f"{VP9} {AAC}")
clip("av1/svt.mp4", f"{AV1} {AAC}")
clip("av1/svt.webm", f"{AV1} -c:a libopus")
clip("av1/svt-10bit.mkv", "-c:v libsvtav1 -preset 10 -crf 30 -pix_fmt yuv420p10le -c:a libopus")
clip("av1/film-grain.mkv", "-c:v libsvtav1 -preset 10 -crf 30 -svtav1-params film-grain=8 -pix_fmt yuv420p -c:a libopus")
clip("av1/aom.mkv", "-c:v libaom-av1 -usage realtime -cpu-used 8 -b:v 1M -pix_fmt yuv420p -c:a libopus")
clip("av1/aom-444.mkv", "-c:v libaom-av1 -usage realtime -cpu-used 8 -b:v 1M -pix_fmt yuv444p -c:a libopus")
clip("mpeg1/plain.mpg", "-c:v mpeg1video -b:v 2M -c:a mp2")
clip("mpeg2/dvd-like.mpg", "-c:v mpeg2video -b:v 3M -c:a ac3 -f vob", video=dict(width=720, height=576))
clip("mpeg2/broadcast.ts", "-c:v mpeg2video -b:v 3M -bf 2 -c:a mp2")
clip("mpeg2/interlaced.mkv", "-c:v mpeg2video -flags +ildct+ilme -b:v 3M -c:a mp2")
clip("mpeg2/422.mkv", "-c:v mpeg2video -pix_fmt yuv422p -b:v 5M -c:a pcm_s16le")
clip("mpeg4/xvid.avi", "-c:v libxvid -b:v 1M -c:a libmp3lame")
clip("mpeg4/divx-b-frames.avi", "-c:v mpeg4 -vtag DX50 -bf 2 -b:v 1M -c:a libmp3lame")
clip("mpeg4/qpel-gmc.mkv", "-c:v mpeg4 -flags +qpel -b:v 1M -c:a aac")
clip("mpeg4/in-mp4.mp4", f"-c:v mpeg4 -b:v 1M {AAC}")
clip("msmpeg4/v2.avi", "-c:v msmpeg4v2 -b:v 1M -c:a libmp3lame")
clip("msmpeg4/v3-divx3.avi", "-c:v msmpeg4 -b:v 1M -c:a libmp3lame")
clip("wmv/7.wmv", "-c:v wmv1 -b:v 1M -c:a wmav1")
clip("wmv/8.wmv", "-c:v wmv2 -b:v 1M -c:a wmav2")
clip("h263/phone.3gp", "-c:v h263 -vf scale=176:144 -b:v 300k -c:a aac")
clip("h263/flash.flv", "-c:v flv -b:v 1M -c:a libmp3lame -ar 44100")
clip("mjpeg/camera.avi", "-c:v mjpeg -q:v 3 -pix_fmt yuvj420p -c:a pcm_s16le")
clip("mjpeg/422.mov", "-c:v mjpeg -q:v 3 -pix_fmt yuvj422p -c:a pcm_s16le")
clip("mjpeg/444.mkv", "-c:v mjpeg -q:v 3 -pix_fmt yuvj444p -c:a pcm_s16le")
clip("theora/plain.ogv", "-c:v libtheora -q:v 8 -c:a libvorbis")
clip("prores/422.mov", "-c:v prores_ks -profile:v 2 -c:a pcm_s16le")
clip("prores/4444.mov", "-c:v prores_ks -profile:v 4 -pix_fmt yuva444p10le -c:a pcm_s24le")
clip("dnxhd/hr.mov", "-c:v dnxhd -profile:v dnxhr_sq -pix_fmt yuv422p -c:a pcm_s16le", video=dict(width=1280, height=720))
clip("lossless/ffv1.mkv", "-c:v ffv1 -c:a flac")
clip("lossless/huffyuv.avi", "-c:v huffyuv -c:a pcm_s16le")
clip("lossless/utvideo.avi", "-c:v utvideo -c:a pcm_s16le")
clip("lossless/raw.avi", "-c:v rawvideo -pix_fmt yuv420p -c:a pcm_s16le")
clip("lossless/raw-rgb.mov", "-c:v rawvideo -pix_fmt rgb24 -c:a pcm_s16be")
clip("lossless/animation-rle.mov", "-c:v qtrle -c:a pcm_s16be")
clip("lossless/png.mov", "-c:v png -c:a pcm_s16le")
clip("lossless/raw.y4m", "-an -pix_fmt yuv420p")
clip("old/cinepak.avi", "-c:v cinepak -c:a pcm_u8")
clip("old/svq1.mov", "-c:v svq1 -b:v 2M -c:a adpcm_ima_qt")
clip("old/flash-screen.flv", "-c:v flashsv -c:a libmp3lame -ar 44100", video=dict(width=320, height=176))
clip("old/h261.mkv", "-c:v h261 -vf scale=352:288 -b:v 1M -c:a pcm_mulaw -ar 8000 -ac 1")
clip("old/dv.avi", "-c:v dvvideo -vf scale=720:576 -pix_fmt yuv420p -c:a pcm_s16le")
clip("other/jpeg2000.mkv", "-c:v jpeg2000 -q:v 3 -c:a flac")
clip("other/dirac.mkv", "-c:v vc2 -pix_fmt yuv422p -c:a flac")
clip("other/cineform.mov", "-c:v cfhd -c:a pcm_s16le", video=dict(width=640, height=368))
clip("other/hap.mov", "-c:v hap -c:a pcm_s16le", video=dict(width=320, height=176))
clip("other/snow.mkv", "-c:v snow -strict -2 -b:v 2M -c:a flac")

# -------------------------------------------------------- video: the containers

clip("container/mp4-index-last.mp4", f"{H264} {AAC}")
clip("container/mp4-index-first.mp4", f"{H264} {AAC} -movflags +faststart")
clip("container/mp4-fragmented.mp4", f"{H264} -g 25 {AAC} -movflags +frag_keyframe+empty_moov+default_base_moof")
clip("container/mp4-fragmented-each-frame.mp4", f"{H264} {AAC} -movflags +frag_every_frame+empty_moov")
clip("container/mp4-dash.mp4", f"{H264} -g 25 {AAC} -movflags +dash+global_sidx+frag_keyframe")
clip("container/quicktime.mov", f"{H264} {AAC}")
clip("container/itunes.m4v", f"{H264} {AAC}")
clip("container/phone.3g2", f"{H264} {AAC}")
clip("container/matroska.mkv", f"{H264} {AAC}")
clip("container/matroska-live.mkv", f"{H264} {AAC} -live 1")
clip("container/webm-live.webm", f"{VP9} -c:a libopus -live 1")
clip("container/transport.ts", f"{H264} {AAC}")
clip("container/bluray.m2ts", f"{H264} -c:a ac3 -mpegts_m2ts_mode 1")
clip("container/h265.ts", f"{H265} {AAC}")
clip("container/program.vob", "-c:v mpeg2video -b:v 3M -c:a mp2 -f vob")
clip("container/flash-h264.flv", f"{H264} {AAC}")
clip("container/h264.avi", f"{H264} -bf 0 -c:a libmp3lame")
clip("container/openDML.avi", "-c:v mpeg4 -b:v 1M -c:a ac3")
clip("container/h264.asf", f"{H264} -c:a wmav2")
clip("container/broadcast.mxf", "-c:v mpeg2video -b:v 5M -c:a pcm_s16le -ar 48000")
clip("container/edit.nut", "-c:v mpeg4 -b:v 1M -c:a pcm_s16le")
clip("container/tivo.wtv", "-c:v mpeg2video -b:v 3M -c:a mp2")
clip("container/av1.ivf", f"-an {AV1}")
clip("container/vp9.ivf", f"-an {VP9}")
clip("container/theora.ogg", "-c:v libtheora -q:v 8 -c:a flac")
clip("container/real.rm", "-c:v rv20 -vf scale=352:288 -b:v 1M -c:a ac3 -ar 44100")


def remuxed(name, options, *command, middle="mp4", **about):
    """Made by FFmpeg, put into its container by another program (`{in}`, `{out}`)."""

    def make(maker, out):
        first = maker.folder / "masters" / f"for-{name.replace('/', '-')}.{middle}"
        maker.ffmpeg("-i", maker.video(), "-i", maker.sound(), *options.split(), first)
        maker.run(*(str(part).replace("{in}", str(first)).replace("{out}", str(out)) for part in command))

    Clip(name, make, **about)


remuxed("container/by-mkvmerge.mkv", f"{H264} {AAC}", "mkvmerge", "-o", "{out}", "{in}")
remuxed("container/by-mkvmerge-no-cues.mkv", f"{H264} {AAC}", "mkvmerge", "--no-cues", "-o", "{out}", "{in}")
remuxed("container/by-mkvmerge-no-lacing.mkv", f"{H264} -c:a libmp3lame", "mkvmerge", "--disable-lacing", "-o", "{out}", "{in}")
remuxed("container/by-mkvmerge-zlib.mkv", f"{H264} {AAC}", "mkvmerge", "--compression", "0:zlib", "--compression", "1:zlib", "-o", "{out}", "{in}")
remuxed("container/by-mkvmerge-header-stripping.mkv", f"{H264} -c:a ac3", "mkvmerge", "--engage", "all_i_slices_are_key_frames", "-o", "{out}", "{in}")
remuxed("container/by-mkvmerge-vp9.webm", f"{VP9} -c:a libopus", "mkvmerge", "--webm", "-o", "{out}", "{in}", middle="webm")
remuxed("container/by-mp4box.mp4", f"{H264} {AAC}", "MP4Box", "-add", "{in}", "-new", "{out}")
remuxed("container/by-mp4box-interleaved.mp4", f"{H264} {AAC}", "MP4Box", "-inter", "500", "-add", "{in}", "-new", "{out}")
remuxed("container/by-mp4box-fragments.mp4", f"{H264} -g 25 {AAC}", "MP4Box", "-frag", "1000", "-add", "{in}", "-new", "{out}")
remuxed("container/by-mp4box-hevc.mp4", f"{H265} {AAC}", "MP4Box", "-add", "{in}", "-new", "{out}")
remuxed("container/by-mencoder.avi", "-c:v mpeg4 -vtag XVID -b:v 1M -c:a libmp3lame", "mencoder", "{in}", "-ovc", "copy", "-oac", "copy", "-o", "{out}", middle="avi")

# ------------------------------------------- video: sizes, rates, colors, timing

for size, dimensions in {"tiny": (64, 48), "odd": (321, 181), "tall": (180, 320), "wide": (1280, 160),
                         "sd": (720, 480), "720p": (1280, 720), "1080p": (1920, 1080), "4k": (3840, 2160)}.items():  # fmt: skip
    pixel_format = "yuv444p" if size == "odd" else "yuv420p"
    if size == "odd":
        clip("size/odd.mkv", "-c:v ffv1 -c:a flac", video=dict(width=321, height=181))
        clip("size/cropped-h264.mp4", f"{H264} -vf crop=318:178:0:0 {AAC}", look="cropped")
        clip("size/odd-vp9.webm", f"{VP9} -c:a libopus", video=dict(width=321, height=181))
        clip("size/odd-av1.mkv", "-c:v libaom-av1 -usage realtime -cpu-used 8 -b:v 1M -pix_fmt yuv420p -c:a libopus", video=dict(width=321, height=181))
        continue
    clip(f"size/{size}-h264.mp4", f"{H264} {AAC}", video=dict(width=dimensions[0], height=dimensions[1]), alone=size in ("4k", "1080p"))
clip("size/1080p-h265.mp4", f"{H265} {AAC}", video=dict(width=1920, height=1080), alone=True)
clip("size/1080p-vp9.webm", f"{VP9} -c:a libopus", video=dict(width=1920, height=1080), alone=True)
clip("size/1080p-av1.mp4", f"{AV1} {AAC}", video=dict(width=1920, height=1080), alone=True)
clip("size/1080p60-h264.mp4", f"{H264} {AAC}", video=dict(width=1920, height=1080, fps=50), alone=True)
clip("size/1080p60-vp9.webm", f"{VP9} -c:a libopus", video=dict(width=1920, height=1080, fps=50), alone=True)
clip("size/1080p60-av1.mp4", f"{AV1} {AAC}", video=dict(width=1920, height=1080, fps=50), alone=True)
clip("size/anamorphic.mp4", f"{H264} -vf setsar=4/3 {AAC}")
clip("size/rotated-phone.mp4", f"{H264} {AAC}", rotate=True)
clip("size/changes-midway.ts", "", look="resized")
for fps in (1, 5, 10, 50):
    clip(f"rate/{fps}fps.mp4", f"{H264} {AAC}", video=dict(fps=fps))
clip("rate/ntsc-film.mp4", f"-r 24000/1001 {H264} {AAC}")
clip("rate/ntsc.mkv", f"-r 30000/1001 {H264} {AAC}")
clip("rate/120fps.mp4", f"-r 120 {H264} {AAC}")
clip("rate/variable.mp4", f"-vf select='not(between(n,25,60))*not(eq(mod(n,7),3))' -fps_mode vfr {H264} {AAC}", gaps=True)
clip("rate/variable.mkv", f"-vf select='not(between(n,25,60))*not(eq(mod(n,7),3))' -fps_mode vfr {H264} {AAC}", gaps=True)
clip("color/full-range.mp4", f"-vf scale=out_range=pc -c:v libx264 -preset veryfast -pix_fmt yuvj420p {AAC}")
clip("color/full-range-vp9.webm", f"-vf scale=out_range=pc:out_color_matrix=bt709,format=yuv420p -color_range pc -colorspace bt709 {VP9} -c:a libopus")
clip("color/bt709-sd.mp4", f"-vf scale=out_color_matrix=bt709 -colorspace bt709 -color_primaries bt709 -color_trc bt709 {H264} {AAC}")
clip("color/bt601-hd.mp4", f"-vf scale=out_color_matrix=bt601 -colorspace smpte170m {H264} {AAC}", video=dict(width=1280, height=720))
clip("color/bt709-hd.mp4", f"-vf scale=out_color_matrix=bt709 -colorspace bt709 -color_primaries bt709 -color_trc bt709 {H264} {AAC}", video=dict(width=1280, height=720))
clip("color/bt709-hd-h265.mp4", f"-vf scale=out_color_matrix=bt709 -colorspace bt709 -color_primaries bt709 -color_trc bt709 {H265} {AAC}", video=dict(width=1280, height=720))
clip("color/bt709-hd-av1.mp4", f"-vf scale=out_color_matrix=bt709 -colorspace bt709 -color_primaries bt709 -color_trc bt709 {AV1} {AAC}", video=dict(width=1280, height=720))
clip("color/hdr10-h265.mkv", f"-vf scale=out_color_matrix=bt2020nc,format=yuv420p10le -colorspace bt2020nc -color_primaries bt2020 -color_trc smpte2084 -c:v libx265 -preset ultrafast -x265-params log-level=error {AAC}")
clip("time/starts-late.mkv", f"{H264} {AAC} -output_ts_offset 3.5")
clip("time/starts-late.mp4", f"{H264} {AAC} -output_ts_offset 3.5")
clip("time/starts-late.ts", f"{H264} {AAC} -output_ts_offset 3600")
clip("time/video-only.mp4", H264, sound=False)
clip("time/video-only.webm", VP9, sound=False)
clip("time/sound-ends-early.mp4", f"{H264} {AAC} -af atrim=end=3", short_sound=True)
clip("time/sound-ends-early.mkv", f"{H264} {AAC} -af atrim=end=3", short_sound=True)
clip("time/sound-goes-on.mp4", f"{H264} -vf trim=end=3 {AAC}", short_picture=True)


def special(name, **about):
    def register(make):
        Clip(name, make, **about)
        return make

    return register


@special("time/sound-starts-late.mp4")
def _(maker, out):
    maker.ffmpeg("-i", maker.video(), "-itsoffset", 1.5, "-ss", 1.5, "-i", maker.sound(), *H264.split(), *AAC.split(), out)


@special("time/sound-starts-late.mkv")
def _(maker, out):
    maker.ffmpeg("-i", maker.video(), "-itsoffset", 1.5, "-ss", 1.5, "-i", maker.sound(), *H264.split(), *AAC.split(), out)


@special("time/picture-starts-late.mp4", gaps=True)
def _(maker, out):
    maker.ffmpeg("-itsoffset", 1.5, "-ss", 1.5, "-i", maker.video(), "-i", maker.sound(), "-map", "0:v", "-map", "1:a",
                 *H264.split(), *AAC.split(), out)  # fmt: skip


@special("time/cut-with-edit-list.mp4", begins=2, plays=4)
def _(maker, out):
    whole = maker.folder / "masters" / "for-edit-list.mp4"
    maker.ffmpeg("-i", maker.video(), "-i", maker.sound(), *H264.split(), "-g", 100, *AAC.split(), whole)
    maker.ffmpeg("-ss", 2, "-i", whole, "-c", "copy", out)


@special("sound-tracks/two.mkv")
def _(maker, out):
    maker.ffmpeg("-i", maker.video(), "-i", maker.sound(), "-i", maker.sound(steady=4000.0), "-map", "0:v", "-map", "1:a",
                 "-map", "2:a", *H264.split(), *AAC.split(), out)  # fmt: skip


@special("sound-tracks/second-is-default.mkv")
def _(maker, out):
    maker.ffmpeg("-i", maker.video(), "-i", maker.sound(), "-i", maker.sound(steady=4000.0), "-map", "0:v", "-map", "1:a",
                 "-map", "2:a", *H264.split(), *AAC.split(), "-disposition:a:0", "0", "-disposition:a:1", "default", out)  # fmt: skip


@special("sound-tracks/two.mp4")
def _(maker, out):
    maker.ffmpeg("-i", maker.video(), "-i", maker.sound(), "-i", maker.sound(steady=4000.0), "-map", "0:v", "-map", "1:a",
                 "-map", "2:a", *H264.split(), *AAC.split(), out)  # fmt: skip


@special("sound-tracks/ac3-then-aac.mkv")
def _(maker, out):
    maker.ffmpeg("-i", maker.video(), "-i", maker.sound(), "-i", maker.sound(steady=4000.0), "-map", "0:v", "-map", "1:a",
                 "-map", "2:a", *H264.split(), "-c:a:0", "ac3", "-c:a:1", "aac", out)  # fmt: skip


@special("sound-tracks/two-pictures.mkv")
def _(maker, out):
    maker.ffmpeg("-i", maker.video(), "-i", maker.sound(), "-i", maker.video(width=64, height=48), "-map", "0:v", "-map",
                 "2:v", "-map", "1:a", *H264.split(), *AAC.split(), out)  # fmt: skip


@special("sound-tracks/cover-and-chapters.mp4")
def _(maker, out):
    chapters = maker.folder / "masters" / "chapters.txt"
    chapters.write_text(";FFMETADATA1\ntitle=A film\n[CHAPTER]\nTIMEBASE=1/1\nSTART=0\nEND=3\ntitle=One\n"
                        "[CHAPTER]\nTIMEBASE=1/1\nSTART=3\nEND=6\ntitle=Two\n")  # fmt: skip
    cover = cover_image(maker, "jpg")
    maker.ffmpeg("-i", maker.video(), "-i", maker.sound(), "-i", chapters, "-i", cover, "-map", "0:v", "-map", "1:a",
                 "-map", "3:v", "-map_metadata", 2, "-map_chapters", 2, *H264.replace("-c:v", "-c:v:0").split(),
                 *AAC.split(), "-c:v:1", "copy", "-disposition:v:1", "attached_pic", out)  # fmt: skip


# --------------------------------------------------------- the sound of a video

for name, extension, options in [
    ("aac-mono", "mp4", "-c:a aac -ac 1"),
    ("aac-22khz", "mp4", "-c:a aac -ar 22050"),
    ("aac-44khz", "mp4", "-c:a aac -ar 44100"),
    ("aac-96khz", "mp4", "-c:a aac -ar 96000"),
    ("aac-5.1", "mp4", "-c:a aac -ac 6"),
    ("aac-7.1", "mkv", "-c:a aac -ac 8"),
    ("mp3", "mp4", "-c:a libmp3lame"),
    ("mp3", "mkv", "-c:a libmp3lame"),
    ("mp2", "mkv", "-c:a mp2"),
    ("ac3", "mkv", "-c:a ac3"),
    ("ac3-5.1", "mp4", "-c:a ac3 -ac 6"),
    ("eac3", "mkv", "-c:a eac3"),
    ("eac3", "mp4", "-c:a eac3"),
    ("dts", "mkv", "-c:a dca -strict -2"),
    ("truehd", "mkv", "-c:a truehd -strict -2"),
    ("opus", "mkv", "-c:a libopus"),
    ("opus", "mp4", "-c:a libopus"),
    ("opus-mono", "webm", "-c:v libvpx-vp9 -deadline realtime -cpu-used 8 -c:a libopus -ac 1"),
    ("opus-5.1", "mkv", "-c:a libopus -ac 6 -mapping_family 1"),
    ("vorbis", "mkv", "-c:a libvorbis"),
    ("vorbis-5.1", "mkv", "-c:a libvorbis -ac 6"),
    ("flac", "mkv", "-c:a flac"),
    ("flac", "mp4", "-c:a flac -strict -2"),
    ("alac", "mp4", "-c:a alac"),
    ("alac", "mov", "-c:a alac"),
    ("pcm-16", "mkv", "-c:a pcm_s16le"),
    ("pcm-24", "mkv", "-c:a pcm_s24le"),
    ("pcm-float", "mkv", "-c:a pcm_f32le"),
    ("pcm-16", "mov", "-c:a pcm_s16le"),
    ("pcm-24-big-endian", "mov", "-c:a pcm_s24be"),
    ("pcm-float", "mov", "-c:a pcm_f32le"),
    ("pcm-8", "mov", "-c:a pcm_u8"),
    ("mu-law", "mov", "-c:a pcm_mulaw"),
    ("adpcm-ima", "mov", "-c:a adpcm_ima_qt"),
    ("wavpack", "mkv", "-c:a wavpack"),
    ("tta", "mkv", "-c:a tta"),
]:
    clip(f"sound/{name}.{extension}", f"{H264 if 'c:v' not in options else ''} {options}")

# ----------------------------------------------------------------------- music

for name, options in {
    "mp3-cbr.mp3": "-c:a libmp3lame -b:a 192k",
    "mp3-vbr.mp3": "-c:a libmp3lame -q:a 2",
    "mp3-no-xing.mp3": "-c:a libmp3lame -b:a 128k -write_xing 0 -id3v2_version 0",
    "mp3-mono-22khz.mp3": "-c:a libmp3lame -ac 1 -ar 22050",
    "mp2.mp2": "-c:a mp2",
    "aac.aac": "-c:a aac",
    "aac.m4a": "-c:a aac",
    "alac.m4a": "-c:a alac",
    "alac-24.m4a": "-c:a alac -sample_fmt s32p",
    "flac.flac": "-c:a flac",
    "flac-24-96khz.flac": "-c:a flac -sample_fmt s32 -ar 96000",
    "flac-5.1.flac": "-c:a flac -ac 6",
    "flac.oga": "-c:a flac",
    "vorbis.ogg": "-c:a libvorbis",
    "vorbis-low.ogg": "-c:a libvorbis -q:a 0 -ar 22050",
    "opus.opus": "-c:a libopus",
    "opus.ogg": "-c:a libopus",
    "opus-voip.opus": "-c:a libopus -application voip -b:a 32k",
    "speex.spx": "-c:a libspeex -ar 16000 -ac 1",
    "wav-16.wav": "-c:a pcm_s16le",
    "wav-24.wav": "-c:a pcm_s24le",
    "wav-32.wav": "-c:a pcm_s32le",
    "wav-float.wav": "-c:a pcm_f32le",
    "wav-double.wav": "-c:a pcm_f64le",
    "wav-8.wav": "-c:a pcm_u8",
    "wav-8khz-mu-law.wav": "-c:a pcm_mulaw -ar 8000 -ac 1",
    "wav-a-law.wav": "-c:a pcm_alaw",
    "wav-adpcm-ms.wav": "-c:a adpcm_ms",
    "wav-adpcm-ima.wav": "-c:a adpcm_ima_wav",
    "wav-5.1.wav": "-c:a pcm_s16le -ac 6",
    "wav-mp3-inside.wav": "-c:a libmp3lame",
    "wave64.w64": "-c:a pcm_s16le",
    "aiff.aiff": "-c:a pcm_s16be",
    "aiff-24.aif": "-c:a pcm_s24be",
    "caf-alac.caf": "-c:a alac",
    "caf-pcm.caf": "-c:a pcm_s16be",
    "sun.au": "-c:a pcm_s16be",
    "matroska.mka": "-c:a libvorbis",
    "webm-opus.weba": "-c:a libopus -f webm",
    "wma-1.wma": "-c:a wmav1",
    "wma-2.wma": "-c:a wmav2",
    "wavpack.wv": "-c:a wavpack",
    "true-audio.tta": "-c:a tta",
    "ac3.ac3": "-c:a ac3",
    "eac3.eac3": "-c:a eac3",
    "dts.dts": "-c:a dca -strict -2",
    "truehd.thd": "-c:a truehd -strict -2",
    "gsm.gsm": "-c:a libgsm -ar 8000 -ac 1",
    "g722.g722": "-c:a g722 -ar 16000 -ac 1",
    "real.ra": "-c:a ac3 -f rm",
}.items():
    clip(f"music/{name}", f"-map 0:a {options}", kind="music")


def cover_image(maker, extension):
    path = maker.folder / "masters" / f"cover.{extension}"
    with maker.lock:  # (Several clips use it.)
        if not path.exists():
            maker.ffmpeg("-ss", 2, "-i", maker.video(), "-frames:v", 1, path)
    return path


def with_cover(name, options, extension="jpg"):
    def make(maker, out):
        cover = cover_image(maker, extension)
        maker.ffmpeg("-i", maker.sound(), "-i", cover, "-map", 0, "-map", 1, *options.split(), "-c:v", "copy",
                     "-disposition:v", "attached_pic", out)  # fmt: skip

    Clip(f"music/{name}", make, "music", cover=True)


with_cover("cover.mp3", "-c:a libmp3lame -id3v2_version 3")
with_cover("cover-png.mp3", "-c:a libmp3lame -id3v2_version 4", "png")
with_cover("cover.m4a", "-c:a aac")
with_cover("cover.flac", "-c:a flac")


def by_fdkaac(name, *options, source=()):
    @special(name, kind="music" if name.startswith("music") else "video")
    def _(maker, out):
        wav = maker.sound()
        if name.startswith("music"):
            maker.run("fdkaac", *options, "-o", out, wav)
        else:
            sound = maker.folder / "masters" / f"for-{name.replace('/', '-')}.m4a"
            maker.run("fdkaac", *options, "-o", sound, wav)
            maker.ffmpeg("-i", maker.video(), "-i", sound, *H264.split(), "-c:a", "copy", out)


by_fdkaac("music/he-aac.m4a", "-p", 5, "-b", 64000)
by_fdkaac("music/he-aac-v2.m4a", "-p", 29, "-b", 32000)
by_fdkaac("music/he-aac.aac", "-p", 5, "-b", 64000, "-f", 2)
by_fdkaac("sound/he-aac.mp4", "-p", 5, "-b", 64000)
by_fdkaac("sound/he-aac-v2.mkv", "-p", 29, "-b", 32000)

# ------------------------------------------------------------------- subtitles


def subtitled(name, kind, codec, tracks=("First",), video=H264, sound="-c:a aac", length=SECONDS):
    def make(maker, out):
        inputs, maps = ["-i", maker.video(seconds=length), "-i", maker.sound(length)], ["-map", "0:v", "-map", "1:a"]
        for i, track in enumerate(tracks):
            inputs += ["-i", maker.subtitles(kind, track, length)]
            maps += ["-map", i + 2, f"-metadata:s:s:{i}", f"language={('eng', 'ita', 'fra')[i]}"]
        maker.ffmpeg(*inputs, *maps, *video.split(), *sound.split(), "-c:s", codec, out)

    Clip(f"subtitles/{name}", make, length=length, subtitles=len(tracks))


subtitled("srt.mkv", "srt", "srt")
subtitled("srt-three-tracks.mkv", "srt", "srt", ("First", "Second", "Third"))
subtitled("ass.mkv", "ass", "ass")
subtitled("ssa.mkv", "ass", "ssa")
subtitled("webvtt.mkv", "vtt", "webvtt")
subtitled("webvtt.webm", "vtt", "webvtt", video=VP9, sound="-c:a libopus")
subtitled("tx3g.mp4", "srt", "mov_text")
subtitled("tx3g-two-tracks.mp4", "srt", "mov_text", ("First", "Second"))
subtitled("tx3g.mov", "srt", "mov_text")
subtitled("tx3g-fragmented.mp4", "srt", "mov_text", sound="-c:a aac -movflags +frag_keyframe+empty_moov")


@special("subtitles/special-text.mkv", subtitles=1)
def _(maker, out):
    text = maker.folder / "masters" / "special.srt"
    text.write_text(
        "1\n00:00:00,500 --> 00:00:01,500\n<i>In italics</i>, <b>bold</b>\n\n"
        "2\n00:00:01,700 --> 00:00:02,700\nTwo\nlines\n\n"
        "3\n00:00:02,900 --> 00:00:03,900\nPerché così? Ça va, größer, Привет\n\n"
        "4\n00:00:04,100 --> 00:00:05,100\n字幕テスト\n\n"
        "5\n00:00:05,200 --> 00:00:05,900\n{\\an8}Tom &amp; Jerry\n",
        encoding="utf-8",
    )
    maker.ffmpeg("-i", maker.video(), "-i", maker.sound(), "-i", text, "-map", "0:v", "-map", "1:a", "-map", "2",
                 *H264.split(), *AAC.split(), "-c:s", "srt", out)  # fmt: skip


@special("subtitles/ass-styled.mkv", subtitles=1)
def _(maker, out):
    text = maker.folder / "masters" / "styled.ass"
    lines = ["{\\b1\\pos(20,20)}Bold at 1", "Line one\\NLine two", "{\\k50}Ka{\\k50}ra{\\k50}oke, with a comma"]
    events = [f"Dialogue: 0,0:00:0{1 + i * 2}.00,0:00:0{2 + i * 2}.00,Default,,0,0,0,,{t}\n" for i, t in enumerate(lines)]
    text.write_text(ASS_HEAD + "".join(events))
    maker.ffmpeg("-i", maker.video(), "-i", maker.sound(), "-i", text, "-map", "0:v", "-map", "1:a", "-map", "2",
                 *H264.split(), *AAC.split(), "-c:s", "copy", out)  # fmt: skip


@special("subtitles/no-sound.mkv", subtitles=1)
def _(maker, out):
    maker.ffmpeg("-i", maker.video(), "-i", maker.subtitles("srt"), *H264.split(), "-c:s", "srt", out)


@special("subtitles/bitmaps-dvd.mkv")
def _(maker, out):
    # (Made from text through a detour: FFmpeg draws no text into bitmaps.)
    first = maker.folder / "masters" / "for-bitmaps.mkv"
    maker.ffmpeg("-i", maker.video(width=720, height=576), "-i", maker.sound(), *H264.split(), *AAC.split(), first)
    index = maker.folder / "masters" / "bitmaps.sup"
    index.write_bytes(pgs(720, 576))
    maker.ffmpeg("-i", first, "-i", index, "-map", 0, "-map", 1, "-c:v", "copy", "-c:a", "copy", "-c:s", "dvdsub", out)


@special("subtitles/bitmaps-bluray.mkv")
def _(maker, out):
    first = maker.folder / "masters" / "for-bitmaps-bluray.mkv"
    maker.ffmpeg("-i", maker.video(width=720, height=576), "-i", maker.sound(), *H264.split(), *AAC.split(), first)
    index = maker.folder / "masters" / "bitmaps-bluray.sup"
    index.write_bytes(pgs(720, 576))
    maker.run("mkvmerge", "-o", out, first, index)


def pgs(width, height):
    """A Blu-ray subtitle: a white box from 1 to 2 s, as presentation graphics."""

    def segment(at, kind, body):
        return b"PG" + struct.pack(">IIBH", int(at * 90000), 0, kind, len(body)) + body

    box_w, box_h = 80, 20
    row = b"\x00" + bytes([0x80 | box_w >> 8 & 0x3F if box_w < 64 else 0xC0 | box_w >> 8, box_w & 0xFF, 1]) + b"\x00\x00"
    data = row * box_h
    window = struct.pack(">BBHHHH", 1, 0, 100, height - 60, box_w, box_h)
    picture = struct.pack(">HBBI", 0, 0, 0xC0, len(data) + 4)[:-3] + struct.pack(">I", len(data) + 4)[1:]
    picture += struct.pack(">HH", box_w, box_h) + data
    shown = struct.pack(">HHBHBBBB", width, height, 0x10, 0, 0x80, 0, 0, 1) + struct.pack(">HBBHH", 0, 0, 0, 100, height - 60)
    hidden = struct.pack(">HHBHBBBB", width, height, 0x10, 1, 0, 0, 0, 0)
    return (segment(1, 0x16, shown) + segment(1, 0x17, window) + segment(1, 0x14, bytes([0, 0, 1, 235, 128, 128, 255]))
            + segment(1, 0x15, picture) + segment(1, 0x80, b"") + segment(2, 0x16, hidden) + segment(2, 0x17, window)
            + segment(2, 0x80, b""))  # fmt: skip


# ---------------------------------------------------------------------- images


def image(name, *options, moving=False, **about):
    def make(maker, out):
        source = maker.video(seconds=2, fps=10) if moving else maker.video()
        cut = [] if moving else ["-frames:v", 1]
        maker.ffmpeg(*([] if moving else ["-ss", 2]), "-i", source, *cut, *options, out)

    Clip(f"image/{name}", make, "image", length=2, moving=moving, **about)


image("png.png")
image("png-16bit.png", "-pix_fmt", "rgb48be")
image("png-alpha.png", "-pix_fmt", "rgba")
image("png-palette.png", "-pix_fmt", "pal8")
image("png-gray.png", "-pix_fmt", "gray")
image("jpeg.jpg", "-q:v", "2")
image("jpeg-444.jpeg", "-q:v", "2", "-pix_fmt", "yuvj444p")
image("bmp.bmp")
image("tiff.tif")
image("tiff-lzw.tiff", "-compression_algo", "lzw")
image("webp-lossy.webp", "-c:v", "libwebp", "-quality", "90")
image("webp-lossless.webp", "-c:v", "libwebp", "-lossless", "1")
image("webp-moving.webp", "-c:v", "libwebp_anim", "-quality", "90", "-loop", "0", moving=True)
image("webp-moving-once.webp", "-c:v", "libwebp_anim", "-quality", "90", "-loop", "1", moving=True)
image("gif.gif", "-vf", "split[a][b];[a]palettegen[p];[b][p]paletteuse")
image("gif-moving.gif", "-vf", "split[a][b];[a]palettegen[p];[b][p]paletteuse", moving=True)
image("ico.ico", "-vf", "scale=128:72")
image("ppm.ppm")
image("pgm.pgm", "-pix_fmt", "gray")
image("tga.tga")
image("qoi.qoi")
image("jpeg2000.jp2")
image("jpeg-xl.jxl", "-c:v", "libjxl")
image("exr.exr", "-pix_fmt", "gbrpf32le")
image("hdr.hdr", "-pix_fmt", "gbrpf32le")
image("dpx.dpx")
image("pcx.pcx")
image("sun.ras", "-c:v", "sunrast")
image("apng.apng", "-plays", "0", moving=True)
image("avif.avif", "-c:v", "libaom-av1", "-still-picture", "1", "-cpu-used", "8")


def converted(name, *command, **about):
    @special(f"image/{name}", kind="image", length=2, **about)
    def _(maker, out):
        source = maker.folder / "masters" / f"for-{name}.png"
        maker.ffmpeg("-ss", 2, "-i", maker.video(), "-frames:v", 1, source)
        maker.run(*(str(part).replace("{in}", str(source)).replace("{out}", str(out)) for part in command))


converted("jpeg-progressive.jpg", "convert", "{in}", "-interlace", "JPEG", "-quality", 92, "{out}")
converted("jpeg-cmyk.jpg", "convert", "{in}", "-colorspace", "CMYK", "-quality", 92, "{out}")
converted("jpeg-gray.jpg", "convert", "{in}", "-colorspace", "Gray", "-quality", 92, "{out}")
converted("jpeg-turned-by-exif.jpg", "convert", "{in}", "-orient", "RightTop", "-quality", 92, "{out}")
converted("png-interlaced.png", "convert", "{in}", "-interlace", "PNG", "{out}")
converted("gif-interlaced.gif", "convert", "{in}", "-interlace", "GIF", "{out}")
converted("svg.svg", "sh", "-c", 'printf \'<svg xmlns="http://www.w3.org/2000/svg" width="320" height="180"><rect width="320" height="180" fill="#c82828"/></svg>\' > "$0"', "{out}", look="red")

# ------------------------------------------------- damaged, and oddly named files


def damaged(name, base_options, damage, sound=True, **about):
    def make(maker, out):
        # (Without the special instructions of the processor, and with one thread: the file has to be
        # the same everywhere, or the damage hits other places, and the baseline doesn't fit.)
        same = ["-threads", "1", "-fflags", "+bitexact", *(["-x264-params", "asm=0"] if "libx264 " in base_options else [])]
        whole = maker.folder / "masters" / f"for-{name.replace('/', '-')}"
        maker.ffmpeg("-cpuflags", "0", "-i", maker.video(), "-i", maker.sound(), *base_options.split(), *same, whole)
        out.write_bytes(damage(whole.read_bytes()))

    Clip(name, make, "broken", **about)


def flipped(data, share=0.0002, start=0.1):
    import random

    data, chance = bytearray(data), random.Random(1)
    for _ in range(int(len(data) * share)):
        data[chance.randrange(int(len(data) * start), int(len(data) * 0.95))] ^= 1 << chance.randrange(8)
    return bytes(data)


damaged("broken/cut-off.mp4", f"{H264} {AAC} -movflags +faststart", lambda d: d[: len(d) * 6 // 10])
damaged("broken/cut-off-without-index.mp4", f"{H264} {AAC}", lambda d: d[: len(d) * 6 // 10])
damaged("broken/cut-off.mkv", f"{H264} {AAC}", lambda d: d[: len(d) * 6 // 10])
damaged("broken/cut-off.webm", f"{VP9} -c:a libopus", lambda d: d[: len(d) * 6 // 10])
damaged("broken/cut-off.mp3", "-map 1:a -c:a libmp3lame", lambda d: d[: len(d) * 6 // 10])
damaged("broken/wrong-bits.mp4", f"{H264} {AAC} -movflags +faststart", flipped)
damaged("broken/wrong-bits.mkv", f"{H264} {AAC}", flipped)
damaged("broken/wrong-bits.webm", f"{VP9} -c:a libopus", flipped)
damaged("broken/wrong-bits.mp3", "-map 1:a -c:a libmp3lame", flipped)
damaged("broken/zeros-in-the-middle.mkv", f"{H264} {AAC}", lambda d: d[: len(d) // 2] + bytes(20000) + d[len(d) // 2 + 20000 :])
damaged("broken/junk-at-the-end.mp4", f"{H264} {AAC}", lambda d: d + b"junk" * 5000)
damaged("broken/junk-before.mp3", "-map 1:a -c:a libmp3lame", lambda d: b"\x00junk" * 400 + d)


@special("broken/empty.mp4", kind="broken")
def _(maker, out):
    out.write_bytes(b"")


@special("broken/text.mkv", kind="broken")
def _(maker, out):
    out.write_text("This is not a video.\n" * 50)


@special("broken/random.mp4", kind="broken")
def _(maker, out):
    import random

    out.write_bytes(random.Random(1).randbytes(100_000))


for name, options in {
    "name/no extension": f"{H264} {AAC} -f mp4",
    "name/wrong-extension.avi": f"{H264} {AAC} -f matroska",
    "name/wrong-extension.txt": f"{H264} {AAC} -f mp4",
    "name/UPPER CASE.MP4": f"{H264} {AAC} -f mp4",
    "name/così è – 日本語 🎬.mkv": f"{H264} {AAC}",
    "name/100% [odd] #1 & 'two'?.mp4": f"{H264} {AAC}",
    "name/a:b.mkv": f"{H264} {AAC}",
    "name/music.dat": "-map 1:a -c:a libmp3lame -f mp3",
}.items():
    clip(name, options)
CLIPS["name/music.dat"].kind = "music"

# ----------------------------------------------- longer ones, to jump around in

LONG = 60
long_video = dict(fps=10)
for name, options in {
    "h264.mp4": f"{H264} -g 50 {AAC}",
    "h264.mkv": f"{H264} -g 50 {AAC}",
    "h264-few-keyframes.mkv": f"{H264} -g 250 -sc_threshold 0 -bf 3 {AAC}",
    "h264-fragmented.mp4": f"{H264} -g 20 {AAC} -movflags +frag_keyframe+empty_moov",
    "h265.mkv": f"{H265} -g 50 {AAC}",
    "vp9.webm": f"{VP9} -g 50 -c:a libopus",
    "av1.mp4": f"{AV1} -g 50 {AAC}",
    "h264-flac.mkv": f"{H264} -g 50 -c:a flac",
    "h264-vorbis.mkv": f"{H264} -g 50 -c:a libvorbis",
    "h264-mp3.mp4": f"{H264} -g 50 -c:a libmp3lame",
    "h264-no-cues.mkv": f"{H264} -g 50 {AAC} -live 1",
    "h264.ts": f"{H264} -g 50 {AAC}",
    "mpeg4.avi": "-c:v mpeg4 -g 50 -b:v 1M -c:a libmp3lame",
}.items():
    clip(f"long/{name}", options, length=LONG, video=long_video)
clip("long/video-only.mp4", f"{H264} -g 50", length=LONG, video=long_video, sound=False)
for name, options in {"mp3.mp3": "-c:a libmp3lame", "flac.flac": "-c:a flac", "vorbis.ogg": "-c:a libvorbis",
                      "opus.opus": "-c:a libopus", "aac.m4a": "-c:a aac", "wav.wav": "-c:a pcm_s16le"}.items():  # fmt: skip
    clip(f"long/{name}", f"-map 0:a {options}", kind="music", length=LONG)
subtitled("long.mkv", "srt", "srt", ("First", "Second"), H264 + " -g 50", length=30)
subtitled("long.mp4", "srt", "mov_text", ("First", "Second"), H264 + " -g 50", length=30)


# What needs more than one step.


def make_rotated(maker, out):
    first = maker.folder / "masters" / "for-rotated.mp4"
    maker.ffmpeg("-i", maker.video(), "-i", maker.sound(), *H264.split(), *AAC.split(), first)
    maker.ffmpeg("-display_rotation", 90, "-i", first, "-c", "copy", out)


def make_changing(maker, out):
    parts = b""
    for i, scale in enumerate(("320:180", "640:360")):
        part = maker.folder / "masters" / f"for-changing-{i}.ts"
        maker.ffmpeg("-ss", i * 3, "-t", 3, "-i", maker.video(), "-ss", i * 3, "-t", 3, "-i", maker.sound(), "-vf",
                     f"scale={scale}:flags=neighbor", *H264.split(), *AAC.split(), "-output_ts_offset", i * 3, part)  # fmt: skip
        parts += part.read_bytes()
    out.write_bytes(parts)


CLIPS["size/rotated-phone.mp4"].make = make_rotated
CLIPS["size/changes-midway.ts"].make = make_changing


def same_recipe(folder):
    """Stops if the clips in a folder were made in another way. Another check may be using it."""
    marker = pathlib.Path(folder).absolute() / "recipe.txt"
    marker.parent.mkdir(parents=True, exist_ok=True)
    if not marker.exists() and not (marker.parent / "masters").exists():
        with whole(marker) as part:
            part.write_text(RECIPE)
    if not marker.exists() or marker.read_text() != RECIPE:
        sys.exit(f"The clips in {folder} were made in another way than the baseline's. Delete that folder.")


def make(folder, names=None, workers=os.cpu_count()):
    """Makes the clips that aren't there yet. Returns the paths by name, and what went wrong."""
    same_recipe(folder)
    with (pathlib.Path(folder) / "lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)  # while another check makes clips
        return make_clips(folder, names, workers)


def make_clips(folder, names, workers):
    maker = Maker(folder)
    names = list(CLIPS) if names is None else names
    # (First, so that no two clips make the same one.)
    for length, dimensions in ((6, {}), (LONG, long_video), (30, {}), (2, dict(fps=10))):
        maker.video(seconds=length, **dimensions)
        maker.sound(length)
    for size in ((720, 576), (1280, 720), (1920, 1080), (64, 48), (321, 181), (320, 176)):
        maker.video(*size)
    maker.video(1920, 1080, 50)
    maker.sound(steady=4000.0)
    problems = {}

    def make_one(name):
        out = maker.folder / name
        if out.exists():
            return
        out.parent.mkdir(parents=True, exist_ok=True)
        # Under another name until it is complete.
        partial = out.parent / f"partial {out.name}"
        try:
            CLIPS[name].make(maker, partial.absolute())
            partial.rename(out)
        except (subprocess.CalledProcessError, OSError) as error:
            partial.unlink(missing_ok=True)
            said = getattr(error, "stderr", None) or str(error).encode()
            problems[name] = said.decode("utf-8", "replace").strip()[-300:]

    with concurrent.futures.ThreadPoolExecutor(workers) as pool:
        list(pool.map(make_one, names))
    return {name: maker.folder / name for name in names if name not in problems}, problems


if __name__ == "__main__":
    if len(sys.argv) < 2 or not shutil.which(FFMPEG):
        sys.exit(__doc__)
    wanted = [name for name in CLIPS if not sys.argv[2:] or any(part in name for part in sys.argv[2:])]
    made, failed = make(sys.argv[1], wanted)
    for name, why in failed.items():
        print(f"not made: {name}: {why}")
    print(f"{len(made)} clips in {sys.argv[1]}")
