//! TIFF strips and rows of tiles, each compressed on its own, as bands

use std::{
    fs::File,
    io::BufReader,
    ops::Range,
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Context, Result, bail};
use tiff::{
    ColorType,
    decoder::{ChunkType, Decoder, DecodingResult},
    tags::Tag,
};

use super::{BandSource, Opener, Probe, rows_from_bands};
use crate::services::image_decode::banded::pixels::{Pixels, expand_gray};

type TiffDecoder = Decoder<BufReader<File>>;

/// Bands past this many bytes would make every tile decode far too much
const MAX_BAND_BYTES: u64 = 256 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Samples {
    Gray,
    GrayAlpha,
    Rgb,
    Rgba,
}

#[derive(Clone, Copy)]
enum Chunks {
    Strips { rows: u32 },
    Tiles { width: u32, height: u32 },
}

/// What decoding a TIFF band by band needs from its first image directory
pub(super) struct TiffLayout {
    size: [u32; 2],
    samples: Samples,
    sixteen_bit: bool,
    chunks: Chunks,
    pub icc: Option<Vec<u8>>,
}

pub(super) fn probe(path: &Path) -> Option<Probe> {
    let mut decoder = open_decoder(path).ok()?;
    let (width, height) = decoder.dimensions().ok()?;
    let size = [width, height];

    let bytes = decoded_bytes(decoder.colortype().ok()?, size);

    Some(Probe {
        bytes,
        opener: layout(&mut decoder, size).map(Opener::Tiff),
    })
}

/// The layout of 8- or 16-bit gray or RGB images, with or without alpha, stored
/// upright with interleaved channels
fn layout(decoder: &mut TiffDecoder, size: [u32; 2]) -> Option<TiffLayout> {
    let (samples, bits) = match decoder.colortype().ok()? {
        ColorType::Gray(bits) => (Samples::Gray, bits),
        ColorType::GrayA(bits) => (Samples::GrayAlpha, bits),
        ColorType::RGB(bits) => (Samples::Rgb, bits),
        ColorType::RGBA(bits) => (Samples::Rgba, bits),
        _ => return None,
    };

    if !matches!(bits, 8 | 16) {
        return None;
    }

    // Planar files keep each channel in separate chunks, and rotation is not applied
    let planar = decoder
        .find_tag_unsigned::<u16>(Tag::PlanarConfiguration)
        .ok()?;
    let orientation = decoder.find_tag_unsigned::<u16>(Tag::Orientation).ok()?;
    if planar.unwrap_or(1) != 1 || orientation.unwrap_or(1) != 1 {
        return None;
    }

    let (chunk_width, chunk_height) = decoder.chunk_dimensions();
    let chunks = match decoder.get_chunk_type() {
        ChunkType::Strip => Chunks::Strips { rows: chunk_height },
        ChunkType::Tile => Chunks::Tiles {
            width: chunk_width,
            height: chunk_height,
        },
    };

    let band_bytes = u64::from(size[0]) * u64::from(chunk_height) * 4;
    if chunk_height == 0 || band_bytes > MAX_BAND_BYTES {
        return None;
    }

    Some(TiffLayout {
        size,
        samples,
        sixteen_bit: bits == 16,
        chunks,
        icc: decoder.get_tag_u8_vec(Tag::IccProfile).ok(),
    })
}

/// What the image crate allocates to decode the whole image in its own sample format
fn decoded_bytes(color: ColorType, size: [u32; 2]) -> u64 {
    let (samples, bits) = match color {
        ColorType::Gray(bits) | ColorType::Palette(bits) => (1, bits),
        ColorType::GrayA(bits) => (2, bits),
        ColorType::RGB(bits) | ColorType::YCbCr(bits) => (3, bits),
        ColorType::RGBA(bits) | ColorType::CMYK(bits) => (4, bits),
        _ => (4, 32),
    };

    let bytes_per_pixel = (samples * u64::from(bits)).div_ceil(8);
    u64::from(size[0]) * u64::from(size[1]) * bytes_per_pixel
}

fn open_decoder(path: &Path) -> Result<TiffDecoder> {
    Ok(Decoder::new(BufReader::new(File::open(path)?))?)
}

pub(super) struct TiffBands {
    path: PathBuf,
    layout: TiffLayout,
    /// Decoders whose directory is already parsed, one taken by each working thread
    decoders: Mutex<Vec<TiffDecoder>>,
}

impl TiffBands {
    pub fn open(path: &Path, layout: TiffLayout) -> Self {
        Self {
            path: path.to_path_buf(),
            layout,
            decoders: Mutex::new(Vec::new()),
        }
    }

    fn band_count(&self) -> usize {
        self.layout.size[1].div_ceil(self.band_rows()) as usize
    }

