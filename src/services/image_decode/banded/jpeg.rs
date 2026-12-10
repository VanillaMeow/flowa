//! JPEGs whose restart markers start every few rows, decoded band by band
//!
//! Restart markers reset the entropy decoder, so the rows between two of them decode
//! on their own once one pass over the file has found where each band starts

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow};
use image::metadata::Orientation;
use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
use zune_jpeg::JpegDecoder;

use super::{
    BandSource, Opener, Probe, frame_bytes, gcd, pixels::Pixels,
    restart_index::RestartIndex, rows_from_bands,
};
use crate::services::image_decode::jpeg_header::{Coding, JpegHeader};

/// Bands taller than this many MCU rows would make every tile decode far too much
const MAX_BAND_MCU_ROWS: u64 = 64;

pub(super) fn probe(path: &Path) -> Option<Probe> {
    let header = JpegHeader::read(path).ok()?;
    let bytes = frame_bytes(header.size, header.components);
    let opener = supports(&header).then_some(Opener::Jpeg(header));

    Some(Probe { bytes, opener })
}

/// Whether `header` describes a JPEG that can be decoded band by band
fn supports(header: &JpegHeader) -> bool {
    header.coding == Coding::Sequential
        && header.components == 3
        && header.orientation == Orientation::NoTransforms
        && !header.size.contains(&0)
        && band_layout(header).is_some()
}

/// The file layout that lets any run of rows decode without the rows above it
pub(super) struct JpegBands {
    path: PathBuf,
    size: [u32; 2],
    /// The file's headers, with the frame height rewritten for each decode
    prefix: Vec<u8>,
    height_offset: usize,
    band_rows: u32,
    /// Bands decoded beyond each side of a range, so vertically subsampled chroma
    /// is interpolated from real neighbors as it is in a whole-image decode
    context_bands: usize,
    index: RestartIndex,
}

impl JpegBands {
    pub fn open(path: &Path, header: JpegHeader) -> Result<Self> {
        let (band_mcu_rows, intervals_per_band) =
            band_layout(&header).context("The JPEG cannot be decoded in bands")?;
        let band_rows = band_mcu_rows * header.mcu_height();
        let bands = header.size[1].div_ceil(band_rows) as usize;

        let index =
            RestartIndex::scan(path, header.data_offset, intervals_per_band, bands)?;

        Ok(Self {
            path: path.to_path_buf(),
            size: header.size,
            prefix: header.prefix,
            height_offset: header.height_offset,
            band_rows,
            context_bands: usize::from(header.max_sampling[1] > 1),
            index,
        })
    }

    /// Decodes whole bands by giving the decoder the headers and only their data
    fn decode_bands(&self, bands: Range<usize>) -> Result<Pixels> {
        let top = bands.start as u32 * self.band_rows;
        let bottom = (bands.end as u32 * self.band_rows).min(self.size[1]);
        let height = u16::try_from(bottom - top)?;

        let (start, stop) = self.index.byte_range(bands.start, bands.end);
        let mut jpeg = self.prefix.clone();
        jpeg[self.height_offset..self.height_offset + 2]
            .copy_from_slice(&height.to_be_bytes());

        let header_len = jpeg.len();
        jpeg.resize(header_len + usize::try_from(stop - start)?, 0);
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut jpeg[header_len..])?;
        jpeg.extend([0xFF, 0xD9]);

        let options = DecoderOptions::default()
            .set_strict_mode(false)
            .set_max_width(usize::MAX)
            .set_max_height(usize::MAX)
            .jpeg_set_out_colorspace(ColorSpace::RGB);
        let pixels = JpegDecoder::new_with_options(ZCursor::new(&jpeg), options)
            .decode()
            .map_err(|error| anyhow!("Could not decode JPEG rows: {error:?}"))?;

        Pixels::from_raw(self.size[0], u32::from(height), 3, pixels)
    }
}

impl BandSource for JpegBands {
    fn size(&self) -> [u32; 2] {
        self.size
    }

    fn channels(&self) -> usize {
        3
    }

    fn band_rows(&self) -> u32 {
        self.band_rows
    }

    fn decode_rows(&self, rows: Range<u32>) -> Result<Pixels> {
        let bands = self.index.len();

        rows_from_bands(rows, self.band_rows, bands, self.context_bands, |range| {
            self.decode_bands(range)
        })
    }
}

/// MCU rows per band and restart intervals per band, when bands start on row
/// boundaries and stay short
fn band_layout(header: &JpegHeader) -> Option<(u32, u64)> {
    let interval = u64::from(header.restart_interval);
    let row = u64::from(header.mcus_per_row());

    if interval == 0 || row == 0 {
        return None;
    }

    // The fewest intervals that end exactly at the end of an MCU row
    let intervals = row / gcd(interval, row);
    let mcu_rows = intervals * interval / row;

    (mcu_rows <= MAX_BAND_MCU_ROWS).then_some((mcu_rows as u32, intervals))
}
