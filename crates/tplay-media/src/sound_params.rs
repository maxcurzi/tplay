//! What decoders need to know about the sound tracks of MKV and MP4 files.

use symphonia_core::audio::Channels;
use symphonia_core::codecs::audio::well_known::*;
use symphonia_core::codecs::audio::{AudioCodecId, AudioCodecParameters};

fn params(codec: AudioCodecId, rate: u32, channels: u16) -> AudioCodecParameters {
    let mut params = AudioCodecParameters::new();
    params.for_codec(codec);
    if codec == CODEC_ID_OPUS {
        // It is always decoded to this rate, and has an order of channels of its own.
        params.with_sample_rate(48_000);
    } else {
        params.with_sample_rate(rate);
        params.with_channels(Channels::Discrete(channels));
    }
    params
}

/// A sound track of an MKV or WebM file. `None` if nothing is known about its codec.
pub(crate) fn of_mkv(
    codec_id: &str,
    private: &[u8],
    rate: f64,
    channels: u64,
    bits: u64,
) -> Option<AudioCodecParameters> {
    let integer = codec_id.starts_with("A_PCM/INT");
    let codec = match codec_id {
        "A_MPEG/L1" => CODEC_ID_MP1,
        "A_MPEG/L2" => CODEC_ID_MP2,
        "A_MPEG/L3" => CODEC_ID_MP3,
        "A_FLAC" => CODEC_ID_FLAC,
        "A_OPUS" => CODEC_ID_OPUS,
        "A_VORBIS" => CODEC_ID_VORBIS,
        "A_ALAC" => CODEC_ID_ALAC,
        "A_PCM/INT/BIG" | "A_PCM/INT/LIT" | "A_PCM/FLOAT/IEEE" => {
            pcm(bits, !integer, codec_id == "A_PCM/INT/BIG")?
        }
        _ if codec_id.starts_with("A_AAC") => CODEC_ID_AAC,
        _ => return None,
    };
    let mut params = params(codec, rate.round() as u32, u16::try_from(channels).ok()?);
    let extra_data = match codec {
        CODEC_ID_VORBIS => vorbis_headers(private)?,
        CODEC_ID_FLAC => flac_stream_info(private.strip_prefix(b"fLaC")?)?,
        _ => private.to_vec(),
    };
    if !extra_data.is_empty() {
        params.with_extra_data(extra_data.into());
    }
    Some(params)
}

/// The first and the last of the three headers, which come with their sizes in front.
fn vorbis_headers(private: &[u8]) -> Option<Vec<u8>> {
    let (2, mut rest) = private.split_first()? else {
        return None;
    };
    let mut size = || {
        let mut size = 0;
        loop {
            let (byte, others) = rest.split_first()?;
            rest = others;
            size += usize::from(*byte);
            if *byte < 255 {
                return Some(size);
            }
        }
    };
    let (identification, comments) = (size()?, size()?);
    let (identification, rest) = rest.split_at_checked(identification)?;
    Some([identification, rest.get(comments..)?].concat())
}

/// The stream information block among the metadata blocks of a FLAC file.
fn flac_stream_info(mut blocks: &[u8]) -> Option<Vec<u8>> {
    loop {
        let (&[kind, a, b, c], rest) = blocks.split_first_chunk()?;
        let size = u32::from_be_bytes([0, a, b, c]) as usize;
        let (block, rest) = rest.split_at_checked(size)?;
        if kind & 0x7F == 0 {
            return (size == 34).then(|| block.to_vec());
        }
        blocks = rest;
    }
}

fn pcm(bits: u64, float: bool, big_endian: bool) -> Option<AudioCodecId> {
    Some(match (bits, float, big_endian) {
        (8, false, _) => CODEC_ID_PCM_U8,
        (16, false, false) => CODEC_ID_PCM_S16LE,
        (16, false, true) => CODEC_ID_PCM_S16BE,
        (24, false, false) => CODEC_ID_PCM_S24LE,
        (24, false, true) => CODEC_ID_PCM_S24BE,
        (32, false, false) => CODEC_ID_PCM_S32LE,
        (32, false, true) => CODEC_ID_PCM_S32BE,
        (32, true, false) => CODEC_ID_PCM_F32LE,
        (32, true, true) => CODEC_ID_PCM_F32BE,
        (64, true, false) => CODEC_ID_PCM_F64LE,
        (64, true, true) => CODEC_ID_PCM_F64BE,
        _ => return None,
    })
}

/// A sound track of an MP4 or MOV file.
#[derive(Debug, Clone, Default)]
pub(crate) struct Mp4Sound {
    pub(crate) params: Option<AudioCodecParameters>,
    /// How sound is stored that isn't in packets of its own: so many samples of all
    /// channels in so many bytes.
    pub(crate) block: Option<(u32, u32)>,
}

