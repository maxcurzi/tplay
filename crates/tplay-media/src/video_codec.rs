//! Pure-Rust video codec decoders unified behind [`VideoCodecDecoder`]:
//! H.264 (`rusty_h264-decoder`), HEVC (`rust_h265`), VP9 (`rusty_vp9`),
//! AV1 (`rusty_av1d`), and MJPEG (`image`).

use crate::color::{h264_color, usual_matrix, vp9_color};
use crate::container::{ColorInfo, VideoCodec, VideoTrackInfo};
use crate::convert::{ChromaLayout, DecodedPicture, PlaneSamples, RawVideoFrame};
use crate::{ERROR_OPENING_VIDEO, MediaError};
use rust_h265::{
    DecodeError as HevcError, Decoder as HevcInner, NalUnit, PixelData as HevcPixelData,
    parse_annex_b, parse_hvcc, parse_nal,
};
use rusty_av1d::rust_api::{
    Decoder as Av1Inner, Picture as Av1Picture, PixelLayout as Av1PixelLayout,
    PlanarImageComponent, Settings as Av1Settings, pixel as av1_pixel,
};
use rusty_h264_common::YuvFrame;
use rusty_h264_decoder::{
    DecodeError as H264Error, Decoder as H264Inner, Decoder16 as H264Deep, YuvFrame16,
};
use rusty_vp9::{DecodedFrame as Vp9Frame, Error as Vp9Error, Vp9Decoder};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use yuv::{YuvRange, YuvStandardMatrix};

/// Trait implemented by each pure-Rust compressed video decoder.
pub trait VideoCodecDecoder: Send {
    /// Submits one compressed packet and appends any newly available display-order frames.
    ///
    /// An error is about this packet (or an earlier one, for decoders that work
    /// on several at once): decoding can go on with the next one, and frames
    /// appended to `out` are good.
    fn decode_packet(
        &mut self,
        data: &[u8],
        pts_secs: Option<f64>,
        out: &mut Vec<DecodedPicture>,
    ) -> Result<(), MediaError>;
    /// Drains all buffered frames at end-of-stream. Frames appended to `out` are
    /// good even when it fails.
    fn flush(&mut self, out: &mut Vec<DecodedPicture>) -> Result<(), MediaError>;
    /// Clears internal decoder state for seeking or replay.
    fn reset(&mut self);
}

/// Builds a pure-Rust decoder for `info`. Fails if the container already says that
/// the video uses something the decoder can't handle.
pub fn create_decoder(info: &VideoTrackInfo) -> Result<Box<dyn VideoCodecDecoder>, MediaError> {
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(1, 4));
    match info.codec {
        VideoCodec::H264 => Ok(Box::new(H264Decoder::new(&info.extra_data, info.color)?)),
        VideoCodec::Hevc => Ok(Box::new(HevcDecoder::new(
            &info.extra_data,
            info.color,
            threads,
        )?)),
        VideoCodec::Vp9 => Ok(Box::new(Vp9CodecDecoder::new(info.color))),
        VideoCodec::Av1 => Ok(Box::new(Av1Decoder::new(threads as u32)?)),
        VideoCodec::Mjpeg => Ok(Box::new(MjpegDecoder)),
    }
}

fn decode_error(codec: &str, error: impl std::fmt::Display) -> MediaError {
    MediaError::Decode(format!("can't decode this {codec} video: {error}"))
}

// --------------------------------------------------------------------------- H.264

enum H264Samples {
    /// 8 bits per sample: nearly all H.264 video.
    U8(H264Inner),
    /// 9 to 14 bits. Slower.
    U16(H264Deep),
}

impl H264Samples {
    /// Picks the decoder for a stream by its parameter sets, which name the bit
    /// depth and chroma format, among others.
    fn for_stream(param_sets: &[u8]) -> Result<Self, H264Error> {
        if !matches!(
            H264Inner::new().decode(param_sets),
            Err(H264Error::Unsupported(_))
        ) {
            return Ok(Self::U8(H264Inner::new()));
        }
        match H264Deep::new().decode(param_sets) {
            Err(error @ H264Error::Unsupported(_)) => Err(error),
            _ => Ok(Self::U16(H264Deep::new())),
        }
    }

