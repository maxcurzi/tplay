//! Pure-Rust media input sources: local files, blocking piped streams, and
//! chunked HTTP `Range` requests over `reqwest`.

use crate::{ERROR_OPENING_VIDEO, MediaError, OpenError};
use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use symphonia_core::io::MediaSource;

/// Streaming pipe source backed by caller-managed buffering (e.g., a growing temp file).
pub trait PipeStream: Read + Seek + Send + Sync {
    /// Whether the upstream pipe has finished delivering all bytes.
    fn is_complete(&self) -> bool;
    /// Whether container headers require waiting for the end of the stream.
    fn waits_for_the_end(&self) -> bool;
}

/// Callback checked while blocking on pipe or network reads.
pub type StopFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// `stop`, or as soon as `flag` is set.
pub(crate) fn stop_or_flag(stop: StopFn, flag: &Arc<AtomicBool>) -> StopFn {
    let flag = Arc::clone(flag);
    Arc::new(move || flag.load(Ordering::Acquire) || stop())
}

/// Sleeps for `duration`, but fails as soon as `stop` fires.
fn sleep_unless_stopped(duration: Duration, stop: &StopFn) -> io::Result<()> {
    let end = Instant::now() + duration;
    loop {
        if stop() {
            return Err(io::Error::other("stopped"));
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

/// Chunk size for YouTube `googlevideo.com` ranged requests (avoids throttling).
const GOOGLEVIDEO_CHUNK_BYTES: u64 = 10 * 1024 * 1024;
/// Chunk size for general seekable HTTP streams.
const HTTP_CHUNK_BYTES: u64 = 2 * 1024 * 1024;
/// How long to wait before each new attempt to go on reading over HTTP: enough for
/// half a minute without a connection.
const RECONNECT_DELAYS: [Duration; 7] = [
    Duration::ZERO,
    retry_after(1),
    retry_after(2),
    retry_after(4),
    retry_after(6),
    retry_after(8),
    retry_after(10),
];

const fn retry_after(secs: u64) -> Duration {
    Duration::from_millis(if cfg!(test) { 10 * secs } else { 1000 * secs })
}
/// How far ahead a seek reads on in the response it has: closer than a new request.
const MAX_READ_AHEAD: u64 = 64 * 1024;
/// Timeout per HTTP request.
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether an http(s) URL points at this computer.
pub fn is_loopback(url: &str) -> bool {
    let rest = url.split("://").nth(1).unwrap_or_default();
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = if host.starts_with('[') {
        host.split(']')
            .next()
            .unwrap_or_default()
            .trim_start_matches('[')
    } else {
        host.split(':').next().unwrap_or_default()
    };
    host == "localhost" || host == "::1" || host.starts_with("127.")
}

/// Returns true if the path looks like a streaming URL.
pub fn is_stream_url(path: &str) -> bool {
    const STREAM_SCHEMES: &[&str] = &[
        "http://",
        "https://",
        "rtsp://",
        "rtsps://",
        "rtmp://",
        "rtmps://",
        "rtmpe://",
        "rtmpte://",
        "srt://",
        "udp://",
        "tcp://",
        "rtp://",
        "mms://",
        "mmsh://",
        "mmst://",
        "hls+http://",
        "hls+https://",
    ];
    STREAM_SCHEMES.iter().any(|scheme| path.starts_with(scheme))
}

/// Whether a path is an HTTP(S) URL.
pub fn is_http_url(path: &str) -> bool {
    path.starts_with("http://") || path.starts_with("https://")
}

/// Wraps a [`PipeStream`] so `Interrupted` retries until bytes arrive or `stop` fires.
pub struct BlockingPipedReader {
    inner: Box<dyn PipeStream>,
    stop: StopFn,
}

impl BlockingPipedReader {
    pub fn new(inner: Box<dyn PipeStream>, stop: StopFn) -> Self {
        Self { inner, stop }
    }

    pub fn is_complete(&self) -> bool {
        self.inner.is_complete()
    }

    pub fn waits_for_the_end(&self) -> bool {
        self.inner.waits_for_the_end()
    }
}

impl Read for BlockingPipedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if (self.stop)() {
                return Err(io::Error::other("stopped"));
            }
            match self.inner.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

impl Seek for BlockingPipedReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Seekable chunked HTTP `Range` reader backed by `reqwest::blocking`.
pub struct HttpRangeReader {
    client: Client,
    url: String,
    chunk_size: u64,
    total_len: Option<u64>,
    seekable: bool,
    pos: u64,
    /// Remaining end (exclusive) of the current ranged response, if bounded.
    response_end: Option<u64>,
    response: Mutex<Option<Response>>,
    /// Responses in a row that ended without a single byte.
    empty_responses: usize,
    stop: StopFn,
}

impl HttpRangeReader {
    pub fn open(url: &str, stop: StopFn) -> Result<(Self, bool), OpenError> {
        let client = Client::builder()
            .timeout(HTTP_TIMEOUT)
            .user_agent(concat!("tplay-media/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| {
                OpenError::Other(MediaError::Open(format!(
                    "{ERROR_OPENING_VIDEO}: {url} ({e})"
                )))
            })?;

        let chunk_size = if url.contains(".googlevideo.com/") {
            GOOGLEVIDEO_CHUNK_BYTES
        } else {
            HTTP_CHUNK_BYTES
        };

        let is_streaming = !is_loopback(url);
        let range_header = format!("bytes=0-{}", chunk_size - 1);
        let resp = client
            .get(url)
            .header(RANGE, range_header)
            .send()
            .map_err(|e| {
                OpenError::Other(MediaError::Open(format!(
                    "{ERROR_OPENING_VIDEO}: {url} ({e})"
                )))
            })?;

        let status = resp.status();
        if status == StatusCode::FORBIDDEN {
            return Err(OpenError::Forbidden);
        }
        if !status.is_success() {
            return Err(OpenError::Other(MediaError::Open(format!(
                "{ERROR_OPENING_VIDEO}: {url} (HTTP {status})"
            ))));
        }

        let (seekable, total_len, response_end) = if status == StatusCode::PARTIAL_CONTENT {
            let (end, total) = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .map(parse_content_range)
                .unwrap_or((None, None));
            (true, total, end.map(|e| e.saturating_add(1)))
        } else {
            let len = resp
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            (false, len, len)
        };

        Ok((
            Self {
                client,
                url: url.to_string(),
                chunk_size,
                total_len,
                seekable,
                pos: 0,
                response_end,
                response: Mutex::new(Some(resp)),
                empty_responses: 0,
                stop,
            },
            is_streaming,
        ))
    }

    fn open_range(&self, start: u64) -> io::Result<(Response, Option<u64>)> {
        let mut last_err = None;
        for delay in RECONNECT_DELAYS {
            sleep_unless_stopped(delay, &self.stop)?;
            let end = match self.total_len {
                Some(total) if start >= total => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "range past end of resource",
                    ));
                }
                Some(total) => (start.saturating_add(self.chunk_size) - 1).min(total - 1),
                None => start.saturating_add(self.chunk_size) - 1,
            };
            let range = format!("bytes={start}-{end}");
            match self.client.get(&self.url).header(RANGE, range).send() {
                Ok(resp) => {
                    let status = resp.status();
                    if status == StatusCode::RANGE_NOT_SATISFIABLE {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "range not satisfiable",
                        ));
                    }
                    if status == StatusCode::PARTIAL_CONTENT {
                        let resp_end = resp
                            .headers()
                            .get(CONTENT_RANGE)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| parse_content_range(s).0)
                            .map(|e| e.saturating_add(1))
                            .or(Some(end + 1));
                        return Ok((resp, resp_end));
                    }
                    if status.is_success() && start == 0 {
                        let resp_end = resp
                            .headers()
                            .get(CONTENT_LENGTH)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok());
                        return Ok((resp, resp_end));
                    }
                    last_err = Some(io::Error::other(format!("HTTP {status}")));
                    // Asking again helps only if the server is busy or broken.
                    let busy = [StatusCode::REQUEST_TIMEOUT, StatusCode::TOO_MANY_REQUESTS];
                    if status.is_client_error() && !busy.contains(&status) {
                        break;
                    }
                }
                Err(e) => {
                    last_err = Some(io::Error::other(e));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("HTTP request failed")))
    }
}

