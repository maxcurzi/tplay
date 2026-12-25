//! FFmpeg-based video decoder that replaces OpenCV's VideoCapture.
//!
//! Provides frame-by-frame video decoding, seeking, and position tracking
//! using the `ffmpeg-next` crate (Rust bindings to libavformat/libavcodec/libswscale).

use super::piped::Piped;
use crate::common::{errors::*, sync::Cancel};
use image::{DynamicImage, ImageBuffer, Rgb};

use ffmpeg_next as ffmpeg;
use ffmpeg_next::Dictionary;
use ffmpeg_next::format::{
    Pixel,
    context::{Input, StreamIo},
    input_from_stream_with_interrupt, input_with_interrupt, input_with_interrupt_and_dictionary,
};
use ffmpeg_next::media::Type;
use ffmpeg_next::software::scaling::{context::Context as ScalingContext, flag::Flags};
use ffmpeg_next::util::frame::video::Video as FfmpegFrame;

use std::sync::Once;
use std::time::{Duration, Instant};

/// How long a seek on a network stream may spend decoding from the keyframe
/// to the target before giving up and playing from where it got to. Checked
/// between packets, so a read that waits for the network can exceed it.
const STREAM_SEEK_BUDGET: Duration = Duration::from_millis(1500);
/// How long it decodes, from the first frame on, before judging whether it can
/// get there in time.
const STREAM_SEEK_TRIAL: Duration = Duration::from_millis(400);

static FFMPEG_INIT: Once = Once::new();

fn ensure_ffmpeg_init() {
    FFMPEG_INIT.call_once(|| {
        ffmpeg::init().expect("Failed to initialize ffmpeg");
        // Suppress ffmpeg's verbose logging (HLS segment fetches, etc.)
        // to avoid dumping noise to stderr on exit.
        ffmpeg::log::set_level(ffmpeg::log::Level::Fatal);
    });
}

/// Whether an http(s) URL points at this computer.
fn is_loopback(url: &str) -> bool {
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

/// Returns true if the path looks like a streaming URL that FFmpeg can open directly.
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

/// What a scaler was built for.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ScalerKey {
    format: Pixel,
    src: (u32, u32),
    dst: (u32, u32),
    smooth: bool,
}

/// An FFmpeg-based video decoder providing frame iteration, seeking, and position tracking.
#[allow(dead_code)]
pub struct VideoDecoder {
    input_ctx: ffmpeg::format::context::Input,
    video_stream_index: usize,
    decoder: ffmpeg::decoder::Video,
    /// Converts decoded frames to RGB at `output_size`, built on first use and
    /// rebuilt when the source format or the output size changes.
    scaler: Option<(ScalerKey, ScalingContext)>,
    /// Bicubic (sharper) scaling instead of area averaging / bilinear.
    smooth: bool,
    /// Size frames are converted to. `None`: the source size.
    output_size: Option<(u32, u32)>,
    /// The frame `next_frame` returned last, as decoded (at the source size).
    last_decoded: Option<FfmpegFrame>,
    /// Total number of frames (estimated from stream metadata, may be 0 if unknown).
    total_frames: i64,
    /// Stream time base as a rational number (for timestamp conversion).
    time_base: ffmpeg::Rational,
    /// Duration of the stream in time_base units.
    stream_duration: i64,
    /// Current frame position (0-based), tracked manually.
    current_frame: i64,
    /// The position in seconds (from the last frame's own timestamp):
    /// what playback syncs on, whatever frame rate the file claims.
    current_secs: f64,
    /// FPS of the video stream.
    fps: f64,
    /// Whether we've reached EOF.
    eof: bool,
    /// Whether the demuxer is exhausted and the decoder is being drained of
    /// the frames it still holds (frame-threaded decoding buffers several).
    draining: bool,
    /// Whether the source is a network stream (affects seek behavior).
    is_streaming: bool,
    /// PTS (in seconds) of the first decoded frame; used to normalise timestamps
    /// so that `current_frame` starts at 0 — matching mpv's `time-pos` behaviour.
    /// `None` until the first frame is decoded.
    pts_offset_secs: Option<f64>,
    /// The file's start time (seconds), when it says.
    start_offset: Option<f64>,
}

