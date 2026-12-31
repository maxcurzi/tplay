//! FFmpeg-based video decoder that replaces OpenCV's VideoCapture.
//!
//! Provides frame-by-frame video decoding, seeking, and position tracking
//! using the `ffmpeg-next` crate (Rust bindings to libavformat/libavcodec/libswscale).

use super::piped::{Piped, PipedReader};
use crate::common::{
    errors::*,
    sync::{Cancel, duration_from_secs},
};
use crate::subtitle::{SubtitleEntry, SubtitleStore, parse_ass_dialogue, strip_formatting};
use image::{DynamicImage, ImageBuffer, Rgb};

use ffmpeg_next as ffmpeg;
use ffmpeg_next::Dictionary;
use ffmpeg_next::codec::Id as CodecId;
use ffmpeg_next::format::{
    Pixel,
    context::{Input, StreamIo},
    input_from_stream_with_interrupt, input_with_interrupt, input_with_interrupt_and_dictionary,
};
use ffmpeg_next::media::Type;
use ffmpeg_next::software::scaling::{context::Context as ScalingContext, flag::Flags};
use ffmpeg_next::util::frame::video::Video as FfmpegFrame;

use std::ffi::CStr;
use std::sync::{Arc, Once};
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

/// RAII wrapper around `ffmpeg::Subtitle` because `ffmpeg-next` does not implement `Drop`.
struct OwnedSubtitle(ffmpeg::Subtitle);

impl OwnedSubtitle {
    fn new() -> Self {
        Self(ffmpeg::Subtitle::new())
    }
}

impl Drop for OwnedSubtitle {
    fn drop(&mut self) {
        // SAFETY: `self.0` was initialized by `Subtitle::new()` (zeroed AVSubtitle)
        // and any allocated rects belong to FFmpeg's allocator.
        unsafe {
            ffmpeg::ffi::avsubtitle_free(self.0.as_mut_ptr());
        }
    }
}

pub(crate) struct SubtitleDecoderTrack {
    pub(crate) stream_index: usize,
    track_idx: usize,
    time_base: f64,
    pub(crate) decoder: ffmpeg::decoder::Subtitle,
}

/// Opens all text-based subtitle streams on `input`, skipping bitmap codecs.
pub(crate) fn open_subtitle_tracks(
    input: &ffmpeg::format::context::Input,
) -> (Option<Arc<SubtitleStore>>, Vec<SubtitleDecoderTrack>) {
    let mut subtitle_decoders = Vec::new();
    let mut subtitle_languages = Vec::new();
    for s in input.streams() {
        if s.parameters().medium() != Type::Subtitle {
            continue;
        }
        let params = s.parameters();
        if matches!(
            params.id(),
            CodecId::DVD_SUBTITLE
                | CodecId::DVB_SUBTITLE
                | CodecId::HDMV_PGS_SUBTITLE
                | CodecId::XSUB
        ) {
            continue;
        }
        let Ok(mut ctx) = ffmpeg::codec::context::Context::from_parameters(params) else {
            continue;
        };
        // Set packet time base so `avcodec_decode_subtitle2` populates
        // `AVSubtitle.pts` and duration-derived `end_display_time`.
        // SAFETY: `ctx.as_mut_ptr()` points to a valid AVCodecContext owned by `ctx`.
        unsafe {
            (*ctx.as_mut_ptr()).pkt_timebase = s.time_base().into();
        }
        let Ok(sub_decoder) = ctx.decoder().subtitle() else {
            continue;
        };
        let track_idx = subtitle_languages.len();
        let lang = s.metadata().get("language").map(str::to_string);
        subtitle_languages.push(lang);
        subtitle_decoders.push(SubtitleDecoderTrack {
            stream_index: s.index(),
            track_idx,
            time_base: f64::from(s.time_base()),
            decoder: sub_decoder,
        });
    }
    let store =
        (!subtitle_languages.is_empty()).then(|| Arc::new(SubtitleStore::new(subtitle_languages)));
    (store, subtitle_decoders)
}

