"""Ways to hand a file to tplay: as a link, through a pipe, or as a live stream."""

import contextlib
import http.server
import os
import pathlib
import socket
import subprocess
import tempfile
import threading
import time
import urllib.parse

import corpus


class Server(http.server.ThreadingHTTPServer):
    """Serves files. The first part of a path says how: `ranges`, `no-ranges`, `slow`,
    `breaks-off` (refuses everything after a while) or `404`."""

    daemon_threads = True
    started = None

    def handle_error(self, *_):
        pass  # the player hangs up whenever it likes


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_HEAD(self):
        self.answer(body=False)

    def do_GET(self):
        self.answer(body=True)

    def offered(self, file):
        """Whether it is one of the clips: this isn't there to read other files."""
        return file.is_file() and any(file.resolve().is_relative_to(folder) for folder in self.server.folders)

    def answer(self, body):
        _, how, path = urllib.parse.unquote(self.path.split("?")[0]).split("/", 2)
        self.server.started = self.server.started or time.monotonic()
        file = pathlib.Path("/" + path)
        off = how == "breaks-off" and 4 < time.monotonic() - self.server.started < 9
        if how == "404" or off or not self.offered(file):
            self.send_response(503 if off else 404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        size = file.stat().st_size
        first, last = 0, size - 1
        asked = self.headers.get("Range") if how != "no-ranges" else None
        if asked:
            start, _, stop = asked.removeprefix("bytes=").partition("-")
            if start:
                first, last = int(start), min(int(stop or last), last)
            else:
                first = max(size - int(stop), 0)
            if first >= size:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{size}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
        self.send_response(206 if asked else 200)
        kinds = {".m3u8": "application/vnd.apple.mpegurl", ".mpd": "application/dash+xml", ".mp4": "video/mp4"}
        self.send_header("Content-Type", kinds.get(file.suffix, "application/octet-stream"))
        self.send_header("Content-Length", str(last - first + 1))
        if how != "no-ranges":
            self.send_header("Accept-Ranges", "bytes")
        if asked:
            self.send_header("Content-Range", f"bytes {first}-{last}/{size}")
        self.end_headers()
        if not body:
            return
        with open(file, "rb") as source:
            source.seek(first)
            left = last - first + 1
            while left > 0:
                if how == "breaks-off" and 4 < time.monotonic() - self.server.started < 9:
                    self.close_connection = True
                    return
                chunk = source.read(min(left, 16384))
                self.wfile.write(chunk)
                left -= len(chunk)
                if how == "slow":
                    time.sleep(0.1)  # 160 KB a second
                elif how == "breaks-off":
                    time.sleep(0.02)


def free_port(kind=socket.SOCK_STREAM):
    with socket.socket(socket.AF_INET, kind) as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


@contextlib.contextmanager
def offer(source, file):
    """Yields what to add to tplay's arguments, a file to pipe in, and what to add to its
    environment."""
    if source == "file":
        # (Not taken for an option.)
        yield [file], None, {}
        return
    if source == "pipe":
        yield ["-"], file, {}
        return
    with tempfile.TemporaryDirectory(prefix="tplay-source-", ignore_cleanup_errors=True) as folder:
        folder = pathlib.Path(folder)
        if source == "named-pipe":
            pipe = folder / "pipe"
            os.mkfifo(pipe)

            def feed():
                with contextlib.suppress(OSError):
                    pipe.write_bytes(file.read_bytes())

            threading.Thread(target=feed, daemon=True).start()
            try:
                yield [pipe], None, {}
            finally:
                # If nobody has opened it, `feed` still waits for that.
                os.close(os.open(pipe, os.O_RDONLY | os.O_NONBLOCK))
            return
        if source in ("udp", "tcp", "srt", "rtmp"):
            yield from stream(source, file)
            return
        server = Server(("127.0.0.1", 0), Handler)
        server.folders = [file.resolve().parent, folder.resolve()]
        threading.Thread(target=server.serve_forever, daemon=True).start()

        def link(path, how="ranges"):
            return f"http://127.0.0.1:{server.server_port}/{how}{urllib.parse.quote(str(path))}"

        def ffmpeg(*arguments):
            command = [corpus.FFMPEG, "-v", "error", "-y", "-i", file, *arguments]
            subprocess.run([str(part) for part in command], check=True, stdin=subprocess.DEVNULL)

        try:
            if source.startswith("http"):
                how = {"http": "ranges", "http-no-ranges": "no-ranges", "http-slow": "slow"}.get(source, source[5:])
                yield [link(file, how)], None, {}
            elif source in ("hls", "hls-fmp4"):
                kind = ["-hls_segment_type", "fmp4"] if source == "hls-fmp4" else []
                ffmpeg("-c", "copy", "-hls_time", 2, "-hls_list_size", 0, *kind, folder / "index.m3u8")
                yield [link(folder / "index.m3u8")], None, {}
            elif source == "dash":
                ffmpeg("-c", "copy", "-seg_duration", 2, folder / "index.mpd")
                yield [link(folder / "index.mpd")], None, {}
            else:
                if source == "youtube":
                    fragments = ["-c", "copy", "-movflags", "+dash+global_sidx+frag_keyframe"]
                    extension = "webm" if file.suffix == ".webm" else "mp4"
                    fragments = fragments[:2] if extension == "webm" else fragments
                    ffmpeg("-map", "0:v", *fragments, folder / f"picture.{extension}")
                    ffmpeg("-map", "0:a", *fragments, folder / f"sound.{extension}")
                    links = [link(folder / f"{part}.{extension}") + "?expire=1" for part in ("picture", "sound")]
                elif source == "youtube-muxed":
                    links = [link(file)]
                else:
                    ffmpeg("-c", "copy", "-hls_time", 2, "-hls_list_size", 0, folder / "index.m3u8")
                    links = [link(folder / "index.m3u8")]
                program = folder / "yt-dlp"
                program.write_text("#!/bin/sh\n" + "".join(f"echo '{each}'\n" for each in links))
                program.chmod(0o755)
                yield ["https://www.youtube.com/watch?v=x"], None, {"PATH": f"{folder}:{os.environ['PATH']}"}
        finally:
            server.shutdown()
            server.server_close()


def stream(source, file):
    port = free_port(socket.SOCK_DGRAM if source in ("udp", "srt") else socket.SOCK_STREAM)
    target, link, kind = {
        "udp": (f"udp://127.0.0.1:{port}?pkt_size=1316", f"udp://127.0.0.1:{port}", "mpegts"),
        "tcp": (f"tcp://127.0.0.1:{port}?listen", f"tcp://127.0.0.1:{port}", "mpegts"),
        "srt": (f"srt://127.0.0.1:{port}?mode=listener", f"srt://127.0.0.1:{port}", "mpegts"),
        "rtmp": (f"rtmp://127.0.0.1:{port}/live/x", f"rtmp://127.0.0.1:{port}/live/x", "flv"),
    }[source]
    listen = ["-listen", "1"] if source == "rtmp" else []
    command = [corpus.FFMPEG, "-v", "error", "-re", "-stream_loop", "3", "-i", str(file), "-c", "copy", *listen, "-f",
               kind, target]  # fmt: skip
    process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(1)
    try:
        yield [link], None, {}
    finally:
        process.kill()
        process.wait()