// SAFETY: The raw pointers in ffmpeg-next's ScalingContext and decoder contexts
// are only accessed from one thread at a time (VideoDecoder is not Clone and is
// moved into exactly one thread). FFmpeg's decoding API is safe for single-threaded use.
unsafe impl Send for VideoDecoder {}

/// Why a video couldn't be opened.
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

/// Opens a file or a network stream. Returns whether it is one that arrives slowly
/// (see `VideoDecoder::is_streaming`) as well.
pub(crate) fn open_input(path: &str, cancel: &Cancel) -> Result<(Input, bool), OpenError> {
    ensure_ffmpeg_init();

    let is_network = path.starts_with("http://") || path.starts_with("https://");
    // A stream from this computer (an app's local server) reads as fast
    // as a file: seek in it exactly, like one, rather than with the
    // allowances made for slow, rate-limited streams.
    let is_streaming = is_network && !is_loopback(path);

    let input_ctx = if is_network {
        let mut opts = Dictionary::new();
        // Buffer up to 5 MB before starting playback to reduce stutter
        opts.set("buffer_size", "5242880");
        // Allow up to 10 seconds of analysis to detect streams properly
        opts.set("analyzeduration", "10000000");
        // Increase probe size for better format detection
        opts.set("probesize", "5000000");
        // Give up on a read that gets no data for 10 s (without this a
        // stalled connection hangs playback, seeks included) and carry on
        // from the same place over a new connection. After waits of 0, 1
        // and 3 s FFmpeg stops trying. (Not `reconnect_streamed`: a video
        // of unknown length would start over whenever it ends.)
        opts.set("rw_timeout", "10000000");
        opts.set("reconnect", "1");
        opts.set("reconnect_delay_max", "5");
        // YouTube throttles an open-ended request to about the video's
        // average bitrate (measured: 172 KB/s), so fast-motion scenes,
        // which need more, stall for seconds. Requests for a bounded
        // range are served at full speed (measured: 66 MB/s), so ask in
        // 10 MB pieces, as yt-dlp does. (FFmpeg 8.1 added this option;
        // older versions ignore it.)
        if path.contains(".googlevideo.com/") {
            opts.set("request_size", "10485760");
        }
        let cancel = cancel.clone();
        input_with_interrupt_and_dictionary(&path, move || cancel.is_cancelled(), opts)
    } else {
        let cancel = cancel.clone();
        input_with_interrupt(&path, move || cancel.is_cancelled())
    }
    .map_err(|e| match e {
        ffmpeg::Error::HttpForbidden => OpenError::Forbidden,
        e => OpenError::Other(MyError::Application(format!(
            "{}: {} ({:?})",
            ERROR_OPENING_VIDEO, path, e
        ))),
    })?;
    Ok((input_ctx, is_streaming))
}

/// Opens what comes through a pipe.
pub(crate) fn open_piped_input(piped: &Piped, cancel: &Cancel) -> Result<Input, MyError> {
    ensure_ffmpeg_init();
    let reader = StreamIo::from_read_seek(piped.reader(cancel)?);
    let cancel = cancel.clone();
    reader
        .and_then(|reader| {
            input_from_stream_with_interrupt(reader, None, None, move || cancel.is_cancelled())
        })
        .map_err(|e| MyError::Application(format!("{ERROR_OPENING_VIDEO}: the pipe ({e:?})")))
}

impl VideoDecoder {
    /// Opens a video file and prepares the decoder.
    #[cfg(test)]
    pub fn open(path: &str) -> Result<Self, MyError> {
        Self::try_open(path, &Cancel::default()).map_err(|e| e.into_error(path))
    }

    /// Opens a video and prepares the decoder. Setting `cancel` interrupts reading
    /// from the network, now and during playback.
    pub(crate) fn try_open(path: &str, cancel: &Cancel) -> Result<Self, OpenError> {
        let (input_ctx, is_streaming) = open_input(path, cancel)?;
        Self::with_input(input_ctx, is_streaming).map_err(OpenError::Other)
    }

