//! Backend-agnostic `VideoDecoder` facade.
//!
//! Uses the pure-Rust `tplay-media` backend (MKV/WebM + MP4/fMP4 +
//! H.264/HEVC/VP9/AV1/MJPEG and Linux V4L2 webcam capture) by default, and
//! transparently falls back to FFmpeg when built with `--features ffmpeg`.

#[cfg(feature = "ffmpeg")]
use crate::pipeline::ffmpeg_video::FfmpegVideoDecoder;
use crate::subtitle::{SubtitleEntry, SubtitleStore, parse_ass_dialogue, strip_formatting};
use crate::{common::errors::ERROR_OPENING_VIDEO, common::errors::MyError, common::sync::Cancel};
use image::DynamicImage;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::Duration;
#[cfg(target_os = "linux")]
use tplay_media::V4l2Capture;
pub(crate) use tplay_media::is_stream_url;
use tplay_media::{
    ContainerKind, MediaError, MediaInput, MkvDemuxer, Mp4Demuxer, PureVideoDecoder,
    SubtitleFormat, SubtitleSink, SubtitleTrackInfo, VideoDemuxer, sniff_container,
};

/// Why a video or audio source could not be opened.
#[derive(Debug)]
pub(crate) enum OpenError {
    /// The server answered HTTP 403 Forbidden.
    Forbidden,
    /// Any other open or probe failure.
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

impl From<tplay_media::OpenError> for OpenError {
    fn from(err: tplay_media::OpenError) -> Self {
        match err {
            tplay_media::OpenError::Forbidden => OpenError::Forbidden,
            tplay_media::OpenError::Other(e) => OpenError::Other(MyError::from(e)),
        }
    }
}

/// Adapter routing raw subtitle packets from `tplay-media` into [`SubtitleStore`].
pub(crate) struct TplaySubtitleSink(pub(crate) Arc<SubtitleStore>);

impl SubtitleSink for TplaySubtitleSink {
    fn push_packet(
        &self,
        track_idx: usize,
        format: SubtitleFormat,
        data: &[u8],
        start_secs: f64,
        duration_secs: Option<f64>,
    ) {
        push_subtitle_packet(&self.0, format, track_idx, data, start_secs, duration_secs);
    }

