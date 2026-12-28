//! The `ImagePipeline` module contains a struct and implementation for converting images to ASCII
//! art. It offers a pipeline for processing images by resizing and converting them into ASCII
//! representations using a character lookup table.
use crate::common::errors::*;
use fast_image_resize as fr;
use image::DynamicImage;
#[cfg(test)]
use image::GrayImage;

/// The `ImagePipeline` struct encapsulates the process of converting an image to ASCII art. It
/// stores the target resolution (width and height) and the character lookup table used for the
/// conversion.
pub struct ImagePipeline {
    /// The target resolution (width and height) for the pipeline.
    pub target_resolution: (u32, u32),
    /// The character lookup table used for the conversion.
    pub char_map: Vec<char>,
    /// Whether to add newlines to the output at the end of each line
    pub new_lines: bool,
    /// Precomputed lookup table: lut[luminance] → character (avoids per-pixel division)
    lut: [char; 256],
    /// Use smooth (CatmullRom) downscaling instead of nearest-neighbor
    pub smooth_resize: bool,
    /// Two-color block rendering (half blocks or sextants), or plain characters.
    pub block_mode: BlockMode,
    /// For a char map of two characters: tell them apart at a brightness that follows the
    /// picture's (see `cut_for`), instead of always at half.
    pub follow_brightness: bool,
}

/// How many pixels each terminal cell shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockMode {
    /// One pixel per cell, drawn as a character from the char map.
    None,
    /// 1x2 pixels per cell: `▀` with a foreground and a background color.
    Half,
    /// 2x3 pixels per cell: a sextant glyph (U+1FB00 block) in two colors.
    Sextant,
    /// A real picture (kitty graphics protocol), not cells at all.
    Pixels,
}

impl BlockMode {
    /// Pixels per cell (width, height).
    pub fn cell_pixels(self) -> (u32, u32) {
        match self {
            BlockMode::None => (1, 1),
            BlockMode::Half => (1, 2),
            BlockMode::Sextant => (2, 3),
            // Not used: pictures are sized from the font in pixels.
            BlockMode::Pixels => (1, 1),
        }
    }
}

impl ImagePipeline {
    /// Constructs a new `ImagePipeline` with the given target resolution (width and height) and
    /// character lookup table (a vector of characters).
    ///
    /// # Arguments
    ///
    /// * `target_resolution` - A tuple of two u32 integers representing the target width and
    ///   height.
    /// * `char_map` - A vector of characters to be used as the lookup table for ASCII
    ///   conversion.
    pub fn new(target_resolution: (u32, u32), char_map: Vec<char>, new_lines: bool) -> Self {
        let lut = Self::build_lut(&char_map);
        Self {
            target_resolution,
            char_map,
            new_lines,
            lut,
            smooth_resize: false,
            block_mode: BlockMode::None,
            follow_brightness: false,
        }
    }

    /// Builds a 256-entry lookup table mapping luminance values directly to characters.
    fn build_lut(char_map: &[char]) -> [char; 256] {
        let mut lut = [' '; 256];
        let len = char_map.len();
        for i in 0..256 {
            lut[i] = char_map[len * i / 256];
        }
        lut
    }

    /// Rebuilds the LUT after a char_map change.
    pub fn rebuild_lut(&mut self) {
        self.lut = Self::build_lut(&self.char_map);
    }

    /// Sets the target resolution (width and height) for the pipeline and returns a mutable
    /// reference to self.
    ///
    /// # Arguments
    ///
    /// * `width` - The target width as a u32 integer.
    /// * `height` - The target height as a u32 integer.
    pub fn set_target_resolution(&mut self, width: u32, height: u32) -> &mut Self {
        self.target_resolution = (width, height);
        self
    }

