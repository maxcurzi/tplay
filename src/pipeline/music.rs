//! Something to look at while music plays: its cover, if the file has one, or
//! else bars that follow the sound, from the low notes on the left to the high
//! ones on the right.
//!
//! The audio decoder decodes the sound once and shares the mono PCM stream here
//! via [`AudioTap`].
#[cfg(feature = "ffmpeg")]
use ffmpeg_next as ffmpeg;
#[cfg(feature = "ffmpeg")]
use ffmpeg_next::format::{context::Input, stream::Disposition};
use image::{DynamicImage, Rgb, RgbImage};
use std::f32::consts::PI;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tplay_media::audio::AudioTap;

/// Pictures per second. (The cover only has to notice seeks and the end.)
const BARS_FPS: f64 = 30.0;
const COVER_FPS: f64 = 10.0;
/// A cover is never shown larger than this.
const COVER_SIZE: u32 = 1200;
/// Samples to look at for each picture: about a tenth of a second.
const WINDOW: usize = 4096;
/// The range of the bars.
const LOWEST_HZ: f32 = 50.0;
const HIGHEST_HZ: f32 = 14_000.0;
/// From an empty to a full bar.
const RANGE_DB: f32 = 45.0;
/// Quieter than this isn't made to fill the screen.
const QUIET_DB: f32 = -65.0;
/// How fast bars fall, in bars per second, and how fast the scale adapts to
/// quieter music, in dB per second.
const FALL: f32 = 1.6;
const ADAPT_DB: f32 = 2.0;
/// Brief wait on startup so the first frame has audio to visualize.
const STARTUP_WAIT: Duration = Duration::from_millis(50);

pub struct Music {
    is_streaming: bool,
    duration: Option<f64>,
    tap: Arc<Mutex<AudioTap>>,
    picture: Picture,
    /// Size to draw at, in pixels.
    size: (u32, u32),
    /// Where the current picture belongs (seconds).
    position: f64,
    /// Whether the picture at `position` has been shown.
    shown: bool,
    ended: bool,
}

enum Picture {
    Cover(DynamicImage),
    Bars(Bars),
}

impl Music {
    /// Builds music visuals backed by `tap` (fed by the single audio decoder).
    pub(crate) fn new(
        cover_image: Option<DynamicImage>,
        duration: Option<f64>,
        is_streaming: bool,
        tap: Arc<Mutex<AudioTap>>,
    ) -> Self {
        let picture = cover_image.map_or(Picture::Bars(Bars::default()), Picture::Cover);
        let mut music = Self {
            is_streaming,
            duration,
            tap,
            picture,
            size: crate::DEFAULT_TERMINAL_SIZE,
            position: 0.0,
            shown: false,
            ended: false,
        };
        music.set_output_size(music.size.0, music.size.1);
        music
    }

    /// Whether it comes from the network.
    pub fn is_streaming(&self) -> bool {
        self.is_streaming
    }

    pub fn fps(&self) -> f64 {
        match self.picture {
            Picture::Cover(_) => COVER_FPS,
            Picture::Bars(_) => BARS_FPS,
        }
    }

    pub fn duration_secs(&self) -> Option<f64> {
        self.duration
    }

    pub fn position_secs(&self) -> f64 {
        self.position
    }

    pub fn is_at_end(&self) -> bool {
        self.ended
    }

    /// Whether the sound is over before the next picture is due, and
    /// [`next_picture`](Self::next_picture) hasn't found that yet.
    pub fn ends_before_next(&self) -> bool {
        let tap = self.tap.lock().unwrap_or_else(|e| e.into_inner());
        !self.ended && self.shown && (tap.ended_at).is_some_and(|end| self.position >= end - 0.05)
    }

