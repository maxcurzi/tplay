//! Pure-Rust `PureVideoDecoder` driving a [`VideoDemuxer`] +
//! [`VideoCodecDecoder`] + [`FrameConverter`] with full parity with the
//! Step 1 FFmpeg video decoder.

use crate::common::errors::MyError;
use crate::pipeline::pure::container::{PacketStream, VideoDemuxer, push_subtitle_packet};
use crate::pipeline::pure::convert::{DecodedPicture, FrameConverter};
use crate::pipeline::pure::video_codec::{self, VideoCodecDecoder};
use crate::subtitle::SubtitleStore;
use image::DynamicImage;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

const STREAM_SEEK_BUDGET: Duration = Duration::from_millis(1500);
const STREAM_SEEK_TRIAL: Duration = Duration::from_millis(400);

/// Pure-Rust video decoder supporting MKV/WebM and MP4/fMP4 containers.
pub struct PureVideoDecoder {
    demuxer: Box<dyn VideoDemuxer>,
    codec: Box<dyn VideoCodecDecoder>,
    converter: FrameConverter,
    subtitles: Option<Arc<SubtitleStore>>,
    smooth: bool,
    output_size: Option<(u32, u32)>,
    last_decoded: Option<DecodedPicture>,
    ready: VecDeque<DecodedPicture>,
    current_frame: i64,
    current_secs: f64,
    fps: f64,
    dimensions: (u32, u32),
    duration_secs: Option<f64>,
    eof: bool,
    draining: bool,
    is_streaming: bool,
    pts_offset_secs: Option<f64>,
    start_offset: Option<f64>,
}

impl PureVideoDecoder {
    /// Wraps an already-probed demuxer and builds the matching pure-Rust decoder.
    pub(crate) fn new(demuxer: Box<dyn VideoDemuxer>, is_streaming: bool) -> Result<Self, MyError> {
        let info = demuxer.video_info().clone();
        let codec = video_codec::create_decoder(&info)?;
        let sub_tracks = demuxer.subtitle_tracks();
        let subtitles = (!sub_tracks.is_empty()).then(|| {
            let langs = sub_tracks.iter().map(|t| t.language.clone()).collect();
            Arc::new(SubtitleStore::new(langs))
        });

        Ok(Self {
            demuxer,
            codec,
            converter: FrameConverter::default(),
            subtitles,
            smooth: false,
            output_size: None,
            last_decoded: None,
            ready: VecDeque::new(),
            current_frame: 0,
            current_secs: 0.0,
            fps: if info.fps > 0.0 { info.fps } else { 30.0 },
            dimensions: (info.width, info.height),
            duration_secs: info.duration_secs,
            eof: false,
            draining: false,
            is_streaming,
            pts_offset_secs: info.start_offset_secs,
            start_offset: info.start_offset_secs,
        })
    }

    pub fn subtitles(&self) -> Option<Arc<SubtitleStore>> {
        self.subtitles.clone()
    }

    pub fn fps(&self) -> f64 {
        self.fps
    }

    pub fn dimensions(&self) -> (u32, u32) {
        self.dimensions
    }

    pub fn is_streaming(&self) -> bool {
        self.is_streaming
    }

    pub fn duration_secs(&self) -> Option<f64> {
        self.duration_secs
    }

    pub fn set_output_size(&mut self, width: u32, height: u32, smooth: bool) {
        if width > 0 && height > 0 {
            self.output_size = Some((width, height));
        }
        self.smooth = smooth;
    }

    pub fn next_frame(&mut self) -> Option<DynamicImage> {
        let decoded = self.next_decoded()?;
        let image = self
            .converter
            .convert(&decoded, self.output_size, self.smooth);
        self.last_decoded = Some(decoded);
        image
    }

    pub fn reconvert_last(&mut self) -> Option<DynamicImage> {
        let decoded = self.last_decoded.as_ref()?;
        self.converter
            .convert(decoded, self.output_size, self.smooth)
    }

    fn next_decoded(&mut self) -> Option<DecodedPicture> {
        if self.eof {
            return None;
        }
        if let Some(pic) = self.pop_ready() {
            return Some(pic);
        }
        if self.draining {
            self.eof = true;
            return None;
        }
        loop {
            match self.next_video_packet() {
                Some((data, pts_secs)) => {
                    let mut out = Vec::new();
                    self.codec.decode_packet(&data, pts_secs, &mut out);
                    if !out.is_empty() {
                        self.ready.extend(out);
                        return self.pop_ready();
                    }
                }
                None => {
                    self.draining = true;
                    let mut out = Vec::new();
                    self.codec.flush(&mut out);
                    self.ready.extend(out);
                    let pic = self.pop_ready();
                    if pic.is_none() {
                        self.eof = true;
                    }
                    return pic;
                }
            }
        }
    }

    fn pop_ready(&mut self) -> Option<DecodedPicture> {
        let pic = self.ready.pop_front()?;
        let (w, h) = pic.dimensions();
        if w > 0 && h > 0 {
            self.dimensions = (w, h);
        }
        if let Some(secs) = pic.pts_secs() {
            let offset = *self.pts_offset_secs.get_or_insert(secs);
            self.current_secs = (secs - offset).max(0.0);
            self.current_frame = (self.current_secs * self.fps).round() as i64;
        } else {
            self.current_frame += 1;
            self.current_secs += 1.0 / self.fps.max(1.0);
        }
        Some(pic)
    }