    /// Decodes an access unit. Pictures come in decoding order, with their place in
    /// the display order.
    fn decode(
        &mut self,
        annex_b: &[u8],
        pts_secs: Option<f64>,
    ) -> Result<Option<(i32, DecodedPicture)>, H264Error> {
        Ok(match self {
            Self::U8(inner) => inner
                .decode(annex_b)?
                .map(|f| (inner.last_poc(), h264_frame_to_pic(f, pts_secs))),
            Self::U16(inner) => inner
                .decode(annex_b)?
                .map(|f| (inner.last_poc(), h264_deep_frame_to_pic(f, pts_secs))),
        })
    }

    fn flush(&mut self) -> Option<(i32, DecodedPicture)> {
        match self {
            Self::U8(inner) => inner
                .flush()
                .map(|f| (inner.last_poc(), h264_frame_to_pic(f, None))),
            Self::U16(inner) => inner
                .flush()
                .map(|f| (inner.last_poc(), h264_deep_frame_to_pic(f, None))),
        }
    }

    fn reset(&mut self) {
        match self {
            Self::U8(inner) => *inner = H264Inner::new(),
            Self::U16(inner) => *inner = H264Deep::new(),
        }
    }
}

struct H264Decoder {
    inner: H264Samples,
    nal_length_size: usize,
    is_avcc: bool,
    param_sets_annex_b: Vec<u8>,
    sent_param_sets: bool,
    reorder_depth: usize,
    reorder_buf: Vec<(i32, DecodedPicture)>,
    au_buf: Vec<u8>,
    color: ColorInfo,
}

impl H264Decoder {
    fn new(avcc_extra: &[u8], color: ColorInfo) -> Result<Self, MediaError> {
        let is_avcc = avcc_extra.len() >= 7 && avcc_extra[0] == 1;
        let (nal_length_size, param_sets_annex_b, profile_idc) = parse_avcc_extra(avcc_extra);
        // Constrained Baseline (66) has no B-frames, so emit immediately.
        let reorder_depth = if profile_idc == Some(66) { 0 } else { 4 };
        let inner = H264Samples::for_stream(&param_sets_annex_b)
            .map_err(|error| decode_error("H.264", error))?;
        Ok(Self {
            color: h264_color(&param_sets_annex_b).or(color),
            inner,
            nal_length_size,
            is_avcc,
            param_sets_annex_b,
            sent_param_sets: false,
            reorder_depth,
            reorder_buf: Vec::new(),
            au_buf: Vec::new(),
        })
    }

    fn flush_reorder(&mut self, out: &mut Vec<DecodedPicture>) {
        self.reorder_buf.sort_by_key(|(poc, _)| *poc);
        out.extend(self.reorder_buf.drain(..).map(|(_, picture)| picture));
    }

    fn push_decoded(
        &mut self,
        (poc, mut picture): (i32, DecodedPicture),
        out: &mut Vec<DecodedPicture>,
    ) {
        self.color.apply(&mut picture);
        if self.reorder_depth == 0 {
            out.push(picture);
            return;
        }
        self.reorder_buf.push((poc, picture));
        if self.reorder_buf.len() > self.reorder_depth {
            self.reorder_buf.sort_by_key(|(p, _)| *p);
            out.push(self.reorder_buf.remove(0).1);
        }
    }
}

impl VideoCodecDecoder for H264Decoder {
    fn decode_packet(
        &mut self,
        data: &[u8],
        pts_secs: Option<f64>,
        out: &mut Vec<DecodedPicture>,
    ) -> Result<(), MediaError> {
        self.au_buf.clear();
        if !self.sent_param_sets && !self.param_sets_annex_b.is_empty() {
            self.au_buf.extend_from_slice(&self.param_sets_annex_b);
            self.sent_param_sets = true;
        }
        let is_idr =
            convert_avcc_to_annex_b(data, self.nal_length_size, self.is_avcc, &mut self.au_buf);
        if is_idr && !self.reorder_buf.is_empty() {
            self.flush_reorder(out);
        }
        if self.au_buf.is_empty() {
            return Ok(());
        }
        let decoded = self
            .inner
            .decode(&self.au_buf, pts_secs)
            .map_err(|e| decode_error("H.264", e))?;
        if let Some(decoded) = decoded {
            self.push_decoded(decoded, out);
        }
        Ok(())
    }

    fn flush(&mut self, out: &mut Vec<DecodedPicture>) -> Result<(), MediaError> {
        while let Some(decoded) = self.inner.flush() {
            self.push_decoded(decoded, out);
        }
        self.flush_reorder(out);
        Ok(())
    }

    fn reset(&mut self) {
        self.inner.reset();
        self.sent_param_sets = false;
        self.reorder_buf.clear();
    }
}

