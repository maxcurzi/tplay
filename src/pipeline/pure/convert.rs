//! YUV-to-RGB color conversion (via `yuv`) and frame scaling (via
//! `fast_image_resize`), with safe scalar fallbacks for edge-case layouts.

use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, RgbImage};
use yuv::{
    YuvGrayImage, YuvPackedImage, YuvPlanarImage, YuvRange, YuvStandardMatrix, i010_to_rgb,
    i012_to_rgb, i210_to_rgb, i212_to_rgb, i410_to_rgba, i412_to_rgb, yuv400_to_rgb, yuv420_to_rgb,
    yuv422_to_rgb, yuv444_to_rgb, yuyv422_to_rgb,
};

/// Chroma subsampling layout for planar YUV frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChromaLayout {
    Gray,
    Yuv420,
    Yuv422,
    Yuv444,
}

/// Raw planar pixel buffers produced by a video codec decoder.
#[derive(Debug, Clone)]
pub(crate) enum PlaneSamples {
    U8 {
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
        y_stride: usize,
        uv_stride: usize,
    },
    U16 {
        y: Vec<u16>,
        u: Vec<u16>,
        v: Vec<u16>,
        y_stride: usize,
        uv_stride: usize,
        bit_depth: u8,
    },
}

/// A decoded planar YUV frame carrying presentation time and color metadata.
#[derive(Debug, Clone)]
pub(crate) struct RawVideoFrame {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) layout: ChromaLayout,
    pub(crate) samples: PlaneSamples,
    pub(crate) range: YuvRange,
    pub(crate) matrix: YuvStandardMatrix,
    pub(crate) pts_secs: Option<f64>,
}

/// Either a planar YUV picture or an already-decoded RGB frame (e.g. MJPEG).
#[derive(Debug, Clone)]
pub(crate) enum DecodedPicture {
    Yuv(RawVideoFrame),
    Rgb {
        image: RgbImage,
        pts_secs: Option<f64>,
    },
}

impl DecodedPicture {
    pub(crate) fn pts_secs(&self) -> Option<f64> {
        match self {
            DecodedPicture::Yuv(f) => f.pts_secs,
            DecodedPicture::Rgb { pts_secs, .. } => *pts_secs,
        }
    }

    pub(crate) fn dimensions(&self) -> (u32, u32) {
        match self {
            DecodedPicture::Yuv(f) => (f.width, f.height),
            DecodedPicture::Rgb { image, .. } => (image.width(), image.height()),
        }
    }
}

/// Reusable YUV->RGB converter and resizer matching Step 1 scaling semantics.
#[derive(Default)]
pub(crate) struct FrameConverter {
    resizer: Resizer,
    rgb_full: Vec<u8>,
    rgba_scratch: Vec<u8>,
    rgb_scaled: Vec<u8>,
}

impl FrameConverter {
    /// Converts a decoded frame to RGB24 at `output_size` (or source size if `None`).
    pub(crate) fn convert(
        &mut self,
        pic: &DecodedPicture,
        output_size: Option<(u32, u32)>,
        smooth: bool,
    ) -> Option<DynamicImage> {
        let (src_w, src_h) = pic.dimensions();
        if src_w == 0 || src_h == 0 {
            return None;
        }
        let (dst_w, dst_h) = output_size.unwrap_or((src_w, src_h));
        match pic {
            DecodedPicture::Yuv(frame) => {
                self.yuv_to_rgb_into(frame)?;
                if dst_w == src_w && dst_h == src_h {
                    return RgbImage::from_raw(src_w, src_h, self.rgb_full.clone())
                        .map(DynamicImage::ImageRgb8);
                }
                let src = std::mem::take(&mut self.rgb_full);
                let res = self.scale_rgb(&src, src_w, src_h, dst_w, dst_h, smooth);
                self.rgb_full = src;
                res
            }
            DecodedPicture::Rgb { image, .. } => {
                let rgb_bytes = image.as_raw();
                if dst_w == src_w && dst_h == src_h {
                    return RgbImage::from_raw(src_w, src_h, rgb_bytes.to_vec())
                        .map(DynamicImage::ImageRgb8);
                }
                self.scale_rgb(rgb_bytes, src_w, src_h, dst_w, dst_h, smooth)
            }
        }
    }