    /// Prepares the decoder for an opened input.
    pub(crate) fn with_input(
        input_ctx: ffmpeg::format::context::Input,
        is_streaming: bool,
    ) -> Result<Self, MyError> {
        let stream = input_ctx.streams().best(Type::Video).ok_or_else(|| {
            MyError::Application(format!("{}: no video stream", ERROR_OPENING_VIDEO))
        })?;

        let video_stream_index = stream.index();
        let time_base = stream.time_base();
        let stream_duration = stream.duration();
        let total_frames = stream.frames();

        let mut context_decoder =
            ffmpeg::codec::context::Context::from_parameters(stream.parameters())
                .map_err(|e| MyError::Application(format!("{}: {:?}", ERROR_OPENING_VIDEO, e)))?;

        // Decode across all cores; `count: 0` lets FFmpeg pick the thread count.
        // Without this the decoder is single-threaded, which can't keep up with
        // high-resolution H.264/AV1 streams.
        // (`Config::kind` rather than a struct literal: the struct grows an
        // extra field when built against FFmpeg older than 6.0.)
        context_decoder.set_threading(ffmpeg::threading::Config::kind(
            ffmpeg::threading::Type::Frame,
        ));

        let decoder = context_decoder
            .decoder()
            .video()
            .map_err(|e| MyError::Application(format!("{}: {:?}", ERROR_OPENING_VIDEO, e)))?;

        let fps = {
            // The average isn't always known; then the nominal one is close.
            [stream.avg_frame_rate(), stream.rate()]
                .into_iter()
                .find(|r| r.numerator() > 0 && r.denominator() > 0)
                .map_or(30.0, f64::from)
        };

        // FFmpeg's converter ends the whole program when asked for this one.
        if decoder.format() == Pixel::None {
            return Err(MyError::Application(format!(
                "{ERROR_OPENING_VIDEO}: its picture format can't be made out (is the file complete?)"
            )));
        }

        // Build the converter for the source size now, so a format FFmpeg
        // can't convert is reported here rather than ending playback silently.
        let key = ScalerKey {
            format: decoder.format(),
            src: (decoder.width(), decoder.height()),
            dst: (decoder.width(), decoder.height()),
            smooth: false,
        };
        let scaler = ScalingContext::get(
            key.format,
            key.src.0,
            key.src.1,
            Pixel::RGB24,
            key.dst.0,
            key.dst.1,
            Flags::BILINEAR,
        )
        .map_err(|e| {
            MyError::Application(format!(
                "{}: failed to create scaler ({:?})",
                ERROR_OPENING_VIDEO, e
            ))
        })?;

        // Positions count from the file's start time, as mpv's do (it
        // rebases on it), so the picture and the sound agree whether playback
        // starts at the top or partway in.
        // SAFETY: reads a plain field of the open format context.
        let start_offset = match unsafe { (*input_ctx.as_ptr()).start_time } {
            t if t == i64::MIN => None,
            t => Some(t as f64 / 1_000_000.0),
        };

        Ok(Self {
            input_ctx,
            video_stream_index,
            decoder,
            scaler: Some((key, scaler)),
            smooth: false,
            output_size: None,
            last_decoded: None,
            total_frames,
            time_base,
            stream_duration,
            current_frame: 0,
            current_secs: 0.0,
            fps,
            eof: false,
            draining: false,
            is_streaming,
            pts_offset_secs: start_offset,
            start_offset,
        })
    }

    /// Returns the FPS of the video.
    pub fn fps(&self) -> f64 {
        self.fps
    }

    /// Returns the source video dimensions (width, height).
    pub fn dimensions(&self) -> (u32, u32) {
        (self.decoder.width(), self.decoder.height())
    }

    /// Returns whether the source is a network stream.
    pub fn is_streaming(&self) -> bool {
        self.is_streaming
    }

    /// Returns the total duration in seconds, or None if unknown.
    pub fn duration_secs(&self) -> Option<f64> {
        // Try stream-level duration first (in time_base units)
        if self.stream_duration > 0 && self.time_base.numerator() > 0 {
            return Some(
                self.stream_duration as f64 * self.time_base.numerator() as f64
                    / self.time_base.denominator() as f64,
            );
        }
        // Fallback: format-level duration (in AV_TIME_BASE = microseconds)
        let fmt_duration = self.input_ctx.duration();
        if fmt_duration > 0 {
            return Some(fmt_duration as f64 / 1_000_000.0);
        }
        None
    }

