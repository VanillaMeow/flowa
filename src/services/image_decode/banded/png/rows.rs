//! PNG scanlines: undoing their filters and converting them to 8-bit RGB or RGBA

use anyhow::{Result, bail};
use png::{BitDepth, ColorType};

/// How the rows of a PNG are stored and what they convert to
pub(super) struct RowFormat {
    pub width: u32,
    pub height: u32,
    color: ColorType,
    depth: u8,
    /// Palette entries as RGB triples
    palette: Vec<u8>,
    /// Alpha for palette entries, or the transparent gray or RGB sample
    transparency: Option<Vec<u8>>,
    /// Three for RGB, four when the image has alpha or a transparent color
    pub channels: usize,
}

impl RowFormat {
    pub fn new(info: &png::Info<'_>) -> Self {
        let transparency = info.trns.as_ref().map(|trns| trns.to_vec());
        let alpha =
            matches!(info.color_type, ColorType::Rgba | ColorType::GrayscaleAlpha);

        Self {
            width: info.width,
            height: info.height,
            color: info.color_type,
            depth: match info.bit_depth {
                BitDepth::One => 1,
                BitDepth::Two => 2,
                BitDepth::Four => 4,
                BitDepth::Eight => 8,
                BitDepth::Sixteen => 16,
            },
            palette: info
                .palette
                .as_ref()
                .map(|palette| palette.to_vec())
                .unwrap_or_default(),
            channels: if alpha || transparency.is_some() {
                4
            } else {
                3
            },
            transparency,
        }
    }

    fn samples_per_pixel(&self) -> usize {
        match self.color {
            ColorType::Grayscale | ColorType::Indexed => 1,
            ColorType::GrayscaleAlpha => 2,
            ColorType::Rgb => 3,
            ColorType::Rgba => 4,
        }
    }

    /// Bytes of one unfiltered row
    pub fn raw_row_bytes(&self) -> usize {
        let bits =
            self.width as usize * self.samples_per_pixel() * usize::from(self.depth);

        bits.div_ceil(8)
    }

    /// Bytes between a byte and the matching byte of the previous pixel, for filters
    pub fn filter_distance(&self) -> usize {
        (self.samples_per_pixel() * usize::from(self.depth) / 8).max(1)
    }

    /// Converts one unfiltered row to 8-bit RGB, or RGBA
    pub fn convert(&self, raw: &[u8], output: &mut [u8]) {
        match (self.color, self.depth) {
            (ColorType::Rgb, 8) if self.channels == 3 => output.copy_from_slice(raw),
            (ColorType::Rgba, 8) => output.copy_from_slice(raw),
            (ColorType::Rgb, _) => {
                let wide = self.depth == 16;
                let key = self.transparency.as_deref();

                for (x, pixel) in output.chunks_exact_mut(self.channels).enumerate() {
                    let sample =
                        |channel: usize| read_sample(raw, x * 3 + channel, wide);
                    pixel[..3]
                        .copy_from_slice(&[0, 1, 2].map(|c| narrow(sample(c), wide)));

                    if let Some(key) = key {
                        let transparent =
                            (0..3).all(|c| sample(c) == key_sample(key, c, wide));
                        pixel[3] = if transparent { 0 } else { u8::MAX };
                    }
                }
            }
            (ColorType::Rgba, _) => {
                for (x, pixel) in output.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    for (channel, value) in pixel.iter_mut().enumerate() {
                        *value = raw[(x * 4 + channel) * 2];
                    }
                }
            }
            (ColorType::GrayscaleAlpha, depth) => {
                let wide = depth == 16;

                for (x, pixel) in output.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let gray = narrow(read_sample(raw, x * 2, wide), wide);
                    let alpha = narrow(read_sample(raw, x * 2 + 1, wide), wide);
                    *pixel = [gray, gray, gray, alpha];
                }
            }
            (ColorType::Grayscale, depth) => {
                let wide = depth == 16;
                let key = self
                    .transparency
                    .as_deref()
                    .map(|key| key_sample(key, 0, wide));

                for (x, pixel) in output.chunks_exact_mut(self.channels).enumerate() {
                    let value = packed_sample(raw, x, depth);
                    let gray = scale_to_byte(value, depth);
                    pixel[..3].copy_from_slice(&[gray, gray, gray]);

                    if let Some(key) = key {
                        pixel[3] = if value == key { 0 } else { u8::MAX };
                    }
                }
            }
            (ColorType::Indexed, depth) => {
                for (x, pixel) in output.chunks_exact_mut(self.channels).enumerate() {
                    let index = usize::from(packed_sample(raw, x, depth));
                    let color = self
                        .palette
                        .get(index * 3..index * 3 + 3)
                        .unwrap_or(&[0; 3]);
                    pixel[..3].copy_from_slice(color);

                    if let Some(alphas) = &self.transparency {
                        pixel[3] = alphas.get(index).copied().unwrap_or(u8::MAX);
                    }
                }
            }
        }
    }
}

/// The `index`th 8- or 16-bit sample of a row
fn read_sample(raw: &[u8], index: usize, wide: bool) -> u16 {
    if wide {
        u16::from_be_bytes([raw[index * 2], raw[index * 2 + 1]])
    } else {
        u16::from(raw[index])
    }
}