const FRAMES_IN_IMA_BLOCK: u32 = 64;
const BYTES_IN_IMA_BLOCK: u32 = 34;

/// Reads the sample description `fourcc` with this body. `boxes` lists the boxes in
/// one.
pub(crate) fn of_mp4<'a, I>(
    fourcc: &[u8; 4],
    body: &'a [u8],
    boxes: impl Fn(&'a [u8]) -> I,
) -> Option<Mp4Sound>
where
    I: Iterator<Item = ([u8; 4], &'a [u8])>,
{
    let u16_at = |at: usize| Some(u16::from_be_bytes(*body.get(at..)?.first_chunk()?));
    let u32_at = |at: usize| Some(u32::from_be_bytes(*body.get(at..)?.first_chunk()?));
    let version = u16_at(8)?;
    let mut channels = u32::from(u16_at(16)?);
    let mut bits = u32::from(u16_at(18)?);
    let mut rate = u32_at(24)? >> 16;
    let mut lpcm_flags = None;
    let mut children = match version {
        1 => 44,
        2 => {
            rate = f64::from_be_bytes(*body.get(32..)?.first_chunk()?).round() as u32;
            channels = u32_at(40)?;
            bits = u32_at(48)?;
            lpcm_flags = u32_at(52);
            64
        }
        _ => 28,
    };
    // Some files say 1 but leave out what comes with it, or the other way round.
    if version == 1 && body.len() < children {
        children = 28;
    }

    // QuickTime has some of the boxes in a `wave` box.
    let mut config = Vec::new();
    for (kind, data) in boxes(body.get(children..)?) {
        config.push((kind, data));
        if &kind == b"wave" {
            config.extend(boxes(data));
        }
    }
    let find = |wanted: &[u8; 4]| {
        let of_kind = config.iter().filter(|(kind, _)| kind == wanted);
        of_kind.map(|(_, data)| *data).max_by_key(|data| data.len())
    };
    let little_endian = find(b"enda").is_some_and(|data| data.ends_with(&[1]));
    let mut extra_data = Vec::new();
    let codec = match fourcc {
        b"mp4a" => {
            let (object_type, config) = parse_esds(find(b"esds")?)?;
            extra_data = config.to_vec();
            match object_type {
                0x40 | 0x66..=0x68 => CODEC_ID_AAC,
                0x69 | 0x6B => {
                    extra_data.clear();
                    CODEC_ID_MP3
                }
                _ => return None,
            }
        }
        b".mp3" | b"ms\0\x55" => CODEC_ID_MP3,
        b".mp2" => CODEC_ID_MP2,
        b"alac" => {
            // (After its version and flags.)
            extra_data = find(b"alac")?.get(4..)?.to_vec();
            CODEC_ID_ALAC
        }
        b"fLaC" => {
            extra_data = flac_stream_info(find(b"dfLa")?.get(4..)?)?;
            CODEC_ID_FLAC
        }
        b"Opus" => {
            extra_data = opus_head(find(b"dOps")?)?;
            CODEC_ID_OPUS
        }
        b"ulaw" => CODEC_ID_PCM_MULAW,
        b"alaw" => CODEC_ID_PCM_ALAW,
        b"ima4" => CODEC_ID_ADPCM_IMA_QT,
        b"raw " => CODEC_ID_PCM_U8,
        b"sowt" if bits == 8 => CODEC_ID_PCM_S8,
        b"twos" if bits == 8 => CODEC_ID_PCM_S8,
        b"sowt" => pcm(bits.into(), false, false)?,
        b"twos" => pcm(bits.into(), false, true)?,
        b"in24" => pcm(24, false, !little_endian)?,
        b"in32" => pcm(32, false, !little_endian)?,
        b"fl32" => pcm(32, true, !little_endian)?,
        b"fl64" => pcm(64, true, !little_endian)?,
        b"lpcm" => {
            let flags = lpcm_flags?;
            pcm(bits.into(), flags & 1 != 0, flags & 2 != 0)?
        }
        b"ipcm" | b"fpcm" => {
            let (flags, bits) = (*find(b"pcmC")?.get(4)?, *find(b"pcmC")?.get(5)?);
            pcm(bits.into(), fourcc == b"fpcm", flags & 1 == 0)?
        }
        _ => return None,
    };
    let mut params = params(codec, rate, u16::try_from(channels).ok()?);
    if !extra_data.is_empty() {
        params.with_extra_data(extra_data.into());
    }
    let block = if codec == CODEC_ID_ADPCM_IMA_QT {
        params.with_frames_per_block(FRAMES_IN_IMA_BLOCK.into());
        Some((
            FRAMES_IN_IMA_BLOCK,
            BYTES_IN_IMA_BLOCK.checked_mul(channels)?,
        ))
    } else {
        let bytes = match codec {
            CODEC_ID_PCM_U8 | CODEC_ID_PCM_S8 | CODEC_ID_PCM_MULAW | CODEC_ID_PCM_ALAW => Some(1),
            CODEC_ID_PCM_S16LE | CODEC_ID_PCM_S16BE => Some(2),
            CODEC_ID_PCM_S24LE | CODEC_ID_PCM_S24BE => Some(3),
            CODEC_ID_PCM_S32LE | CODEC_ID_PCM_S32BE => Some(4),
            CODEC_ID_PCM_F32LE | CODEC_ID_PCM_F32BE => Some(4),
            CODEC_ID_PCM_F64LE | CODEC_ID_PCM_F64BE => Some(8),
            _ => None,
        };
        bytes.and_then(|bytes| Some((1, channels.checked_mul(bytes)?)))
    };
    if block.is_some() {
        params.with_max_frames_per_packet(FRAMES_IN_PACKET.into());
    }
    Some(Mp4Sound {
        params: Some(params),
        block: block.filter(|(_, bytes)| *bytes > 0),
    })
}

/// How many samples to read at a time of sound that isn't in packets.
pub(crate) const FRAMES_IN_PACKET: u32 = 1024;

/// The kind of codec in an `esds` box, and its configuration.
fn parse_esds(data: &[u8]) -> Option<(u8, &[u8])> {
    /// The tag and the contents of the descriptor that comes first, and what follows.
    fn descriptor(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let (&tag, mut rest) = data.split_first()?;
        let mut size = 0;
        for _ in 0..4 {
            let (&byte, others) = rest.split_first()?;
            rest = others;
            size = size << 7 | usize::from(byte & 0x7F);
            if byte & 0x80 == 0 {
                break;
            }
        }
        // (Sizes can be too large.)
        let (contents, rest) = rest.split_at(size.min(rest.len()));
        Some((tag, contents, rest))
    }

    // After the version and flags.
    let (3, stream, _) = descriptor(data.get(4..)?)? else {
        return None;
    };
    let flags = *stream.get(2)?;
    let mut at = 3;
    if flags & 0x80 != 0 {
        at += 2;
    }
    if flags & 0x40 != 0 {
        at += 1 + usize::from(*stream.get(at)?);
    }
    if flags & 0x20 != 0 {
        at += 2;
    }
    let (4, decoder, _) = descriptor(stream.get(at..)?)? else {
        return None;
    };
    let config = descriptor(decoder.get(13..)?).filter(|(tag, ..)| *tag == 5);
    Some((
        *decoder.first()?,
        config.map_or(&[], |(_, config, _)| config),
    ))
}

/// The `OpusHead` of an Ogg file, from the same in an MP4: its numbers are the other
/// way round.
fn opus_head(dops: &[u8]) -> Option<Vec<u8>> {
    let &[
        _,
        channels,
        skip_a,
        skip_b,
        a,
        b,
        c,
        d,
        gain_a,
        gain_b,
        ref mapping @ ..,
    ] = dops
    else {
        return None;
    };
    let mut head = b"OpusHead\x01".to_vec();
    head.extend([channels, skip_b, skip_a, d, c, b, a, gain_b, gain_a]);
    head.extend(mapping);
    Some(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vorbis_and_flac_headers() {
        let private = [&[2, 3, 255, 1][..], b"abc", &[b'c'; 256], b"setup"].concat();
        assert_eq!(vorbis_headers(&private).unwrap(), b"abcsetup");
        assert!(vorbis_headers(&[2, 255, 255]).is_none());

        let info = [7; 34];
        let blocks = [&[4, 0, 0, 2, 1, 1][..], &[0x80, 0, 0, 34], &info].concat();
        assert_eq!(flac_stream_info(&blocks).unwrap(), info);
        assert!(flac_stream_info(&blocks[..20]).is_none());
    }

    #[test]
    fn test_esds_with_and_without_long_sizes() {
        let config = [0x12, 0x10];
        let decoder = [
            &[4, 19, 0x40][..],
            &[0; 12],
            &[5, 0x80, 0x80, 0x02],
            &config,
        ]
        .concat();
        let esds = [&[0; 4][..], &[3, 24, 0, 1, 0], &decoder].concat();
        assert_eq!(parse_esds(&esds), Some((0x40, &config[..])));
        assert_eq!(parse_esds(&esds[..6]), None);
    }
}