    /// Converts packed `YUYV` 4:2:2 (e.g., Linux V4L2 camera capture) to RGB24.
    #[cfg(target_os = "linux")]
    pub(crate) fn convert_yuyv(
        &mut self,
        yuyv: &[u8],
        src_w: u32,
        src_h: u32,
        stride: u32,
        output_size: Option<(u32, u32)>,
        smooth: bool,
    ) -> Option<DynamicImage> {
        if src_w == 0 || src_h == 0 {
            return None;
        }
        let rgb_stride = src_w.checked_mul(3)?;
        let need = (rgb_stride as usize).checked_mul(src_h as usize)?;
        self.rgb_full.resize(need, 0);
        let packed = YuvPackedImage {
            yuy: yuyv,
            yuy_stride: stride,
            width: src_w,
            height: src_h,
        };
        if yuyv422_to_rgb(
            &packed,
            &mut self.rgb_full,
            rgb_stride,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
        )
        .is_err()
        {
            return None;
        }
        let (dst_w, dst_h) = output_size.unwrap_or((src_w, src_h));
        if dst_w == src_w && dst_h == src_h {
            let buf = self.rgb_full.clone();
            return RgbImage::from_raw(src_w, src_h, buf).map(DynamicImage::ImageRgb8);
        }
        let src = std::mem::take(&mut self.rgb_full);
        let res = self.scale_rgb(&src, src_w, src_h, dst_w, dst_h, smooth);
        self.rgb_full = src;
        res
    }

    fn scale_rgb(
        &mut self,
        src_bytes: &[u8],
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        smooth: bool,
    ) -> Option<DynamicImage> {
        let src_need = (src_w as usize)
            .checked_mul(src_h as usize)?
            .checked_mul(3)?;
        if src_bytes.len() < src_need || dst_w == 0 || dst_h == 0 {
            return None;
        }
        let dst_need = (dst_w as usize)
            .checked_mul(dst_h as usize)?
            .checked_mul(3)?;
        self.rgb_scaled.resize(dst_need, 0);

        let mut src_copy = src_bytes[..src_need].to_vec();
        let src_image = Image::from_slice_u8(src_w, src_h, &mut src_copy, PixelType::U8x3).ok()?;
        let mut dst_image = Image::from_slice_u8(
            dst_w,
            dst_h,
            &mut self.rgb_scaled[..dst_need],
            PixelType::U8x3,
        )
        .ok()?;

        let alg = if smooth {
            ResizeAlg::Convolution(FilterType::CatmullRom)
        } else if dst_w < src_w || dst_h < src_h {
            ResizeAlg::Convolution(FilterType::Box)
        } else {
            ResizeAlg::Convolution(FilterType::Bilinear)
        };
        let options = ResizeOptions::new().resize_alg(alg);
        self.resizer
            .resize(&src_image, &mut dst_image, &options)
            .ok()?;
        RgbImage::from_raw(dst_w, dst_h, self.rgb_scaled[..dst_need].to_vec())
            .map(DynamicImage::ImageRgb8)
    }