/// The high byte of a 16-bit sample, or an 8-bit sample as is
fn narrow(sample: u16, wide: bool) -> u8 {
    if wide {
        (sample >> 8) as u8
    } else {
        sample as u8
    }
}

/// The `channel`th sample of a tRNS color key, which the png crate stores in one
/// byte per sample below 16 bits
fn key_sample(key: &[u8], channel: usize, wide: bool) -> u16 {
    let bytes = if wide {
        key.get(channel * 2..channel * 2 + 2)
    } else {
        key.get(channel..=channel)
    };

    match bytes {
        Some(&[high, low]) => u16::from_be_bytes([high, low]),
        Some(&[value]) => u16::from(value),
        _ => u16::MAX,
    }
}

/// The `index`th sample of a row packing 1, 2, 4, 8, or 16 bits per sample
fn packed_sample(raw: &[u8], index: usize, depth: u8) -> u16 {
    match depth {
        16 => u16::from_be_bytes([raw[index * 2], raw[index * 2 + 1]]),
        8 => u16::from(raw[index]),
        _ => {
            let bits = usize::from(depth);
            let per_byte = 8 / bits;
            let byte = raw[index / per_byte];
            let shift = 8 - bits * (index % per_byte + 1);
            u16::from((byte >> shift) & ((1 << bits) - 1))
        }
    }
}

/// Stretches a sample of `depth` bits to the full 8-bit range
fn scale_to_byte(value: u16, depth: u8) -> u8 {
    match depth {
        16 => (value >> 8) as u8,
        8 => value as u8,
        _ => (u32::from(value) * 255 / ((1 << depth) - 1)) as u8,
    }
}

/// Undoes a row's filter in place, given the unfiltered previous row
pub(super) fn unfilter(
    filter: u8,
    distance: usize,
    previous: &[u8],
    current: &mut [u8],
) -> Result<()> {
    match (filter, distance) {
        (0, _) => {}
        (1, _) => sub(distance, current),
        (2, _) => up(previous, current),
        (3, 3) => average::<3>(previous, current),
        (3, 4) => average::<4>(previous, current),
        (3, _) => average_any(distance, previous, current),
        (4, 3) => paeth::<3>(previous, current),
        (4, 4) => paeth::<4>(previous, current),
        (4, _) => paeth_any(distance, previous, current),
        _ => bail!("The PNG uses unknown row filter {filter}"),
    }

    Ok(())
}

fn sub(distance: usize, current: &mut [u8]) {
    for index in distance..current.len() {
        current[index] = current[index].wrapping_add(current[index - distance]);
    }
}

fn up(previous: &[u8], current: &mut [u8]) {
    for (byte, above) in current.iter_mut().zip(previous) {
        *byte = byte.wrapping_add(*above);
    }
}

/// Average filtering with the pixel size fixed, so the compiler keeps it in registers
fn average<const N: usize>(previous: &[u8], current: &mut [u8]) {
    let mut left = [0_u8; N];
    let (pixels, _) = current.as_chunks_mut::<N>();
    let (above, _) = previous.as_chunks::<N>();

    for (pixel, above) in pixels.iter_mut().zip(above) {
        for channel in 0..N {
            let mean = (u16::from(left[channel]) + u16::from(above[channel])) / 2;
            pixel[channel] = pixel[channel].wrapping_add(mean as u8);
        }

        left = *pixel;
    }
}

fn average_any(distance: usize, previous: &[u8], current: &mut [u8]) {
    for index in 0..current.len() {
        let left = if index >= distance {
            current[index - distance]
        } else {
            0
        };
        let mean = (u16::from(left) + u16::from(previous[index])) / 2;
        current[index] = current[index].wrapping_add(mean as u8);
    }
}

fn paeth<const N: usize>(previous: &[u8], current: &mut [u8]) {
    let mut left = [0_u8; N];
    let mut upper_left = [0_u8; N];
    let (pixels, _) = current.as_chunks_mut::<N>();
    let (above, _) = previous.as_chunks::<N>();

    for (pixel, above) in pixels.iter_mut().zip(above) {
        for channel in 0..N {
            let predicted = predict(left[channel], above[channel], upper_left[channel]);
            pixel[channel] = pixel[channel].wrapping_add(predicted);
        }

        left = *pixel;
        upper_left = *above;
    }
}

fn paeth_any(distance: usize, previous: &[u8], current: &mut [u8]) {
    for index in 0..current.len() {
        let (left, upper_left) = if index >= distance {
            (current[index - distance], previous[index - distance])
        } else {
            (0, 0)
        };

        let predicted = predict(left, previous[index], upper_left);
        current[index] = current[index].wrapping_add(predicted);
    }
}

/// The Paeth predictor: whichever neighbor is closest to left + above - upper left
fn predict(left: u8, above: u8, upper_left: u8) -> u8 {
    let [a, b, c] = [left, above, upper_left].map(i16::from);
    let estimate = a + b - c;
    let [distance_a, distance_b, distance_c] =
        [a, b, c].map(|value| (estimate - value).abs());

    if distance_a <= distance_b && distance_a <= distance_c {
        left
    } else if distance_b <= distance_c {
        above
    } else {
        upper_left
    }
}