fn h264_frame_to_pic(frame: YuvFrame, pts_secs: Option<f64>) -> DecodedPicture {
    let samples = PlaneSamples::U8 {
        y: frame.y,
        u: frame.u,
        v: frame.v,
        y_stride: frame.width,
        uv_stride: frame.width.div_ceil(2),
    };
    h264_picture(frame.width, frame.height, samples, pts_secs)
}

fn h264_deep_frame_to_pic(frame: YuvFrame16, pts_secs: Option<f64>) -> DecodedPicture {
    let samples = PlaneSamples::U16 {
        y: frame.y,
        u: frame.u,
        v: frame.v,
        y_stride: frame.width,
        uv_stride: frame.width.div_ceil(2),
        bit_depth: frame.bit_depth,
    };
    h264_picture(frame.width, frame.height, samples, pts_secs)
}

fn h264_picture(
    width: usize,
    height: usize,
    samples: PlaneSamples,
    pts_secs: Option<f64>,
) -> DecodedPicture {
    DecodedPicture::Yuv(RawVideoFrame {
        width: width as u32,
        height: height as u32,
        layout: ChromaLayout::Yuv420,
        samples,
        range: YuvRange::Limited,
        matrix: usual_matrix(height as u32),
        pts_secs,
    })
}

/// Parses an ISO/IEC 14496-15 `AVCDecoderConfigurationRecord` into
/// `(nal_length_size, annex_b_sps_pps, profile_idc)`.
fn parse_avcc_extra(extra: &[u8]) -> (usize, Vec<u8>, Option<u8>) {
    if extra.len() < 7 || extra[0] != 1 {
        return (4, Vec::new(), None);
    }
    let profile_idc = Some(extra[1]);
    let length_size = ((extra[4] & 0x03) + 1) as usize;
    let mut annex_b = Vec::new();
    let mut off = 6usize;
    let sps_count = (extra[5] & 0x1F) as usize;
    for _ in 0..sps_count {
        if off + 2 > extra.len() {
            break;
        }
        let len = u16::from_be_bytes([extra[off], extra[off + 1]]) as usize;
        off += 2;
        if off + len > extra.len() {
            break;
        }
        annex_b.extend_from_slice(&[0, 0, 0, 1]);
        annex_b.extend_from_slice(&extra[off..off + len]);
        off += len;
    }
    if off < extra.len() {
        let pps_count = extra[off] as usize;
        off += 1;
        for _ in 0..pps_count {
            if off + 2 > extra.len() {
                break;
            }
            let len = u16::from_be_bytes([extra[off], extra[off + 1]]) as usize;
            off += 2;
            if off + len > extra.len() {
                break;
            }
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(&extra[off..off + len]);
            off += len;
        }
    }
    (length_size, annex_b, profile_idc)
}

/// Converts length-prefixed AVCC NALs into Annex-B (or passes through if the
/// stream is not AVCC and starts with an Annex-B start code).
/// Returns `true` if the access unit contains an IDR slice (NAL type 5).
fn convert_avcc_to_annex_b(
    data: &[u8],
    length_size: usize,
    force_avcc: bool,
    out: &mut Vec<u8>,
) -> bool {
    if !force_avcc && (data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1])) {
        out.extend_from_slice(data);
        return contains_annex_b_idr(data);
    }
    let mut off = 0usize;
    let mut is_idr = false;
    while off + length_size <= data.len() {
        let mut nal_len = 0usize;
        for &b in &data[off..off + length_size] {
            nal_len = (nal_len << 8) | b as usize;
        }
        off += length_size;
        if nal_len == 0 || off + nal_len > data.len() {
            break;
        }
        let nal = &data[off..off + nal_len];
        if (nal[0] & 0x1F) == 5 {
            is_idr = true;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        off += nal_len;
    }
    is_idr
}

fn contains_annex_b_idr(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 4 <= data.len() {
        let hdr_off = if data[i..].starts_with(&[0, 0, 0, 1]) {
            Some(i + 4)
        } else if data[i..].starts_with(&[0, 0, 1]) {
            Some(i + 3)
        } else {
            None
        };
        if let Some(pos) = hdr_off {
            if let Some(&b) = data.get(pos) {
                if (b & 0x1F) == 5 {
                    return true;
                }
            }
            i = pos;
        } else {
            i += 1;
        }
    }
    false
}

// --------------------------------------------------------------------------- HEVC