    /// Resizes a given `DynamicImage` to the target resolution specified in the `self` object.
    ///
    /// This function takes a reference to a `DynamicImage` and resizes it using the nearest
    /// neighbor algorithm. The resized image is returned as a `DynamicImage`.
    ///
    /// # Arguments
    ///
    /// * `img` - A reference to the `DynamicImage` to be resized.
    ///
    /// # Returns
    ///
    /// A `Result` containing a resized `DynamicImage` if the operation is successful, or a
    /// `MyError` if an error occurs.
    ///
    /// # Errors
    ///
    /// This function may return a `MyError` if any of the following conditions are encountered:
    ///
    /// * The input image has a width or height of zero.
    /// * The target resolution has a width or height of zero.
    /// * An error occurs while creating an `fr::Image` from the input image.
    /// * An error occurs while resizing the image using the `fr::Resizer`.
    /// * An error occurs while creating an `ImageBuffer` from the resized image data.
    pub fn resize(&self, img: &DynamicImage) -> Result<DynamicImage, MyError> {
        let width = img.width();
        let height = img.height();
        // Video frames arrive already at the target size (the decoder scales
        // them): nothing to do.
        if (width, height) == self.target_resolution && matches!(img, DynamicImage::ImageRgb8(_)) {
            return Ok(img.clone());
        }
        let src_image = fr::images::Image::from_vec_u8(
            width,
            height,
            img.to_rgb8().into_raw(),
            fr::PixelType::U8x3,
        )
        .map_err(|err| MyError::Pipeline(format!("{ERROR_RESIZE}:{err:?}")))?;
        let mut dst_image = fr::images::Image::new(
            self.target_resolution.0,
            self.target_resolution.1,
            fr::PixelType::U8x3,
        );

        let mut resizer = fr::Resizer::new();
        resizer
            .resize(
                &src_image,
                &mut dst_image,
                &fr::ResizeOptions::new().resize_alg(if self.smooth_resize {
                    fr::ResizeAlg::Convolution(fr::FilterType::CatmullRom)
                } else {
                    fr::ResizeAlg::Nearest
                }),
            )
            .map_err(|err| MyError::Pipeline(format!("{ERROR_RESIZE}:{err:?}")))?;

        let dst_image = dst_image.into_vec();
        let img_buff = image::ImageBuffer::<image::Rgb<u8>, _>::from_vec(
            self.target_resolution.0,
            self.target_resolution.1,
            dst_image,
        )
        .ok_or(MyError::Pipeline(ERROR_DATA.to_string()))?;
        Ok(DynamicImage::ImageRgb8(img_buff))
    }

    /// Converts the given grayscale image to ASCII art using the character lookup table stored in
    /// this `ImagePipeline`.
    ///
    /// This method iterates through the pixels of the input image and maps each pixel's grayscale
    /// value to a character from the lookup table. The resulting ASCII art is returned as a
    /// `String`.
    ///
    /// # Arguments
    ///
    /// * `input` - A reference to a `GrayImage` to be converted to ASCII art.
    ///
    /// # Returns
    ///
    /// A `String` containing the ASCII art representation of the input image.
    #[cfg(test)]
    pub fn to_ascii(&self, input: &GrayImage) -> String {
        let (width, height) = (input.width(), input.height());
        let capacity = (width + 1) * height + 1;
        let mut output = String::with_capacity(capacity as usize);

        for y in 0..height {
            output.extend((0..width).map(|x| {
                let lum = input.get_pixel(x, y)[0] as usize;
                self.lut[lum]
            }));

            if self.new_lines && y < height - 1 {
                output.push('\r');
                output.push('\n');
            }
        }

        output
    }