/// Parses `Content-Range: bytes start-end/total` into `(Some(end), total)`.
fn parse_content_range(header: &str) -> (Option<u64>, Option<u64>) {
    let Some(rest) = header.strip_prefix("bytes ") else {
        return (None, None);
    };
    let Some((range, total)) = rest.split_once('/') else {
        return (None, None);
    };
    let end = range
        .split_once('-')
        .and_then(|(_, end)| end.trim().parse::<u64>().ok());
    let total = if total.trim() == "*" {
        None
    } else {
        total.trim().parse::<u64>().ok()
    };
    (end, total)
}

impl Read for HttpRangeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if (self.stop)() {
                return Err(io::Error::other("stopped"));
            }
            if let Some(total) = self.total_len {
                if self.pos >= total {
                    return Ok(0);
                }
            }
            let need_open = {
                let guard = self.response.lock().unwrap_or_else(|e| e.into_inner());
                guard.is_none()
            };
            if need_open {
                if !self.seekable && self.pos > 0 {
                    return Ok(0);
                }
                match self.open_range(self.pos) {
                    Ok((resp, resp_end)) => {
                        *self.response.lock().unwrap_or_else(|e| e.into_inner()) = Some(resp);
                        self.response_end = resp_end;
                    }
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(0),
                    Err(e) => return Err(e),
                }
            }

            let read_result = {
                let mut guard = self.response.lock().unwrap_or_else(|e| e.into_inner());
                match guard.as_mut() {
                    Some(resp) => resp.read(buf),
                    None => continue,
                }
            };
            match read_result {
                Ok(n) if n > 0 => {
                    self.pos += n as u64;
                    self.empty_responses = 0;
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                // The end of this ranged chunk, or a broken connection: the next
                // request goes on from `self.pos`. The end of the whole resource
                // is `total_len`, or a server that has no more to send.
                ended if self.seekable => {
                    *self.response.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    let Some(&delay) = RECONNECT_DELAYS.get(self.empty_responses) else {
                        return ended.and(Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "the server keeps closing the connection",
                        )));
                    };
                    self.empty_responses += 1;
                    sleep_unless_stopped(delay, &self.stop)?;
                }
                ended => return ended,
            }
        }
    }
}