#[derive(Copy, Clone)]
struct MinPts(f64);

impl PartialEq for MinPts {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0) == Ordering::Equal
    }
}

impl Eq for MinPts {}

impl PartialOrd for MinPts {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MinPts {
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.total_cmp(&self.0)
    }
}

/// Keeps track of the pictures that the H.265 decoder leaves out: those shown before
/// a keyframe but built on pictures before it, when decoding starts at that keyframe.
struct SkippedPictures {
    /// The next keyframe is where decoding starts.
    starting: bool,
    skipping: bool,
}

impl Default for SkippedPictures {
    fn default() -> Self {
        Self {
            starting: true,
            skipping: false,
        }
    }
}

impl SkippedPictures {
    /// Whether this starts a picture that will come out of the decoder.
    fn is_new_picture(&mut self, nal: &NalUnit) -> bool {
        use rust_h265::NalUnitType::{
            BlaNLp, BlaWLp, BlaWRadl, Cra, Eos, IdrNLp, IdrWRadl, RaslN, RaslR,
        };

        // first_slice_segment_in_pic_flag
        let first_slice = nal.rbsp.first().is_some_and(|byte| byte & 0x80 != 0);
        if nal.nal_unit_type == Eos {
            self.starting = true;
        }
        if nal.nuh_layer_id > 0 || !nal.nal_unit_type.is_vcl() || !first_slice {
            return false;
        }
        match nal.nal_unit_type {
            BlaWLp | BlaWRadl | BlaNLp => self.skipping = true,
            Cra => self.skipping = self.starting,
            IdrWRadl | IdrNLp => self.skipping = false,
            RaslN | RaslR => return !self.skipping,
            _ => return true,
        }
        self.starting = false;
        true
    }
}

struct HevcDecoder {
    inner: HevcInner,
    threads: usize,
    length_size: u8,
    is_hvcc: bool,
    param_sets: Vec<Vec<u8>>,
    sent_param_sets: bool,
    /// The times of the pictures in the decoder, which come out in display order.
    pending_pts: BinaryHeap<MinPts>,
    skipped: SkippedPictures,
    last_pts: Option<f64>,
    color: ColorInfo,
}

impl HevcDecoder {
    fn new(hvcc_extra: &[u8], color: ColorInfo, threads: usize) -> Result<Self, MediaError> {
        let is_hvcc = hvcc_extra.len() >= 23;
        let (length_size, param_sets) = parse_hvcc_extra(hvcc_extra);
        // The parameter sets name the bit depth and chroma format, among others.
        let mut trial = HevcInner::new();
        for nal in param_sets.iter().filter_map(|bytes| parse_nal(bytes)) {
            if let Err(error @ HevcError::Unsupported(_)) = trial.decode_nal(&nal) {
                return Err(decode_error("H.265", error));
            }
        }
        Ok(Self {
            inner: HevcInner::new().with_display_order().with_threads(threads),
            threads,
            length_size,
            is_hvcc,
            param_sets,
            sent_param_sets: false,
            pending_pts: BinaryHeap::new(),
            skipped: SkippedPictures::default(),
            last_pts: None,
            color,
        })
    }

    fn feed_param_sets(&mut self) {
        if self.sent_param_sets {
            return;
        }
        self.sent_param_sets = true;
        for nal_bytes in &self.param_sets {
            if let Some(nal) = parse_nal(nal_bytes) {
                let _ = self.inner.decode_nal(&nal);
            }
        }
    }

    fn drain_outputs(&mut self, out: &mut Vec<DecodedPicture>) {
        while let Some(frame) = self.inner.next_output() {
            let pts = self.pending_pts.pop().map(|p| p.0).or(self.last_pts);
            self.last_pts = pts;
            let mut picture = hevc_frame_to_pic(frame, pts);
            self.color.apply(&mut picture);
            out.push(picture);
        }
    }
}