    /// Converts RGB pixel data directly to ASCII art, computing luminance inline.
    /// Avoids the separate grayscale conversion pass and its allocation entirely.
    pub fn to_ascii_from_rgb(&self, rgb_data: &[u8], width: u32, height: u32) -> String {
        let capacity = (width + 1) as usize * height as usize + 1;
        let mut output = String::with_capacity(capacity);
        let lut = match self.char_map[..] {
            [dark, bright] if self.follow_brightness => {
                let cut = cut_for(rgb_data);
                std::array::from_fn(|lum| if lum < cut { dark } else { bright })
            }
            _ => self.lut,
        };

        for y in 0..height {
            let row_start = (y * width * 3) as usize;
            for x in 0..width {
                let idx = row_start + (x as usize) * 3;
                output.push(lut[luma(&rgb_data[idx..idx + 3])]);
            }

            if self.new_lines && y < height - 1 {
                output.push('\r');
                output.push('\n');
            }
        }

        output
    }
    /// Converts RGB pixel data to half-block characters (▀) with 2x vertical resolution.
    /// Each terminal cell represents 2 vertical pixels using foreground and background colors.
    /// Returns (string of ▀ characters, rgb_data with 6 bytes per cell: top_rgb + bottom_rgb).
    pub fn to_half_blocks_from_rgb(
        &self,
        rgb_data: &[u8],
        width: u32,
        height: u32,
    ) -> (String, Vec<u8>) {
        let out_height = height / 2;
        let capacity = (width as usize + 1) * out_height as usize;
        let mut output = String::with_capacity(capacity);
        // 6 bytes per cell: 3 for top pixel (foreground), 3 for bottom pixel (background)
        let mut rgb_out = Vec::with_capacity(capacity * 6);

        for y in (0..height).step_by(2) {
            let top_row_start = (y * width * 3) as usize;
            let bot_row_start = if y + 1 < height {
                ((y + 1) * width * 3) as usize
            } else {
                top_row_start // duplicate last row if odd height
            };

            for x in 0..width as usize {
                let top_idx = top_row_start + x * 3;
                let bot_idx = bot_row_start + x * 3;

                output.push('▀');

                // Top pixel RGB (foreground)
                rgb_out.push(rgb_data[top_idx]);
                rgb_out.push(rgb_data[top_idx + 1]);
                rgb_out.push(rgb_data[top_idx + 2]);
                // Bottom pixel RGB (background)
                rgb_out.push(rgb_data[bot_idx]);
                rgb_out.push(rgb_data[bot_idx + 1]);
                rgb_out.push(rgb_data[bot_idx + 2]);
            }

            if self.new_lines && y + 2 < height {
                output.push('\r');
                output.push('\n');
            }
        }

        (output, rgb_out)
    }

    /// Converts RGB pixel data to sextant cells: 2x3 pixels per cell, each
    /// cell a glyph from the Unicode sextant block in two colors. `width` and
    /// `height` are in pixels and should be multiples of 2 and 3.
    /// Returns (string of glyphs, 6 bytes per cell: fg_rgb + bg_rgb).
    pub fn to_sextants_from_rgb(
        &self,
        rgb_data: &[u8],
        width: u32,
        height: u32,
    ) -> (String, Vec<u8>) {
        let (w, h) = (width as usize, height as usize);
        let (cols, rows) = (w / 2, h / 3);
        // Sextant glyphs take 4 bytes in UTF-8.
        let mut output = String::with_capacity(cols * rows * 4 + rows * 2);
        let mut rgb_out = Vec::with_capacity(cols * rows * 6);
        let mut px = [[0u8; 3]; 6];

        for row in 0..rows {
            for col in 0..cols {
                // Pixel order matches the sextant bit order: top-left,
                // top-right, middle-left, middle-right, bottom-left, bottom-right.
                for (i, p) in px.iter_mut().enumerate() {
                    let x = col * 2 + (i & 1);
                    let y = row * 3 + (i >> 1);
                    let idx = (y * w + x) * 3;
                    p.copy_from_slice(&rgb_data[idx..idx + 3]);
                }
                let (mask, fg, bg) = split_cell(&px);
                output.push(sextant_glyph(mask));
                rgb_out.extend_from_slice(&fg);
                rgb_out.extend_from_slice(&bg);
            }
            if self.new_lines && row + 1 < rows {
                output.push('\r');
                output.push('\n');
            }
        }

        (output, rgb_out)
    }
}

/// How bright a pixel is (0-255): BT.709 (sRGB) luma, matching the image crate's
/// into_luma8().
fn luma(rgb: &[u8]) -> usize {
    let [r, g, b] = [rgb[0] as usize, rgb[1] as usize, rgb[2] as usize];
    // 2126/10000 ≈ 0.2126, 7152/10000 ≈ 0.7152, 722/10000 ≈ 0.0722
    (r * 2126 + g * 7152 + b * 722) / 10000
}

/// The brightness from which on a pixel counts as bright, if there is only bright and
/// dark. In a bright picture that is half of the full brightness. In a darker one it is
/// lower, so that there is something to see: a little below the average, as noise would
/// make a flat picture flicker right at it. Down to nearly black, where only noise is left.
fn cut_for(rgb_data: &[u8]) -> usize {
    let pixels = (rgb_data.len() / 3).max(1);
    let average = rgb_data.chunks_exact(3).map(luma).sum::<usize>() / pixels;
    (average * 7 / 8).clamp(16, 128)
}