impl Seek for HttpRangeReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if !self.seekable {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let target = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
            SeekFrom::End(delta) => self.total_len.and_then(|len| len.checked_add_signed(delta)),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;

        if target == self.pos {
            return Ok(self.pos);
        }
        if let Some(ahead) = target.checked_sub(self.pos) {
            if ahead <= MAX_READ_AHEAD && self.response_end.is_some_and(|end| target < end) {
                let mut guard = self.response.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(resp) = guard.as_mut() {
                    let skipped = io::copy(&mut resp.by_ref().take(ahead), &mut io::sink());
                    if skipped.is_ok_and(|n| n == ahead) {
                        self.pos = target;
                        return Ok(self.pos);
                    }
                }
            }
        }
        self.pos = target;
        // Reopen lazily on the next read so consecutive seeks do not send wasted requests.
        *self.response.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.response_end = None;
        Ok(self.pos)
    }
}

/// Unified pure-Rust readable/seekable media source for containers and audio.
pub enum MediaInput {
    File {
        file: File,
        len: Option<u64>,
    },
    Piped(BlockingPipedReader),
    Http(HttpRangeReader),
    /// Replays bytes already read for container sniffing on a non-seekable input.
    Prefixed {
        prefix: Vec<u8>,
        pos: usize,
        rest: Box<MediaInput>,
    },
}

impl MediaInput {
    /// Opens a local file path or HTTP(S) URL with a custom stop predicate.
    pub fn open_path(path: &str, stop: StopFn) -> Result<(Self, bool), OpenError> {
        if is_http_url(path) {
            let (reader, is_streaming) = HttpRangeReader::open(path, stop)?;
            Ok((MediaInput::Http(reader), is_streaming))
        } else {
            let file = File::open(path).map_err(|e| {
                OpenError::Other(MediaError::Open(format!(
                    "{ERROR_OPENING_VIDEO}: {path} ({e})"
                )))
            })?;
            let len = file.metadata().ok().map(|m| m.len());
            Ok((MediaInput::File { file, len }, false))
        }
    }

