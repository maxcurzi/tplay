//! Sound output through ALSA, for Linux. The sound servers (PipeWire, PulseAudio) are
//! ALSA's default device where they run.
//!
//! This asks the device for its delay itself. `cpal` takes it from the device's status,
//! which has none for sound servers, so with Bluetooth headphones the picture would be
//! ahead of the sound.
use crate::audio::output::{MAX_DELAY, OutputState, sound_channels, spread};
use alsa::pcm::{Access, Format, HwParams, IO, PCM};
use alsa::{Direction, ValueOr};
use crossbeam_channel::bounded;
use std::cell::Cell;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
/// How much sound the device is asked to hold, in microseconds.
const BUFFER_TIME: u32 = 100_000;
const PERIOD_TIME: u32 = 25_000;
/// How long opening may take (a sound server may not answer).
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// How often waiting for the device looks whether playback was stopped.
const WAIT_MS: u32 = 50;
/// How often it looks for sound to play, when there is none.
const IDLE_SLEEP: Duration = Duration::from_millis(5);
/// How often a device that fails is opened again before giving up, and how long after.
const REOPEN_TRIES: u32 = 5;
const REOPEN_AFTER: Duration = Duration::from_millis(200);
/// How many errors in a row are an ordinary interruption, such as running out of sound.
const MAX_ERRORS_IN_A_ROW: u32 = 10;