    fn yuv_to_rgb_into(&mut self, frame: &RawVideoFrame) -> Option<()> {
        let w = frame.width;
        let h = frame.height;
        let rgb_stride = w.checked_mul(3)?;
        let need = (rgb_stride as usize).checked_mul(h as usize)?;
        self.rgb_full.resize(need, 0);

        match &frame.samples {
            PlaneSamples::U8 {
                y,
                u,
                v,
                y_stride,
                uv_stride,
            } => {
                let ok = match frame.layout {
                    ChromaLayout::Gray => yuv400_to_rgb(
                        &YuvGrayImage {
                            y_plane: y,
                            y_stride: *y_stride as u32,
                            width: w,
                            height: h,
                        },
                        &mut self.rgb_full,
                        rgb_stride,
                        frame.range,
                        frame.matrix,
                    )
                    .is_ok(),
                    ChromaLayout::Yuv420 => yuv420_to_rgb(
                        &YuvPlanarImage {
                            y_plane: y,
                            y_stride: *y_stride as u32,
                            u_plane: u,
                            u_stride: *uv_stride as u32,
                            v_plane: v,
                            v_stride: *uv_stride as u32,
                            width: w,
                            height: h,
                        },
                        &mut self.rgb_full,
                        rgb_stride,
                        frame.range,
                        frame.matrix,
                    )
                    .is_ok(),
                    ChromaLayout::Yuv422 => yuv422_to_rgb(
                        &YuvPlanarImage {
                            y_plane: y,
                            y_stride: *y_stride as u32,
                            u_plane: u,
                            u_stride: *uv_stride as u32,
                            v_plane: v,
                            v_stride: *uv_stride as u32,
                            width: w,
                            height: h,
                        },
                        &mut self.rgb_full,
                        rgb_stride,
                        frame.range,
                        frame.matrix,
                    )
                    .is_ok(),
                    ChromaLayout::Yuv444 => yuv444_to_rgb(
                        &YuvPlanarImage {
                            y_plane: y,
                            y_stride: *y_stride as u32,
                            u_plane: u,
                            u_stride: *uv_stride as u32,
                            v_plane: v,
                            v_stride: *uv_stride as u32,
                            width: w,
                            height: h,
                        },
                        &mut self.rgb_full,
                        rgb_stride,
                        frame.range,
                        frame.matrix,
                    )
                    .is_ok(),
                };
                if !ok {
                    scalar_yuv_to_rgb_u8(frame, &mut self.rgb_full);
                }
            }
            PlaneSamples::U16 {
                y,
                u,
                v,
                y_stride,
                uv_stride,
                bit_depth,
            } => {
                let planar = YuvPlanarImage {
                    y_plane: y,
                    y_stride: *y_stride as u32,
                    u_plane: u,
                    u_stride: *uv_stride as u32,
                    v_plane: v,
                    v_stride: *uv_stride as u32,
                    width: w,
                    height: h,
                };
                let ok = match (frame.layout, *bit_depth) {
                    (ChromaLayout::Yuv420, 10) => i010_to_rgb(
                        &planar,
                        &mut self.rgb_full,
                        rgb_stride,
                        frame.range,
                        frame.matrix,
                    )
                    .is_ok(),
                    (ChromaLayout::Yuv420, 12) => i012_to_rgb(
                        &planar,
                        &mut self.rgb_full,
                        rgb_stride,
                        frame.range,
                        frame.matrix,
                    )
                    .is_ok(),
                    (ChromaLayout::Yuv422, 10) => i210_to_rgb(
                        &planar,
                        &mut self.rgb_full,
                        rgb_stride,
                        frame.range,
                        frame.matrix,
                    )
                    .is_ok(),
                    (ChromaLayout::Yuv422, 12) => i212_to_rgb(
                        &planar,
                        &mut self.rgb_full,
                        rgb_stride,
                        frame.range,
                        frame.matrix,
                    )
                    .is_ok(),
                    (ChromaLayout::Yuv444, 10) => {
                        let rgba_stride = w.checked_mul(4)?;
                        let rgba_need = (rgba_stride as usize).checked_mul(h as usize)?;
                        self.rgba_scratch.resize(rgba_need, 0);
                        let res = i410_to_rgba(
                            &planar,
                            &mut self.rgba_scratch,
                            rgba_stride,
                            frame.range,
                            frame.matrix,
                        );
                        if res.is_ok() {
                            for (dst, src) in self
                                .rgb_full
                                .chunks_exact_mut(3)
                                .zip(self.rgba_scratch.chunks_exact(4))
                            {
                                dst.copy_from_slice(&src[..3]);
                            }
                            true
                        } else {
                            false
                        }
                    }
                    (ChromaLayout::Yuv444, 12) => i412_to_rgb(
                        &planar,
                        &mut self.rgb_full,
                        rgb_stride,
                        frame.range,
                        frame.matrix,
                    )
                    .is_ok(),
                    _ => false,
                };
                if !ok {
                    scalar_yuv_to_rgb_u16(frame, &mut self.rgb_full);
                }
            }
        }
        Some(())
    }
}

fn matrix_coeffs(matrix: YuvStandardMatrix) -> (f32, f32, f32, f32) {
    match matrix {
        YuvStandardMatrix::Bt709 => (1.5748, 0.1873, 0.4681, 1.8556),
        YuvStandardMatrix::Bt2020 => (1.4746, 0.1646, 0.5714, 1.8814),
        _ => (1.402, 0.344136, 0.714136, 1.772),
    }
}

fn yuv_sample_to_rgb(
    y: f32,
    u: f32,
    v: f32,
    range: YuvRange,
    matrix: YuvStandardMatrix,
) -> [u8; 3] {
    let (y_norm, u_norm, v_norm) = match range {
        YuvRange::Limited => (
            (y - 16.0) * (255.0 / 219.0),
            (u - 128.0) * (255.0 / 224.0),
            (v - 128.0) * (255.0 / 224.0),
        ),
        YuvRange::Full => (y, u - 128.0, v - 128.0),
    };
    let (cr_r, cb_g, cr_g, cb_b) = matrix_coeffs(matrix);
    let r = (y_norm + cr_r * v_norm).round().clamp(0.0, 255.0) as u8;
    let g = (y_norm - cb_g * u_norm - cr_g * v_norm)
        .round()
        .clamp(0.0, 255.0) as u8;
    let b = (y_norm + cb_b * u_norm).round().clamp(0.0, 255.0) as u8;
    [r, g, b]
}

fn chroma_coords(x: usize, y: usize, layout: ChromaLayout) -> (usize, usize) {
    match layout {
        ChromaLayout::Gray => (0, 0),
        ChromaLayout::Yuv420 => (x / 2, y / 2),
        ChromaLayout::Yuv422 => (x / 2, y),
        ChromaLayout::Yuv444 => (x, y),
    }
}