    fn clear(&self) {
        self.0.clear_entries();
    }
}

/// Builds a [`SubtitleStore`] and matching [`SubtitleSink`] when `tracks` is non-empty.
pub(crate) fn make_subtitle_store_and_sink(
    tracks: &[SubtitleTrackInfo],
) -> (Option<Arc<SubtitleStore>>, Option<Arc<dyn SubtitleSink>>) {
    if tracks.is_empty() {
        return (None, None);
    }
    let langs = tracks.iter().map(|t| t.language.clone()).collect();
    let store = Arc::new(SubtitleStore::new(langs));
    let sink: Arc<dyn SubtitleSink> = Arc::new(TplaySubtitleSink(Arc::clone(&store)));
    (Some(store), Some(sink))
}

/// Parses a single raw subtitle packet and pushes it into `store`.
pub(crate) fn push_subtitle_packet(
    store: &SubtitleStore,
    format: SubtitleFormat,
    track_idx: usize,
    data: &[u8],
    start_secs: f64,
    duration_secs: Option<f64>,
) {
    let text = match format {
        SubtitleFormat::PlainText => {
            let raw = String::from_utf8_lossy(data);
            strip_formatting(&raw)
        }
        SubtitleFormat::MkvAss | SubtitleFormat::Ass => {
            let raw = String::from_utf8_lossy(data);
            parse_ass_dialogue(&raw)
        }
        SubtitleFormat::MovText => {
            if data.len() < 2 {
                return;
            }
            let text_len = u16::from_be_bytes([data[0], data[1]]) as usize;
            let end = 2usize.saturating_add(text_len).min(data.len());
            let raw = String::from_utf8_lossy(&data[2..end]);
            strip_formatting(&raw)
        }
    };
    if text.is_empty() {
        return;
    }
    let start = start_secs.max(0.0);
    let dur = duration_secs
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(5.0);
    let end = start + dur;
    if !start.is_finite() || !end.is_finite() || end <= start {
        return;
    }
    let (Ok(start_dur), Ok(end_dur)) = (
        Duration::try_from_secs_f64(start),
        Duration::try_from_secs_f64(end),
    ) else {
        return;
    };
    store.push_entry(
        track_idx,
        SubtitleEntry {
            start: start_dur,
            end: end_dur,
            text,
        },
    );
}

/// Builds the pure-Rust decoder for the video in `demuxer`, and the store its
/// subtitles go to.
pub(crate) fn open_pure_decoder(
    demuxer: Box<dyn VideoDemuxer>,
    is_streaming: bool,
) -> Result<(PureVideoDecoder, Option<Arc<SubtitleStore>>), MyError> {
    let (store, sink) = make_subtitle_store_and_sink(demuxer.subtitle_tracks());
    match PureVideoDecoder::new(demuxer, is_streaming, sink) {
        Ok(decoder) => Ok((decoder, store)),
        Err(e @ MediaError::Decode(_)) => Err(MyError::Application(format!(
            "{ERROR_OPENING_VIDEO}: {e} (tplay built with --features ffmpeg may play it)"
        ))),
        Err(e) => Err(MyError::from(e)),
    }
}

/// Probes a [`MediaInput`] as a video container (`MkvDemuxer` or `Mp4Demuxer`).
pub(crate) fn try_open_pure_video(
    mut input: MediaInput,
    is_streaming: bool,
) -> Result<(PureVideoDecoder, Option<Arc<SubtitleStore>>), OpenError> {
    let mut head = [0u8; 16];
    let mut n = 0;
    while n < head.len() {
        match input.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(OpenError::Other(MyError::from(e))),
        }
    }
    if input.seek(SeekFrom::Start(0)).is_err() {
        input = input.with_prefix(head[..n].to_vec());
    }
    match sniff_container(&head[..n]) {
        ContainerKind::Mkv => {
            let probe = MkvDemuxer::probe(input).map_err(|e| OpenError::Other(MyError::from(e)))?;
            let demuxer = probe.demuxer.ok_or_else(|| {
                OpenError::Other(MyError::Application(
                    "no supported video stream".to_string(),
                ))
            })?;
            open_pure_decoder(Box::new(demuxer), is_streaming).map_err(OpenError::Other)
        }
        ContainerKind::Mp4 => {
            let probe = Mp4Demuxer::probe(input).map_err(|e| OpenError::Other(MyError::from(e)))?;
            let demuxer = probe.demuxer.ok_or_else(|| {
                OpenError::Other(MyError::Application(
                    "no supported video stream".to_string(),
                ))
            })?;
            open_pure_decoder(Box::new(demuxer), is_streaming).map_err(OpenError::Other)
        }
        ContainerKind::Unknown => Err(OpenError::Other(MyError::Application(
            "unsupported container format (build with --features ffmpeg for more formats)"
                .to_string(),
        ))),
    }
}

enum VideoBackend {
    Pure(PureVideoDecoder, Option<Arc<SubtitleStore>>),
    #[cfg(target_os = "linux")]
    V4l2(V4l2Capture),
    #[cfg(feature = "ffmpeg")]
    Ffmpeg(FfmpegVideoDecoder),
}

/// Unified video decoder driving either pure-Rust decoding, Linux V4L2 capture,
/// or the optional FFmpeg backend.
pub struct VideoDecoder(VideoBackend);