/// Decodes a subtitle packet into `store`, safely sanitizing non-UTF-8 bytes.
pub(crate) fn decode_subtitle_packet(
    store: &SubtitleStore,
    subtitle_decoders: &mut [SubtitleDecoderTrack],
    stream_index: usize,
    packet: &ffmpeg::Packet,
    offset_secs: f64,
    fallback_secs: f64,
) {
    let Some(track) = subtitle_decoders
        .iter_mut()
        .find(|t| t.stream_index == stream_index)
    else {
        return;
    };
    let mut owned = OwnedSubtitle::new();
    let Ok(true) = track.decoder.decode(packet, &mut owned.0) else {
        return;
    };
    let mut lines = Vec::new();
    for rect in owned.0.rects() {
        match rect {
            ffmpeg::subtitle::Rect::Text(t) => {
                // SAFETY: `Rect::Text` guarantees `rect.as_ptr()` is valid; check null
                // and decode lossily instead of `t.get()` (which calls `from_utf8_unchecked`).
                let ptr = unsafe { (*t.as_ptr()).text };
                if !ptr.is_null() {
                    let bytes = unsafe { CStr::from_ptr(ptr) }.to_bytes();
                    let text = String::from_utf8_lossy(bytes);
                    let clean = strip_formatting(&text);
                    if !clean.is_empty() {
                        lines.push(clean);
                    }
                }
            }
            ffmpeg::subtitle::Rect::Ass(a) => {
                // SAFETY: same as above for `AVSubtitleRect.ass`.
                let ptr = unsafe { (*a.as_ptr()).ass };
                if !ptr.is_null() {
                    let bytes = unsafe { CStr::from_ptr(ptr) }.to_bytes();
                    let text = String::from_utf8_lossy(bytes);
                    let clean = parse_ass_dialogue(&text);
                    if !clean.is_empty() {
                        lines.push(clean);
                    }
                }
            }
            _ => {}
        }
    }
    if lines.is_empty() {
        return;
    }
    let base_secs = if let Some(pts_us) = owned.0.pts() {
        pts_us as f64 / 1_000_000.0
    } else if let Some(pts) = packet.pts() {
        pts as f64 * track.time_base
    } else {
        fallback_secs + offset_secs
    };
    let start_secs = (base_secs + owned.0.start() as f64 / 1000.0 - offset_secs).max(0.0);
    let max_valid_end_ms = 24 * 3_600_000;
    let end_secs = if owned.0.end() > owned.0.start() && owned.0.end() < max_valid_end_ms {
        base_secs + owned.0.end() as f64 / 1000.0 - offset_secs
    } else if packet.duration() > 0 && track.time_base > 0.0 {
        base_secs + packet.duration() as f64 * track.time_base - offset_secs
    } else {
        start_secs + 5.0
    };
    if end_secs > start_secs {
        store.push_entry(
            track.track_idx,
            SubtitleEntry {
                start: duration_from_secs(start_secs),
                end: duration_from_secs(end_secs),
                text: lines.join(" "),
            },
        );
    }
}

