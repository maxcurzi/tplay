//! Backend-agnostic `VideoDecoder` facade.
//!
//! Uses the pure-Rust backend (MKV/WebM + MP4/fMP4 + H.264/HEVC/VP9/AV1/MJPEG
//! and Linux V4L2 webcam capture) by default, and transparently falls back to
//! FFmpeg when built with `--features ffmpeg`.

#[cfg(feature = "ffmpeg")]
use crate::pipeline::ffmpeg_video::FfmpegVideoDecoder;
pub(crate) use crate::pipeline::pure::io::{OpenError, is_stream_url};
#[cfg(target_os = "linux")]
use crate::pipeline::pure::v4l2::V4l2Capture;
use crate::pipeline::pure::video::PureVideoDecoder;
use crate::pipeline::pure::{io::MediaInput, mkv_demux::MkvDemuxer, mp4_demux::Mp4Demuxer};
use crate::subtitle::SubtitleStore;
use crate::{common::errors::MyError, common::sync::Cancel};
use image::DynamicImage;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

/// Container magic sniff result for pure-Rust video demuxing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContainerKind {
    Mkv,
    Mp4,
    Unknown,
}

/// Sniffs MKV/WebM vs MP4/MOV/fMP4 from leading bytes.
pub(crate) fn sniff_container(head: &[u8]) -> ContainerKind {
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return ContainerKind::Mkv;
    }
    if head.len() >= 8
        && matches!(
            &head[4..8],
            b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip" | b"styp"
        )
    {
        return ContainerKind::Mp4;
    }
    ContainerKind::Unknown
}

/// Probes a [`MediaInput`] as a video container (`MkvDemuxer` or `Mp4Demuxer`).
pub(crate) fn try_open_pure_video(
    mut input: MediaInput,
    is_streaming: bool,
) -> Result<PureVideoDecoder, OpenError> {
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
            let probe = MkvDemuxer::probe(input).map_err(OpenError::Other)?;
            let demuxer = probe.demuxer.ok_or_else(|| {
                OpenError::Other(MyError::Application(
                    "no supported video stream".to_string(),
                ))
            })?;
            PureVideoDecoder::new(Box::new(demuxer), is_streaming).map_err(OpenError::Other)
        }
        ContainerKind::Mp4 => {
            let probe = Mp4Demuxer::probe(input).map_err(OpenError::Other)?;
            let demuxer = probe.demuxer.ok_or_else(|| {
                OpenError::Other(MyError::Application(
                    "no supported video stream".to_string(),
                ))
            })?;
            PureVideoDecoder::new(Box::new(demuxer), is_streaming).map_err(OpenError::Other)
        }
        ContainerKind::Unknown => Err(OpenError::Other(MyError::Application(
            "unsupported container format (build with --features ffmpeg for more formats)"
                .to_string(),
        ))),
    }
}

enum VideoBackend {
    Pure(PureVideoDecoder),
    #[cfg(target_os = "linux")]
    V4l2(V4l2Capture),
    #[cfg(feature = "ffmpeg")]
    Ffmpeg(FfmpegVideoDecoder),
}

/// Unified video decoder driving either pure-Rust decoding, Linux V4L2 capture,
/// or the optional FFmpeg backend.
pub struct VideoDecoder(VideoBackend);

