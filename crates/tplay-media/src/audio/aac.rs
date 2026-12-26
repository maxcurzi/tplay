//! The AAC decoder `rusty_aac` as one that Symphonia can use. (Its own decodes only
//! the plainest kind of AAC, in mono and stereo.)

use rusty_aac::{AacDecoder, AudioSpecificConfig, DecodedAudio, Error as AacError};
use symphonia_core::audio::{
    AsGenericAudioBufferRef, AudioBuffer, AudioSpec, Channels, GenericAudioBufferRef, Position,
};
use symphonia_core::codecs::CodecInfo;
use symphonia_core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia_core::codecs::audio::{
    AudioCodecParameters, AudioDecoder, AudioDecoderOptions, FinalizeResult,
};
use symphonia_core::codecs::registry::{RegisterableAudioDecoder, SupportedAudioCodec};
use symphonia_core::errors::{Error, Result, decode_error, unsupported_error};
use symphonia_core::packet::PacketRef;
use symphonia_core::support_audio_codec;

/// The number of the kind of AAC that files without a configuration have.
const LOW_COMPLEXITY: u8 = 2;

pub(crate) struct Aac {
    params: AudioCodecParameters,
    decoder: AacDecoder,
    decoded: AudioBuffer<f32>,
    /// The sample rate and the number of channels of `decoded`.
    format: (u32, u16),
}

impl Aac {
    fn try_new(params: &AudioCodecParameters) -> Result<Self> {
        Ok(Self {
            decoder: decoder(params)?,
            params: params.clone(),
            decoded: AudioBuffer::new(AudioSpec::new(48_000, channels(2)), 0),
            format: (48_000, 2),
        })
    }

    fn keep(&mut self, audio: &DecodedAudio) {
        let format = (audio.sample_rate, audio.channels);
        let frames = audio.frames();
        if self.format != format || self.decoded.capacity() < frames {
            let spec = AudioSpec::new(audio.sample_rate, channels(audio.channels));
            self.decoded = AudioBuffer::new(spec, frames);
            self.format = format;
        }
        self.decoded.clear();
        for frame in audio.samples.chunks_exact(audio.channels.into()) {
            self.decoded.render(Some(1), frame);
        }
    }
}

fn decoder(params: &AudioCodecParameters) -> Result<AacDecoder> {
    let decoder = match (params.extra_data.as_deref(), params.sample_rate) {
        (Some(config), _) if !config.is_empty() => AacDecoder::with_config_bytes(config),
        (_, Some(sample_rate)) => Ok(AacDecoder::with_config(AudioSpecificConfig {
            object_type: LOW_COMPLEXITY,
            sample_rate,
            channels: params.channels.as_ref().map_or(2, Channels::count) as u16,
        })),
        _ => return unsupported_error("aac: neither a configuration nor a sample rate"),
    };
    decoder.map_err(|_| Error::Unsupported("aac: a kind of AAC that can't be decoded"))
}

/// The decoder has the channels in the usual order.
fn channels(count: u16) -> Channels {
    match count {
        // (Other formats with four have them in the corners.)
        4 => Channels::Positioned(
            Position::FRONT_LEFT
                | Position::FRONT_RIGHT
                | Position::FRONT_CENTER
                | Position::REAR_CENTER,
        ),
        _ => Channels::Discrete(count),
    }
}

impl AudioDecoder for Aac {
    fn reset(&mut self) {
        if let Ok(decoder) = decoder(&self.params) {
            self.decoder = decoder;
        }
    }

    fn codec_info(&self) -> &CodecInfo {
        &Self::supported_codecs()[0].info
    }

    fn codec_params(&self) -> &AudioCodecParameters {
        &self.params
    }

    fn decode_ref(&mut self, packet: &PacketRef<'_>) -> Result<GenericAudioBufferRef<'_>> {
        self.decoded.clear();
        match self.decoder.decode(packet.data, None) {
            Ok(audio) if audio.channels > 0 => self.keep(&audio),
            Ok(_) | Err(AacError::Again) => {}
            Err(_) => return decode_error("aac: a damaged packet"),
        }
        Ok(self.decoded.as_generic_audio_buffer_ref())
    }

    fn finalize(&mut self) -> FinalizeResult {
        FinalizeResult::default()
    }

    fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
        self.decoded.as_generic_audio_buffer_ref()
    }
}

impl RegisterableAudioDecoder for Aac {
    fn try_registry_new(
        params: &AudioCodecParameters,
        _options: &AudioDecoderOptions,
    ) -> Result<Box<dyn AudioDecoder>> {
        Ok(Box::new(Self::try_new(params)?))
    }

    fn supported_codecs() -> &'static [SupportedAudioCodec] {
        &[support_audio_codec!(
            CODEC_ID_AAC,
            "aac",
            "Advanced Audio Coding"
        )]
    }
}