    fn next_video_packet(&mut self) -> Option<(Vec<u8>, Option<f64>)> {
        loop {
            let pkt = self.demuxer.next_packet().ok()??;
            match pkt.stream {
                PacketStream::Video => return Some((pkt.data, pkt.pts_secs)),
                PacketStream::Subtitle {
                    store_track_idx,
                    format,
                } => {
                    if let Some(store) = &self.subtitles {
                        let offset = self.pts_offset_secs.or(self.start_offset).unwrap_or(0.0);
                        let raw_start = pkt.pts_secs.unwrap_or(self.current_secs + offset);
                        push_subtitle_packet(
                            store,
                            format,
                            store_track_idx,
                            &pkt.data,
                            raw_start - offset,
                            pkt.duration_secs,
                        );
                    }
                }
            }
        }
    }

    pub fn skip_frames(&mut self, n: usize) {
        for _ in 0..n {
            if self.next_decoded().is_none() {
                break;
            }
        }
    }

    pub fn reset(&mut self) {
        let _ = self.demuxer.reset();
        self.codec.reset();
        if let Some(store) = &self.subtitles {
            store.clear_entries();
        }
        self.last_decoded = None;
        self.ready.clear();
        self.current_frame = 0;
        self.current_secs = 0.0;
        self.pts_offset_secs = self.start_offset;
        self.eof = false;
        self.draining = false;
    }

    pub fn is_at_end(&self) -> bool {
        self.eof
    }

    pub fn seek_to_seconds_abs(&mut self, seconds: f64) -> bool {
        self.seek_to_seconds(seconds.max(0.0))
    }

    pub fn seek_seconds(&mut self, seconds: f64) -> bool {
        let target = (self.current_secs + seconds).max(0.0);
        self.seek_to_seconds(target)
    }

    fn seek_to_seconds(&mut self, target_secs: f64) -> bool {
        if target_secs > 0.0 && self.pts_offset_secs.is_none() {
            self.pts_offset_secs = Some(self.start_offset.unwrap_or(0.0));
        }
        let abs_secs = target_secs + self.pts_offset_secs.unwrap_or(0.0);
        let ok = self.demuxer.seek_keyframe(abs_secs).unwrap_or(false);
        if ok {
            self.codec.reset();
            self.ready.clear();
            self.last_decoded = None;
            self.eof = false;
            self.draining = false;
            let budget = self.is_streaming.then_some(STREAM_SEEK_BUDGET);
            self.decode_forward_to(abs_secs, budget);
        }
        ok
    }

    fn decode_forward_to(&mut self, target_abs_secs: f64, budget: Option<Duration>) {
        let started = Instant::now();
        let mut span: Option<(f64, f64)> = None;
        let mut until_first = Duration::ZERO;
        loop {
            if let (Some(budget), Some((first, last))) = (budget, span) {
                let total = (target_abs_secs - first).max(1e-6);
                let share = (last - first) / total;
                let since_first = started.elapsed().saturating_sub(until_first);
                if !worth_decoding_on(until_first, since_first, share, budget) {
                    return;
                }
            } else {
                until_first = started.elapsed();
            }

            if self.ready.is_empty() {
                if self.draining {
                    self.eof = true;
                    return;
                }
                match self.next_video_packet() {
                    Some((data, pts_secs)) => {
                        let mut out = Vec::new();
                        self.codec.decode_packet(&data, pts_secs, &mut out);
                        self.ready.extend(out);
                    }
                    None => {
                        self.draining = true;
                        let mut out = Vec::new();
                        self.codec.flush(&mut out);
                        self.ready.extend(out);
                        if self.ready.is_empty() {
                            self.eof = true;
                            return;
                        }
                    }
                }
            }

            while let Some(pic) = self.ready.front() {
                let pts = pic.pts_secs().unwrap_or(0.0);
                span = Some((span.map_or(pts, |(f, _)| f), pts));
                let offset = *self.pts_offset_secs.get_or_insert(pts);
                self.current_secs = (pts - offset).max(0.0);
                self.current_frame = (self.current_secs * self.fps).round() as i64;
                if pts >= target_abs_secs {
                    // Leave the target frame at the front so the next `next_frame()` shows it.
                    return;
                }
                self.ready.pop_front();
            }
        }
    }

    pub fn get_position_frames(&self) -> i64 {
        self.current_frame
    }

    pub fn position_secs(&self) -> f64 {
        self.current_secs
    }
}

fn worth_decoding_on(
    until_first: Duration,
    since_first: Duration,
    share: f64,
    budget: Duration,
) -> bool {
    if until_first + since_first >= budget {
        return false;
    }
    if since_first < STREAM_SEEK_TRIAL || share <= 0.0 {
        return true;
    }
    until_first.as_secs_f64() + since_first.as_secs_f64() / share <= budget.as_secs_f64()
}