/// An FFmpeg-based video decoder providing frame iteration, seeking, and position tracking.
#[allow(dead_code)]
pub struct VideoDecoder {
    input_ctx: ffmpeg::format::context::Input,
    video_stream_index: usize,
    decoder: ffmpeg::decoder::Video,
    subtitle_decoders: Vec<SubtitleDecoderTrack>,
    subtitles: Option<Arc<SubtitleStore>>,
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
    /// so that `current_frame` starts at 0 — matching the audio clock.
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

/// Opens a file or a network stream. Returns whether it is one that arrives slowly
/// (see `VideoDecoder::is_streaming`) as well.
pub(crate) fn open_input(path: &str, cancel: &Cancel) -> Result<(Input, bool), OpenError> {
    let cancel = cancel.clone();
    open_input_with_stop(path, move || cancel.is_cancelled())
}

/// Opens a file or a network stream with a custom interrupt callback.
pub(crate) fn open_input_with_stop(
    path: &str,
    stop: impl Fn() -> bool + Clone + Send + Sync + 'static,
) -> Result<(Input, bool), OpenError> {
    let (mut input, is_streaming) = open_unmeasured(path, stop.clone())?;
    if input.duration() <= 0 {
        if let Some(length) = measured_length(path, stop) {
            // SAFETY: writes a plain field of the open format context. FFmpeg
            // fills it in on opening, and doesn't use it for reading.
            unsafe { (*input.as_mut_ptr()).duration = (length * 1_000_000.0) as i64 };
        }
    }
    Ok((input, is_streaming))
}

/// Opens a file or a network stream as it is.
fn open_unmeasured(
    path: &str,
    stop: impl Fn() -> bool + Clone + Send + Sync + 'static,
) -> Result<(Input, bool), OpenError> {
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
        // Read ahead, so that a short jump doesn't have to wait for a new
        // connection. (`stop` is then called from FFmpeg's thread for that too.)
        // Not possible for a playlist: that names other files to read.
        let ahead = format!("async:{path}");
        match input_with_interrupt_and_dictionary(&ahead, stop.clone(), opts.clone()) {
            Ok(input) if !matches!(input.format().name(), "hls" | "dash") => Ok(input),
            Ok(_) | Err(ffmpeg::Error::InvalidData | ffmpeg::Error::ProtocolNotFound) => {
                input_with_interrupt_and_dictionary(&path, stop, opts)
            }
            Err(error) => Err(error),
        }
    } else {
        input_with_interrupt(&path, stop)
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

/// The next packet of any stream, if there is one. Skips what is damaged, but not
/// forever: once interrupted, some formats fail again and again.
pub(crate) fn next_packet(input: &mut Input) -> Option<ffmpeg::Packet> {
    const MAX_ERRORS_IN_A_ROW: usize = 1000;
    let mut packet = ffmpeg::Packet::empty();
    for _ in 0..MAX_ERRORS_IN_A_ROW {
        match packet.read(input) {
            Ok(()) => return Some(packet),
            Err(ffmpeg::Error::InvalidData) => {}
            Err(_) => return None,
        }
    }
    None
}

/// How long a file is that doesn't say so (a recording that was cut off, or one
/// made to be streamed), in seconds: the last timestamp near its end.
fn measured_length(
    path: &str,
    stop: impl Fn() -> bool + Clone + Send + Sync + 'static,
) -> Option<f64> {
    const NEAR_END: u64 = 4 << 20;
    let size = std::fs::metadata(path).ok().filter(|m| m.is_file())?.len();
    let (mut input, _) = open_unmeasured(path, stop).ok()?;
    if size > NEAR_END {
        let near_end = (size - NEAR_END) as i64;
        // SAFETY: `input` is an open format context that nothing else uses.
        let moved = unsafe {
            ffmpeg::ffi::av_seek_frame(
                input.as_mut_ptr(),
                -1,
                near_end,
                ffmpeg::ffi::AVSEEK_FLAG_BYTE,
            )
        };
        if moved < 0 {
            return None;
        }
    }
    // SAFETY: reads a plain field of the open format context.
    let start = match unsafe { (*input.as_ptr()).start_time } {
        i64::MIN => 0.0,
        start => start as f64 / 1_000_000.0,
    };
    let mut end = 0.0;
    while let Some(packet) = next_packet(&mut input) {
        let time_base = input.stream(packet.stream()).map(|s| s.time_base());
        if let (Some(pts), Some(time_base)) = (packet.pts(), time_base) {
            end = f64::max(end, (pts + packet.duration()) as f64 * f64::from(time_base));
        }
    }
    (end > start).then_some(end - start)
}

/// Opens what comes through a pipe.
pub(crate) fn open_piped_input(piped: &Piped, cancel: &Cancel) -> Result<Input, MyError> {
    let reader = piped.reader(cancel)?;
    let cancel = cancel.clone();
    open_piped_input_reader(reader, move || cancel.is_cancelled())
}

/// Opens a [`PipedReader`] with a custom interrupt callback.
pub(crate) fn open_piped_input_reader(
    reader: PipedReader,
    stop: impl Fn() -> bool + Send + 'static,
) -> Result<Input, MyError> {
    ensure_ffmpeg_init();
    StreamIo::from_read_seek(reader)
        .and_then(|reader| input_from_stream_with_interrupt(reader, None, None, stop))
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
        mut input_ctx: ffmpeg::format::context::Input,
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

        // Open text-based subtitle streams so subtitles are decoded in-process
        // without spawning ffprobe/ffmpeg CLI tools.
        let (subtitles, subtitle_decoders) = open_subtitle_tracks(&input_ctx);

        // Discard streams we do not decode (e.g., audio is handled on its own thread).
        let keep_indices: Vec<usize> = std::iter::once(video_stream_index)
            .chain(subtitle_decoders.iter().map(|t| t.stream_index))
            .collect();
        for mut s in input_ctx.streams_mut() {
            if !keep_indices.contains(&s.index()) {
                // SAFETY: `s.as_mut_ptr()` points to a valid AVStream owned by `input_ctx`.
                unsafe {
                    (*s.as_mut_ptr()).discard = ffmpeg::ffi::AVDiscard::AVDISCARD_ALL;
                }
            }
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

        // Positions count from the file's start time, as the audio player does
        // (it rebases on it), so the picture and the sound agree whether
        // playback starts at the top or partway in.
        // SAFETY: reads a plain field of the open format context.
        let start_offset = match unsafe { (*input_ctx.as_ptr()).start_time } {
            t if t == i64::MIN => None,
            t => Some(t as f64 / 1_000_000.0),
        };

        Ok(Self {
            input_ctx,
            video_stream_index,
            decoder,
            subtitle_decoders,
            subtitles,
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

    /// Returns the shared subtitle store if this video has text subtitle streams.
    pub fn subtitles(&self) -> Option<Arc<SubtitleStore>> {
        self.subtitles.clone()
    }

    /// Returns the FPS of the video.
    pub fn fps(&self) -> f64 {
        self.fps
    }

    /// Returns the source video dimensions (width, height), as it is shown: a
    /// video whose pixels aren't square (anamorphic, such as 1440x1080 shown at
    /// 16:9) is as wide as it is shown, so the picture keeps its shape.
    pub fn dimensions(&self) -> (u32, u32) {
        let sar = self.pixel_shape();
        shown_size(
            self.decoder.width(),
            self.decoder.height(),
            (sar.numerator(), sar.denominator()),
        )
    }

    /// The shape of the video's pixels (the sample aspect ratio), 0 if unknown.
    /// The container may state it (MKV, MP4), and the coded video may (H.264,
    /// MPEG-2). FFmpeg's players prefer what the container says, and some codecs
    /// (VP9, AV1) leave it to the container altogether.
    fn pixel_shape(&self) -> ffmpeg::Rational {
        // SAFETY: the stream belongs to `input_ctx`, which is open, and the
        // index is the one it was found at. Neither is written to, and no
        // frame is passed.
        unsafe {
            let input = self.input_ctx.as_ptr() as *mut ffmpeg::ffi::AVFormatContext;
            let stream = *(*input).streams.add(self.video_stream_index);
            ffmpeg::ffi::av_guess_sample_aspect_ratio(input, stream, std::ptr::null_mut()).into()
        }
    }

    /// Returns whether the source is a network stream.
    pub fn is_streaming(&self) -> bool {
        self.is_streaming
    }

    /// Returns the total duration in seconds, or None if unknown.
    pub fn duration_secs(&self) -> Option<f64> {
        // Of the whole file (in AV_TIME_BASE = microseconds): the sound can be
        // longer than the picture.
        let fmt_duration = self.input_ctx.duration();
        if fmt_duration > 0 {
            return Some(fmt_duration as f64 / 1_000_000.0);
        }
        // Fallback: stream-level duration (in time_base units)
        if self.stream_duration > 0 && self.time_base.numerator() > 0 {
            return Some(
                self.stream_duration as f64 * self.time_base.numerator() as f64
                    / self.time_base.denominator() as f64,
            );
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
                // matching the audio clock which always starts at 0.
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

    /// Get the next packet belonging to the video stream, decoding any
    /// interleaved text subtitle packets along the way.
    fn next_video_packet(&mut self) -> Option<ffmpeg::Packet> {
        loop {
            let packet = next_packet(&mut self.input_ctx)?;
            if packet.stream() == self.video_stream_index {
                return Some(packet);
            }
            if let Some(store) = &self.subtitles {
                let offset = self.pts_offset_secs.or(self.start_offset).unwrap_or(0.0);
                decode_subtitle_packet(
                    store,
                    &mut self.subtitle_decoders,
                    packet.stream(),
                    &packet,
                    offset,
                    self.current_secs,
                );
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

    /// Resets playback to the beginning. Returns false if it can't.
    pub fn reset(&mut self) -> bool {
        // Seek to the very beginning
        if self.input_ctx.seek(0, ..i64::MAX).is_err() {
            return false;
        }
        self.decoder.flush();
        for track in &mut self.subtitle_decoders {
            track.decoder.flush();
        }
        if let Some(store) = &self.subtitles {
            store.clear_entries();
        }
        self.last_decoded = None;
        self.current_frame = 0;
        self.current_secs = 0.0;
        self.pts_offset_secs = self.start_offset;
        self.eof = false;
        self.draining = false;
        true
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
        // Fix the origin before seeking so a post-seek frame cannot lazily anchor it.
        if target_secs > 0.0 && self.pts_offset_secs.is_none() {
            self.pts_offset_secs = Some(self.start_offset.unwrap_or(0.0));
        }
        // Convert from normalised (0-based) time back to absolute stream time
        let abs_secs = target_secs + self.pts_offset_secs.unwrap_or(0.0);
        // decode_forward_to compares against PTS in stream time_base units
        let stream_ts = (abs_secs * self.time_base.denominator() as f64
            / self.time_base.numerator() as f64) as i64;

        if !self.is_streaming && !self.subtitle_decoders.is_empty() {
            self.read_subtitles_before(target_secs, abs_secs, stream_ts);
        }
        // Seek to the nearest keyframe at or before the target.
        if !self.seek_input(abs_secs) {
            return false;
        }
        if self.is_streaming {
            // Keyframes can be seconds apart, so stopping at the keyframe
            // makes a short skip ahead land back where playback already
            // was. Decode forward to the target, but only for so long: on
            // a rate-limited stream that can take seconds, and playback
            // then continues from wherever it got to (callers resync the
            // audio to that position).
            self.decode_forward_to(stream_ts, Some(STREAM_SEEK_BUDGET));
            return true;
        }
        // Decode forward from the keyframe to the exact target for
        // frame-accurate seeking. Without an index (MPEG-TS), the seek can end
        // between keyframes, and the first picture is then the next keyframe,
        // seconds too late: start further back until it isn't.
        let mut back = 1.0;
        while self.decode_forward_to(stream_ts, None) != Some(true) {
            if back >= target_secs {
                // From the very start then, where the first picture can be late.
                if self.reset() {
                    self.decode_forward_to(stream_ts, None);
                }
                break;
            }
            if !self.seek_input(abs_secs - back) {
                break;
            }
            back *= 2.0;
        }
        true
    }

    /// Reads the subtitles of the last seconds before the target of a jump: one that
    /// is still shown there can be stored before the keyframe that the picture
    /// starts from.
    fn read_subtitles_before(&mut self, target_secs: f64, abs_secs: f64, stream_ts: i64) {
        const SECS_BEFORE: f64 = 10.0;
        if self.seek_input(abs_secs - target_secs.min(SECS_BEFORE)) {
            self.current_secs = target_secs;
            while let Some(packet) = self.next_video_packet() {
                if packet
                    .dts()
                    .or(packet.pts())
                    .is_some_and(|ts| ts >= stream_ts)
                {
                    break;
                }
            }
        }
    }

    /// Moves the input to `abs_secs`, in the time of the stream, and empties
    /// the decoders. Changes nothing if the input can't seek.
    fn seek_input(&mut self, abs_secs: f64) -> bool {
        // With no stream given, FFmpeg expects microseconds.
        let seek_ts = (abs_secs * 1_000_000.0) as i64;
        if self.input_ctx.seek(seek_ts, ..seek_ts + 1).is_err() {
            return false;
        }
        self.decoder.flush();
        for track in &mut self.subtitle_decoders {
            track.decoder.flush();
        }
        self.last_decoded = None;
        self.eof = false;
        self.draining = false;
        true
    }

    /// Decode and discard frames until the next frame's PTS reaches `target_ts`.
    /// Updates `current_frame` from the PTS of the last consumed frame so that
    /// the position counter stays accurate after a seek.
    ///
    /// A `budget` stops it early: when it runs out, or as soon as it is clear
    /// that it won't be enough. Only once a frame has been decoded, though, so
    /// the position always reflects where the seek actually landed.
    ///
    /// Returns whether the first frame was at or before the target, if there
    /// was a frame.
    fn decode_forward_to(&mut self, target_ts: i64, budget: Option<Duration>) -> Option<bool> {
        let started = Instant::now();
        let mut decoded = None;
        let mut until_first = Duration::ZERO;
        loop {
            if let (Some(budget), Some((first, last))) = (budget, decoded) {
                let share = (last - first) as f64 / (target_ts.saturating_sub(first)).max(1) as f64;
                let since_first = started.elapsed() - until_first;
                if !worth_decoding_on(until_first, since_first, share, budget) {
                    break;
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
                        break;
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
                    break;
                }
            }
        }
        decoded.map(|(first, _)| first <= target_ts)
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

/// A picture's size as shown, from its stored size and its pixels' shape (the
/// sample aspect ratio): wider or narrower, the same height. An unknown (0) or
/// square (1:1) shape leaves it as it is.
fn shown_size(width: u32, height: u32, (num, den): (i32, i32)) -> (u32, u32) {
    if num <= 0 || den <= 0 || num == den {
        return (width, height);
    }
    let shown = (width as f64 * num as f64 / den as f64).round() as u32;
    (shown.max(1), height)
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
    fn test_anamorphic_video_is_as_wide_as_it_is_shown() {
        // Broadcast HD: 1440x1080 stored, 4:3 pixels, shown at 16:9.
        assert_eq!(shown_size(1440, 1080, (4, 3)), (1920, 1080));
        // DVD widescreen: 720x480, 32:27 pixels.
        assert_eq!(shown_size(720, 480, (32, 27)), (853, 480));
        // Square pixels, or unknown: as stored.
        assert_eq!(shown_size(1920, 1080, (1, 1)), (1920, 1080));
        assert_eq!(shown_size(1920, 1080, (0, 1)), (1920, 1080));
        assert_eq!(shown_size(1920, 1080, (0, 0)), (1920, 1080));
    }

    #[test]
    fn test_the_container_can_state_the_pixel_shape() {
        // Square pixels in the coded video, DVD widescreen ones (32:27) said
        // by the container only.
        let coded = tempfile::Builder::new().suffix(".mp4").tempfile().unwrap();
        let shown = tempfile::Builder::new().suffix(".mkv").tempfile().unwrap();
        let coded_path = coded.path().to_str().unwrap();
        let shown_path = shown.path().to_str().unwrap();
        for args in [
            &[
                "-f",
                "lavfi",
                "-i",
                "color=s=720x480:r=10:d=1",
                "-vf",
                "setsar=1",
                "-c:v",
                "mpeg4",
                coded_path,
            ][..],
            &[
                "-i", coded_path, "-c", "copy", "-aspect", "16:9", shown_path,
            ],
        ] {
            let status = Command::new("ffmpeg")
                .args(["-y", "-v", "error"])
                .args(args)
                .status()
                .expect("Failed to run ffmpeg to create test video");
            assert!(status.success(), "ffmpeg failed to create test video");
        }

        let decoder = VideoDecoder::open(shown_path).unwrap();
        assert_eq!(decoder.dimensions(), (853, 480));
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

    #[test]
    fn test_decodes_embedded_subtitles_in_process() {
        let dir = tempfile::tempdir().unwrap();
        let srt0 = dir.path().join("0.srt");
        let srt1 = dir.path().join("1.srt");
        let mkv = dir.path().join("subs.mkv");
        std::fs::write(&srt0, "1\n00:00:00,000 --> 00:00:05,000\nFirst track\n").unwrap();
        std::fs::write(&srt1, "1\n00:00:00,000 --> 00:00:05,000\nSecond track\n").unwrap();
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=16x16:r=10:d=1",
                "-i",
                srt0.to_str().unwrap(),
                "-i",
                srt1.to_str().unwrap(),
                "-map",
                "0",
                "-map",
                "1",
                "-map",
                "2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:s",
                "srt",
                mkv.to_str().unwrap(),
            ])
            .status()
            .expect("ffmpeg failed to run");
        assert!(status.success(), "ffmpeg failed to mux subtitle clip");

        let mut decoder = VideoDecoder::open(mkv.to_str().unwrap()).unwrap();
        let store = decoder.subtitles().expect("expected subtitle store");
        assert_eq!(store.track_count(), 2);
        while decoder.next_frame().is_some() {}
        store.set_enabled(true);
        assert_eq!(
            store.get_subtitle_at(Duration::from_secs(1)).as_deref(),
            Some("First track")
        );
        store.cycle_track();
        assert_eq!(
            store.get_subtitle_at(Duration::from_secs(1)).as_deref(),
            Some("Second track")
        );
    }

    /// Twelve seconds of video with a keyframe every five, made by `ffmpeg`.
    fn few_keyframes(suffix: &str, output: &[&str]) -> NamedTempFile {
        let tmp = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi"])
            .args(["-i", "testsrc=s=160x120:r=10:d=12"])
            .args(output)
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "50"])
            .args(["-sc_threshold", "0"])
            .arg(tmp.path())
            .status()
            .unwrap();
        assert!(status.success());
        tmp
    }

    #[test]
    fn test_seek_without_an_index_does_not_land_late() {
        let clip = few_keyframes(".ts", &[]);
        let mut decoder = VideoDecoder::open(clip.path().to_str().unwrap()).unwrap();
        for target in [7.0, 3.0, 11.0, 0.3, 4.9, 9.5, 0.0, 6.0] {
            assert!(decoder.seek_to_seconds_abs(target));
            let at = decoder.position_secs();
            assert!((at - target).abs() < 0.2, "{at} instead of {target}");
        }
    }

    #[test]
    fn test_seek_into_a_subtitle_that_starts_before_the_keyframe() {
        let mut srt = tempfile::Builder::new().suffix(".srt").tempfile().unwrap();
        std::io::Write::write_all(&mut srt, b"1\n00:00:04,000 --> 00:00:07,000\nStill here\n")
            .unwrap();
        let path = srt.path().to_str().unwrap();
        let clip = few_keyframes(
            ".mkv",
            &["-i", path, "-map", "0", "-map", "1", "-c:s", "srt"],
        );
        let mut decoder = VideoDecoder::open(clip.path().to_str().unwrap()).unwrap();
        let store = decoder.subtitles().unwrap();
        store.set_enabled(true);
        assert!(decoder.seek_to_seconds_abs(6.0));
        assert!((decoder.position_secs() - 6.0).abs() < 0.2);
        let shown = store.get_subtitle_at(Duration::from_secs(6));
        assert_eq!(shown.as_deref(), Some("Still here"));
    }

    #[test]
    fn test_length_of_a_file_that_does_not_state_it() {
        // As written to a pipe: the length can't be filled in afterwards.
        let clip = few_keyframes(".mkv", &["-live", "1"]);
        let path = clip.path().to_str().unwrap();
        let (unmeasured, _) = open_unmeasured(path, || false).unwrap();
        assert!(unmeasured.duration() <= 0);
        let decoder = VideoDecoder::open(path).unwrap();
        let length = decoder.duration_secs().unwrap();
        assert!((length - 12.0).abs() < 0.2, "{length}");
    }
}