    /// Sets the size frames are converted to. Scaling inside the color
    /// conversion is far cheaper than converting at the source size and
    /// shrinking afterwards: a 1080p frame is ~6 MB of RGB, the terminal
    /// needs a few hundred KB.
    ///
    /// `smooth` scales with a bicubic filter, like `--smooth` does for images.
    pub fn set_output_size(&mut self, width: u32, height: u32, smooth: bool) {
        if width > 0 && height > 0 {
            self.output_size = Some((width, height));
        }
        self.smooth = smooth;
    }

    /// Decodes and returns the next frame as a `DynamicImage`.
    pub fn next_frame(&mut self) -> Option<DynamicImage> {
        let decoded = self.next_decoded()?;
        let image = self.convert(&decoded);
        self.last_decoded = Some(decoded);
        image
    }

    /// Converts the frame `next_frame` returned last again, at the current
    /// output size. Frames are scaled down as they are converted, so a paused
    /// picture that has to grow needs this to stay sharp.
    pub fn reconvert_last(&mut self) -> Option<DynamicImage> {
        let decoded = self.last_decoded.take()?;
        let image = self.convert(&decoded);
        self.last_decoded = Some(decoded);
        image
    }

    /// Decodes the next frame without converting it.
    fn next_decoded(&mut self) -> Option<FfmpegFrame> {
        if self.eof {
            return None;
        }
        // Try to receive already-buffered decoded frames first
        if let Some(img) = self.receive_frame() {
            return Some(img);
        }
        if self.draining {
            // The decoder has handed back everything it had buffered.
            self.eof = true;
            return None;
        }
        // Feed packets until we get a frame or reach EOF
        loop {
            match self.next_video_packet() {
                Some(packet) => {
                    if self.decoder.send_packet(&packet).is_err() {
                        continue;
                    }
                    if let Some(img) = self.receive_frame() {
                        return Some(img);
                    }
                }
                None => {
                    // Demuxer exhausted — flush the decoder and drain the
                    // frames it still holds, one per call.
                    self.draining = true;
                    let _ = self.decoder.send_eof();
                    let img = self.receive_frame();
                    if img.is_none() {
                        self.eof = true;
                    }
                    return img;
                }
            }
        }
    }

    /// Converts a decoded frame to RGB at the output size.
    fn convert(&mut self, decoded: &FfmpegFrame) -> Option<DynamicImage> {
        let (src_w, src_h) = (decoded.width(), decoded.height());
        let (dst_w, dst_h) = self.output_size.unwrap_or((src_w, src_h));
        let key = ScalerKey {
            format: decoded.format(),
            src: (src_w, src_h),
            dst: (dst_w, dst_h),
            smooth: self.smooth,
        };
        if self.scaler.as_ref().is_none_or(|(k, _)| *k != key) {
            // Area averaging when shrinking: every source pixel counts, so
            // fine detail doesn't shimmer the way it does when sampling.
            let flags = if key.smooth {
                Flags::BICUBIC
            } else if dst_w < src_w || dst_h < src_h {
                Flags::AREA
            } else {
                Flags::BILINEAR
            };
            let scaler =
                ScalingContext::get(key.format, src_w, src_h, Pixel::RGB24, dst_w, dst_h, flags)
                    .ok()?;
            self.scaler = Some((key, scaler));
        }
        let (_, scaler) = self.scaler.as_mut()?;
        let mut rgb_frame = FfmpegFrame::empty();
        scaler.run(decoded, &mut rgb_frame).ok()?;
        frame_to_image(&rgb_frame)
    }

