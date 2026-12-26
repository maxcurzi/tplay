//! Pure-Rust `PureVideoDecoder` driving a [`VideoDemuxer`] +
//! [`VideoCodecDecoder`] + [`FrameConverter`] with full parity with the
//! Step 1 FFmpeg video decoder.

use crate::MediaError;
use crate::container::{DemuxPacket, PacketStream, SubtitleSink, VideoDemuxer};
use crate::convert::{DecodedPicture, FrameConverter};
use crate::video_codec::{self, VideoCodecDecoder};
use image::DynamicImage;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

const STREAM_SEEK_BUDGET: Duration = Duration::from_millis(1500);
const STREAM_SEEK_TRIAL: Duration = Duration::from_millis(400);
/// How many packets may fail before the first picture: a stream can start between
/// two keyframes, which are up to about ten seconds apart.
const MAX_FAILED_AT_START: usize = 300;

/// How many pictures to look at for the frame rate if the container doesn't say it.
const FRAME_RATE_PICTURES: usize = 24;
const DEFAULT_FPS: f64 = 30.0;

/// A compressed picture and when to show it, in seconds.
type VideoPacket = (Vec<u8>, Option<f64>);

/// Pure-Rust video decoder supporting MKV/WebM and MP4/fMP4 containers.
pub struct PureVideoDecoder {
    demuxer: Box<dyn VideoDemuxer>,
    /// Packets that were read ahead.
    peeked: VecDeque<DemuxPacket>,
    codec: Box<dyn VideoCodecDecoder>,
    converter: FrameConverter,
    subtitles: Option<Arc<dyn SubtitleSink>>,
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
    /// Time of the first picture in the file: 0 seconds for the viewer. Known once
    /// that picture is decoded.
    origin_secs: Option<f64>,
    /// Subtitles that came before the origin was known.
    early_subtitles: Vec<DemuxPacket>,
}

impl PureVideoDecoder {
    /// Wraps an already-probed demuxer and builds the matching pure-Rust decoder.
    ///
    /// Decodes the first picture, which waits in line for
    /// [`next_frame`](Self::next_frame): fails if there is none, so that the caller can say so or try another decoder.
    pub fn new(
        demuxer: Box<dyn VideoDemuxer>,
        is_streaming: bool,
        subtitles: Option<Arc<dyn SubtitleSink>>,
    ) -> Result<Self, MediaError> {
        let info = demuxer.video_info().clone();
        let codec = video_codec::create_decoder(&info)?;

        let mut decoder = Self {
            demuxer,
            peeked: VecDeque::new(),
            codec,
            converter: FrameConverter::default(),
            subtitles,
            smooth: false,
            output_size: None,
            last_decoded: None,
            ready: VecDeque::new(),
            current_frame: 0,
            current_secs: 0.0,
            fps: info.fps,
            dimensions: (info.width, info.height),
            duration_secs: info.duration_secs,
            eof: false,
            draining: false,
            is_streaming,
            origin_secs: None,
            early_subtitles: Vec::new(),
        };
        if !(decoder.fps.is_finite() && decoder.fps > 0.0) {
            decoder.fps = decoder.measure_fps().unwrap_or(DEFAULT_FPS);
        }
        decoder.decode_first_picture()?;
        Ok(decoder)
    }

    /// Reads ahead and derives the frame rate from the times of the first pictures.
    fn measure_fps(&mut self) -> Option<f64> {
        let mut pictures = 0;
        while pictures < FRAME_RATE_PICTURES {
            // The end or an error comes up again after the packets read ahead.
            let Ok(Some(packet)) = self.demuxer.next_packet() else {
                break;
            };
            pictures += usize::from(packet.stream == PacketStream::Video);
            self.peeked.push_back(packet);
        }
        let video = || (self.peeked.iter()).filter(|p| p.stream == PacketStream::Video);
        let durations = video().map(|p| p.duration_secs).collect::<Option<Vec<_>>>();
        average_fps(durations.as_deref().unwrap_or_default())
            .or_else(|| average_fps(&gaps(video().filter_map(|p| p.pts_secs).collect())))
    }

