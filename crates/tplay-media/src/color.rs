//! What H.264 and VP9 streams say about their colors, which their decoders don't
//! pass on.

use crate::container::ColorInfo;
use crate::convert::DecodedPicture;
use yuv::{YuvRange, YuvStandardMatrix};

/// The matrix number that means "not specified".
const UNSPECIFIED: u16 = 2;

impl ColorInfo {
    /// This, and what it leaves open from `other`.
    pub(crate) fn or(self, other: ColorInfo) -> ColorInfo {
        let matrix = self.matrix.filter(|matrix| *matrix != UNSPECIFIED);
        ColorInfo {
            full_range: self.full_range.or(other.full_range),
            matrix: matrix.or(other.matrix),
        }
    }

    /// Corrects how a picture is going to be turned into colors.
    pub(crate) fn apply(self, picture: &mut DecodedPicture) {
        let DecodedPicture::Yuv(frame) = picture else {
            return;
        };
        if let Some(full) = self.full_range {
            frame.range = if full {
                YuvRange::Full
            } else {
                YuvRange::Limited
            };
        }
        frame.matrix = match self.matrix {
            Some(1) => YuvStandardMatrix::Bt709,
            Some(4) => YuvStandardMatrix::Fcc,
            Some(5 | 6) => YuvStandardMatrix::Bt601,
            Some(7) => YuvStandardMatrix::Smpte240,
            Some(9 | 10) => YuvStandardMatrix::Bt2020,
            _ => frame.matrix,
        };
    }
}

/// The matrix for a video that doesn't name one.
pub(crate) fn usual_matrix(height: u32) -> YuvStandardMatrix {
    if height >= 720 {
        YuvStandardMatrix::Bt709
    } else {
        YuvStandardMatrix::Bt601
    }
}

/// Reads bits, the highest first. `None` past the end.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<bool> {
        let byte = self.data.get(self.at / 8)?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(bit == 1)
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        (0..count).try_fold(0, |n: u32, _| Some(n << 1 | u32::from(self.bit()?)))
    }

    /// An unsigned Exp-Golomb code, `ue(v)`.
    fn golomb(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.bit()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.bits(zeros)?)
    }

    fn signed_golomb(&mut self) -> Option<i64> {
        let code = i64::from(self.golomb()?);
        Some(if code % 2 == 1 {
            (code + 1) / 2
        } else {
            -(code / 2)
        })
    }
}

/// The colors by the sequence parameter set among these Annex B NAL units.
pub(crate) fn h264_color(annex_b: &[u8]) -> ColorInfo {
    let mut color = None;
    let starts = (annex_b.windows(3).enumerate()).filter(|(_, bytes)| *bytes == [0, 0, 1]);
    for (start, _) in starts {
        let nal = &annex_b[start + 3..];
        if nal.first().is_some_and(|header| header & 0x1F == 7) {
            color = color.or_else(|| sps_color(&nal[1..]));
        }
    }
    color.unwrap_or_default()
}