impl VideoDecoder {
    pub(crate) fn from_pure(decoder: PureVideoDecoder) -> Self {
        Self(VideoBackend::Pure(decoder))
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
        #[cfg(target_os = "linux")]
        if V4l2Capture::is_device_path(path) {
            return V4l2Capture::open(path)
                .map(Self::from_v4l2)
                .map_err(OpenError::Other);
        }

        let pure_res = MediaInput::open_path(path, cancel)
            .and_then(|(input, is_streaming)| try_open_pure_video(input, is_streaming));

        match pure_res {
            Ok(decoder) => Ok(Self::from_pure(decoder)),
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
            VideoBackend::Pure(d) => d.subtitles(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => None,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.subtitles(),
        }
    }

    pub fn fps(&self) -> f64 {
        match &self.0 {
            VideoBackend::Pure(d) => d.fps(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.fps(),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.fps(),
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        match &self.0 {
            VideoBackend::Pure(d) => d.dimensions(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.dimensions(),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.dimensions(),
        }
    }

    pub fn is_streaming(&self) -> bool {
        match &self.0 {
            VideoBackend::Pure(d) => d.is_streaming(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => true,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.is_streaming(),
        }
    }

    pub fn duration_secs(&self) -> Option<f64> {
        match &self.0 {
            VideoBackend::Pure(d) => d.duration_secs(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => None,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.duration_secs(),
        }
    }

    pub fn set_output_size(&mut self, width: u32, height: u32, smooth: bool) {
        match &mut self.0 {
            VideoBackend::Pure(d) => d.set_output_size(width, height, smooth),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.set_output_size(width, height, smooth),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.set_output_size(width, height, smooth),
        }
    }

    pub fn next_frame(&mut self) -> Option<DynamicImage> {
        match &mut self.0 {
            VideoBackend::Pure(d) => d.next_frame(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.next_frame(),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.next_frame(),
        }
    }

    pub fn reconvert_last(&mut self) -> Option<DynamicImage> {
        match &mut self.0 {
            VideoBackend::Pure(d) => d.reconvert_last(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.reconvert_last(),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.reconvert_last(),
        }
    }

    pub fn skip_frames(&mut self, n: usize) {
        match &mut self.0 {
            VideoBackend::Pure(d) => d.skip_frames(n),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => {}
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.skip_frames(n),
        }
    }

    pub fn reset(&mut self) {
        match &mut self.0 {
            VideoBackend::Pure(d) => d.reset(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => {}
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.reset(),
        }
    }

    pub fn is_at_end(&self) -> bool {
        match &self.0 {
            VideoBackend::Pure(d) => d.is_at_end(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => false,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.is_at_end(),
        }
    }

    pub fn seek_to_seconds_abs(&mut self, seconds: f64) -> bool {
        match &mut self.0 {
            VideoBackend::Pure(d) => d.seek_to_seconds_abs(seconds),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => false,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.seek_to_seconds_abs(seconds),
        }
    }

    pub fn seek_seconds(&mut self, seconds: f64) -> bool {
        match &mut self.0 {
            VideoBackend::Pure(d) => d.seek_seconds(seconds),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(_) => false,
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.seek_seconds(seconds),
        }
    }

    pub fn get_position_frames(&self) -> i64 {
        match &self.0 {
            VideoBackend::Pure(d) => d.get_position_frames(),
            #[cfg(target_os = "linux")]
            VideoBackend::V4l2(d) => d.get_position_frames(),
            #[cfg(feature = "ffmpeg")]
            VideoBackend::Ffmpeg(d) => d.get_position_frames(),
        }
    }

    pub fn position_secs(&self) -> f64 {
        match &self.0 {
            VideoBackend::Pure(d) => d.position_secs(),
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
            store
                .get_subtitle_at(std::time::Duration::from_secs(1))
                .as_deref(),
            Some("First track")
        );
        store.cycle_track();
        assert_eq!(
            store
                .get_subtitle_at(std::time::Duration::from_secs(1))
                .as_deref(),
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
    fn test_pure_audio_player_decodes_seeks_and_sets_speed() {
        use crate::audio::player::{AudioPlayer, AudioPlayerControls, AudioSource};
        use crate::audio::pure_player;
        use crate::audio::tap::AudioTap;
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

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
            MediaInput::open_path(tmp.path().to_str().unwrap(), &Cancel::default()).unwrap();
        let format = pure_player::probe_format(input, tmp.path().to_str()).unwrap();
        let track_id = pure_player::select_audio_track(format.as_ref()).unwrap();
        let duration_secs = pure_player::track_duration_secs(format.as_ref(), track_id);
        let tap = Arc::new(Mutex::new(AudioTap::default()));
        let mut player = AudioPlayer::new(
            AudioSource::PureOpened {
                format,
                track_id,
                duration_secs,
                tap: Some(Arc::clone(&tap)),
                subtitles: None,
            },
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
