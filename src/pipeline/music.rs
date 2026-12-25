//! Something to look at while music plays: its cover, if the file has one, or
//! else bars that follow the sound, from the low notes on the left to the high
//! ones on the right.
//!
//! mpv plays the sound. This reads the file a second time, only to know what
//! there is to hear at each moment.
use crate::common::errors::*;
use ffmpeg::format::{context::Input, sample::Sample, stream::Disposition};
use ffmpeg::media::Type;
use ffmpeg_next as ffmpeg;
use image::{DynamicImage, Rgb, RgbImage};
use std::f32::consts::PI;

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

pub struct Music {
    input: Input,
    is_streaming: bool,
    stream_index: usize,
    decoder: ffmpeg::decoder::Audio,
    /// Seconds per unit of the stream's timestamps.
    time_base: f64,
    /// The file's start time (seconds), or else that of the first sound;
    /// positions count from it, as mpv's do.
    start: Option<f64>,
    duration: Option<f64>,
    heard: Heard,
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

/// The decoded sound around the current position, in mono.
#[derive(Default)]
struct Heard {
    samples: Vec<f32>,
    /// Time of the first one (seconds).
    from: f64,
    /// Samples per second.
    rate: f64,
    /// There is no more to decode.
    all: bool,
}

impl Heard {
    fn until(&self) -> f64 {
        self.from + self.samples.len() as f64 / self.rate.max(1.0)
    }

    fn add(&mut self, at: Option<f64>, rate: f64, samples: impl Iterator<Item = f32>) {
        let at = at.unwrap_or_else(|| self.until());
        if self.samples.is_empty() || self.rate != rate || (at - self.until()).abs() > 0.1 {
            self.samples.clear();
            (self.from, self.rate) = (at, rate);
        }
        self.samples.extend(samples);
    }

    /// The samples around a moment; silence where there are none.
    fn around(&self, at: f64) -> impl Iterator<Item = f32> + '_ {
        let first = ((at - self.from) * self.rate) as i64 - WINDOW as i64 / 2;
        (first..first + WINDOW as i64).map(|i| {
            usize::try_from(i)
                .ok()
                .and_then(|i| self.samples.get(i))
                .copied()
                .unwrap_or(0.0)
        })
    }

    /// Forgets what is over.
    fn forget_before(&mut self, at: f64) {
        let over = ((at - self.from) * self.rate) as i64 - WINDOW as i64;
        if over > 16 * WINDOW as i64 {
            let over = (over as usize).min(self.samples.len());
            self.samples.drain(..over);
            self.from += over as f64 / self.rate;
        }
    }
}