impl VideoCodecDecoder for HevcDecoder {
    fn decode_packet(
        &mut self,
        data: &[u8],
        pts_secs: Option<f64>,
        out: &mut Vec<DecodedPicture>,
    ) -> Result<(), MediaError> {
        self.feed_param_sets();
        let nals =
            if !self.is_hvcc && (data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1])) {
                parse_annex_b(data)
            } else {
                parse_hvcc(data, self.length_size)
            };
        let mut result = Ok(());
        for nal in &nals {
            // Errors in pictures decoded on their own threads, which come out anyway.
            while let Some(error) = self.inner.next_error() {
                result = result.and(Err(decode_error("H.265", error)));
            }
            let decoded = self.inner.decode_nal(nal);
            // With threads, an error here means that the picture couldn't start.
            let started = decoded.is_ok() || self.threads < 2;
            if self.skipped.is_new_picture(nal) && started {
                self.pending_pts.extend(pts_secs.map(MinPts));
            }
            if let Err(error) = decoded {
                result = result.and(Err(decode_error("H.265", error)));
            }
            self.drain_outputs(out);
        }
        result
    }

    fn flush(&mut self, out: &mut Vec<DecodedPicture>) -> Result<(), MediaError> {
        self.drain_outputs(out);
        while let Some(frame) = self.inner.flush() {
            let pts = self.pending_pts.pop().map(|p| p.0).or(self.last_pts);
            self.last_pts = pts;
            let mut picture = hevc_frame_to_pic(frame, pts);
            self.color.apply(&mut picture);
            out.push(picture);
        }
        // From pictures that were decoded on their own threads.
        match self.inner.next_error() {
            Some(error) => Err(decode_error("H.265", error)),
            None => Ok(()),
        }
    }

    fn reset(&mut self) {
        self.inner = HevcInner::new()
            .with_display_order()
            .with_threads(self.threads);
        self.sent_param_sets = false;
        self.pending_pts.clear();
        self.skipped = SkippedPictures::default();
        self.last_pts = None;
    }
}

fn parse_hvcc_extra(extra: &[u8]) -> (u8, Vec<Vec<u8>>) {
    if extra.len() < 23 {
        return (4, Vec::new());
    }
    let length_size = (extra[21] & 0x03) + 1;
    let num_arrays = extra[22] as usize;
    let mut off = 23usize;
    let mut nals = Vec::new();
    for _ in 0..num_arrays {
        if off + 3 > extra.len() {
            break;
        }
        let count = u16::from_be_bytes([extra[off + 1], extra[off + 2]]) as usize;
        off += 3;
        for _ in 0..count {
            if off + 2 > extra.len() {
                break;
            }
            let len = u16::from_be_bytes([extra[off], extra[off + 1]]) as usize;
            off += 2;
            if off + len > extra.len() {
                break;
            }
            nals.push(extra[off..off + len].to_vec());
            off += len;
        }
    }
    (length_size, nals)
}

fn hevc_frame_to_pic(frame: rust_h265::Frame, pts_secs: Option<f64>) -> DecodedPicture {
    let w = frame.width;
    let h = frame.height;
    let layout = match frame.chroma_format_idc {
        0 => ChromaLayout::Gray,
        2 => ChromaLayout::Yuv422,
        3 => ChromaLayout::Yuv444,
        _ => ChromaLayout::Yuv420,
    };
    let cw = match layout {
        ChromaLayout::Gray => 0,
        ChromaLayout::Yuv444 => w as usize,
        _ => (w as usize).div_ceil(2),
    };
    let target_bit_depth = frame.bit_depth.clamp(8, 16);
    let samples = match (frame.y, frame.u, frame.v) {
        (HevcPixelData::U8(y), HevcPixelData::U8(u), HevcPixelData::U8(v)) => PlaneSamples::U8 {
            y,
            u,
            v,
            y_stride: w as usize,
            uv_stride: cw,
        },
        (y, u, v) => PlaneSamples::U16 {
            y: hevc_to_u16(y, target_bit_depth),
            u: hevc_to_u16(u, target_bit_depth),
            v: hevc_to_u16(v, target_bit_depth),
            y_stride: w as usize,
            uv_stride: cw,
            bit_depth: target_bit_depth,
        },
    };
    DecodedPicture::Yuv(RawVideoFrame {
        width: w,
        height: h,
        layout,
        samples,
        range: YuvRange::Limited,
        matrix: usual_matrix(h),
        pts_secs,
    })
}

fn hevc_to_u16(data: HevcPixelData, target_bit_depth: u8) -> Vec<u16> {
    let shift = target_bit_depth.saturating_sub(8);
    match data {
        HevcPixelData::U8(v) => v.into_iter().map(|s| u16::from(s) << shift).collect(),
        HevcPixelData::U16(v) => v,
    }
}

// --------------------------------------------------------------------------- VP9

struct Vp9CodecDecoder {
    inner: Vp9Decoder,
    /// What the container says, and what goes for the current pictures.
    container_color: ColorInfo,
    color: ColorInfo,
}

