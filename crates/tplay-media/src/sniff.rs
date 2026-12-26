//! Tells from the first bytes of a file what kind it is.

use crate::Unsupported;

/// What kind of file it is.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ContainerKind {
    /// Matroska or WebM.
    Mkv,
    /// MP4, MOV and the like.
    Mp4,
    /// Music, or another file that has only sound.
    Sound,
    /// One that this crate can't play.
    Unsupported(Unsupported),
    Unknown,
}

/// How many of the first bytes [`sniff_container`] should see.
pub const SNIFFED_BYTES: usize = 8 * 1024;

/// Tells the kind of file from its first bytes.
pub fn sniff_container(head: &[u8]) -> ContainerKind {
    const MP4_BOXES: [&[u8]; 8] = [
        b"ftyp", b"moov", b"mdat", b"wide", b"free", b"skip", b"styp", b"pnot",
    ];
    let unsupported = |kind| ContainerKind::Unsupported(Unsupported::Format(Some(kind)));
    let kind_at_8 = head.get(8..12).unwrap_or_default();
    match head {
        [0x1A, 0x45, 0xDF, 0xA3, ..] => ContainerKind::Mkv,
        // An AVIF is a picture.
        _ if head.get(4..8) == Some(b"ftyp") && [&b"avif"[..], b"avis"].contains(&kind_at_8) => {
            unsupported("AVIF")
        }
        _ if (head.get(4..8)).is_some_and(|kind| MP4_BOXES.contains(&kind)) => ContainerKind::Mp4,
        [b'O', b'g', b'g', b'S', ..] => sniff_ogg(head),
        [b'R', b'I', b'F', b'F', ..] if kind_at_8 == b"WAVE" => sniff_wav(head),
        [b'F', b'O', b'R', b'M', ..] if [&b"AIFF"[..], b"AIFC"].contains(&kind_at_8) => {
            ContainerKind::Sound
        }
        [b'f', b'L', b'a', b'C', ..] | [b'c', b'a', b'f', b'f', ..] | [b'I', b'D', b'3', ..] => {
            ContainerKind::Sound
        }
        _ => {
            let known = UNSUPPORTED.iter().find(|(at, magic, _)| {
                (head.get(*at..)).is_some_and(|there| there.starts_with(magic))
            });
            if let Some((.., name)) = known {
                unsupported(name)
            } else if is_transport_stream(head) {
                unsupported("MPEG-TS")
            } else if has_mpeg_sound(head) {
                ContainerKind::Sound
            } else {
                ContainerKind::Unknown
            }
        }
    }
}

/// Files that other players know, by the bytes at a place near the start.
const UNSUPPORTED: &[(usize, &[u8], &str)] = &[
    (8, b"AVI ", "AVI"),
    (8, b"AVIX", "AVI"),
    (0, b"FLV", "FLV"),
    (
        0,
        &[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11],
        "Windows Media",
    ),
    (0, &[0, 0, 1, 0xBA], "MPEG"),
    (0, &[0, 0, 1, 0xB3], "MPEG"),
    (0, b".RMF", "RealMedia"),
    (0, b".ra\xFD", "RealAudio"),
    (0, &[6, 0x0E, 0x2B, 0x34, 2, 5, 1, 1, 0x0D, 1, 2], "MXF"),
    (0, &[0xB7, 0xD8, 0x00, 0x20, 0x37, 0x49, 0xDA, 0x11], "WTV"),
    (0, b"nut/multimedia container", "NUT"),
    (0, b"DKIF", "IVF"),
    (0, b"YUV4MPEG2", "YUV4MPEG"),
    (0, b"#EXTM3U", "HLS"),
    (0, b".snd", "AU"),
    (0, b"riff\x2E\x91\xCF\x11", "Wave64"),
    (0, b"RF64", "RF64"),
    (0, b"wvPk", "WavPack"),
    (0, b"TTA1", "True Audio"),
    (0, b"MAC ", "Monkey's Audio"),
    (0, b"MPCK", "Musepack"),
    (0, b"MP+", "Musepack"),
    (0, b"DSD ", "DSD"),
    (0, b"FRM8", "DSD"),
    (0, b"#!AMR", "AMR"),
    (0, &[0x0B, 0x77], "AC-3"),
    (0, &[0x7F, 0xFE, 0x80, 0x01], "DTS"),
    (4, &[0xF8, 0x72, 0x6F, 0xBA], "TrueHD"),
    // Raw H.264 and H.265 start with a parameter set.
    (0, &[0, 0, 0, 1], "raw video"),
    (0, &[0, 0, 1, 0x67], "raw video"),
    (0, &[0, 0, 0, 12, b'j', b'P', b' ', b' '], "JPEG 2000"),
    (0, &[0, 0, 0, 12, b'J', b'X', b'L', b' '], "JPEG XL"),
    (0, &[0xFF, 0x4F, 0xFF, 0x51], "JPEG 2000"),
    (0, &[0xFF, 0x0A], "JPEG XL"),
    (0, &[0x76, 0x2F, 0x31, 0x01], "OpenEXR"),
    (0, b"#?RADIANCE", "Radiance HDR"),
    (0, b"SDPX", "DPX"),
    (0, b"XPDS", "DPX"),
    (0, b"8BPS", "Photoshop"),
    (0, b"qoif", "QOI"),
    (0, &[0x59, 0xA6, 0x6A, 0x95], "Sun raster"),
];