/// Splits a cell's pixels into two colors. Returns the mask of pixels drawn in
/// the foreground color (bit i = pixel i), the foreground and the background.
fn split_cell(px: &[[u8; 3]; 6]) -> (u8, [u8; 3], [u8; 3]) {
    // Cut along the channel with the widest range, at its midpoint.
    let mut lo = [255u8; 3];
    let mut hi = [0u8; 3];
    for p in px {
        for c in 0..3 {
            lo[c] = lo[c].min(p[c]);
            hi[c] = hi[c].max(p[c]);
        }
    }
    let ch = (0..3).max_by_key(|&c| hi[c] - lo[c]).unwrap_or(0);
    if hi[ch] - lo[ch] < 2 {
        // Flat cell: one color fills it.
        let mean = mean_of(px, 0b11_1111);
        return (0, mean, mean);
    }
    let mid = (lo[ch] as u16 + hi[ch] as u16) / 2;
    let mut mask = 0u8;
    for (i, p) in px.iter().enumerate() {
        if p[ch] as u16 > mid {
            mask |= 1 << i;
        }
    }
    let mut fg = mean_of(px, mask);
    let mut bg = mean_of(px, !mask & 0b11_1111);

    // One refinement pass: give each pixel to the nearer of the two colors.
    let mut refined = 0u8;
    for (i, p) in px.iter().enumerate() {
        if distance(p, &fg) < distance(p, &bg) {
            refined |= 1 << i;
        }
    }
    if refined != mask && refined != 0 && refined != 0b11_1111 {
        mask = refined;
        fg = mean_of(px, mask);
        bg = mean_of(px, !mask & 0b11_1111);
    }
    (mask, fg, bg)
}

/// Mean color of the pixels whose bits are set in `mask` (must not be empty).
fn mean_of(px: &[[u8; 3]; 6], mask: u8) -> [u8; 3] {
    let mut sum = [0u32; 3];
    let mut n = 0u32;
    for (i, p) in px.iter().enumerate() {
        if mask & (1 << i) != 0 {
            for c in 0..3 {
                sum[c] += p[c] as u32;
            }
            n += 1;
        }
    }
    let n = n.max(1);
    [
        ((sum[0] + n / 2) / n) as u8,
        ((sum[1] + n / 2) / n) as u8,
        ((sum[2] + n / 2) / n) as u8,
    ]
}

fn distance(a: &[u8; 3], b: &[u8; 3]) -> u32 {
    (0..3)
        .map(|c| {
            let d = a[c] as i32 - b[c] as i32;
            (d * d) as u32
        })
        .sum()
}

