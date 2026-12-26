//! Sound output through `cpal`, for every system but Linux.
use crate::audio::output::{MAX_DELAY, OutputState};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};
use std::sync::Arc;

/// The open device. Dropping it stops the sound.
pub(crate) type Device = cpal::Stream;

/// Opens the default output, which plays what `state` holds. Returns its sample rate and
/// number of channels as well.
pub(crate) fn open(state: &Arc<OutputState>) -> Option<(Device, u32, usize)> {
    #[cfg(windows)]
    keep_com_loaded();

    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let default_config = device.default_output_config().ok()?;
    let sample_rate = default_config.sample_rate().0;
    let sample_format = default_config.sample_format();

    // Prefer stereo when the default device reports >2 channels (e.g., 5.1/7.1)
    // and natively supports stereo at the same rate.
    let channels = if default_config.channels() > 2 {
        let supports_stereo = device
            .supported_output_configs()
            .ok()
            .is_some_and(|mut configs| {
                configs.any(|c| {
                    c.channels() == 2
                        && c.sample_format() == sample_format
                        && c.min_sample_rate().0 <= sample_rate
                        && c.max_sample_rate().0 >= sample_rate
                })
            });
        if supports_stereo {
            2
        } else {
            default_config.channels()
        }
    } else {
        default_config.channels()
    };

    let config = StreamConfig {
        channels,
        sample_rate: cpal::SampleRate(sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };

    let stream = match sample_format {
        SampleFormat::F32 => build_stream::<f32>(&device, &config, Arc::clone(state))?,
        SampleFormat::I16 => build_stream::<i16>(&device, &config, Arc::clone(state))?,
        SampleFormat::U16 => build_stream::<u16>(&device, &config, Arc::clone(state))?,
        SampleFormat::I32 => build_stream::<i32>(&device, &config, Arc::clone(state))?,
        SampleFormat::F64 => build_stream::<f64>(&device, &config, Arc::clone(state))?,
        SampleFormat::U8 => build_stream::<u8>(&device, &config, Arc::clone(state))?,
        SampleFormat::I8 => build_stream::<i8>(&device, &config, Arc::clone(state))?,
        SampleFormat::I64 => build_stream::<i64>(&device, &config, Arc::clone(state))?,
        SampleFormat::U32 => build_stream::<u32>(&device, &config, Arc::clone(state))?,
        SampleFormat::U64 => build_stream::<u64>(&device, &config, Arc::clone(state))?,
        _ => return None,
    };

    stream.play().ok()?;
    Some((stream, sample_rate, channels as usize))
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    state: Arc<OutputState>,
) -> Option<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let sample_rate = config.sample_rate.0;
    let mut scratch = Vec::<f32>::new();
    let error_state = Arc::clone(&state);

    device
        .build_output_stream(
            config,
            move |data: &mut [T], info| {
                if state.is_silent_instead() {
                    data.fill(T::from_sample(0.0));
                    return;
                }
                if scratch.len() != data.len() {
                    scratch.resize(data.len(), 0.0);
                }
                let time = info.timestamp();
                let delay = time
                    .playback
                    .duration_since(&time.callback)
                    .unwrap_or_default();
                let delay = delay.min(MAX_DELAY);
                state.fill_delayed(&mut scratch, channels, sample_rate, delay, None);
                for (dst, &src) in data.iter_mut().zip(&scratch) {
                    *dst = T::from_sample(src);
                }
            },
            // Never print audio errors to stderr while the terminal is in raw mode;
            // signal the watchdog so playback seamlessly falls back to the null sink.
            move |_| {
                error_state.set_device_failed();
            },
            None,
        )
        .ok()
}

/// Keeps COM loaded for as long as the program runs. cpal holds on to a COM object from
/// the first thread that uses it, and COM goes away together with the last thread that
/// uses it: the next sound to be opened, on another thread, would crash.
#[cfg(windows)]
fn keep_com_loaded() {
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoIncrementMTAUsage(cookie: *mut *mut std::ffi::c_void) -> i32;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let mut cookie = std::ptr::null_mut();
        // SAFETY: `cookie` is a valid place for the handle, which is never given back.
        // If this fails, everything is as it was.
        let _ = unsafe { CoIncrementMTAUsage(&mut cookie) };
    });
}