impl Music {
    /// Takes over an opened file or stream that has sound, but no video.
    pub fn new(input: Input, is_streaming: bool) -> Result<Self, MyError> {
        let failed = |e| MyError::Application(format!("{ERROR_OPENING_VIDEO}: {e:?}"));
        let stream = (input.streams().best(Type::Audio))
            .ok_or_else(|| MyError::Application(format!("{ERROR_OPENING_VIDEO}: no sound")))?;
        let decoder = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
            .and_then(|context| context.decoder().audio())
            .map_err(failed)?;
        let (stream_index, time_base) = (stream.index(), f64::from(stream.time_base()));
        // SAFETY: reads a plain field of the open format context.
        let start = match unsafe { (*input.as_ptr()).start_time } {
            i64::MIN => None,
            t => Some(t as f64 / 1_000_000.0),
        };
        let duration = (input.duration() > 0).then(|| input.duration() as f64 / 1_000_000.0);
        let picture = cover(&input).map_or(Picture::Bars(Bars::default()), Picture::Cover);
        let mut music = Self {
            input,
            is_streaming,
            stream_index,
            decoder,
            time_base,
            start,
            duration,
            heard: Heard::default(),
            picture,
            size: crate::DEFAULT_TERMINAL_SIZE,
            position: 0.0,
            shown: false,
            ended: false,
        };
        music.set_output_size(music.size.0, music.size.1);
        Ok(music)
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
        self.listen_until(at);
        // The player's clock can stop a moment before the end.
        let over = !self.shown && self.heard.samples.is_empty()
            || self.shown && at > self.heard.until() - 0.05;
        if self.heard.all && over {
            self.ended = true;
            return None;
        }
        (self.position, self.shown) = (at, true);
        if let Picture::Bars(bars) = &mut self.picture {
            bars.follow(self.heard.around(at), self.heard.rate as f32, step as f32);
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

    /// Continues from a position in seconds. Returns whether that worked.
    pub fn seek_to(&mut self, seconds: f64) -> bool {
        let seconds = seconds.max(0.0);
        let target = ((seconds + self.start.unwrap_or(0.0)) * 1_000_000.0) as i64;
        if self.input.seek(target, ..target + 1).is_err() {
            return false;
        }
        self.decoder.flush();
        self.heard = Heard::default();
        if let Picture::Bars(bars) = &mut self.picture {
            bars.start_afresh();
        }
        (self.position, self.shown, self.ended) = (seconds, false, false);
        true
    }

    /// Decodes until there is enough to hear around a moment (seconds).
    fn listen_until(&mut self, moment: f64) {
        let until = moment + 0.2;
        while !self.heard.all && (self.heard.samples.is_empty() || self.heard.until() < until) {
            let packet = loop {
                match self.input.packets().next() {
                    Some((stream, packet)) if stream.index() == self.stream_index => {
                        break Some(packet);
                    }
                    Some(_) => {}
                    None => break None,
                }
            };
            // (What can't be decoded is left out.)
            let _ = match &packet {
                Some(packet) => self.decoder.send_packet(packet),
                None => self.decoder.send_eof(),
            };
            let mut frame = ffmpeg::frame::Audio::empty();
            while self.decoder.receive_frame(&mut frame).is_ok() {
                let at = (frame.pts()).map(|pts| pts as f64 * self.time_base);
                let start = *self.start.get_or_insert(at.unwrap_or(0.0));
                let at = at.map(|at| at - start);
                let sound = mono(&frame);
                (self.heard).add(at, frame.rate() as f64, sound.into_iter());
                self.heard.forget_before(moment);
            }
            self.heard.all = packet.is_none();
        }
    }
}

/// The cover that comes with the music, if there is one that can be shown.
fn cover(input: &Input) -> Option<DynamicImage> {
    (input.streams())
        .filter(|s| s.disposition().contains(Disposition::ATTACHED_PIC))
        .find_map(|s| attached_picture(&s))
}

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
    let image = image::load_from_memory(data).ok()?;
    let image = if image.width().max(image.height()) > COVER_SIZE {
        image.thumbnail(COVER_SIZE, COVER_SIZE)
    } else {
        image
    };
    Some(DynamicImage::ImageRgb8(image.into_rgb8()))
}

/// A frame's samples, all channels mixed, from -1 to 1.
fn mono(frame: &ffmpeg::frame::Audio) -> Vec<f32> {
    /// Mixes the channels: each a plane of its own, or side by side in one.
    fn mix<T: ffmpeg::frame::audio::Sample + Copy>(
        frame: &ffmpeg::frame::Audio,
        value: impl Fn(T) -> f32,
    ) -> Vec<f32> {
        if frame.planes() == 0 || frame.samples() == 0 {
            return Vec::new();
        }
        let channels = (frame.channels() as usize).max(1);
        if frame.is_planar() {
            let mut mixed = vec![0.0; frame.samples()];
            for channel in 0..frame.planes() {
                for (sum, sample) in mixed.iter_mut().zip(frame.plane::<T>(channel)) {
                    *sum += value(*sample) / channels as f32;
                }
            }
            mixed
        } else {
            (frame.plane::<T>(0).chunks_exact(channels))
                .map(|c| c.iter().map(|s| value(*s)).sum::<f32>() / channels as f32)
                .collect()
        }
    }
    match frame.format() {
        Sample::U8(_) => mix(frame, |s: u8| (s as f32 - 128.0) / 128.0),
        Sample::I16(_) => mix(frame, |s: i16| s as f32 / 32_768.0),
        Sample::I32(_) => mix(frame, |s: i32| s as f32 / 2_147_483_648.0),
        Sample::F32(_) => mix(frame, |s: f32| s),
        Sample::F64(_) => mix(frame, |s: f64| s as f32),
        _ => vec![0.0; frame.samples()],
    }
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
}