/// The glyph whose foreground covers the pixels in `mask` (bit 0 = top-left,
/// bit 5 = bottom-right). The sextant block (U+1FB00–U+1FB3B) lists masks
/// 1–62 in order, minus the two that already exist as half blocks.
fn sextant_glyph(mask: u8) -> char {
    match mask & 0b11_1111 {
        0 => ' ',
        0b01_0101 => '▌',
        0b10_1010 => '▐',
        0b11_1111 => '█',
        m => {
            let m = m as u32;
            let skipped = (m > 0b01_0101) as u32 + (m > 0b10_1010) as u32;
            char::from_u32(0x1FB00 + m - 1 - skipped).unwrap_or('█')
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::char_maps::CHARS1;
    use image::{DynamicImage, ImageError};
    use reqwest;
    use std::io::Cursor;

    const TEST_IMAGE_URL: &str = "https://sipi.usc.edu/database/preview/misc/4.1.01.png";

    fn download_image(url: &str) -> Result<DynamicImage, ImageError> {
        let response = reqwest::blocking::get(url)
            .expect("Failed to download image")
            .bytes()
            .expect("Failed to get image bytes");

        let image_data = Cursor::new(response);
        image::load(image_data, image::ImageFormat::Png)
    }

    #[test]
    fn test_sextant_glyphs_follow_the_unicode_block() {
        assert_eq!(sextant_glyph(0), ' ');
        assert_eq!(sextant_glyph(0b11_1111), '█');
        assert_eq!(sextant_glyph(0b01_0101), '▌');
        assert_eq!(sextant_glyph(0b10_1010), '▐');
        assert_eq!(sextant_glyph(1), '\u{1FB00}'); // SEXTANT-1
        assert_eq!(sextant_glyph(20), '\u{1FB13}'); // SEXTANT-35
        assert_eq!(sextant_glyph(22), '\u{1FB14}'); // SEXTANT-235
        assert_eq!(sextant_glyph(62), '\u{1FB3B}'); // SEXTANT-23456
        // Every mask maps to a distinct glyph.
        let glyphs: std::collections::HashSet<char> = (0..64).map(sextant_glyph).collect();
        assert_eq!(glyphs.len(), 64);
    }

    #[test]
    fn test_split_cell_separates_two_colors() {
        let red = [200, 10, 10];
        let blue = [10, 10, 200];
        // Left column red, right column blue.
        let px = [red, blue, red, blue, red, blue];
        let (mask, fg, bg) = split_cell(&px);
        let (fg_px, bg_px) = if fg == red { (red, blue) } else { (blue, red) };
        assert_eq!((fg, bg), (fg_px, bg_px));
        for (i, p) in px.iter().enumerate() {
            assert_eq!(mask & (1 << i) != 0, *p == fg);
        }
    }

    #[test]
    fn test_split_cell_flat_is_one_color() {
        let px = [[50, 60, 70]; 6];
        assert_eq!(split_cell(&px), (0, [50, 60, 70], [50, 60, 70]));
    }

    #[test]
    fn test_sextant_frame_has_one_glyph_and_six_bytes_per_cell() {
        let pipeline = ImagePipeline::new((8, 6), vec![' '], false);
        let rgb: Vec<u8> = (0..8 * 6 * 3).map(|i| (i * 7 % 256) as u8).collect();
        let (glyphs, colors) = pipeline.to_sextants_from_rgb(&rgb, 8, 6);
        assert_eq!(glyphs.chars().count(), 4 * 2);
        assert_eq!(colors.len(), 4 * 2 * 6);
    }

    /// What two characters make of gray pixels, in a single row.
    fn two_characters(follow_brightness: bool, grays: &[u8]) -> String {
        let width = grays.len() as u32;
        let mut pipeline = ImagePipeline::new((width, 1), vec!['.', '#'], false);
        pipeline.follow_brightness = follow_brightness;
        let rgb: Vec<u8> = grays.iter().flat_map(|gray| [*gray; 3]).collect();
        pipeline.to_ascii_from_rgb(&rgb, width, 1)
    }

    #[test]
    fn test_two_characters_show_dark_pictures() {
        let dark = [10, 60, 20, 50];
        assert_eq!(two_characters(false, &dark), "....");
        assert_eq!(two_characters(true, &dark), ".#.#");
        // Nothing to see in black, even if it is noisy.
        assert_eq!(two_characters(true, &[0, 9, 4, 12]), "....");
        // A flat dark picture is all of one kind, noise or not.
        assert_eq!(two_characters(true, &[40, 38, 41, 39]), "####");
    }

    #[test]
    fn test_two_characters_keep_bright_pictures() {
        for bright in [[255; 4], [127, 128, 255, 200], [120, 250, 240, 130]] {
            assert_eq!(
                two_characters(true, &bright),
                two_characters(false, &bright)
            );
        }
    }

    #[test]
    fn test_new() {
        let image = ImagePipeline::new((120, 80), vec!['a', 'b', 'c'], false);
        assert_eq!(image.target_resolution, (120, 80));
        assert_eq!(image.char_map, vec!['a', 'b', 'c']);
    }

    #[test]
    fn test_process() {
        let image = ImagePipeline::new((120, 80), vec!['a', 'b', 'c'], false);
        let input = download_image(TEST_IMAGE_URL).expect("Failed to download image");

        let output = image.resize(&input).expect("Failed to resize image");
        assert_eq!(output.width(), 120);
        assert_eq!(output.height(), 80);
    }

    #[test]
    fn test_to_ascii_ext() {
        let image = ImagePipeline::new((120, 80), CHARS1.chars().collect(), false);
        let input = download_image(TEST_IMAGE_URL).expect("Failed to download image");
        let output = image.to_ascii(
            &image
                .resize(&input)
                .expect("Failed to resize image")
                .into_luma8(),
        );
        assert_eq!(output.chars().count(), 120 * 80);
    }

    #[test]
    fn test_to_ascii() {
        let image = ImagePipeline::new((120, 80), vec!['a', 'b', 'c'], false);
        let input = download_image(TEST_IMAGE_URL).expect("Failed to download image");
        let output = image.to_ascii(
            &image
                .resize(&input)
                .expect("Failed to resize image")
                .into_luma8(),
        );
        assert_eq!(output.len(), 120 * 80);
    }
}