    /// Receives a decoded frame from the decoder.
    /// Updates `current_frame` from PTS for accurate position tracking after seeks.
    fn receive_frame(&mut self) -> Option<FfmpegFrame> {
        let mut decoded = FfmpegFrame::empty();
        if self.decoder.receive_frame(&mut decoded).is_ok() {
            // Update position from PTS (accurate after seeks)
            if let Some(pts) = decoded.pts() {
                let secs = pts as f64 * self.time_base.numerator() as f64
                    / self.time_base.denominator() as f64;
                // Record the first PTS so we can normalise to 0-based time,
                // matching mpv's `time-pos` which always starts at 0.
                let offset = *self.pts_offset_secs.get_or_insert(secs);
                self.current_frame = ((secs - offset) * self.fps).round() as i64;
                self.current_secs = (secs - offset).max(0.0);
            } else {
                self.current_frame += 1;
                self.current_secs += 1.0 / self.fps.max(1.0);
            }
            Some(decoded)
        } else {
            None
        }
    }

    /// Get the next packet belonging to the video stream.
    fn next_video_packet(&mut self) -> Option<ffmpeg::Packet> {
        loop {
            let mut packet_iter = self.input_ctx.packets();
            match packet_iter.next() {
                Some((stream, packet)) => {
                    if stream.index() == self.video_stream_index {
                        return Some(packet);
                    }
                    // skip non-video packets
                }
                None => return None,
            }
        }
    }

    /// Skips `n` frames by decoding (and discarding) them.
    pub fn skip_frames(&mut self, n: usize) {
        for _ in 0..n {
            // Skipped frames are never shown: don't convert them.
            if self.next_decoded().is_none() {
                break;
            }
        }
    }

    /// Resets playback to the beginning.
    pub fn reset(&mut self) {
        // Seek to the very beginning
        let _ = self.input_ctx.seek(0, ..i64::MAX);
        self.decoder.flush();
        self.last_decoded = None;
        self.current_frame = 0;
        self.current_secs = 0.0;
        self.pts_offset_secs = self.start_offset;
        self.eof = false;
        self.draining = false;
    }

    /// Returns whether the decoder has reached the end of the stream.
    pub fn is_at_end(&self) -> bool {
        self.eof
    }

    /// Seeks to an absolute position in seconds.
    pub fn seek_to_seconds_abs(&mut self, seconds: f64) -> bool {
        self.seek_to_seconds(seconds.max(0.0))
    }

    /// Seeks by `seconds` relative to the current position.
    /// Positive values seek forward, negative values seek backward.
    /// Returns `true` if the seek was (at least partially) successful.
    pub fn seek_seconds(&mut self, seconds: f64) -> bool {
        // Compute current position in seconds
        let current_secs = self.current_secs;
        let target_secs = (current_secs + seconds).max(0.0);

        self.seek_to_seconds(target_secs)
    }

    /// Seeks to an absolute position in seconds.
    ///
    /// After the keyframe seek, decodes and discards frames up to the target
    /// position so that the next call to `next_frame()` returns the frame at
    /// (or just past) the requested time — matching the old OpenCV behaviour
    /// and keeping `current_frame` accurate for A/V sync.
    fn seek_to_seconds(&mut self, target_secs: f64) -> bool {
        // Convert from normalised (0-based) time back to absolute stream time
        let abs_secs = target_secs + self.pts_offset_secs.unwrap_or(0.0);
        // input_ctx.seek with stream_index=-1 expects AV_TIME_BASE (microseconds)
        let seek_ts = (abs_secs * 1_000_000.0) as i64;
        // decode_forward_to compares against PTS in stream time_base units
        let stream_ts = (abs_secs * self.time_base.denominator() as f64
            / self.time_base.numerator() as f64) as i64;

        // Seek to the nearest keyframe at or before the target.
        let result = self.input_ctx.seek(seek_ts, ..seek_ts + 1).is_ok();

        if result {
            self.decoder.flush();
            self.last_decoded = None;
            self.eof = false;
            self.draining = false;

            if self.is_streaming {
                // Keyframes can be seconds apart, so stopping at the keyframe
                // makes a short skip ahead land back where playback already
                // was. Decode forward to the target, but only for so long: on
                // a rate-limited stream that can take seconds, and playback
                // then continues from wherever it got to (callers resync the
                // audio to that position).
                self.decode_forward_to(stream_ts, Some(STREAM_SEEK_BUDGET));
            } else {
                // Decode forward from the keyframe to the exact target
                // for frame-accurate seeking.
                self.decode_forward_to(stream_ts, None);
            }
        }
        result
    }

