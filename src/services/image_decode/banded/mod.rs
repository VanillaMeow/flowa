//! JPEGs too large to hold in memory, decoded band by band at their restart markers
//!
//! Restart markers reset the entropy decoder, so the rows between two of them decode
//! on their own. One pass over the file finds where each band starts. Opening the
//! image decodes every band in parallel into a reduced copy kept in memory, and zoomed
//! tiles decode only the bands they cover

mod index;

use std::{
    collections::VecDeque,
    fs::File,
    io::{Read, Seek, SeekFrom},
    num::NonZero,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use egui::ColorImage;
use image::{
    RgbImage, RgbaImage, buffer::ConvertBuffer, imageops, metadata::Orientation,
};
use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
use zune_jpeg::JpegDecoder;

use super::{
    Budget, Decoded, PREVIEW_EDGE,
    color::ColorConversion,
    color_image,
    jpeg_header::{Coding, JpegHeader},
    make_frame,
    resize::{self, Region},
    size,
};
use crate::{
    services::thumbnails::THUMBNAIL_SIZE, viewer::image_session::RegionSource,
};
use index::RestartIndex;

/// Bands taller than this many MCU rows would make every tile decode far too much
const MAX_BAND_MCU_ROWS: u64 = 64;
/// Full-resolution pixels one worker decodes at a time
const PIECE_BYTES: u64 = 32 << 20;
/// Tile rows kept regardless of the memory limit, so the rows on screen never evict
/// one another
const MIN_CACHED_BANDS: usize = 4;

/// Whether `header` describes a JPEG that can be decoded band by band
pub(super) fn supports(header: &JpegHeader) -> bool {
    header.coding == Coding::Sequential
        && header.components == 3
        && header.orientation == Orientation::NoTransforms
        && !header.size.contains(&0)
        && band_layout(header).is_some()
}

/// Opens the image with a reduced copy that fits half of `budget`
pub(super) fn decode(
    path: &Path,
    header: JpegHeader,
    budget: Budget,
) -> Result<Decoded> {
    let color = ColorConversion::new(header.icc.as_deref()).label;
    let bands = JpegBands::open(path, header)?;

    let pyramid_stride = pyramid_stride(bands.size, budget.0 / 2);
    let pyramid = bands.band(0..bands.size[1], pyramid_stride)?;

    let preview_size =
        size::shrink_to_fit(pyramid.dimensions().into(), [PREVIEW_EDGE; 2]);
    let preview: RgbaImage =
        resize::downscale_rgb(&pyramid, None, preview_size)?.convert();

    let image = BandedJpeg {
        bands,
        pyramid,
        pyramid_stride,
        cache: Mutex::new(BandCache::new(budget.0 / 2)),
    };

    Ok(Decoded {
        frames: vec![make_frame(preview, Duration::ZERO)?],
        vector: None,
        regions: Some(Arc::new(image)),
        color,
    })
}

/// Builds a filmstrip thumbnail from one row of evenly spaced bands
pub(super) fn thumbnail(path: &Path, header: JpegHeader) -> Result<ColorImage> {
    let bands = JpegBands::open(path, header)?;
    let [width, height] = bands.size;
    let thumbnail_size = size::shrink_to_fit(bands.size, THUMBNAIL_SIZE);

    let samples = (thumbnail_size[1] * 2).min(height);
    let mut rows = RgbImage::new(width, samples);

    fill_parallel(&mut rows, width as usize * 3, |sample, row| {
        let sample = u64::try_from(sample)?;
        let y = (sample * 2 + 1) * u64::from(height) / (u64::from(samples) * 2);
        let y = u32::try_from(y)?;

        row.copy_from_slice(&bands.decode_rows(y..y + 1)?);
        Ok(())
    })?;

    let mut small = resize::downscale_rgb(&rows, None, thumbnail_size)?;
    ColorConversion::rgb(bands.icc.as_deref()).apply_raw(&mut small);

    Ok(color_image(&small.convert()))
}

/// A huge JPEG viewed through a reduced copy and bands decoded on demand
pub struct BandedJpeg {
    bands: JpegBands,
    /// The whole image shrunk by `pyramid_stride`, which coarse tiles are cut from
    pyramid: RgbImage,
    pyramid_stride: u32,
    cache: Mutex<BandCache>,
}

impl RegionSource for BandedJpeg {
    fn size(&self) -> [u32; 2] {
        self.bands.size
    }

    /// The reduced copy plus the most that cached bands may hold
    fn memory_bytes(&self) -> u64 {
        self.pyramid.as_raw().len() as u64 + self.lock_cache().limit
    }

    /// Reads in sRGB, from the reduced copy when it is detailed enough
    fn read(&self, origin: [u32; 2], size: [u32; 2], stride: u32) -> Result<RgbaImage> {
        let region = Region {
            x: origin[0],
            y: origin[1],
            width: size[0],
            height: size[1],
        };

        let pixels = if stride >= self.pyramid_stride {
            self.read_pyramid(region, stride)?
        } else {
            self.read_band(region, stride)?
        };

        Ok(pixels.convert())
    }
}

impl BandedJpeg {
    fn read_pyramid(&self, region: Region, stride: u32) -> Result<RgbImage> {
        let scaled =
            scale_region(region, self.pyramid_stride, self.pyramid.dimensions());
        let stride = stride / self.pyramid_stride;

        if stride == 1 {
            let crop = imageops::crop_imm(
                &self.pyramid,
                scaled.x,
                scaled.y,
                scaled.width,
                scaled.height,
            );
            return Ok(crop.to_image());
        }

        let size = [scaled.width, scaled.height].map(|edge| edge.div_ceil(stride));
        resize::downscale_rgb(&self.pyramid, Some(scaled), size)
    }

    /// Crops a region from the cached band of rows it spans
    fn read_band(&self, region: Region, stride: u32) -> Result<RgbImage> {
        let band = self.band(region.y..region.y + region.height, stride)?;
        let first = region.x / stride;
        let end = (region.x + region.width).div_ceil(stride).min(band.width());

        let crop =
            imageops::crop_imm(band.as_ref(), first, 0, end - first, band.height());
        Ok(crop.to_image())
    }

    fn band(&self, rows: Range<u32>, stride: u32) -> Result<Arc<RgbImage>> {
        let key = BandKey {
            rows: rows.clone(),
            stride,
        };

        if let Some(band) = self.lock_cache().get(&key) {
            return Ok(band);
        }

        // Decode outside the lock; tiles come from one worker, so nothing waits on it
        let band = Arc::new(self.bands.band(rows, stride)?);
        self.lock_cache().insert(key, Arc::clone(&band));

        Ok(band)
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, BandCache> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The file layout that lets any run of rows decode without the rows above it
struct JpegBands {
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
    icc: Option<Vec<u8>>,
}

impl JpegBands {
    fn open(path: &Path, header: JpegHeader) -> Result<Self> {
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
            icc: header.icc,
        })
    }

    /// Decodes `rows` across the full width, shrunk by `stride` and converted to sRGB
    fn band(&self, rows: Range<u32>, stride: u32) -> Result<RgbImage> {
        let width = self.size[0].div_ceil(stride);
        let height = rows.len().div_ceil(stride as usize);
        let piece_rows = self.piece_rows(rows.len() as u32, stride);

        let mut band = RgbImage::new(width, u32::try_from(height)?);
        let piece_bytes = (piece_rows / stride) as usize * width as usize * 3;

        fill_parallel(&mut band, piece_bytes, |piece, output| {
            let start = rows.start + u32::try_from(piece)? * piece_rows;
            let end = (start + piece_rows).min(rows.end);
            let pixels = self.decode_rows(start..end)?;

            let mut pixels = if stride == 1 {
                pixels
            } else {
                let size = [width, (end - start).div_ceil(stride)];
                resize::downscale_rgb(&pixels, None, size)?
            };

            ColorConversion::rgb(self.icc.as_deref()).apply_raw(&mut pixels);
            output.copy_from_slice(&pixels);
            Ok(())
        })?;

        Ok(band)
    }

    /// Rows each worker decodes at once: an even share, within the memory per piece
    fn piece_rows(&self, rows: u32, stride: u32) -> u32 {
        let threads = thread::available_parallelism().map_or(1, NonZero::get);
        let even_share = rows.div_ceil(threads as u32);
        let memory_cap = (PIECE_BYTES / (u64::from(self.size[0]) * 3)).max(1) as u32;

        even_share
            .min(memory_cap)
            .max(self.band_rows * 2)
            .next_multiple_of(stride)
    }

    /// Decodes exactly `rows` at full resolution
    fn decode_rows(&self, rows: Range<u32>) -> Result<RgbImage> {
        let first = (rows.start / self.band_rows) as usize;
        let end = rows.end.div_ceil(self.band_rows) as usize;
        let decode_first = first.saturating_sub(self.context_bands);
        let decode_end = (end + self.context_bands).min(self.index.len());

        let decoded = self.decode_bands(decode_first..decode_end)?;
        let row_bytes = self.size[0] as usize * 3;
        let skip = (rows.start - decode_first as u32 * self.band_rows) as usize;
        let mut kept = decoded.into_raw();
        kept.truncate((skip + rows.len()) * row_bytes);
        kept.drain(..skip * row_bytes);

        RgbImage::from_raw(self.size[0], rows.len() as u32, kept)
            .context("Invalid JPEG band size")
    }

    /// Decodes whole bands by giving the decoder the headers and only their data
    fn decode_bands(&self, bands: Range<usize>) -> Result<RgbImage> {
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

        RgbImage::from_raw(self.size[0], u32::from(height), pixels)
            .context("The JPEG decoder returned an unexpected size")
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

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }

    a
}

/// The smallest power-of-two reduction whose RGB pixels fit within `limit` bytes
fn pyramid_stride(size: [u32; 2], limit: u64) -> u32 {
    let mut stride = 2_u32;

    while stride < 1 << 12 {
        let [width, height] = size.map(|edge| u64::from(edge.div_ceil(stride)));
        if width * height * 3 <= limit {
            break;
        }

        stride *= 2;
    }

    stride
}

/// Maps a full-resolution region onto an image shrunk by `stride`
fn scale_region(region: Region, stride: u32, bounds: (u32, u32)) -> Region {
    let x = region.x / stride;
    let y = region.y / stride;
    let end_x = (region.x + region.width).div_ceil(stride).min(bounds.0);
    let end_y = (region.y + region.height).div_ceil(stride).min(bounds.1);

    Region {
        x,
        y,
        width: end_x.saturating_sub(x).max(1),
        height: end_y.saturating_sub(y).max(1),
    }
}

/// Fills `buffer` in chunks of `chunk_len` bytes on every core, stopping at the
/// first error
fn fill_parallel(
    buffer: &mut [u8],
    chunk_len: usize,
    job: impl Fn(usize, &mut [u8]) -> Result<()> + Sync,
) -> Result<()> {
    let chunks = Mutex::new(buffer.chunks_mut(chunk_len.max(1)).enumerate());
    let failed = AtomicBool::new(false);
    let threads = thread::available_parallelism().map_or(1, NonZero::get);

    let next_chunk = || {
        chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .next()
    };
    let work = || -> Result<()> {
        while !failed.load(Ordering::Relaxed) {
            let Some((index, chunk)) = next_chunk() else {
                break;
            };

            if let Err(error) = job(index, chunk) {
                failed.store(true, Ordering::Relaxed);
                return Err(error);
            }
        }

        Ok(())
    };

    thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();

        workers.into_iter().try_for_each(|worker| {
            worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    })
}

#[derive(Clone, PartialEq, Eq)]
struct BandKey {
    rows: Range<u32>,
    stride: u32,
}

/// Recently read bands, oldest first
struct BandCache {
    entries: VecDeque<(BandKey, Arc<RgbImage>)>,
    limit: u64,
}

impl BandCache {
    fn new(limit: u64) -> Self {
        Self {
            entries: VecDeque::new(),
            limit,
        }
    }

    fn get(&mut self, key: &BandKey) -> Option<Arc<RgbImage>> {
        let position = self.entries.iter().position(|(cached, _)| cached == key)?;
        let entry = self.entries.remove(position)?;
        let band = Arc::clone(&entry.1);
        self.entries.push_back(entry);

        Some(band)
    }

    fn insert(&mut self, key: BandKey, band: Arc<RgbImage>) {
        self.entries.push_back((key, band));

        while self.entries.len() > MIN_CACHED_BANDS && self.bytes() > self.limit {
            self.entries.pop_front();
        }
    }

    fn bytes(&self) -> u64 {
        self.entries
            .iter()
            .map(|(_, band)| band.as_raw().len() as u64)
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::{BandCache, BandKey, gcd, pyramid_stride};

    #[test]
    fn bands_cover_whole_rows_of_restart_intervals() {
        assert_eq!(gcd(5710, 5710), 5710);
        assert_eq!(gcd(4, 10), 2);
        assert_eq!(pyramid_stride([45680, 28406], 512 << 20), 4);
        assert_eq!(pyramid_stride([45680, 28406], 2048 << 20), 2);
    }

    #[test]
    fn the_band_cache_keeps_a_minimum_and_evicts_the_oldest() {
        let mut cache = BandCache::new(0);
        let key = |start| BandKey {
            rows: start..start + 1,
            stride: 1,
        };

        for start in 0..6 {
            let band = std::sync::Arc::new(image::RgbImage::new(1, 1));
            cache.insert(key(start), band);
        }

        assert_eq!(cache.entries.len(), super::MIN_CACHED_BANDS);
        assert!(cache.get(&key(0)).is_none());
        assert!(cache.get(&key(5)).is_some());
    }
}