impl Vp9CodecDecoder {
    fn new(color: ColorInfo) -> Self {
        Self {
            inner: Vp9Decoder::new(),
            container_color: color,
            color,
        }
    }

    fn drain(&mut self, out: &mut Vec<DecodedPicture>) -> Result<(), MediaError> {
        loop {
            match self.inner.next_frame() {
                Ok(frame) => {
                    let mut picture = vp9_frame_to_pic(frame);
                    self.color.apply(&mut picture);
                    out.push(picture);
                }
                Err(Vp9Error::Again | Vp9Error::Eof) => return Ok(()),
                Err(error) => return Err(decode_error("VP9", error)),
            }
        }
    }
}

impl VideoCodecDecoder for Vp9CodecDecoder {
    fn decode_packet(
        &mut self,
        data: &[u8],
        pts_secs: Option<f64>,
        out: &mut Vec<DecodedPicture>,
    ) -> Result<(), MediaError> {
        if let Some(color) = vp9_color(data) {
            self.color = color.or(self.container_color);
        }
        let pts_us = pts_secs.map(|s| (s * 1_000_000.0).round() as i64);
        self.inner
            .push(data, pts_us)
            .map_err(|e| decode_error("VP9", e))?;
        self.drain(out)
    }

    fn flush(&mut self, out: &mut Vec<DecodedPicture>) -> Result<(), MediaError> {
        self.inner.flush();
        self.drain(out)
    }

    fn reset(&mut self) {
        self.inner = Vp9Decoder::new();
        self.color = self.container_color;
    }
}

fn vp9_frame_to_pic(frame: Vp9Frame) -> DecodedPicture {
    let layout = match (frame.subsampling_x, frame.subsampling_y) {
        (0, 0) => ChromaLayout::Yuv444,
        (1, 0) => ChromaLayout::Yuv422,
        _ => ChromaLayout::Yuv420,
    };
    let pts_secs = frame.pts.map(|us| us as f64 / 1_000_000.0);
    let y_stride = frame
        .strides
        .first()
        .copied()
        .unwrap_or(frame.width as usize);
    let uv_stride = frame.strides.get(1).copied().unwrap_or(0);
    let samples = if frame.bit_depth <= 8 && frame.planes.len() >= 3 {
        let mut planes = frame.planes.into_iter();
        let y = planes.next().unwrap_or_default();
        let u = planes.next().unwrap_or_default();
        let v = planes.next().unwrap_or_default();
        PlaneSamples::U8 {
            y,
            u,
            v,
            y_stride,
            uv_stride,
        }
    } else {
        let to_u16 = |b: Vec<u8>| -> Vec<u16> {
            b.chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect()
        };
        let mut planes = frame.planes.into_iter();
        let y = to_u16(planes.next().unwrap_or_default());
        let u = to_u16(planes.next().unwrap_or_default());
        let v = to_u16(planes.next().unwrap_or_default());
        PlaneSamples::U16 {
            y,
            u,
            v,
            y_stride: y_stride / 2,
            uv_stride: uv_stride / 2,
            bit_depth: frame.bit_depth.clamp(8, 16) as u8,
        }
    };
    DecodedPicture::Yuv(RawVideoFrame {
        width: frame.width,
        height: frame.height,
        layout,
        samples,
        range: YuvRange::Limited,
        matrix: usual_matrix(frame.height),
        pts_secs,
    })
}

// --------------------------------------------------------------------------- AV1

struct Av1Decoder {
    inner: Av1Inner,
    threads: u32,
}

impl Av1Decoder {
    fn new(threads: u32) -> Result<Self, MediaError> {
        let mut settings = Av1Settings::new();
        settings.set_n_threads(threads);
        let inner = Av1Inner::with_settings(&settings).map_err(|e| {
            MediaError::Open(format!("{ERROR_OPENING_VIDEO}: AV1 init failed ({e:?})"))
        })?;
        Ok(Self { inner, threads })
    }

    fn drain_pictures(&mut self, out: &mut Vec<DecodedPicture>) -> Result<(), MediaError> {
        loop {
            match self.inner.get_picture() {
                Ok(pic) => out.extend(av1_picture_to_pic(&pic)),
                Err(err) if is_try_again(&err) => return Ok(()),
                Err(err) => return Err(decode_error("AV1", err)),
            }
        }
    }
}