    fn next_packet(&mut self) -> Result<Option<DemuxPacket>, MediaError> {
        match self.peeked.pop_front() {
            Some(packet) => Ok(Some(packet)),
            None => self.demuxer.next_packet(),
        }
    }

    fn decode_first_picture(&mut self) -> Result<(), MediaError> {
        let mut first_error = None;
        let mut failed = 0;
        while self.ready.is_empty() && !self.draining {
            if let Err(error) = self.decode_more() {
                first_error.get_or_insert(error);
                failed += 1;
                if failed >= MAX_FAILED_AT_START {
                    break;
                }
            }
        }
        if self.ready.is_empty() {
            return Err(first_error.unwrap_or_else(|| {
                MediaError::Decode("there is no picture in this video".into())
            }));
        }
        if self.origin_secs.is_none() {
            let first = self.ready.iter().find_map(|pic| pic.pts_secs());
            self.origin_secs = Some(first.unwrap_or(0.0));
            for packet in std::mem::take(&mut self.early_subtitles) {
                self.pass_on_subtitle(packet);
            }
        }
        Ok(())
    }

    /// Hands a subtitle packet to the sink, or keeps it until its time can be told.
    fn pass_on_subtitle(&mut self, packet: DemuxPacket) {
        let PacketStream::Subtitle {
            store_track_idx,
            format,
        } = packet.stream
        else {
            return;
        };
        let Some(sink) = &self.subtitles else {
            return;
        };
        let Some(origin) = self.origin_secs else {
            self.early_subtitles.push(packet);
            return;
        };
        let start = packet.pts_secs.map(|secs| secs - origin);
        sink.push_packet(
            store_track_idx,
            format,
            &packet.data,
            start.unwrap_or(self.current_secs),
            packet.duration_secs,
        );
    }

    fn origin(&self) -> f64 {
        self.origin_secs.unwrap_or(0.0)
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
        while self.ready.is_empty() && !self.draining {
            // A damaged packet costs its picture, not the rest of the video.
            let _ = self.decode_more();
        }
        let pic = self.pop_ready();
        self.eof = pic.is_none();
        pic
    }

    /// Decodes the next packet, or at the end what the decoder still holds, into
    /// `ready`. Sets `draining` at the end.
    fn decode_more(&mut self) -> Result<(), MediaError> {
        let mut out = Vec::new();
        let result = match self.next_video_packet() {
            Ok(Some((data, pts_secs))) => self.codec.decode_packet(&data, pts_secs, &mut out),
            end => {
                self.draining = true;
                let flushed = self.codec.flush(&mut out);
                end.and(flushed)
            }
        };
        self.ready.extend(out);
        result
    }

    fn pop_ready(&mut self) -> Option<DecodedPicture> {
        let pic = self.ready.pop_front()?;
        let (w, h) = pic.dimensions();
        if w > 0 && h > 0 {
            self.dimensions = (w, h);
        }
        if let Some(secs) = pic.pts_secs() {
            self.current_secs = (secs - self.origin()).max(0.0);
            self.current_frame = (self.current_secs * self.fps).round() as i64;
        } else {
            self.current_frame += 1;
            self.current_secs += 1.0 / self.fps.max(1.0);
        }
        Some(pic)
    }

    fn next_video_packet(&mut self) -> Result<Option<VideoPacket>, MediaError> {
        while let Some(pkt) = self.next_packet()? {
            if pkt.stream == PacketStream::Video {
                return Ok(Some((pkt.data, pkt.pts_secs)));
            }
            self.pass_on_subtitle(pkt);
        }
        Ok(None)
    }

    pub fn skip_frames(&mut self, n: usize) {
        for _ in 0..n {
            if self.next_decoded().is_none() {
                break;
            }
        }
    }

