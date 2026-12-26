//! Pure-Rust `PureVideoDecoder` driving a [`VideoDemuxer`] +
//! [`VideoCodecDecoder`] + [`FrameConverter`] with full parity with the
//! Step 1 FFmpeg video decoder.

use crate::container::{DemuxPacket, PacketStream, SubtitleSink, VideoDemuxer};
use crate::convert::{DecodedPicture, FrameConverter};
use crate::video_codec::{self, VideoCodecDecoder};
use crate::{ContainerKind, MediaError, MediaInput, MkvDemuxer, Mp4Demuxer, sniff_container};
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
/// What to read ahead for that at most, whatever else comes in between.
const MAX_READ_AHEAD_PACKETS: usize = 1000;
const MAX_READ_AHEAD_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_FPS: f64 = 30.0;
/// Frame rates that a video can have: others come from damaged files.
pub const FRAME_RATES: std::ops::RangeInclusive<f64> = 0.01..=1000.0;

/// How many pictures to leave out after a jump: some videos have no keyframes, or
/// don't mark them.
const MAX_LEFT_OUT: usize = 1000;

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
    /// The time in the file that is 0 seconds for the viewer.
    start_secs: f64,
    /// After a jump, pictures that build on earlier ones can't be decoded: how many
    /// more to leave out while looking for one that doesn't.
    look_for_keyframe: usize,
    /// Why there is no more to read, if it isn't the end.
    error: Option<MediaError>,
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
            start_secs: info.start_secs,
            look_for_keyframe: 0,
            error: None,
        };
        if !FRAME_RATES.contains(&decoder.fps) {
            decoder.fps = decoder.measure_fps().unwrap_or(DEFAULT_FPS);
        }
        decoder.decode_first_picture()?;
        Ok(decoder)
    }

    /// Reads ahead and derives the frame rate from the times of the first pictures.
    fn measure_fps(&mut self) -> Option<f64> {
        let (mut pictures, mut bytes) = (0, 0);
        while pictures < FRAME_RATE_PICTURES
            && self.peeked.len() < MAX_READ_AHEAD_PACKETS
            && bytes < MAX_READ_AHEAD_BYTES
        {
            // The end or an error comes up again after the packets read ahead.
            let Ok(Some(packet)) = self.demuxer.next_packet() else {
                break;
            };
            pictures += usize::from(packet.stream == PacketStream::Video);
            bytes += packet.data.len();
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
            return Err(first_error
                .unwrap_or_else(|| MediaError::Open("there is no picture in this video".into())));
        }
        Ok(())
    }

    /// Hands a subtitle packet to the sink.
    fn pass_on_subtitle(&self, packet: &DemuxPacket) {
        let (
            Some(sink),
            PacketStream::Subtitle {
                store_track_idx,
                format,
            },
        ) = (&self.subtitles, packet.stream)
        else {
            return;
        };
        let start = packet.pts_secs.map(|secs| secs - self.start_secs);
        sink.push_packet(
            store_track_idx,
            format,
            &packet.data,
            start.unwrap_or(self.current_secs),
            packet.duration_secs,
        );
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
            Ok(Some(packet)) => self.decode_packet(&packet, &mut out),
            end => {
                self.draining = true;
                self.error = match &end {
                    Err(error @ MediaError::Read(_)) => Some(error.clone()),
                    // Damaged or cut off: what there is has been played.
                    _ => None,
                };
                let flushed = self.codec.flush(&mut out);
                end.and(flushed)
            }
        };
        self.ready.extend(out);
        result
    }

    fn decode_packet(
        &mut self,
        packet: &DemuxPacket,
        out: &mut Vec<DecodedPicture>,
    ) -> Result<(), MediaError> {
        let result = (self.codec).decode_packet(&packet.data, packet.pts_secs, out);
        if result.is_ok() || !packet.is_keyframe {
            return result;
        }
        // A keyframe needs nothing before it: what is left of a damaged picture must
        // be in its way.
        let _ = self.codec.flush(out);
        self.codec.reset();
        // Or the error was about an earlier picture, and this one is there already.
        if packet.pts_secs.is_some() {
            out.retain(|picture| picture.pts_secs() != packet.pts_secs);
        }
        (self.codec).decode_packet(&packet.data, packet.pts_secs, out)
    }

    /// Why there are no more pictures, if it isn't the end.
    pub fn take_error(&mut self) -> Option<MediaError> {
        self.eof.then(|| self.error.take()).flatten()
    }

    fn pop_ready(&mut self) -> Option<DecodedPicture> {
        let pic = self.ready.pop_front()?;
        let (w, h) = pic.dimensions();
        if w > 0 && h > 0 {
            self.dimensions = (w, h);
        }
        if let Some(secs) = pic.pts_secs() {
            self.current_secs = (secs - self.start_secs).max(0.0);
            self.current_frame = (self.current_secs * self.fps).round() as i64;
        } else {
            self.current_frame += 1;
            self.current_secs += 1.0 / self.fps.max(1.0);
        }
        Some(pic)
    }

    fn next_video_packet(&mut self) -> Result<Option<DemuxPacket>, MediaError> {
        while let Some(pkt) = self.next_packet()? {
            if pkt.stream == PacketStream::Video {
                if self.look_for_keyframe > 0 && !pkt.is_keyframe {
                    self.look_for_keyframe -= 1;
                    continue;
                }
                self.look_for_keyframe = 0;
                return Ok(Some(pkt));
            }
            self.pass_on_subtitle(&pkt);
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
        self.error = None;
        self.look_for_keyframe = 0;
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
        let abs_secs = target_secs + self.start_secs;
        let ok = self.demuxer.seek_keyframe(abs_secs).unwrap_or(false);
        if ok {
            self.peeked.clear();
            self.codec.reset();
            self.ready.clear();
            self.last_decoded = None;
            self.eof = false;
            self.draining = false;
            self.error = None;
            self.look_for_keyframe = MAX_LEFT_OUT;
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
                self.current_secs = (pts - self.start_secs).max(0.0);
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
    FRAME_RATES.contains(&fps).then_some(fps)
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

/// What there is in a file or a stream: see [`probe_video`].
pub enum ProbedMedia {
    Video {
        demuxer: Box<dyn VideoDemuxer>,
        /// There is also sound: [`probe_audio`](crate::probe_audio) opens it, in an input
        /// of its own.
        has_audio: bool,
    },
    /// Only sound, or something unknown. If the input isn't returned, it has to be opened
    /// again.
    NoVideo(Option<MediaInput>),
}

/// Looks for a video in a file or a stream.
pub fn probe_video(input: MediaInput) -> Result<ProbedMedia, MediaError> {
    let (input, head) = input.sniff()?;
    let (demuxer, has_audio): (Option<Box<dyn VideoDemuxer>>, bool) = match sniff_container(&head) {
        ContainerKind::Mkv => {
            let probe = MkvDemuxer::probe(input)?;
            (probe.demuxer.map(|d| Box::new(d) as _), probe.has_audio)
        }
        ContainerKind::Mp4 => {
            let probe = Mp4Demuxer::probe(input)?;
            (probe.demuxer.map(|d| Box::new(d) as _), probe.has_audio)
        }
        ContainerKind::Unsupported(what) => return Err(MediaError::Unsupported(what)),
        ContainerKind::Sound | ContainerKind::Unknown => {
            return Ok(ProbedMedia::NoVideo(Some(input)));
        }
    };
    Ok(match demuxer {
        Some(demuxer) => ProbedMedia::Video { demuxer, has_audio },
        None => ProbedMedia::NoVideo(None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::reader::{Item, SoundReader};

    /// What FFmpeg makes of a test picture with these options.
    fn make(suffix: &str, source: &str, options: &[&str]) -> tempfile::NamedTempFile {
        let file = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
        let status = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", source])
            .args(options)
            .arg(file.path())
            .status()
            .expect("failed to run ffmpeg");
        assert!(status.success(), "ffmpeg failed to make a test video");
        file
    }

    fn open_file(path: &str) -> Result<(PureVideoDecoder, Arc<Cues>), MediaError> {
        let (input, _) = MediaInput::open_path(path, Arc::new(|| false)).unwrap();
        let ProbedMedia::Video { demuxer, .. } = probe_video(input)? else {
            panic!("no video in {path}");
        };
        let cues = Arc::new(Cues::default());
        let decoder = PureVideoDecoder::new(demuxer, false, Some(cues.clone()))?;
        Ok((decoder, cues))
    }

    /// When the sound starts, in the time of the viewer.
    fn start_of_sound(path: &str) -> f64 {
        let (input, _) = MediaInput::open_path(path, Arc::new(|| false)).unwrap();
        let mut sound = SoundReader::open(input, None).unwrap();
        let start = sound.open_a_track(false).unwrap().start_secs.unwrap();
        loop {
            if let Item::Sound(_, pts_secs) = sound.next().unwrap() {
                return pts_secs.unwrap() - start;
            }
        }
    }

    fn open(suffix: &str, source: &str, options: &[&str]) -> Result<PureVideoDecoder, MediaError> {
        let file = make(suffix, source, options);
        open_file(file.path().to_str().unwrap()).map(|(decoder, _)| decoder)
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
        let file = make(".mkv", "testsrc2=s=64x64:r=10:d=3", &options.concat());
        open_file(file.path().to_str().unwrap()).unwrap()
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
    fn test_sound_and_pictures_start_together() {
        let sound = ["-f", "lavfi", "-i", "sine=d=2"];
        let codecs = ["-c:v", "libx264", "-c:a", "aac"];
        let close = |a: f64, b: f64| (a - b).abs() < 0.03;
        let open = |suffix: &str, delay: &str, options: &[&str]| {
            // `-itsoffset` is for the sound, which comes second.
            let options = [&["-itsoffset", delay], &sound[..], &codecs, options].concat();
            let file = make(suffix, "testsrc2=s=64x64:r=10:d=2", &options);
            let path = file.path().to_str().unwrap();
            let (mut decoder, _) = open_file(path).unwrap();
            assert!(decoder.next_frame().is_some());
            (
                decoder.position_secs(),
                start_of_sound(path),
                decoder.duration_secs(),
            )
        };
        // All of it is later in the file than 0.
        let (first, sound_start, _) = open(".mkv", "0", &["-output_ts_offset", "3.5"]);
        assert!(
            close(first, 0.0) && close(sound_start, 0.0),
            "{first} {sound_start}"
        );

        // The sound comes a second later, or the pictures do. Only an edit list
        // says so in an MP4.
        let (first, sound_start, _) = open(".mp4", "1", &[]);
        assert!(
            close(first, 0.0) && close(sound_start, 1.0),
            "{first} {sound_start}"
        );
        let later = ["-vf", "setpts=PTS+1/TB"];
        let (first, sound_start, duration) = open(".mp4", "0", &later);
        assert!(
            close(first, 1.0) && close(sound_start, 0.0),
            "{first} {sound_start}"
        );
        assert!(close(duration.unwrap(), 3.0), "{duration:?}");
        // An edit list can also leave out the first second of the sound.
        let (first, sound_start, _) = open(".mp4", "-1", &[]);
        assert!(
            close(first, 0.0) && close(sound_start, -1.0),
            "{first} {sound_start}"
        );
        let (first, sound_start, _) = open(".mkv", "-1", &[]);
        assert!(
            close(first, 1.0) && close(sound_start, 0.0),
            "{first} {sound_start}"
        );

        // Fragments, which nothing says the length of.
        let fragments = ["-movflags", "empty_moov+frag_keyframe", "-bf", "0"];
        let (first, _, duration) = open(".mp4", "0", &fragments);
        let duration = duration.unwrap();
        assert!(
            close(first, 0.0) && (duration - 2.0).abs() < 0.2,
            "{first} {duration}"
        );
        // Each track has fragments of its own.
        let flags = "delay_moov+frag_keyframe+separate_moof";
        let separate = ["-movflags", flags, "-bf", "0"];
        let (first, sound_start, _) = open(".mp4", "0", &[&later[..], &separate].concat());
        assert!(
            close(first, 1.0) && close(sound_start, 0.0),
            "{first} {sound_start}"
        );
    }

    #[test]
    fn test_seek_into_a_cluster_that_starts_before_the_keyframe() {
        let source = "nullsrc=s=320x240:r=10,geq=lum='16+N':cb=128:cr=128";
        let options = ["-t", "20", "-g", "25", "-c:v", "libx264", "-bf", "3"];
        let options = [&options[..], &["-pix_fmt", "yuv420p", "-crf", "18"]].concat();
        let mut decoder = open(".mkv", source, &options).unwrap();
        for target in [9.0, 12.0, 17.0, 3.0] {
            assert!(decoder.seek_to_seconds_abs(target));
            let picture = decoder.next_frame();
            let at = decoder.position_secs();
            assert!(
                picture.is_some() && (at - target).abs() < 0.11,
                "{target}: {at}"
            );
        }
        assert_eq!(std::iter::from_fn(|| decoder.next_frame()).count(), 169);
    }

    #[test]
    fn test_subtitle_that_is_on_the_screen_after_a_seek() {
        let mut srt = tempfile::Builder::new().suffix(".srt").tempfile().unwrap();
        let cue = "1\n00:00:01,000 --> 00:00:05,000\nHello\n";
        std::io::Write::write_all(&mut srt, cue.as_bytes()).unwrap();
        let options = ["-i", srt.path().to_str().unwrap(), "-c:s", "mov_text"];
        let options = [&options[..], &["-c:v", "libx264", "-g", "10"]].concat();
        let file = make(".mp4", "testsrc2=s=64x64:r=10:d=6", &options);
        let (mut decoder, cues) = open_file(file.path().to_str().unwrap()).unwrap();
        cues.clear();
        assert!(decoder.seek_to_seconds_abs(4.0) && decoder.next_frame().is_some());
        let starts = cues.0.lock().unwrap().clone();
        assert!(
            starts.iter().any(|at| (at - 1.0).abs() < 0.01),
            "{starts:?}"
        );
    }

    #[test]
    fn test_damaged_frame_rate() {
        let file = make(".mp4", "testsrc2=s=64x64:r=10:d=1", &["-c:v", "libx264"]);
        let mut bytes = std::fs::read(file.path()).unwrap();
        for (kind, at, value) in [(b"mdhd", 16, u32::MAX), (b"stts", 16, 1)] {
            let found = bytes.windows(4).position(|window| window == kind);
            let at = found.unwrap() + at;
            bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
        }
        std::fs::write(file.path(), bytes).unwrap();
        let (decoder, ..) = open_file(file.path().to_str().unwrap()).unwrap();
        assert!(FRAME_RATES.contains(&decoder.fps()), "{}", decoder.fps());
    }

    /// Serves a file with a server that is out of order for the requests in `broken`.
    fn serve(file: Vec<u8>, broken: std::ops::Range<usize>) -> String {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v.mkv", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for (request, mut stream) in listener.incoming().flatten().enumerate() {
                let lines = BufReader::new(&stream).lines().map_while(Result::ok);
                let headers: Vec<String> = lines
                    .take_while(|line| !line.is_empty())
                    .map(|line| line.to_lowercase())
                    .collect();
                if broken.contains(&request) {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    continue;
                }
                let range = headers.iter().find_map(|h| h.strip_prefix("range: bytes="));
                let from: usize = range.unwrap().split('-').next().unwrap().parse().unwrap();
                let to = (from + 20_000).min(file.len());
                let _ = write!(
                    stream,
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    to - 1,
                    file.len(),
                    to - from
                );
                let _ = stream.write_all(&file[from..to]);
            }
        });
        url
    }

    #[test]
    fn test_outage_in_the_middle_of_a_video() {
        let file = make(".mkv", "testsrc2=s=320x240:r=10:d=6", &["-c:v", "libx264"]);
        let bytes = std::fs::read(file.path()).unwrap();
        assert!(bytes.len() > 110_000, "{}", bytes.len());

        // A short one goes by unnoticed.
        let (mut decoder, ..) = open_file(&serve(bytes.clone(), 5..9)).unwrap();
        assert_eq!(std::iter::from_fn(|| decoder.next_frame()).count(), 60);
        assert!(decoder.take_error().is_none());

        // Of one that doesn't end, the viewer hears.
        let (mut decoder, ..) = open_file(&serve(bytes.clone(), 5..usize::MAX)).unwrap();
        assert!(std::iter::from_fn(|| decoder.next_frame()).count() < 60);
        let error = decoder.take_error().unwrap().to_string();
        assert!(error.contains("503"), "{error}");

        // A file that ends too early just ends.
        std::fs::write(file.path(), &bytes[..bytes.len() / 2]).unwrap();
        let (mut decoder, ..) = open_file(file.path().to_str().unwrap()).unwrap();
        assert!(std::iter::from_fn(|| decoder.next_frame()).count() > 5);
        assert!(decoder.take_error().is_none());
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