impl VideoDecoder {
    pub(crate) fn from_pure(
        decoder: PureVideoDecoder,
        subtitles: Option<Arc<SubtitleStore>>,
    ) -> Self {
        Self(VideoBackend::Pure(decoder, subtitles))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn from_v4l2(capture: V4l2Capture) -> Self {
        Self(VideoBackend::V4l2(capture))
    }

    #[cfg(feature = "ffmpeg")]
    pub(crate) fn from_ffmpeg(decoder: FfmpegVideoDecoder) -> Self {
        Self(VideoBackend::Ffmpeg(decoder))
    }

    /// Opens a video file, URL, or webcam device, trying pure-Rust first and
    /// falling back to FFmpeg (when compiled with `--features ffmpeg`).
    pub(crate) fn try_open(path: &str, cancel: &Cancel) -> Result<Self, OpenError> {
        let cancel_stop = cancel.clone();
        let stop: tplay_media::StopFn = Arc::new(move || cancel_stop.is_cancelled());
        let open_file = || {
            let (input, is_streaming) = MediaInput::open_path(path, stop.clone())?;
            let (decoder, subtitles) = try_open_pure_video(input, is_streaming)?;
            Ok(Self::from_pure(decoder, subtitles))
        };
        #[cfg(target_os = "linux")]
        let opened = if V4l2Capture::is_device_path(path) {
            V4l2Capture::open(path, &stop)
                .map(Self::from_v4l2)
                .map_err(|e| OpenError::Other(MyError::from(e)))
        } else {
            open_file()
        };
        #[cfg(not(target_os = "linux"))]
        let opened = open_file();

        match opened {
            Ok(decoder) => Ok(decoder),
            Err(OpenError::Forbidden) => Err(OpenError::Forbidden),
            Err(err) if cancel.is_cancelled() => Err(err),
            Err(err) => {
                #[cfg(feature = "ffmpeg")]
                {
                    let _ = err;
                    FfmpegVideoDecoder::try_open(path, cancel).map(Self::from_ffmpeg)
                }
                #[cfg(not(feature = "ffmpeg"))]
                {
                    Err(err)
                }
            }
        }
    }

    pub fn subtitles(&self) -> Option<Arc<SubtitleStore>> {
        match &self.0 {
            VideoBackend::Pure(_, subs) => subs.clone(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => None,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.subtitles(),
        }
    }

    pub fn fps(&self) -> f64 {
        match &self.0 {
            VideoBackend::Pure(d, _) => d.fps(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.fps(),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.fps(),
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        match &self.0 {
            VideoBackend::Pure(d, _) => d.dimensions(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.dimensions(),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.dimensions(),
        }
    }

    pub fn is_streaming(&self) -> bool {
        match &self.0 {
            VideoBackend::Pure(d, _) => d.is_streaming(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => true,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.is_streaming(),
        }
    }

    pub fn duration_secs(&self) -> Option<f64> {
        match &self.0 {
            VideoBackend::Pure(d, _) => d.duration_secs(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => None,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.duration_secs(),
        }
    }

    pub fn set_output_size(&mut self, width: u32, height: u32, smooth: bool) {
        match &mut self.0 {
            VideoBackend::Pure(d, _) => d.set_output_size(width, height, smooth),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.set_output_size(width, height, smooth),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.set_output_size(width, height, smooth),
        }
    }

    pub fn next_frame(&mut self) -> Option<DynamicImage> {
        match &mut self.0 {
            VideoBackend::Pure(d, _) => d.next_frame(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.next_frame(),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.next_frame(),
        }
    }

    pub fn reconvert_last(&mut self) -> Option<DynamicImage> {
        match &mut self.0 {
            VideoBackend::Pure(d, _) => d.reconvert_last(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.reconvert_last(),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.reconvert_last(),
        }
    }

    pub fn skip_frames(&mut self, n: usize) {
        match &mut self.0 {
            VideoBackend::Pure(d, _) => d.skip_frames(n),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => {}
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.skip_frames(n),
        }
    }

    /// Starts over. Returns false if it can't.
    pub fn reset(&mut self) -> bool {
        match &mut self.0 {
            VideoBackend::Pure(d, _) => d.reset(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => true,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.reset(),
        }
    }

    /// Why there are no more pictures, if it isn't the end.
    pub fn take_error(&mut self) -> Option<MyError> {
        match &mut self.0 {
            VideoBackend::Pure(d, _) => d.take_error().map(MyError::from),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => None,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(_) => None,
        }
    }

    pub fn is_at_end(&self) -> bool {
        match &self.0 {
            VideoBackend::Pure(d, _) => d.is_at_end(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => false,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.is_at_end(),
        }
    }

    pub fn seek_to_seconds_abs(&mut self, seconds: f64) -> bool {
        match &mut self.0 {
            VideoBackend::Pure(d, _) => d.seek_to_seconds_abs(seconds),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => false,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.seek_to_seconds_abs(seconds),
        }
    }

    pub fn seek_seconds(&mut self, seconds: f64) -> bool {
        match &mut self.0 {
            VideoBackend::Pure(d, _) => d.seek_seconds(seconds),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => false,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.seek_seconds(seconds),
        }
    }

    pub fn get_position_frames(&self) -> i64 {
        match &self.0 {
            VideoBackend::Pure(d, _) => d.get_position_frames(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.get_position_frames(),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.get_position_frames(),
        }
    }

    pub fn position_secs(&self) -> f64 {
        match &self.0 {
            VideoBackend::Pure(d, _) => d.position_secs(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.position_secs(),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.position_secs(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::NamedTempFile;

    /// Creates a tiny synthetic test video (10 frames, 16x16, 10fps, red solid color).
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
    fn test_push_subtitle_packet_formats() {
        let store = SubtitleStore::new(vec![Some("eng".into())]);
        store.set_enabled(true);

        push_subtitle_packet(
            &store,
            SubtitleFormat::PlainText,
            0,
            b"<i>Hello</i>\nworld",
            1.0,
            Some(2.0),
        );
        push_subtitle_packet(
            &store,
            SubtitleFormat::MkvAss,
            0,
            b"0,0,Default,,0,0,0,,{\\i1}ASS\\Nline{\\i0}",
            4.0,
            Some(2.0),
        );
        let mut mov_text = Vec::from(11u16.to_be_bytes());
        mov_text.extend_from_slice(b"Timed text!");
        push_subtitle_packet(
            &store,
            SubtitleFormat::MovText,
            0,
            &mov_text,
            7.0,
            Some(2.0),
        );

        assert_eq!(
            store
                .get_subtitle_at(Duration::from_secs_f64(1.5))
                .as_deref(),
            Some("Hello world")
        );
        assert_eq!(
            store
                .get_subtitle_at(Duration::from_secs_f64(4.5))
                .as_deref(),
            Some("ASS line")
        );
        assert_eq!(
            store
                .get_subtitle_at(Duration::from_secs_f64(7.5))
                .as_deref(),
            Some("Timed text!")
        );
    }

    #[test]
    fn test_push_subtitle_packet_ignores_overflow_timestamps() {
        let store = SubtitleStore::new(vec![Some("eng".into())]);
        store.set_enabled(true);

        push_subtitle_packet(
            &store,
            SubtitleFormat::PlainText,
            0,
            b"huge",
            1e30,
            Some(2.0),
        );
        push_subtitle_packet(
            &store,
            SubtitleFormat::PlainText,
            0,
            b"inf",
            f64::INFINITY,
            Some(2.0),
        );
        assert!(store.get_subtitle_at(Duration::from_secs(0)).is_none());
    }

    #[test]
    fn test_pure_video_decoder_mp4_roundtrip() {
        let tmp = create_test_video();
        let mut decoder =
            VideoDecoder::try_open(tmp.path().to_str().unwrap(), &Cancel::default()).unwrap();
        assert!(decoder.fps() > 0.0);
        let first = decoder.next_frame().unwrap().to_rgb8();
        assert_eq!(first.dimensions(), (16, 16));
        let px = first.get_pixel(8, 8);
        assert!(px[0] > 200 && px[1] < 50 && px[2] < 50, "got {px:?}");

        decoder.set_output_size(8, 4, false);
        let resized = decoder.reconvert_last().unwrap();
        assert_eq!((resized.width(), resized.height()), (8, 4));

        while decoder.next_frame().is_some() {}
        assert!(decoder.is_at_end());
        decoder.reset();
        assert!(!decoder.is_at_end());
        assert!(decoder.next_frame().is_some());
    }

    #[test]
    fn test_pure_video_decoder_mkv_subtitles_and_seek() {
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
                "color=c=blue:s=16x16:r=10:d=2",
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

        let mut decoder =
            VideoDecoder::try_open(mkv.to_str().unwrap(), &Cancel::default()).unwrap();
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
        assert!(decoder.seek_to_seconds_abs(0.5));
        assert!(decoder.next_frame().is_some());
    }

    #[test]
    fn test_pure_video_decoder_fmp4_and_bframes() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("frag.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x64:r=15:d=2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-bf",
                "3",
                "-g",
                "15",
                "-movflags",
                "frag_keyframe+empty_moov",
                mp4.to_str().unwrap(),
            ])
            .status()
            .expect("ffmpeg failed to run");
        assert!(status.success(), "ffmpeg failed to create fMP4");

        let mut decoder =
            VideoDecoder::try_open(mp4.to_str().unwrap(), &Cancel::default()).unwrap();
        let mut count = 0usize;
        while decoder.next_frame().is_some() {
            count += 1;
        }
        assert!(count >= 25, "expected ~30 frames from fMP4, got {count}");
        assert!(decoder.seek_to_seconds_abs(1.0));
        assert!(decoder.next_frame().is_some());
    }

    #[test]
    fn test_pure_video_decoder_10_bit_h264() {
        let clip = tempfile::Builder::new().suffix(".mp4").tempfile().unwrap();
        let status = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
            .args(["color=c=red:s=64x64:r=10:d=1", "-c:v", "libx264"])
            .args(["-pix_fmt", "yuv420p10le", clip.path().to_str().unwrap()])
            .status()
            .expect("ffmpeg failed to run");
        assert!(status.success(), "ffmpeg failed to create a 10-bit clip");

        let mut decoder =
            VideoDecoder::try_open(clip.path().to_str().unwrap(), &Cancel::default()).unwrap();
        assert!(matches!(decoder.0, VideoBackend::Pure(..)));
        let mut count = 0;
        while let Some(frame) = decoder.next_frame() {
            let [r, g, b] = frame.to_rgb8().get_pixel(32, 32).0;
            assert!(r > 230 && g < 30 && b < 30, "not red: {r} {g} {b}");
            count += 1;
        }
        assert_eq!(count, 10);
    }

    /// The pure-Rust H.264 decoder can't do these: they must not open as a video
    /// without a picture.
    #[test]
    fn test_unsupported_video_is_refused_or_left_to_ffmpeg() {
        let dir = tempfile::tempdir().unwrap();
        for format in ["yuv422p", "yuv444p"] {
            for extension in ["mp4", "mkv"] {
                let clip = dir.path().join(format!("{format}.{extension}"));
                let status = Command::new("ffmpeg")
                    .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
                    .args(["testsrc2=s=64x64:r=10:d=1", "-c:v", "libx264"])
                    .args(["-pix_fmt", format, clip.to_str().unwrap()])
                    .status()
                    .expect("ffmpeg failed to run");
                assert!(status.success(), "ffmpeg failed to create {clip:?}");

                let opened = VideoDecoder::try_open(clip.to_str().unwrap(), &Cancel::default());
                #[cfg(feature = "ffmpeg")]
                assert!(opened.unwrap().next_frame().is_some(), "{clip:?}");
                #[cfg(not(feature = "ffmpeg"))]
                match opened.map(|_| ()) {
                    Err(OpenError::Other(error)) => {
                        let error = error.to_string();
                        assert!(error.contains("can't decode this H.264 video"), "{error}");
                    }
                    other => panic!("{clip:?}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn test_pure_audio_player_decodes_seeks_and_sets_speed() {
        use crate::audio::player::{AudioPlayer, AudioPlayerControls, AudioSource};
        use std::sync::Mutex;
        use std::time::Instant;
        use tplay_media::AudioTap;

        let tmp = tempfile::Builder::new().suffix(".flac").tempfile().unwrap();
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:r=44100:d=2",
                "-c:a",
                "flac",
                tmp.path().to_str().unwrap(),
            ])
            .status()
            .expect("run ffmpeg");
        assert!(status.success());

        let (input, _) =
            MediaInput::open_path(tmp.path().to_str().unwrap(), Arc::new(|| false)).unwrap();
        let opened = tplay_media::probe_audio(input, tmp.path().to_str()).unwrap();
        let tap = Arc::new(Mutex::new(AudioTap::default()));
        let mut player = AudioPlayer::new(
            AudioSource::PureOpened(opened.into_source(Some(Arc::clone(&tap)), None)),
            None,
            &Cancel::default(),
        )
        .unwrap();

        player.player.set_volume(80.0).unwrap();
        player.player.set_speed(1.5).unwrap();
        assert!((player.player.get_speed() - 1.5).abs() < 1e-6);

        let deadline = Instant::now() + Duration::from_secs(2);
        while tap.lock().unwrap().samples.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!tap.lock().unwrap().samples.is_empty());

        player.player.seek_absolute(1.0).unwrap();
        assert!((player.player.get_position().as_secs_f64() - 1.0).abs() < 0.05);
        player.player.stop().unwrap();
    }
}