    /// Starts over. Returns false if it can't, as with a stream that can't be
    /// rewound: it then stays where it is, or ends.
    pub fn reset(&mut self) -> bool {
        if self.demuxer.reset().is_err() {
            return false;
        }
        self.peeked.clear();
        self.codec.reset();
        if let Some(sink) = &self.subtitles {
            sink.clear();
        }
        self.last_decoded = None;
        self.ready.clear();
        self.current_frame = 0;
        self.current_secs = 0.0;
        self.draining = false;
        self.eof = self.decode_first_picture().is_err();
        !self.eof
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
        let abs_secs = target_secs + self.origin();
        let ok = self.demuxer.seek_keyframe(abs_secs).unwrap_or(false);
        if ok {
            self.peeked.clear();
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
                let _ = self.decode_more();
                if self.draining && self.ready.is_empty() {
                    self.eof = true;
                    return;
                }
            }

            while let Some(pic) = self.ready.front() {
                let pts = pic.pts_secs().unwrap_or(0.0);
                span = Some((span.map_or(pts, |(f, _)| f), pts));
                self.current_secs = (pts - self.origin()).max(0.0);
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

/// The times between pictures, without the holes where some are missing.
fn gaps(mut times: Vec<f64>) -> Vec<f64> {
    times.sort_by(f64::total_cmp);
    let mut gaps: Vec<f64> = times.windows(2).map(|pair| pair[1] - pair[0]).collect();
    gaps.sort_by(f64::total_cmp);
    let usual = gaps.get(gaps.len() / 2).copied().unwrap_or_default();
    gaps.retain(|gap| *gap <= 1.5 * usual);
    gaps
}

fn average_fps(durations: &[f64]) -> Option<f64> {
    let fps = durations.len() as f64 / durations.iter().sum::<f64>();
    (0.01..=1000.0).contains(&fps).then_some(fps)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MediaInput, MkvDemuxer, Mp4Demuxer};

    /// Opens what FFmpeg makes of a test picture with these options.
    fn open(suffix: &str, source: &str, options: &[&str]) -> Result<PureVideoDecoder, MediaError> {
        let file = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
        let path = file.path().to_str().unwrap();
        let status = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", source])
            .args(options)
            .arg(path)
            .status()
            .expect("failed to run ffmpeg");
        assert!(status.success(), "ffmpeg failed to make a test video");
        let (input, _) = MediaInput::open_path(path, Arc::new(|| false)).unwrap();
        let demuxer: Box<dyn VideoDemuxer> = if suffix == ".mkv" {
            Box::new(MkvDemuxer::probe(input)?.demuxer.unwrap())
        } else {
            Box::new(Mp4Demuxer::probe(input)?.demuxer.unwrap())
        };
        PureVideoDecoder::new(demuxer, false, Some(Arc::new(Cues::default())))
    }

    /// Notes when subtitles start.
    #[derive(Default)]
    struct Cues(std::sync::Mutex<Vec<f64>>);

    impl SubtitleSink for Cues {
        fn push_packet(
            &self,
            _: usize,
            _: crate::SubtitleFormat,
            _: &[u8],
            start_secs: f64,
            _: Option<f64>,
        ) {
            self.0.lock().unwrap().push(start_secs);
        }

        fn clear(&self) {
            self.0.lock().unwrap().clear();
        }
    }

    /// A video whose first picture is at 5 seconds, with a subtitle 0.2 s later.
    fn late_start() -> (PureVideoDecoder, Arc<Cues>) {
        let mut srt = tempfile::Builder::new().suffix(".srt").tempfile().unwrap();
        let cue = "1\n00:00:00,200 --> 00:00:01,000\nHello\n";
        std::io::Write::write_all(&mut srt, cue.as_bytes()).unwrap();
        let options = [
            &["-i", srt.path().to_str().unwrap()][..],
            &["-c:v", "libx264", "-g", "10", "-output_ts_offset", "5"],
        ];
        let mut decoder = open(".mkv", "testsrc2=s=64x64:r=10:d=3", &options.concat()).unwrap();
        // Open it again with a sink to look into.
        let cues = Arc::new(Cues::default());
        assert!(decoder.demuxer.reset().is_ok());
        let decoder = PureVideoDecoder::new(decoder.demuxer, false, Some(cues.clone())).unwrap();
        (decoder, cues)
    }

    #[test]
    fn test_subtitles_of_a_video_that_starts_late() {
        let (mut decoder, cues) = late_start();
        for _ in 0..2 {
            while decoder.next_frame().is_some() {}
            let starts = cues.0.lock().unwrap().clone();
            assert_eq!(starts.len(), 1);
            assert!((starts[0] - 0.2).abs() < 0.01, "at {} s", starts[0]);
            assert!(decoder.reset());
        }
    }

    #[test]
    fn test_seek_before_the_first_picture_of_a_video_that_starts_late() {
        let (mut decoder, _) = late_start();
        assert!(decoder.seek_to_seconds_abs(1.0));
        assert!(decoder.next_frame().is_some());
        let at = decoder.position_secs();
        assert!((at - 1.0).abs() < 0.01, "at {at} s");
    }

    #[test]
    fn test_starting_over() {
        let mut decoder = open(".mkv", "testsrc2=s=64x64:r=10:d=1", &[]).unwrap();
        for _ in 0..2 {
            assert_eq!(std::iter::from_fn(|| decoder.next_frame()).count(), 10);
            assert!(decoder.is_at_end());
            assert!(decoder.reset() && !decoder.is_at_end());
        }

        // Halfway, a stream that can't be rewound goes on, and it stays at its end.
        let demuxer = Box::new(crate::mkv_demux::tests::unseekable_video());
        let mut decoder = PureVideoDecoder::new(demuxer, true, None).unwrap();
        decoder.skip_frames(20);
        assert!(!decoder.reset());
        assert_eq!(std::iter::from_fn(|| decoder.next_frame()).count(), 40);
        assert!(!decoder.reset() && decoder.is_at_end());
    }

    #[test]
    fn test_frame_rate_of_fragmented_mp4() {
        let source = "testsrc2=s=64x64:r=50:d=1";
        let options = ["-c:v", "libx264", "-movflags", "empty_moov+frag_keyframe"];
        let mut decoder = open(".mp4", source, &options).unwrap();
        assert!((decoder.fps() - 50.0).abs() < 0.1, "{} fps", decoder.fps());
        // Reading ahead for it loses nothing.
        let pictures = std::iter::from_fn(|| decoder.next_frame()).count();
        assert_eq!(pictures, 50);
    }

    #[test]
    fn test_frame_rate_from_times() {
        let fps = |times: &[f64]| average_fps(&gaps(times.to_vec()));
        // Out of order, in whole milliseconds, and with a picture missing.
        let times = [0.0, 0.05, 0.017, 0.033, 0.067, 0.1, 0.117];
        assert!((fps(&times).unwrap() - 60.0).abs() < 1.0);
        assert_eq!(fps(&[1.0]), None);
        assert_eq!(fps(&[1.0, 1.0]), None);
    }

    #[test]
    fn test_video_without_a_picture_does_not_open() {
        let source = "testsrc2=s=64x64:r=10:d=1";
        let options = ["-c:v", "libx264", "-frames:v", "0"];
        let error = open(".mkv", source, &options).err().unwrap().to_string();
        assert!(error.contains("no picture"), "{error}");
    }

    #[test]
    fn test_h265_times_after_a_seek_into_an_open_gop() {
        // The pictures shown just before the keyframe build on pictures before it.
        let source = "testsrc2=s=128x128:r=10:d=6";
        let gop = "keyint=20:min-keyint=20:open-gop=1:bframes=4:b-adapt=0:scenecut=0:log-level=0";
        let options = ["-c:v", "libx265", "-x265-params", gop];
        let mut decoder = open(".mkv", source, &options).unwrap();
        assert!(decoder.seek_to_seconds_abs(2.0));
        let mut times = Vec::new();
        while decoder.next_frame().is_some() {
            times.push((decoder.position_secs() * 10.0).round() as i64);
        }
        assert_eq!(times, (20..60).collect::<Vec<_>>());
    }
}