    /// Wraps a [`PipeStream`] with a stop predicate.
    pub fn from_pipe(stream: Box<dyn PipeStream>, stop: StopFn) -> Self {
        MediaInput::Piped(BlockingPipedReader::new(stream, stop))
    }

    /// Wraps a non-seekable input so `prefix` bytes are replayed before reading further.
    pub fn with_prefix(self, prefix: Vec<u8>) -> Self {
        if prefix.is_empty() {
            return self;
        }
        MediaInput::Prefixed {
            prefix,
            pos: 0,
            rest: Box::new(self),
        }
    }

    /// Reads the first bytes, for [`sniff_container`](crate::sniff_container), and goes
    /// back to the start.
    pub fn sniff(mut self) -> std::io::Result<(Self, Vec<u8>)> {
        let mut head = Vec::new();
        let limit = crate::SNIFFED_BYTES as u64;
        (&mut self).take(limit).read_to_end(&mut head)?;
        let input = if self.seek(SeekFrom::Start(0)).is_ok() {
            self
        } else {
            self.with_prefix(head.clone())
        };
        Ok((input, head))
    }

    /// Also stops reading as soon as `flag` is set.
    #[must_use]
    pub fn or_stop_on(mut self, flag: &Arc<AtomicBool>) -> Self {
        self.add_stop_flag(flag);
        self
    }

    fn add_stop_flag(&mut self, flag: &Arc<AtomicBool>) {
        match self {
            MediaInput::File { .. } => {}
            MediaInput::Piped(piped) => piped.stop = stop_or_flag(Arc::clone(&piped.stop), flag),
            MediaInput::Http(http) => http.stop = stop_or_flag(Arc::clone(&http.stop), flag),
            MediaInput::Prefixed { rest, .. } => rest.add_stop_flag(flag),
        }
    }

    /// Whether this input can reliably seek backwards/forwards.
    pub fn is_seekable(&self) -> bool {
        match self {
            MediaInput::File { .. } => true,
            MediaInput::Piped(p) => p.is_complete() || p.waits_for_the_end(),
            MediaInput::Http(h) => h.seekable,
            MediaInput::Prefixed { .. } => false,
        }
    }

    /// Reads the last bytes of a file that can be read from anywhere, but not many over a
    /// network. Returns where they start, too.
    pub(crate) fn read_end(&mut self) -> Option<(u64, Vec<u8>)> {
        let limit = match self {
            MediaInput::File { .. } => 4 << 20,
            _ => 256 << 10,
        };
        let len = self.byte_len().filter(|_| self.is_seekable())?;
        let start = len.saturating_sub(limit);
        self.seek(SeekFrom::Start(start)).ok()?;
        let mut end = Vec::new();
        self.take(limit).read_to_end(&mut end).ok()?;
        Some((start, end))
    }

    /// Total byte length if known without seeking to end.
    pub fn byte_len(&self) -> Option<u64> {
        match self {
            MediaInput::File { len, .. } => *len,
            MediaInput::Piped(_) => None,
            MediaInput::Http(h) => h.total_len,
            MediaInput::Prefixed { rest, .. } => rest.byte_len(),
        }
    }
}

impl Read for MediaInput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            MediaInput::File { file, .. } => file.read(buf),
            MediaInput::Piped(p) => p.read(buf),
            MediaInput::Http(h) => h.read(buf),
            MediaInput::Prefixed { prefix, pos, rest } => {
                if *pos < prefix.len() {
                    let take = (prefix.len() - *pos).min(buf.len());
                    buf[..take].copy_from_slice(&prefix[*pos..*pos + take]);
                    *pos += take;
                    Ok(take)
                } else {
                    rest.read(buf)
                }
            }
        }
    }
}