    /// Runs `work` with a pooled decoder, opening another when all are busy
    fn with_decoder<T>(
        &self,
        work: impl FnOnce(&mut TiffDecoder) -> Result<T>,
    ) -> Result<T> {
        let pooled = self.lock_decoders().pop();
        let mut decoder = match pooled {
            Some(decoder) => decoder,
            None => open_decoder(&self.path)?,
        };

        let result = work(&mut decoder);

        // A decoder that failed may be left mid-read, so only good ones return
        if result.is_ok() {
            self.lock_decoders().push(decoder);
        }

        result
    }

    fn lock_decoders(&self) -> std::sync::MutexGuard<'_, Vec<TiffDecoder>> {
        self.decoders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn decode_bands(&self, bands: Range<usize>) -> Result<Pixels> {
        let [width, height] = self.layout.size;
        let band_rows = self.band_rows();
        let top = bands.start as u32 * band_rows;
        let bottom = (bands.end as u32 * band_rows).min(height);

        let mut pixels = Pixels::new(width, bottom - top, self.channels());
        let band_bytes = band_rows as usize * pixels.row_bytes();

        self.with_decoder(|decoder| {
            let outputs = pixels.data.chunks_mut(band_bytes);

            for (band, output) in bands.clone().zip(outputs) {
                match self.layout.chunks {
                    Chunks::Strips { .. } => self.read_strip(decoder, band, output)?,
                    Chunks::Tiles {
                        width: tile_width, ..
                    } => self.read_tile_row(decoder, band, tile_width, output)?,
                }
            }

            Ok(())
        })?;

        Ok(pixels)
    }

    fn read_strip(
        &self,
        decoder: &mut TiffDecoder,
        strip: usize,
        output: &mut [u8],
    ) -> Result<()> {
        let strip = u32::try_from(strip)?;

        // 8-bit RGB and RGBA strips already match the output layout
        if !self.layout.sixteen_bit
            && matches!(self.layout.samples, Samples::Rgb | Samples::Rgba)
        {
            decoder.read_chunk_bytes(strip, output)?;
            return Ok(());
        }

        let samples = self.to_output(decoder.read_chunk(strip)?)?;
        output.copy_from_slice(&samples);
        Ok(())
    }

    /// Places every tile of a row side by side
    fn read_tile_row(
        &self,
        decoder: &mut TiffDecoder,
        row: usize,
        tile_width: u32,
        output: &mut [u8],
    ) -> Result<()> {
        let channels = self.channels();
        let row_bytes = self.layout.size[0] as usize * channels;
        let across = self.layout.size[0].div_ceil(tile_width);

        for column in 0..across {
            let index = u32::try_from(row)? * across + column;
            let (data_width, _) = decoder.chunk_data_dimensions(index);
            let tile = self.to_output(decoder.read_chunk(index)?)?;
            let tile_row_bytes = data_width as usize * channels;
            let offset = (column * tile_width) as usize * channels;

            for (y, tile_row) in tile.chunks_exact(tile_row_bytes).enumerate() {
                let start = y * row_bytes + offset;
                output[start..start + tile_row_bytes].copy_from_slice(tile_row);
            }
        }

        Ok(())
    }

    /// Converts decoded samples to 8-bit RGB, or RGBA when the image has alpha
    fn to_output(&self, decoded: DecodingResult) -> Result<Vec<u8>> {
        let samples = match decoded {
            DecodingResult::U8(samples) => samples,
            DecodingResult::U16(samples) => samples
                .into_iter()
                .map(|value| (value >> 8) as u8)
                .collect(),
            _ => bail!("Unsupported TIFF sample format"),
        };

        Ok(match self.layout.samples {
            Samples::Gray => expand_gray(&samples, false),
            Samples::GrayAlpha => expand_gray(&samples, true),
            Samples::Rgb | Samples::Rgba => samples,
        })
    }
}

impl BandSource for TiffBands {
    fn size(&self) -> [u32; 2] {
        self.layout.size
    }

    fn channels(&self) -> usize {
        match self.layout.samples {
            Samples::Gray | Samples::Rgb => 3,
            Samples::GrayAlpha | Samples::Rgba => 4,
        }
    }

    fn band_rows(&self) -> u32 {
        match self.layout.chunks {
            Chunks::Strips { rows } => rows,
            Chunks::Tiles { height, .. } => height,
        }
    }

    fn decode_rows(&self, rows: Range<u32>) -> Result<Pixels> {
        rows_from_bands(rows, self.band_rows(), self.band_count(), 0, |bands| {
            self.decode_bands(bands)
        })
        .context("Could not decode TIFF rows")
    }
}