impl VideoCodecDecoder for Av1Decoder {
    fn decode_packet(
        &mut self,
        data: &[u8],
        pts_secs: Option<f64>,
        out: &mut Vec<DecodedPicture>,
    ) -> Result<(), MediaError> {
        // Ensure no prior pending data remains before calling send_data (which asserts None).
        if let Err(err) = self.inner.send_pending_data() {
            if is_try_again(&err) {
                self.reset();
            }
        }
        let pts_us = pts_secs.map(|s| (s * 1_000_000.0).round() as i64);
        match self
            .inner
            .send_data(data.to_vec().into_boxed_slice(), None, pts_us, None)
        {
            Ok(()) => self.drain_pictures(out),
            Err(err) if is_try_again(&err) => {
                // Drain output queue and retry pending input until accepted or error.
                for _ in 0..64 {
                    let drained = self.drain_pictures(out);
                    match self.inner.send_pending_data() {
                        Ok(()) => return drained.and(self.drain_pictures(out)),
                        Err(e) if is_try_again(&e) => {}
                        Err(e) => {
                            let _ = self.drain_pictures(out);
                            return Err(decode_error("AV1", e));
                        }
                    }
                }
                let drained = self.drain_pictures(out);
                self.reset();
                drained
            }
            Err(err) => Err(decode_error("AV1", err)),
        }
    }

    fn flush(&mut self, out: &mut Vec<DecodedPicture>) -> Result<(), MediaError> {
        // NOTE: Do NOT call `self.inner.flush()` here — that discards buffered frames.
        // Drain pending input (if any) and pull remaining pictures instead.
        let _ = self.inner.send_pending_data();
        self.drain_pictures(out)
    }

    fn reset(&mut self) {
        self.inner.flush();
        if let Ok(rebuilt) = Self::new(self.threads) {
            self.inner = rebuilt.inner;
        }
    }
}

fn is_try_again(err: &impl std::fmt::Debug) -> bool {
    format!("{err:?}") == "TryAgain"
}

fn av1_picture_to_pic(pic: &Av1Picture) -> Option<DecodedPicture> {
    let w = pic.width();
    let h = pic.height();
    let layout = match pic.pixel_layout() {
        Av1PixelLayout::I400 => ChromaLayout::Gray,
        Av1PixelLayout::I422 => ChromaLayout::Yuv422,
        Av1PixelLayout::I444 => ChromaLayout::Yuv444,
        Av1PixelLayout::I420 => ChromaLayout::Yuv420,
    };
    let range = match pic.color_range() {
        av1_pixel::YUVRange::Full => YuvRange::Full,
        av1_pixel::YUVRange::Limited => YuvRange::Limited,
    };
    let matrix = match pic.matrix_coefficients() {
        av1_pixel::MatrixCoefficients::BT709 => YuvStandardMatrix::Bt709,
        av1_pixel::MatrixCoefficients::BT470BG | av1_pixel::MatrixCoefficients::ST170M => {
            YuvStandardMatrix::Bt601
        }
        av1_pixel::MatrixCoefficients::BT2020NonConstantLuminance
        | av1_pixel::MatrixCoefficients::BT2020ConstantLuminance => YuvStandardMatrix::Bt2020,
        _ => usual_matrix(h),
    };
    let pts_secs = pic.timestamp().map(|us| us as f64 / 1_000_000.0);
    let y_bytes = pic.plane(PlanarImageComponent::Y);
    let y_stride = pic.stride(PlanarImageComponent::Y) as usize;
    let (u_bytes, v_bytes, uv_stride) = if layout == ChromaLayout::Gray {
        (&[][..], &[][..], 0)
    } else {
        (
            pic.plane(PlanarImageComponent::U),
            pic.plane(PlanarImageComponent::V),
            pic.stride(PlanarImageComponent::U) as usize,
        )
    };
    let bpc = pic.bits_per_component().map_or(8, |b| b.0);
    let samples = if pic.bit_depth() <= 8 {
        let ch = match layout {
            ChromaLayout::Gray => 0,
            ChromaLayout::Yuv420 => (h as usize).div_ceil(2),
            _ => h as usize,
        };
        let cw = match layout {
            ChromaLayout::Gray => 0,
            ChromaLayout::Yuv444 => w as usize,
            _ => (w as usize).div_ceil(2),
        };
        PlaneSamples::U8 {
            y: copy_plane_u8(y_bytes, y_stride, w as usize, h as usize),
            u: copy_plane_u8(u_bytes, uv_stride, cw, ch),
            v: copy_plane_u8(v_bytes, uv_stride, cw, ch),
            y_stride: w as usize,
            uv_stride: cw,
        }
    } else {
        let ch = match layout {
            ChromaLayout::Gray => 0,
            ChromaLayout::Yuv420 => (h as usize).div_ceil(2),
            _ => h as usize,
        };
        let cw = match layout {
            ChromaLayout::Gray => 0,
            ChromaLayout::Yuv444 => w as usize,
            _ => (w as usize).div_ceil(2),
        };
        PlaneSamples::U16 {
            y: copy_plane_u16_le(y_bytes, y_stride, w as usize, h as usize),
            u: copy_plane_u16_le(u_bytes, uv_stride, cw, ch),
            v: copy_plane_u16_le(v_bytes, uv_stride, cw, ch),
            y_stride: w as usize,
            uv_stride: cw,
            bit_depth: bpc.clamp(8, 16),
        }
    };
    Some(DecodedPicture::Yuv(RawVideoFrame {
        width: w,
        height: h,
        layout,
        samples,
        range,
        matrix,
        pts_secs,
    }))
}