impl Seek for MediaInput {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            MediaInput::File { file, .. } => file.seek(pos),
            MediaInput::Piped(p) => p.seek(pos),
            MediaInput::Http(h) => h.seek(pos),
            MediaInput::Prefixed {
                pos: p,
                prefix,
                rest,
            } => match pos {
                SeekFrom::Current(0) if *p < prefix.len() => Ok(*p as u64),
                SeekFrom::Current(0) => rest.seek(pos),
                _ => Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unseekable stream",
                )),
            },
        }
    }
}

impl MediaSource for MediaInput {
    fn is_seekable(&self) -> bool {
        MediaInput::is_seekable(self)
    }

    fn byte_len(&self) -> Option<u64> {
        MediaInput::byte_len(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_loopback() {
        assert!(is_loopback("http://127.0.0.1:5000/a/index.m3u8"));
        assert!(is_loopback("http://localhost/x"));
        assert!(is_loopback("http://[::1]:80/x"));
        assert!(!is_loopback("https://rr1.googlevideo.com/videoplayback"));
        assert!(!is_loopback("http://example.com:127/x"));
    }

    #[test]
    fn test_parse_content_range() {
        assert_eq!(
            parse_content_range("bytes 0-99/1000"),
            (Some(99), Some(1000))
        );
        assert_eq!(parse_content_range("bytes 50-99/*"), (Some(99), None));
        assert_eq!(parse_content_range("invalid"), (None, None));
    }

    /// Serves `0123456789` on localhost, and in one response at most `per_response`
    /// bytes of what it promised. Counts the requests.
    fn serve_digits(per_response: usize) -> (String, Arc<Mutex<usize>>) {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/digits", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(0));
        let counter = Arc::clone(&requests);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                *counter.lock().unwrap() += 1;
                let lines = BufReader::new(&stream).lines().map_while(Result::ok);
                let range = lines
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| {
                        Some(
                            line.to_lowercase()
                                .strip_prefix("range: bytes=")?
                                .to_string(),
                        )
                    })
                    .unwrap();
                let from: usize = range.split('-').next().unwrap().parse().unwrap();
                let body = &b"0123456789"[from..];
                let _ = write!(
                    stream,
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-9/10\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body[..body.len().min(per_response)]);
            }
        });
        (url, requests)
    }

    #[test]
    fn test_http_goes_on_where_the_connection_broke() {
        let (url, _) = serve_digits(4);
        let (mut input, _) = MediaInput::open_path(&url, Arc::new(|| false)).unwrap();
        let mut all = Vec::new();
        input.read_to_end(&mut all).unwrap();
        assert_eq!(&all, b"0123456789");
    }

    #[test]
    fn test_http_gives_up_on_a_server_that_sends_nothing() {
        let (url, requests) = serve_digits(0);
        let (mut input, _) = MediaInput::open_path(&url, Arc::new(|| false)).unwrap();
        assert!(input.read(&mut [0; 4]).is_err());
        assert_eq!(*requests.lock().unwrap(), 1 + RECONNECT_DELAYS.len());
    }

    #[test]
    fn test_http_short_skip_keeps_the_connection() {
        let (url, requests) = serve_digits(10);
        let (mut input, _) = MediaInput::open_path(&url, Arc::new(|| false)).unwrap();
        let mut two = [0; 2];
        input.read_exact(&mut two).unwrap();
        input.seek(SeekFrom::Current(3)).unwrap();
        input.read_exact(&mut two).unwrap();
        assert_eq!((&two, *requests.lock().unwrap()), (b"56", 1));
        input.seek(SeekFrom::Start(1)).unwrap();
        input.read_exact(&mut two).unwrap();
        assert_eq!((&two, *requests.lock().unwrap()), (b"12", 2));
    }

    #[test]
    fn test_media_input_with_prefix_replays_bytes() {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut tmp, b"0123456789").unwrap();
        let (mut input, _) =
            MediaInput::open_path(tmp.path().to_str().unwrap(), Arc::new(|| false)).unwrap();
        let mut head = [0u8; 4];
        input.read_exact(&mut head).unwrap();
        let mut prefixed = input.with_prefix(head.to_vec());
        assert!(!prefixed.is_seekable());
        let mut all = Vec::new();
        prefixed.read_to_end(&mut all).unwrap();
        assert_eq!(&all, b"0123456789");
    }
}