    /// Decode and discard frames until the next frame's PTS reaches `target_ts`.
    /// Updates `current_frame` from the PTS of the last consumed frame so that
    /// the position counter stays accurate after a seek.
    ///
    /// A `budget` stops it early: when it runs out, or as soon as it is clear
    /// that it won't be enough. Only once a frame has been decoded, though, so
    /// the position always reflects where the seek actually landed.
    fn decode_forward_to(&mut self, target_ts: i64, budget: Option<Duration>) {
        let started = Instant::now();
        let mut decoded = None;
        let mut until_first = Duration::ZERO;
        loop {
            if let (Some(budget), Some((first, last))) = (budget, decoded) {
                let share = (last - first) as f64 / (target_ts.saturating_sub(first)).max(1) as f64;
                let since_first = started.elapsed() - until_first;
                if !worth_decoding_on(until_first, since_first, share, budget) {
                    return;
                }
            } else {
                until_first = started.elapsed();
            }
            match self.next_video_packet() {
                Some(packet) => {
                    if self.decoder.send_packet(&packet).is_err() {
                        continue;
                    }
                    if self.consume_decoded_up_to(target_ts, &mut decoded) {
                        return;
                    }
                }
                None => {
                    // Ran out of packets: the decoder may still hold buffered
                    // frames (frame-threaded decoding lags behind the input),
                    // so flush it before declaring EOF.
                    self.draining = true;
                    let _ = self.decoder.send_eof();
                    if !self.consume_decoded_up_to(target_ts, &mut decoded) {
                        self.eof = true;
                    }
                    return;
                }
            }
        }
    }

    /// Consumes the frames the decoder currently holds, keeping `current_frame`
    /// up to date, and stops once one reaches `target_ts`.
    ///
    /// Returns `true` if the target was reached.
    /// Extends `span`, the PTS of the first and the last frame consumed.
    fn consume_decoded_up_to(&mut self, target_ts: i64, span: &mut Option<(i64, i64)>) -> bool {
        let mut decoded = FfmpegFrame::empty();
        while self.decoder.receive_frame(&mut decoded).is_ok() {
            let pts = decoded.pts().unwrap_or(0);
            *span = Some((span.map_or(pts, |(first, _)| first), pts));
            // Update current_frame from PTS (normalised by offset)
            let secs = pts as f64 * self.time_base.numerator() as f64
                / self.time_base.denominator() as f64;
            let offset = *self.pts_offset_secs.get_or_insert(secs);
            self.current_frame = ((secs - offset) * self.fps).round() as i64;
            self.current_secs = (secs - offset).max(0.0);

            if pts >= target_ts {
                return true;
            }
        }
        false
    }

    /// Seeks to a specific frame index (0-based).
    #[cfg(test)]
    pub fn seek_to_frame(&mut self, target_frame: usize) {
        let target_secs = target_frame as f64 / self.fps;
        self.seek_to_seconds(target_secs);
    }

    /// Returns the current frame position (0-based).
    pub fn get_position_frames(&self) -> i64 {
        self.current_frame
    }

    /// The position in seconds.
    pub fn position_secs(&self) -> f64 {
        self.current_secs
    }
}

/// Whether a seek should go on decoding: there is time left and, once it has had
/// a fair trial, it is on course to arrive within the budget.
///
/// `until_first` is how long the first frame took (waiting for the network,
/// mostly), and `share` (0-1) how much of the way from there to the target it has
/// decoded in the `since_first` that followed.
fn worth_decoding_on(
    until_first: Duration,
    since_first: Duration,
    share: f64,
    budget: Duration,
) -> bool {
    if until_first + since_first >= budget {
        return false;
    }
    // With a single frame there is no speed to judge yet.
    if since_first < STREAM_SEEK_TRIAL || share <= 0.0 {
        return true;
    }
    until_first.as_secs_f64() + since_first.as_secs_f64() / share <= budget.as_secs_f64()
}