fn copy_plane_u8(src: &[u8], stride: usize, width: usize, height: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(width * height);
    for row in 0..height {
        let start = row * stride;
        if let Some(slice) = src.get(start..start + width) {
            out.extend_from_slice(slice);
        } else {
            out.resize(out.len() + width, 0);
        }
    }
    out
}

fn copy_plane_u16_le(src: &[u8], byte_stride: usize, width: usize, height: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(width * height);
    let row_bytes = width * 2;
    for row in 0..height {
        let start = row * byte_stride;
        if let Some(slice) = src.get(start..start + row_bytes) {
            out.extend(
                slice
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]])),
            );
        } else {
            out.resize(out.len() + width, 0);
        }
    }
    out
}

// --------------------------------------------------------------------------- MJPEG

struct MjpegDecoder;

impl VideoCodecDecoder for MjpegDecoder {
    fn decode_packet(
        &mut self,
        data: &[u8],
        pts_secs: Option<f64>,
        out: &mut Vec<DecodedPicture>,
    ) -> Result<(), MediaError> {
        let img = image::load_from_memory(data).map_err(|e| decode_error("MJPEG", e))?;
        out.push(DecodedPicture::Rgb {
            image: img.into_rgb8(),
            pts_secs,
        });
        Ok(())
    }

    fn flush(&mut self, _out: &mut Vec<DecodedPicture>) -> Result<(), MediaError> {
        Ok(())
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_avcc_to_annex_b_and_idr_detection() {
        let mut avcc = Vec::new();
        // 4-byte length + non-IDR slice (type 1)
        avcc.extend_from_slice(&3u32.to_be_bytes());
        avcc.extend_from_slice(&[0x41, 0xAA, 0xBB]);
        // 4-byte length + IDR slice (type 5)
        avcc.extend_from_slice(&2u32.to_be_bytes());
        avcc.extend_from_slice(&[0x65, 0xCC]);

        let mut out = Vec::new();
        assert!(convert_avcc_to_annex_b(&avcc, 4, true, &mut out));
        assert_eq!(
            out,
            vec![0, 0, 0, 1, 0x41, 0xAA, 0xBB, 0, 0, 0, 1, 0x65, 0xCC]
        );
    }

    #[test]
    fn test_parse_avcc_extra() {
        let avcc = [
            1, 66, 0xC0, 30, 0xFF, // version 1, Baseline 66, len_size=4
            0xE1, 0, 3, 0x67, 66, 0xC0, // 1 SPS
            1, 0, 2, 0x68, 0xCE, // 1 PPS
        ];
        let (len_sz, annex_b, profile) = parse_avcc_extra(&avcc);
        assert_eq!(len_sz, 4);
        assert_eq!(profile, Some(66));
        assert_eq!(
            annex_b,
            vec![0, 0, 0, 1, 0x67, 66, 0xC0, 0, 0, 0, 1, 0x68, 0xCE]
        );
    }

    #[test]
    fn test_hevc_to_u16_scales_u8_chroma() {
        let scaled = hevc_to_u16(HevcPixelData::U8(vec![0, 128, 255]), 10);
        assert_eq!(scaled, vec![0, 512, 1020]);
        let native = hevc_to_u16(HevcPixelData::U16(vec![0, 512, 1023]), 10);
        assert_eq!(native, vec![0, 512, 1023]);
    }
}