/// ITU-T H.264, 7.3.2.1.1 and E.1.1. `None` if there is nothing about colors.
fn sps_color(sps: &[u8]) -> Option<ColorInfo> {
    // Without the bytes that keep the data from looking like a start code. What
    // follows the set isn't reached.
    let mut data = Vec::with_capacity(sps.len());
    for (i, byte) in sps.iter().enumerate() {
        if !(*byte == 3 && i >= 2 && sps[i - 2..i] == [0, 0]) {
            data.push(*byte);
        }
    }
    let mut r = Bits { data: &data, at: 0 };
    let profile = r.bits(8)?;
    r.bits(16)?; // constraints and level
    r.golomb()?; // ID
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
        let chroma_format = r.golomb()?;
        if chroma_format == 3 {
            r.bit()?;
        }
        r.golomb()?; // bit depths
        r.golomb()?;
        r.bit()?;
        if r.bit()? {
            let lists = if chroma_format == 3 { 12 } else { 8 };
            for list in 0..lists {
                if r.bit()? {
                    skip_scaling_list(&mut r, if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.golomb()?; // log2_max_frame_num_minus4
    match r.golomb()? {
        0 => {
            r.golomb()?;
        }
        1 => {
            r.bit()?;
            r.signed_golomb()?;
            r.signed_golomb()?;
            for _ in 0..r.golomb()?.min(255) {
                r.signed_golomb()?;
            }
        }
        _ => {}
    }
    r.golomb()?; // reference pictures
    r.bit()?;
    r.golomb()?; // size
    r.golomb()?;
    if !r.bit()? {
        r.bit()?;
    }
    r.bit()?;
    if r.bit()? {
        // Cropping.
        for _ in 0..4 {
            r.golomb()?;
        }
    }
    if !r.bit()? {
        return None; // no VUI
    }
    if r.bit()? && r.bits(8)? == 255 {
        r.bits(32)?; // aspect ratio
    }
    if r.bit()? {
        r.bit()?; // overscan
    }
    if !r.bit()? {
        return None; // no video signal type
    }
    r.bits(3)?;
    let full_range = Some(r.bit()?);
    let matrix = if r.bit()? {
        r.bits(16)?; // primaries and transfer
        Some(r.bits(8)? as u16)
    } else {
        None
    };
    Some(ColorInfo { full_range, matrix })
}

fn skip_scaling_list(r: &mut Bits, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i64, 8i64);
    for _ in 0..size {
        if next != 0 {
            next = (last + r.signed_golomb()? + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// The colors by a VP9 frame, if it is a keyframe.
pub(crate) fn vp9_color(frame: &[u8]) -> Option<ColorInfo> {
    let mut r = Bits { data: frame, at: 0 };
    if r.bits(2)? != 2 {
        return None;
    }
    let profile = u32::from(r.bit()?) | u32::from(r.bit()?) << 1;
    if profile == 3 {
        r.bit()?;
    }
    let (existing, inter) = (r.bit()?, r.bit()?);
    if existing || inter {
        return None;
    }
    r.bits(2)?; // shown, and resilient to errors
    if r.bits(24)? != 0x49_83_42 {
        return None;
    }
    if profile >= 2 {
        r.bit()?; // bit depth
    }
    let matrix = match r.bits(3)? {
        1 | 3 => Some(6),
        2 => Some(1),
        4 => Some(7),
        5 => Some(9),
        7 => return None, // RGB
        _ => None,
    };
    Some(ColorInfo {
        full_range: Some(r.bit()?),
        matrix,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(options: &[&str]) -> Vec<u8> {
        let out = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=64x64:d=0.1"])
            .args(options)
            .arg("-")
            .output()
            .expect("failed to run ffmpeg");
        assert!(out.status.success());
        out.stdout
    }

    #[test]
    fn test_h264_says_its_colors() {
        for (range, matrix, full, number) in
            [("pc", "bt709", true, 1), ("tv", "smpte170m", false, 6)]
        {
            for profile in ["baseline", "high"] {
                let options = [
                    ["-c:v", "libx264", "-pix_fmt", "yuv420p"],
                    ["-profile:v", profile, "-color_range", range],
                    ["-colorspace", matrix, "-f", "h264"],
                ];
                let color = h264_color(&encode(options.as_flattened()));
                assert_eq!(color.full_range, Some(full), "{profile} {range}");
                assert_eq!(color.matrix, Some(number), "{profile} {matrix}");
            }
        }
        assert_eq!(h264_color(&[0, 0, 1, 0x67, 100]), ColorInfo::default());
    }

    #[test]
    fn test_vp9_says_its_colors() {
        let options = [
            ["-c:v", "libvpx-vp9", "-pix_fmt", "yuv420p"],
            ["-color_range", "pc", "-colorspace", "bt2020nc"],
            ["-deadline", "realtime", "-f", "ivf"],
        ];
        let ivf = encode(options.as_flattened());
        // Headers of the file and of the frame.
        let color = vp9_color(&ivf[32 + 12..]).unwrap();
        assert_eq!((color.full_range, color.matrix), (Some(true), Some(9)));
        assert_eq!(vp9_color(&[]), None);
    }
}