    /// The cover's size. Bars have none: they fill the whole area.
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        match &self.picture {
            Picture::Cover(image) => Some((image.width(), image.height())),
            Picture::Bars(_) => None,
        }
    }

    pub fn set_output_size(&mut self, width: u32, height: u32) {
        self.size = (width.max(1), height.max(1));
        if let Picture::Bars(bars) = &mut self.picture {
            bars.fit(self.size.0);
        }
    }

    pub fn next_picture(&mut self) -> Option<DynamicImage> {
        let step = 1.0 / self.fps();
        let at = self.position + if self.shown { step } else { 0.0 };

        // Give the audio decoder a brief moment on the first picture, also after a
        // seek, so it isn't blank.
        if !self.shown {
            let deadline = Instant::now() + STARTUP_WAIT;
            loop {
                let ready = self
                    .tap
                    .lock()
                    .map(|t| t.ended_at.is_some() || (t.from..t.until()).contains(&at))
                    .unwrap_or(true);
                if ready || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let (ended, samples, rate) = {
            let mut tap = self.tap.lock().unwrap_or_else(|e| e.into_inner());
            let over =
                (tap.ended_at).is_some_and(|end| at >= if self.shown { end - 0.05 } else { end });
            if over {
                (true, Vec::new(), 0.0)
            } else {
                let samples = tap.around(at, WINDOW);
                let rate = tap.rate;
                tap.forget_before(at, WINDOW);
                (false, samples, rate)
            }
        };

        if ended {
            self.ended = true;
            return None;
        }
        (self.position, self.shown) = (at, true);
        if let Picture::Bars(bars) = &mut self.picture {
            bars.follow(samples.into_iter(), rate as f32, step as f32);
        }
        Some(self.picture())
    }

    /// The current picture, at the current size.
    pub fn picture(&self) -> DynamicImage {
        match &self.picture {
            Picture::Cover(image) => image.clone(),
            Picture::Bars(bars) => bars.draw(self.size),
        }
    }

    pub fn skip(&mut self, pictures: usize) {
        self.position += pictures as f64 / self.fps();
    }

    /// Continues from a position in seconds. The tap is the audio player's to
    /// reset: it may have got there first, and even have reached the end again.
    pub fn seek_to(&mut self, seconds: f64) -> bool {
        if let Picture::Bars(bars) = &mut self.picture {
            bars.start_afresh();
        }
        (self.position, self.shown, self.ended) = (seconds.max(0.0), false, false);
        true
    }
}

/// Decodes and caps an embedded cover image to [`COVER_SIZE`].
pub(crate) fn normalize_cover(data: &[u8]) -> Option<DynamicImage> {
    let image = image::load_from_memory(data).ok()?;
    let image = if image.width().max(image.height()) > COVER_SIZE {
        image.thumbnail(COVER_SIZE, COVER_SIZE)
    } else {
        image
    };
    Some(DynamicImage::ImageRgb8(image.into_rgb8()))
}

/// The cover that comes with the music, if there is one that can be shown.
#[cfg(feature = "ffmpeg")]
pub(crate) fn cover(input: &Input) -> Option<DynamicImage> {
    (input.streams())
        .filter(|s| s.disposition().contains(Disposition::ATTACHED_PIC))
        .find_map(|s| attached_picture(&s))
}

#[cfg(feature = "ffmpeg")]
fn attached_picture(stream: &ffmpeg::format::stream::Stream) -> Option<DynamicImage> {
    // SAFETY: a stream with this disposition holds the picture in a packet, which
    // lives as long as the stream; `data` points to `size` bytes, if to any.
    let data = unsafe {
        let packet = &(*stream.as_ptr()).attached_pic;
        if packet.data.is_null() || packet.size <= 0 {
            return None;
        }
        std::slice::from_raw_parts(packet.data, packet.size as usize)
    };
    normalize_cover(data)
}

/// Bars for how loud the low to the high notes are.
#[derive(Default)]
struct Bars {
    /// How loud each frequency is: `WINDOW / 2` steps up to half the sample rate.
    spectrum: Vec<f32>,
    rate: f32,
    /// What a full bar means now, in dB.
    full_db: Option<f32>,
    /// How many bars there are, and their heights (0 to 1).
    count: usize,
    heights: Vec<f32>,
}

impl Bars {
    /// Forgets how loud it has been.
    fn start_afresh(&mut self) {
        self.heights.clear();
        self.full_db = None;
    }

    /// Has as many bars as fit the width.
    fn fit(&mut self, width: u32) {
        let (bar_width, gap) = Self::widths(width);
        let count = ((width + gap) / (bar_width + gap)) as usize;
        if count != self.count {
            self.count = count;
            self.heights.clear();
            self.rise_and_fall(0.0);
        }
    }

    /// Listens to a window of samples, `seconds` after the last one.
    fn follow(&mut self, samples: impl Iterator<Item = f32>, rate: f32, seconds: f32) {
        let (mut re, mut im) = (Vec::with_capacity(WINDOW), vec![0.0; WINDOW]);
        re.extend(samples.enumerate().map(|(i, s)| {
            // Fades in and out, so that the edges aren't heard as clicks.
            s * (0.5 - 0.5 * (2.0 * PI * i as f32 / WINDOW as f32).cos())
        }));
        re.resize(WINDOW, 0.0);
        fft(&mut re, &mut im);
        self.spectrum = (re.iter().zip(&im).take(WINDOW / 2))
            .map(|(re, im)| re.hypot(*im) * 4.0 / WINDOW as f32)
            .collect();
        self.rate = rate;
        self.rise_and_fall(seconds);
    }

    fn rise_and_fall(&mut self, seconds: f32) {
        let count = self.count;
        let levels: Vec<f32> = (0..count).map(|bar| self.level_db(bar, count)).collect();
        let loudest = levels.iter().copied().fold(QUIET_DB, f32::max);
        let full = (self.full_db).map_or(loudest, |full| loudest.max(full - ADAPT_DB * seconds));
        self.full_db = Some(full);
        self.heights.resize(count, 0.0);
        for (height, level) in self.heights.iter_mut().zip(levels) {
            let now = ((level - full) / RANGE_DB + 1.0).clamp(0.0, 1.0);
            *height = now.max(*height - FALL * seconds);
        }
    }

    /// How loud the notes of one of `count` bars are.
    fn level_db(&self, bar: usize, count: usize) -> f32 {
        let highest = HIGHEST_HZ.min(self.rate / 2.0).max(LOWEST_HZ * 2.0);
        let hz = |bar: f32| LOWEST_HZ * (highest / LOWEST_HZ).powf(bar / count as f32);
        let step = (self.rate / WINDOW as f32).max(f32::MIN_POSITIVE);
        let (from, to) = (hz(bar as f32) / step, hz(bar as f32 + 1.0) / step);
        let at = |i: usize| self.spectrum.get(i).copied().unwrap_or(0.0);
        let loudest = if to - from < 1.0 {
            // Finer than the spectrum: in between two of its steps.
            let middle = (from + to) / 2.0;
            let (i, part) = (middle as usize, middle.fract());
            at(i) * (1.0 - part) + at(i + 1) * part
        } else {
            (from.round() as usize..to.round() as usize)
                .map(at)
                .fold(0.0, f32::max)
        };
        // Music has less in the high notes, and they'd hardly show.
        let octaves = (hz(bar as f32 + 0.5) / 1000.0).log2();
        20.0 * loudest.max(1e-6).log10() + 3.0 * octaves
    }

    /// The width of a bar and of the gap after it.
    fn widths(width: u32) -> (u32, u32) {
        let both = (width / 48).max(2);
        let gap = (both / 4).max(1);
        (both - gap, gap)
    }

    fn draw(&self, (width, height): (u32, u32)) -> DynamicImage {
        let (bar_width, gap) = Self::widths(width);
        let count = self.heights.len().max(1);
        let mut image = RgbImage::new(width, height);
        // What is left over of the width goes to both sides.
        let used = (count as u32 * (bar_width + gap)).saturating_sub(gap);
        let left = width.saturating_sub(used) / 2;
        for (bar, bar_height) in self.heights.iter().enumerate() {
            let color = rainbow(bar as f32 / count as f32);
            let x = left + bar as u32 * (bar_width + gap);
            let filled = bar_height * height as f32;
            for row in 0..(filled.ceil() as u32).min(height) {
                // Brighter towards the top, and the topmost pixel by how much of
                // it is filled.
                let light = 0.45 + 0.55 * (row as f32 + 1.0) / height as f32;
                let light = light * (filled - row as f32).min(1.0);
                let color = Rgb(color.map(|c| (c * light * 255.0) as u8));
                for x in x..(x + bar_width).min(width) {
                    image.put_pixel(x, height - 1 - row, color);
                }
            }
        }
        DynamicImage::ImageRgb8(image)
    }
}

/// A bright color from red (0) by way of green to violet (1).
fn rainbow(at: f32) -> [f32; 3] {
    let hue = at * 5.0;
    [0.0, 4.0, 2.0].map(|shift: f32| {
        let distance = ((hue + shift).rem_euclid(6.0) - 3.0).abs();
        0.25 + 0.75 * (distance - 1.0).clamp(0.0, 1.0)
    })
}

/// A Fourier transform in place; the length has to be a power of two.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut length = 2;
    while length <= n {
        let half = length / 2;
        for k in 0..half {
            let (sin, cos) = (-2.0 * PI * k as f32 / length as f32).sin_cos();
            for a in (k..n).step_by(length) {
                let b = a + half;
                let (r, i) = (re[b] * cos - im[b] * sin, re[b] * sin + im[b] * cos);
                (re[b], im[b]) = (re[a] - r, im[a] - i);
                (re[a], im[a]) = (re[a] + r, im[a] + i);
            }
        }
        length *= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f32) -> impl Iterator<Item = f32> {
        (0..WINDOW).map(move |i| 0.5 * (2.0 * PI * hz * i as f32 / 44_100.0).sin())
    }

    #[test]
    fn test_a_tone_raises_its_bar() {
        for hz in [80.0, 440.0, 5_000.0] {
            let mut bars = Bars {
                count: 40,
                ..Default::default()
            };
            bars.follow(tone(hz), 44_100.0, 0.03);
            let highest = (0..40).max_by(|a, b| bars.heights[*a].total_cmp(&bars.heights[*b]));
            let expected = 40.0 * (hz / LOWEST_HZ).ln() / (HIGHEST_HZ / LOWEST_HZ).ln();
            let off = highest.unwrap() as f32 + 0.5 - expected;
            assert!(off.abs() < 1.5, "{hz} Hz: bar {highest:?}, not {expected}");
            assert!(bars.heights[highest.unwrap()] > 0.95);
        }
    }

    #[test]
    fn test_bars_fall_slowly_and_silence_is_empty() {
        let mut bars = Bars {
            count: 40,
            ..Default::default()
        };
        bars.follow(tone(440.0), 44_100.0, 0.03);
        let before = bars.heights.clone();
        bars.follow(std::iter::empty(), 44_100.0, 0.03);
        let after = bars.heights.iter().copied().fold(0.0, f32::max);
        assert!(after > 0.8 && after < before.iter().copied().fold(0.0, f32::max));
        for _ in 0..60 {
            bars.follow(std::iter::empty(), 44_100.0, 0.03);
        }
        assert!(bars.heights.iter().all(|h| *h == 0.0));
    }

    #[test]
    fn test_draws_at_any_size() {
        let mut bars = Bars::default();
        bars.follow(tone(440.0), 44_100.0, 0.03);
        for size in [(1, 1), (3, 2), (80, 24), (800, 360)] {
            bars.fit(size.0);
            let image = bars.draw(size);
            assert_eq!((image.width(), image.height()), size);
        }
    }

    #[test]
    fn test_music_tap_eof_and_seek_reset() {
        let tap = Arc::new(Mutex::new(AudioTap::default()));
        {
            let mut t = tap.lock().unwrap();
            t.add(Some(0.0), 44_100.0, tone(440.0));
            t.ended_at = Some(t.until());
        }
        let mut music = Music::new(None, Some(0.1), false, Arc::clone(&tap));
        assert!(music.next_picture().is_some());
        assert!(!music.is_at_end());
        while music.next_picture().is_some() {}
        assert!(music.is_at_end());

        // Looping, before the audio player has heard of it.
        assert!(music.seek_to(0.0));
        assert!(!music.is_at_end());
        assert!(music.next_picture().is_some());
        // And after it has played to the end again.
        let end = tap.lock().unwrap().until();
        assert!(music.seek_to(end - 0.06));
        while music.next_picture().is_some() {}
        assert!(music.is_at_end());
    }

    #[test]
    fn test_end_heard_of_after_the_last_picture() {
        let tap = Arc::new(Mutex::new(AudioTap::default()));
        tap.lock().unwrap().add(Some(0.0), 44_100.0, tone(440.0));
        let end = tap.lock().unwrap().until();
        let cover = Some(DynamicImage::new_rgb8(4, 4));
        let mut music = Music::new(cover, Some(end), false, Arc::clone(&tap));
        // The last picture is due at 0.1 s, just after the last sound.
        assert!(music.next_picture().is_some() && music.next_picture().is_some());
        assert!(music.position_secs() > end && !music.ends_before_next());

        tap.lock().unwrap().ended_at = Some(end);
        assert!(music.ends_before_next());
        assert!(music.next_picture().is_none() && music.is_at_end());
        assert!(!music.ends_before_next());
        // From the start again, there is more to come.
        assert!(music.seek_to(0.0) && music.next_picture().is_some());
        assert!(!music.ends_before_next());
    }
}