/// Converts an RGB24 FFmpeg frame to a `DynamicImage`.
fn frame_to_image(frame: &FfmpegFrame) -> Option<DynamicImage> {
    let width = frame.width();
    let height = frame.height();
    let stride = frame.stride(0);
    let data = frame.data(0);

    // Build pixel buffer, handling stride != width*3
    let row_bytes = (width * 3) as usize;
    let mut pixels = Vec::with_capacity(row_bytes * height as usize);
    for y in 0..height as usize {
        let row_start = y * stride;
        pixels.extend_from_slice(&data[row_start..row_start + row_bytes]);
    }

    ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, pixels).map(DynamicImage::ImageRgb8)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::NamedTempFile;

    /// Creates a tiny synthetic test video (10 frames, 16x16, 10fps, red solid color).
    /// Returns a NamedTempFile that keeps the file alive for the duration of the test.
    pub(crate) fn create_test_video() -> NamedTempFile {
        let tmp = tempfile::Builder::new()
            .suffix(".mp4")
            .tempfile()
            .expect("Failed to create temp file");
        let path = tmp.path().to_str().unwrap().to_string();

        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=16x16:r=10:d=1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-t",
                "1",
                &path,
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("Failed to run ffmpeg to create test video");

        assert!(status.success(), "ffmpeg failed to create test video");
        tmp
    }

    #[test]
    fn test_is_loopback() {
        assert!(is_loopback("http://127.0.0.1:5000/a/index.m3u8"));
        assert!(is_loopback("http://localhost/x"));
        assert!(is_loopback("http://[::1]:80/x"));
        assert!(!is_loopback("https://rr1.googlevideo.com/videoplayback"));
        assert!(!is_loopback("http://example.com:127/x"));
    }

    #[test]
    fn test_open_invalid_path_returns_error() {
        let result = VideoDecoder::open("/nonexistent/path/to/video.mp4");
        assert!(result.is_err());
    }

    #[test]
    fn test_open_valid_video() {
        let tmp = create_test_video();
        let decoder = VideoDecoder::open(tmp.path().to_str().unwrap());
        assert!(decoder.is_ok());
        let decoder = decoder.unwrap();
        assert!(decoder.fps() > 0.0);
        assert!(!decoder.is_at_end());
        assert_eq!(decoder.get_position_frames(), 0);
    }

    #[test]
    fn test_next_frame_returns_valid_image() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        let frame = decoder.next_frame();
        assert!(frame.is_some());
        let img = frame.unwrap();
        assert_eq!(img.width(), 16);
        assert_eq!(img.height(), 16);
        assert_eq!(decoder.get_position_frames(), 0);
    }

    #[test]
    fn test_next_frame_rgb_values() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        let frame = decoder.next_frame().unwrap();
        let rgb = frame.to_rgb8();
        let pixel = rgb.get_pixel(8, 8);
        // Red video: R should be high, G and B should be low
        // (not exact 255/0/0 due to YUV420 conversion, but clearly red)
        assert!(
            pixel[0] > 200,
            "Red channel should be high, got {}",
            pixel[0]
        );
        assert!(
            pixel[1] < 50,
            "Green channel should be low, got {}",
            pixel[1]
        );
        assert!(
            pixel[2] < 50,
            "Blue channel should be low, got {}",
            pixel[2]
        );
    }

    #[test]
    fn test_skip_frames_advances_position() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        decoder.skip_frames(3);
        assert_eq!(decoder.get_position_frames(), 2);
    }

    #[test]
    fn test_eof_after_all_frames() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        // Exhaust all frames (10fps * 1s = ~10 frames)
        while decoder.next_frame().is_some() {}
        assert!(decoder.is_at_end());
        assert!(decoder.next_frame().is_none());
    }

    #[test]
    fn test_reset_returns_to_start() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        // Read a few frames
        for _ in 0..5 {
            decoder.next_frame();
        }
        assert!(decoder.get_position_frames() > 0);

        decoder.reset();
        assert_eq!(decoder.get_position_frames(), 0);
        assert!(!decoder.is_at_end());

        // Should be able to read frames again
        let frame = decoder.next_frame();
        assert!(frame.is_some());
    }

    #[test]
    fn test_seek_seconds_forward() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        let result = decoder.seek_seconds(0.5);
        assert!(result);
        assert!(!decoder.is_at_end());
        // Should be able to read a frame after seeking
        let frame = decoder.next_frame();
        assert!(frame.is_some());
    }

    #[test]
    fn test_seek_seconds_backward_clamps_to_zero() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        // Read some frames first
        for _ in 0..5 {
            decoder.next_frame();
        }
        // Seek backward further than current position
        let result = decoder.seek_seconds(-100.0);
        assert!(result);
        assert_eq!(decoder.get_position_frames(), 0);
    }

    #[test]
    fn test_seek_to_frame() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        decoder.seek_to_frame(5);
        assert!(!decoder.is_at_end());
        let frame = decoder.next_frame();
        assert!(frame.is_some());
    }

    #[test]
    fn test_open_builds_scaler() {
        let tmp = create_test_video();
        let decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        assert!(decoder.scaler.is_some());
    }

    #[test]
    fn test_set_output_size_scales_frames() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        decoder.set_output_size(8, 4, false);
        let frame = decoder.next_frame().unwrap();
        assert_eq!((frame.width(), frame.height()), (8, 4));
        // Still solid red after scaling.
        let rgb = frame.to_rgb8();
        let px = rgb.get_pixel(3, 2);
        assert!(px[0] > 200 && px[1] < 50 && px[2] < 50);
    }

    #[test]
    fn test_reconvert_last_uses_the_new_size() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        assert!(decoder.reconvert_last().is_none());
        decoder.set_output_size(4, 2, false);
        decoder.next_frame().unwrap();
        let position = decoder.get_position_frames();
        decoder.set_output_size(12, 8, false);
        let frame = decoder.reconvert_last().unwrap();
        assert_eq!((frame.width(), frame.height()), (12, 8));
        // Same frame: the position hasn't moved.
        assert_eq!(decoder.get_position_frames(), position);
    }

    #[test]
    fn test_set_output_size_smooth_rebuilds_scaler() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        decoder.set_output_size(8, 8, true);
        let frame = decoder.next_frame().unwrap();
        assert_eq!((frame.width(), frame.height()), (8, 8));
        let (key, _) = decoder.scaler.as_ref().unwrap();
        assert!(key.smooth);
        assert_eq!(key.dst, (8, 8));
    }

    #[test]
    fn test_reset_after_eof() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        // Exhaust all frames
        while decoder.next_frame().is_some() {}
        assert!(decoder.is_at_end());

        // Reset and verify we can play again
        decoder.reset();
        assert!(!decoder.is_at_end());
        assert_eq!(decoder.get_position_frames(), 0);
        let frame = decoder.next_frame();
        assert!(frame.is_some());
    }

    #[test]
    fn test_try_open_invalid_path_is_not_forbidden() {
        // Only a 403 is retried when a stream opens; anything else isn't.
        let result = VideoDecoder::try_open("/nonexistent/path/to/video.mp4", &Cancel::default());
        assert!(matches!(result, Err(OpenError::Other(_))));
    }

    #[test]
    fn test_decode_forward_without_time_still_decodes_a_frame() {
        let tmp = create_test_video();
        let mut decoder = VideoDecoder::open(tmp.path().to_str().unwrap()).unwrap();
        decoder.current_frame = -1;
        // There is no time at all: it still decodes a frame, so
        // the position reflects where the seek landed.
        decoder.decode_forward_to(i64::MAX, Some(Duration::ZERO));
        assert!(decoder.get_position_frames() >= 0);
    }

    #[test]
    fn test_seek_stops_early_when_it_cannot_arrive_in_time() {
        let ms = Duration::from_millis;
        let go_on = |first, since, share| worth_decoding_on(ms(first), ms(since), share, ms(1500));
        // On course: half way after 500 ms.
        assert!(go_on(0, 500, 0.5));
        // A tenth of the way after 500 ms: hopeless.
        assert!(!go_on(0, 500, 0.1));
        // Too early to tell, however long the first frame took.
        assert!(go_on(700, 100, 0.01));
        // A slow start leaves less time, but doesn't count as slow decoding.
        assert!(go_on(700, 500, 0.7));
        assert!(!go_on(700, 500, 0.5));
        // One frame so far.
        assert!(go_on(0, 500, 0.0));
        // Out of time, however close.
        assert!(!go_on(1000, 500, 0.99));
    }
}