/// The open device. Dropping it stops the sound.
pub(crate) struct Device {
    state: Arc<OutputState>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Device {
    fn drop(&mut self) {
        self.state.set_stopped();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Opens the default output, which plays what `state` holds. Returns its sample rate and
/// the number of channels to give it as well.
pub(crate) fn open(state: &Arc<OutputState>) -> Option<(Device, u32, usize)> {
    // No buffer: if nobody waits for it any more, the thread ends.
    let (tx_opened, rx_opened) = bounded(0);
    let thread_state = Arc::clone(state);
    let thread = thread::Builder::new()
        .name("tplay-audio-out".into())
        .spawn(move || {
            silence_messages();
            let Ok(output) = Output::open() else {
                return;
            };
            if tx_opened
                .send((output.rate, sound_channels(output.channels)))
                .is_ok()
            {
                play(output, &thread_state);
            }
        })
        .ok()?;
    let (rate, channels) = rx_opened.recv_timeout(OPEN_TIMEOUT).ok()?;
    let device = Device {
        state: Arc::clone(state),
        thread: Some(thread),
    };
    Some((device, rate, channels))
}

/// Plays until playback is stopped, or the device is lost for good.
fn play(mut output: Output, state: &OutputState) {
    let (rate, channels) = (output.rate, output.channels);
    let mut tries = 0;
    loop {
        if output.play(state, &mut tries).is_ok() {
            return;
        }
        // A sound server that starts again, or headphones that were unplugged.
        drop(output);
        output = loop {
            if tries == REOPEN_TRIES {
                state.set_device_failed();
                return;
            }
            tries += 1;
            thread::sleep(REOPEN_AFTER);
            if state.is_stopped() {
                return;
            }
            match Output::open() {
                Ok(new) if (new.rate, new.channels) == (rate, channels) => break new,
                _ => {}
            }
        };
    }
}

struct Output {
    pcm: PCM,
    format: Format,
    rate: u32,
    channels: usize,
    period: usize,
    errors_in_a_row: Cell<u32>,
}

impl Output {
    fn open() -> alsa::Result<Self> {
        // Not blocking, to be able to stop at any time.
        let pcm = PCM::new("default", Direction::Playback, true)?;
        let (format, rate, channels, period) = {
            let hw = HwParams::any(&pcm)?;
            hw.set_access(Access::RWInterleaved)?;
            let format = [Format::float(), Format::s16()]
                .into_iter()
                .find(|format| hw.set_format(*format).is_ok())
                .ok_or_else(|| alsa::Error::unsupported("snd_pcm_hw_params_set_format"))?;
            let channels = hw.set_channels_near(CHANNELS)?;
            let rate = hw.set_rate_near(SAMPLE_RATE, ValueOr::Nearest)?;
            hw.set_period_time_near(PERIOD_TIME, ValueOr::Nearest)?;
            hw.set_buffer_time_near(BUFFER_TIME, ValueOr::Nearest)?;
            pcm.hw_params(&hw)?;
            let (buffer, period) = (hw.get_buffer_size()?, hw.get_period_size()?);

            let sw = pcm.sw_params_current()?;
            sw.set_start_threshold((buffer - period).max(1))?;
            sw.set_avail_min(period)?;
            pcm.sw_params(&sw)?;
            (format, rate, channels as usize, period.max(1) as usize)
        };
        Ok(Self {
            pcm,
            format,
            rate,
            channels,
            period,
            errors_in_a_row: Cell::new(0),
        })
    }

    /// Plays until playback is stopped, or the device fails. Sets `failures` to 0 when it
    /// has played something.
    fn play(&self, state: &OutputState, failures: &mut u32) -> alsa::Result<()> {
        let mut writer = Writer::new(&self.pcm, self.format)?;
        let channels = sound_channels(self.channels);
        let mut sound = vec![0.0; self.period * channels];
        let mut samples = Vec::with_capacity(self.period * self.channels);
        let mut outdated = state.outdated();
        while !state.is_stopped() && !state.is_silent_instead() {
            if std::mem::replace(&mut outdated, state.outdated()) != outdated {
                self.pcm.drop()?;
                self.pcm.prepare()?;
                state.device_emptied();
            }
            if !state.has_sound() {
                thread::sleep(IDLE_SLEEP);
                continue;
            }
            if !self.has_room()? {
                continue;
            }
            let delay = self.pcm.delay().unwrap_or(0).max(0) as f64 / f64::from(self.rate);
            let delay = Duration::from_secs_f64(delay).min(MAX_DELAY);
            let emptied_at = Some(outdated);
            if !state.fill_delayed(&mut sound, channels, self.rate, delay, emptied_at) {
                continue;
            }
            samples.clear();
            samples.extend(spread(&sound, self.channels));
            let mut rest = &samples[..];
            while !rest.is_empty() && !state.is_stopped() && !state.is_silent_instead() {
                match writer.write(rest) {
                    Ok(frames) => {
                        rest = &rest[frames * self.channels..];
                        *failures = 0;
                        self.errors_in_a_row.set(0);
                    }
                    Err(error) if error.errno() == libc::EAGAIN => {
                        self.has_room()?;
                    }
                    // It had run out of sound, for example.
                    Err(error) => self.recover(error)?,
                }
            }
        }
        Ok(())
    }

    /// Whether the device takes more. Waits a little for that.
    fn has_room(&self) -> alsa::Result<bool> {
        let has_room = || -> alsa::Result<bool> {
            let frames = self.pcm.avail_update()?;
            Ok(frames >= self.period as alsa::pcm::Frames)
        };
        let waited = has_room().and_then(|room| {
            if room {
                return Ok(true);
            }
            let ready = self.pcm.wait(Some(WAIT_MS))?;
            let room = has_room()?;
            if ready && !room {
                // It says that there is room, but there isn't enough.
                thread::sleep(IDLE_SLEEP);
            }
            Ok(room)
        });
        waited.or_else(|error| self.recover(error).map(|()| false))
    }

    /// Goes on after an error, if that makes sense.
    fn recover(&self, error: alsa::Error) -> alsa::Result<()> {
        self.errors_in_a_row.set(self.errors_in_a_row.get() + 1);
        if self.errors_in_a_row.get() > MAX_ERRORS_IN_A_ROW {
            return Err(error);
        }
        self.pcm.try_recover(error, true)
    }
}

/// Hands samples to the device in the format that it takes.
enum Writer<'a> {
    Float(IO<'a, f32>),
    Int(IO<'a, i16>, Vec<i16>),
}

impl<'a> Writer<'a> {
    fn new(pcm: &'a PCM, format: Format) -> alsa::Result<Self> {
        Ok(if format == Format::float() {
            Writer::Float(pcm.io_f32()?)
        } else {
            Writer::Int(pcm.io_i16()?, Vec::new())
        })
    }

    /// Returns how many frames the device has taken.
    fn write(&mut self, samples: &[f32]) -> alsa::Result<usize> {
        match self {
            Writer::Float(io) => io.writei(samples),
            Writer::Int(io, converted) => {
                let as_int = |s: &f32| (s * f32::from(i16::MAX)).round() as i16;
                converted.clear();
                converted.extend(samples.iter().map(as_int));
                io.writei(converted)
            }
        }
    }
}

/// Keeps ALSA from printing messages on this thread: they would end up in the picture.
fn silence_messages() {
    use std::ffi::{c_char, c_int, c_void};
    // (The last argument is a `va_list`. Nothing looks at it.)
    type Handler = unsafe extern "C" fn(
        *const c_char,
        c_int,
        *const c_char,
        c_int,
        *const c_char,
        *mut c_void,
    );
    unsafe extern "C" fn ignore(
        _file: *const c_char,
        _line: c_int,
        _function: *const c_char,
        _error: c_int,
        _format: *const c_char,
        _arguments: *mut c_void,
    ) {
    }
    #[link(name = "asound")]
    unsafe extern "C" {
        fn snd_lib_error_set_local(handler: Option<Handler>) -> Option<Handler>;
    }
    // SAFETY: the handler does nothing, and is there for as long as the program.
    unsafe { snd_lib_error_set_local(Some(ignore)) };
}