/// Whether there is an MPEG transport stream: its packets, of 188 bytes, all start with
/// the same byte. On a Blu-ray disc they also have a time in front.
fn is_transport_stream(head: &[u8]) -> bool {
    const PACKETS: usize = 5;
    [(188, 0), (192, 4)].iter().any(|(size, at)| {
        let mut starts = head.iter().skip(*at).step_by(*size).take(PACKETS);
        starts.len() == PACKETS && starts.all(|byte| *byte == 0x47)
    })
}

/// Whether there are frames of MP3, MP2, or AAC, not necessarily from the start:
/// recorded web radio starts anywhere.
fn has_mpeg_sound(head: &[u8]) -> bool {
    const FRAMES: usize = 3;
    (0..head.len()).any(|start| {
        let mut at = start;
        let mut kind = None;
        (0..FRAMES).all(|_| {
            let Some(header) = head.get(at..).and_then(|rest| rest.first_chunk()) else {
                // (One frame alone could be a coincidence, unless it is where it should be.)
                return kind.is_some() && start == 0;
            };
            let Some((this, size)) = mpeg_frame(header) else {
                return false;
            };
            at += size;
            *kind.get_or_insert(this) == this
        })
    })
}

/// What doesn't change from one MPEG sound frame to the next, and the size of the one
/// with this header.
fn mpeg_frame(header: &[u8; 6]) -> Option<([u8; 2], usize)> {
    const KBITS_1: [[u16; 14]; 3] = [
        [
            32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
        ],
        [
            32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
        ],
        [
            32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ],
    ];
    const KBITS_2: [[u16; 14]; 2] = [
        [
            32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
        ],
        [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    ];
    let [0xFF, version_and_layer, rates, ..] = *header else {
        return None;
    };
    if version_and_layer & 0xE0 != 0xE0 {
        return None;
    }
    let same = [version_and_layer, rates & 0x0C];
    if version_and_layer & 0xF6 == 0xF0 {
        // AAC.
        let [_, _, _, a, b, c] = header.map(usize::from);
        let size = (a & 3) << 11 | b << 3 | c >> 5;
        return (size > 7 && rates >> 2 & 0xF < 13).then_some(([same[0], rates], size));
    }
    let version = version_and_layer >> 3 & 3;
    let layer = usize::from(4 - (version_and_layer >> 1 & 3));
    let (bit_rate, sample_rate) = (usize::from(rates >> 4), usize::from(rates >> 2 & 3));
    let padding = usize::from(rates >> 1 & 1);
    let sample_rate: usize = *[44100, 48000, 32000].get(sample_rate)?;
    let (is_version_1, sample_rate) = match version {
        0 => (false, sample_rate / 4),
        2 => (false, sample_rate / 2),
        3 => (true, sample_rate),
        _ => return None,
    };
    if layer > 3 || !(1..15).contains(&bit_rate) {
        return None;
    }
    let kbits = if is_version_1 {
        KBITS_1[layer - 1][bit_rate - 1]
    } else {
        KBITS_2[usize::from(layer > 1)][bit_rate - 1]
    };
    let bits = usize::from(kbits) * 1000;
    let size = match layer {
        1 => (12 * bits / sample_rate + padding) * 4,
        3 if !is_version_1 => 72 * bits / sample_rate + padding,
        _ => 144 * bits / sample_rate + padding,
    };
    Some((same, size))
}

/// Looks at the first page of each stream in an Ogg file: these come first.
fn sniff_ogg(head: &[u8]) -> ContainerKind {
    const VIDEO: [(&[u8], &str); 4] = [
        (b"\x80theora", "Theora"),
        (b"BBCD\0", "Dirac"),
        (b"OVP80", "VP8"),
        (b"\x01video", "OGM"),
    ];
    const SOUND: [&[u8]; 3] = [b"\x01vorbis", b"OpusHead", b"\x7FFLAC"];
    let (mut sound, mut other) = (false, None);
    let mut rest = head;
    while let Some(segments) = (rest.get(26)).filter(|_| rest.starts_with(b"OggS")) {
        let is_first_page = rest[5] & 2 != 0;
        let data = 27 + usize::from(*segments);
        let sizes = rest.get(27..data).unwrap_or_default();
        let page = rest.get(data..).unwrap_or_default();
        if !is_first_page {
            break;
        }
        if let Some((_, name)) = VIDEO.iter().find(|(magic, _)| page.starts_with(magic)) {
            let codec = Unsupported::VideoCodec((*name).to_string());
            return ContainerKind::Unsupported(codec);
        }
        sound |= SOUND.iter().any(|magic| page.starts_with(magic));
        if page.starts_with(b"Speex   ") {
            other = Some(Unsupported::AudioCodec("Speex".to_string()));
        }
        let size: usize = sizes.iter().copied().map(usize::from).sum();
        rest = page.get(size..).unwrap_or_default();
    }
    match other.filter(|_| !sound) {
        Some(other) => ContainerKind::Unsupported(other),
        None => ContainerKind::Sound,
    }
}

fn sniff_wav(head: &[u8]) -> ContainerKind {
    let codec = match wav_codec(head) {
        Some(0x02 | 0x11 | 1 | 3 | 6 | 7 | WAV_MP3 | 0xFFFE) | None => {
            return ContainerKind::Sound;
        }
        Some(0x31) => "GSM",
        Some(0x45 | 0x64 | 0x65) => "G.726",
        Some(0x50) => "MP2 in WAV",
        Some(0xFF | 0x1600..=0x1602) => "AAC in WAV",
        Some(0x160..=0x163) => "WMA",
        Some(0x2000) => "AC-3",
        Some(0x2001) => "DTS",
        Some(_) => "this kind of WAV",
    };
    ContainerKind::Unsupported(Unsupported::AudioCodec(codec.to_string()))
}

const WAV_MP3: u16 = 0x55;

fn wav_chunks(head: &[u8]) -> impl Iterator<Item = (&[u8], usize)> {
    let mut at = 12;
    std::iter::from_fn(move || {
        let kind = head.get(at..at + 4)?;
        let size = u32::from_le_bytes(*head.get(at + 4..)?.first_chunk()?) as usize;
        let body = at + 8;
        at = body.checked_add(size)?.checked_add(size % 2)?;
        Some((kind, body))
    })
}

fn wav_codec(head: &[u8]) -> Option<u16> {
    let (_, format) = wav_chunks(head).find(|(kind, _)| kind == b"fmt ")?;
    Some(u16::from_le_bytes(*head.get(format..)?.first_chunk()?))
}

/// Where the MP3 starts that is in a WAV file, if there is one.
pub(crate) fn mp3_in_wav(head: &[u8]) -> Option<u64> {
    if !head.starts_with(b"RIFF") || wav_codec(head) != Some(WAV_MP3) {
        return None;
    }
    let (_, start) = wav_chunks(head).find(|(kind, _)| kind == b"data")?;
    Some(start as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn made_by_ffmpeg(args: &[&str]) -> Vec<u8> {
        let mut ffmpeg = std::process::Command::new("ffmpeg");
        ffmpeg.args(["-v", "error"]).args(args).arg("-");
        ffmpeg.output().expect("failed to run ffmpeg").stdout
    }

    #[test]
    fn test_sound_by_its_content() {
        let sine = ["-f", "lavfi", "-i", "sine=d=1"];
        for output in [
            &["-f", "mp3"][..],
            &["-f", "mp3", "-id3v2_version", "0", "-write_xing", "0"],
            &["-f", "mp3", "-ar", "22050", "-b:a", "8k"],
            &["-f", "mp2"],
            &["-f", "adts"],
            &["-f", "flac"],
            &["-f", "wav"],
            &["-f", "wav", "-c:a", "libmp3lame"],
            &["-f", "aiff"],
            &["-f", "ogg", "-c:a", "libvorbis"],
        ] {
            let sound = made_by_ffmpeg(&[&sine[..], output].concat());
            assert!(sound.len() > 1000, "{output:?}");
            let head = &sound[..sound.len().min(SNIFFED_BYTES)];
            assert_eq!(sniff_container(head), ContainerKind::Sound, "{output:?}");
        }

        // From the middle, as web radio.
        let mp3 = made_by_ffmpeg(&[&sine[..], &["-f", "mp3"]].concat());
        assert_eq!(sniff_container(&mp3[2000..]), ContainerKind::Sound);
    }

    #[test]
    fn test_kinds_that_need_another_player() {
        let picture = ["-f", "lavfi", "-i", "testsrc=d=0.2:s=64x64"];
        for (output, expected) in [
            (&["-f", "mpegts"][..], "MPEG-TS files can't be played"),
            (&["-f", "avi"], "AVI files can't be played"),
            (&["-f", "flv"], "FLV files can't be played"),
            (&["-f", "vob"], "MPEG files can't be played"),
            (&["-f", "mpeg2video"], "MPEG files can't be played"),
            (&["-f", "rawvideo"], "unknown kind of file"),
            (
                &["-f", "ogg", "-c:v", "libtheora"],
                "Theora video can't be decoded",
            ),
        ] {
            let video = made_by_ffmpeg(&[&picture[..], output].concat());
            let kind = sniff_container(&video[..video.len().min(SNIFFED_BYTES)]);
            let error = match kind {
                ContainerKind::Unsupported(unsupported) => unsupported,
                ContainerKind::Unknown => Unsupported::Format(None),
                other => panic!("{output:?} is {other:?}"),
            };
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn test_start_of_a_file_that_is_cut_off() {
        for head in [&b""[..], b"OggS", b"RIFF\0\0\0\0WAVE", b"\xFF\xFB", b"\xFF"] {
            sniff_container(head);
        }
    }
}
