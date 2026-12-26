//! Pure-Rust media input sources: local files, blocking piped streams, and
//! chunked HTTP `Range` requests over `reqwest`.

use crate::common::errors::{ERROR_OPENING_VIDEO, MyError};
use crate::common::sync::Cancel;
use crate::pipeline::piped::PipedReader;
use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use symphonia_core::io::MediaSource;

/// Why a video or audio source couldn't be opened.
#[derive(Debug)]
pub(crate) enum OpenError {
    /// The server answered 403 Forbidden.
    Forbidden,
    Other(MyError),
}

impl OpenError {
    pub(crate) fn into_error(self, path: &str) -> MyError {
        match self {
            OpenError::Forbidden => MyError::Application(format!(
                "{ERROR_OPENING_VIDEO}: {path} (HTTP 403 Forbidden)"
            )),
            OpenError::Other(e) => e,
        }
    }
}

/// Callback checked while blocking on pipe or network reads.
pub(crate) type StopFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Chunk size for YouTube `googlevideo.com` ranged requests (avoids throttling).
const GOOGLEVIDEO_CHUNK_BYTES: u64 = 10 * 1024 * 1024;
/// Chunk size for general seekable HTTP streams.
const HTTP_CHUNK_BYTES: u64 = 2 * 1024 * 1024;
/// Backoff delays between transient HTTP read reconnect attempts.
const RECONNECT_DELAYS: [Duration; 3] = [
    Duration::from_secs(0),
    Duration::from_secs(1),
    Duration::from_secs(3),
];
/// Timeout per HTTP request.
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether an http(s) URL points at this computer.
pub(crate) fn is_loopback(url: &str) -> bool {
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
pub(crate) fn is_http_url(path: &str) -> bool {
    path.starts_with("http://") || path.starts_with("https://")
}

/// Wraps [`PipedReader`] so `Interrupted` retries until bytes arrive or `stop` fires.
pub(crate) struct BlockingPipedReader {
    inner: PipedReader,
    stop: StopFn,
}

impl BlockingPipedReader {
    pub(crate) fn new(inner: PipedReader, stop: StopFn) -> Self {
        Self { inner, stop }
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.inner.is_complete()
    }

    pub(crate) fn waits_for_the_end(&self) -> bool {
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
pub(crate) struct HttpRangeReader {
    client: Client,
    url: String,
    chunk_size: u64,
    total_len: Option<u64>,
    seekable: bool,
    pos: u64,
    /// Remaining end (exclusive) of the current ranged response, if bounded.
    response_end: Option<u64>,
    response: Mutex<Option<Response>>,
    stop: StopFn,
}

impl HttpRangeReader {
    pub(crate) fn open(url: &str, stop: StopFn) -> Result<(Self, bool), OpenError> {
        let client = Client::builder()
            .timeout(HTTP_TIMEOUT)
            .user_agent(concat!("tplay/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| {
                OpenError::Other(MyError::Application(format!(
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
                OpenError::Other(MyError::Application(format!(
                    "{ERROR_OPENING_VIDEO}: {url} ({e})"
                )))
            })?;

        let status = resp.status();
        if status == StatusCode::FORBIDDEN {
            return Err(OpenError::Forbidden);
        }
        if !status.is_success() {
            return Err(OpenError::Other(MyError::Application(format!(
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
                stop,
            },
            is_streaming,
        ))
    }

    fn open_range(&self, start: u64) -> io::Result<(Response, Option<u64>)> {
        let mut last_err = None;
        for delay in RECONNECT_DELAYS {
            if (self.stop)() {
                return Err(io::Error::other("stopped"));
            }
            if !delay.is_zero() {
                std::thread::sleep(delay);
                if (self.stop)() {
                    return Err(io::Error::other("stopped"));
                }
            }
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
                    if status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND {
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
                Ok(0) => {
                    // End of this ranged chunk (or EOF of the whole resource).
                    *self.response.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    if !self.seekable {
                        return Ok(0);
                    }
                    if let Some(total) = self.total_len {
                        if self.pos >= total {
                            return Ok(0);
                        }
                    } else if self.response_end.is_some_and(|end| self.pos < end) {
                        return Ok(0);
                    }
                    continue;
                }
                Ok(n) => {
                    self.pos += n as u64;
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if self.seekable => {
                    // Drop the broken connection and reopen at `self.pos`.
                    *self.response.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    if (self.stop)() {
                        return Err(io::Error::other("stopped"));
                    }
                    match self.open_range(self.pos) {
                        Ok((resp, resp_end)) => {
                            *self.response.lock().unwrap_or_else(|e| e.into_inner()) = Some(resp);
                            self.response_end = resp_end;
                            continue;
                        }
                        Err(_) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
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
        self.pos = target;
        // Reopen lazily on the next read so consecutive seeks do not send wasted requests.
        *self.response.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.response_end = None;
        Ok(self.pos)
    }
}

/// Unified pure-Rust readable/seekable media source for containers and audio.
pub(crate) enum MediaInput {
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
    /// Opens a local file path or HTTP(S) URL.
    pub(crate) fn open_path(path: &str, cancel: &Cancel) -> Result<(Self, bool), OpenError> {
        let cancel = cancel.clone();
        Self::open_path_with_stop(path, Arc::new(move || cancel.is_cancelled()))
    }

    /// Opens a local file path or HTTP(S) URL with a custom stop predicate.
    pub(crate) fn open_path_with_stop(path: &str, stop: StopFn) -> Result<(Self, bool), OpenError> {
        if is_http_url(path) {
            let (reader, is_streaming) = HttpRangeReader::open(path, stop)?;
            Ok((MediaInput::Http(reader), is_streaming))
        } else {
            let file = File::open(path).map_err(|e| {
                OpenError::Other(MyError::Application(format!(
                    "{ERROR_OPENING_VIDEO}: {path} ({e})"
                )))
            })?;
            let len = file.metadata().ok().map(|m| m.len());
            Ok((MediaInput::File { file, len }, false))
        }
    }

    /// Wraps a [`PipedReader`] with a stop predicate.
    pub(crate) fn from_piped(reader: PipedReader, stop: StopFn) -> Self {
        MediaInput::Piped(BlockingPipedReader::new(reader, stop))
    }

    /// Wraps a non-seekable input so `prefix` bytes are replayed before reading further.
    pub(crate) fn with_prefix(self, prefix: Vec<u8>) -> Self {
        if prefix.is_empty() {
            return self;
        }
        MediaInput::Prefixed {
            prefix,
            pos: 0,
            rest: Box::new(self),
        }
    }

    /// Whether this input can reliably seek backwards/forwards.
    pub(crate) fn is_seekable(&self) -> bool {
        match self {
            MediaInput::File { .. } => true,
            MediaInput::Piped(p) => p.is_complete() || p.waits_for_the_end(),
            MediaInput::Http(h) => h.seekable,
            MediaInput::Prefixed { .. } => false,
        }
    }

    /// Total byte length if known without seeking to end.
    pub(crate) fn byte_len(&self) -> Option<u64> {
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

    #[test]
    fn test_media_input_with_prefix_replays_bytes() {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut tmp, b"0123456789").unwrap();
        let (mut input, _) =
            MediaInput::open_path(tmp.path().to_str().unwrap(), &Cancel::default()).unwrap();
        let mut head = [0u8; 4];
        input.read_exact(&mut head).unwrap();
        let mut prefixed = input.with_prefix(head.to_vec());
        assert!(!prefixed.is_seekable());
        let mut all = Vec::new();
        prefixed.read_to_end(&mut all).unwrap();
        assert_eq!(&all, b"0123456789");
    }
}