fn scalar_yuv_to_rgb_u8(frame: &RawVideoFrame, out: &mut [u8]) {
    let PlaneSamples::U8 {
        y,
        u,
        v,
        y_stride,
        uv_stride,
    } = &frame.samples
    else {
        return;
    };
    let (w, h) = (frame.width as usize, frame.height as usize);
    for row in 0..h {
        for col in 0..w {
            let yv = y.get(row * y_stride + col).copied().unwrap_or(16) as f32;
            let (uv, vv) = if frame.layout == ChromaLayout::Gray {
                (128.0, 128.0)
            } else {
                let (cx, cy) = chroma_coords(col, row, frame.layout);
                let idx = cy * uv_stride + cx;
                (
                    u.get(idx).copied().unwrap_or(128) as f32,
                    v.get(idx).copied().unwrap_or(128) as f32,
                )
            };
            let dst = (row * w + col) * 3;
            if let Some(px) = out.get_mut(dst..dst + 3) {
                px.copy_from_slice(&yuv_sample_to_rgb(yv, uv, vv, frame.range, frame.matrix));
            }
        }
    }
}

fn scalar_yuv_to_rgb_u16(frame: &RawVideoFrame, out: &mut [u8]) {
    let PlaneSamples::U16 {
        y,
        u,
        v,
        y_stride,
        uv_stride,
        bit_depth,
    } = &frame.samples
    else {
        return;
    };
    let bd = (*bit_depth).clamp(8, 16);
    let scale = 255.0 / ((1u32 << bd) - 1) as f32;
    let neutral_code = 1u16 << (bd - 1);
    let (w, h) = (frame.width as usize, frame.height as usize);
    for row in 0..h {
        for col in 0..w {
            let yv = y.get(row * y_stride + col).copied().unwrap_or(0) as f32 * scale;
            let (uv, vv) = if frame.layout == ChromaLayout::Gray {
                (128.0, 128.0)
            } else {
                let (cx, cy) = chroma_coords(col, row, frame.layout);
                let idx = cy * uv_stride + cx;
                (
                    u.get(idx).copied().unwrap_or(neutral_code) as f32 * scale,
                    v.get(idx).copied().unwrap_or(neutral_code) as f32 * scale,
                )
            };
            let dst = (row * w + col) * 3;
            if let Some(px) = out.get_mut(dst..dst + 3) {
                px.copy_from_slice(&yuv_sample_to_rgb(yv, uv, vv, frame.range, frame.matrix));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_convert_yuv420_422_444_and_10bit() {
        let mut conv = FrameConverter::default();
        // Pure-ish green in BT.601 limited range: Y=149, U=43, V=21
        for layout in [
            ChromaLayout::Yuv420,
            ChromaLayout::Yuv422,
            ChromaLayout::Yuv444,
        ] {
            let (cw, ch) = match layout {
                ChromaLayout::Yuv420 => (2, 2),
                ChromaLayout::Yuv422 => (2, 4),
                ChromaLayout::Yuv444 => (4, 4),
                ChromaLayout::Gray => unreachable!(),
            };
            let frame = DecodedPicture::Yuv(RawVideoFrame {
                width: 4,
                height: 4,
                layout,
                samples: PlaneSamples::U8 {
                    y: vec![149; 16],
                    u: vec![43; cw * ch],
                    v: vec![21; cw * ch],
                    y_stride: 4,
                    uv_stride: cw,
                },
                range: YuvRange::Limited,
                matrix: YuvStandardMatrix::Bt601,
                pts_secs: Some(0.0),
            });
            let img = conv.convert(&frame, None, false).unwrap().to_rgb8();
            let px = img.get_pixel(1, 1);
            assert!(
                px[1] > 200 && px[0] < 40 && px[2] < 40,
                "{layout:?}: {px:?}"
            );
        }

        // 10-bit 4:2:0 green (shifted left by 2).
        let frame10 = DecodedPicture::Yuv(RawVideoFrame {
            width: 4,
            height: 4,
            layout: ChromaLayout::Yuv420,
            samples: PlaneSamples::U16 {
                y: vec![149 << 2; 16],
                u: vec![43 << 2; 4],
                v: vec![21 << 2; 4],
                y_stride: 4,
                uv_stride: 2,
                bit_depth: 10,
            },
            range: YuvRange::Limited,
            matrix: YuvStandardMatrix::Bt601,
            pts_secs: Some(0.0),
        });
        let img = conv
            .convert(&frame10, Some((2, 2)), true)
            .unwrap()
            .to_rgb8();
        assert_eq!(img.dimensions(), (2, 2));
        let px = img.get_pixel(0, 0);
        assert!(px[1] > 200 && px[0] < 40 && px[2] < 40, "10-bit: {px:?}");
    }
}
