//! Images too large to hold in memory, decoded band by band
//!
//! A band is a run of rows that decodes without the rows above it: the rows between
//! JPEG restart markers, a TIFF strip or row of tiles, or the PNG rows after a
//! decompressor checkpoint. Opening an image keeps a reduced copy in memory, which the
//! preview and coarse tiles come from, and finer tiles decode only the bands they span.
//! Pixels stay RGB unless the image has alpha

mod jpeg;
mod pixels;
mod png;
mod restart_index;
mod tiff;

use std::{
    collections::VecDeque,
    num::NonZero,
    ops::Range,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::Result;
use egui::ColorImage;
use image::{ImageFormat, RgbaImage};

use super::{
    Budget, Decoded, PREVIEW_EDGE, color::ColorConversion, color_image, frame_bytes,
    jpeg_header::JpegHeader, make_frame, size,
};
use crate::{
    services::{resize::Region, thumbnails::THUMBNAIL_SIZE},
    viewer::image_session::RegionSource,
};
use pixels::Pixels;

/// Full-resolution pixels one worker decodes at a time
const PIECE_BYTES: u64 = 32 << 20;
/// Tile rows kept regardless of the memory limit, so the rows on screen never evict
/// one another
const MIN_CACHED_BANDS: usize = 4;

/// Rows of an image that decode in bands, before color conversion
trait BandSource: Send + Sync {
    fn size(&self) -> [u32; 2];

    /// Three for RGB, four when the image has alpha
    fn channels(&self) -> usize;

    /// Rows that decode together, so reads are cheapest in whole bands
    fn band_rows(&self) -> u32;

    /// Decodes exactly `rows` at full resolution
    fn decode_rows(&self, rows: Range<u32>) -> Result<Pixels>;

    /// What the source keeps in memory to decode bands, such as checkpoints
    fn memory_bytes(&self) -> u64 {
        0
    }
}

/// What a file's header says about opening it in bands
struct Probe {
    /// What the usual decoder would allocate for the pixels
    bytes: u64,
    /// How to open the image, or `None` when its layout cannot be read in bands
    opener: Option<Opener>,
}

enum Opener {
    Jpeg(JpegHeader),
    Tiff(tiff::TiffLayout),
    Png,
}

impl Probe {
    /// Reads the header of an image that exceeds `budget`, or `None` when it fits or
    /// its format is not one that bands support
    fn oversized(
        path: &Path,
        format: Option<ImageFormat>,
        budget: Budget,
    ) -> Option<Self> {
        let probe = match format? {
            ImageFormat::Jpeg => jpeg::probe(path),
            ImageFormat::Tiff => tiff::probe(path),
            ImageFormat::Png => png::probe(path),
            _ => None,
        }?;

        (!budget.allows(probe.bytes)).then_some(probe)
    }
}

/// Opens an image whose pixels exceed `budget` band by band, or returns `None` when
/// the usual decoders should read it
pub(super) fn open(
    path: &Path,
    format: Option<ImageFormat>,
    budget: Budget,
) -> Result<Option<Decoded>> {
    let Some(probe) = Probe::oversized(path, format, budget) else {
        return Ok(None);
    };
    let opener = probe
        .opener
        .ok_or_else(|| budget.limit_error(probe.bytes))?;

    let decoded = match opener {
        Opener::Jpeg(header) => {
            let icc = header.icc.clone();
            BandedImage::open(jpeg::JpegBands::open(path, header)?, icc, budget)?
        }
        Opener::Tiff(layout) => {
            let icc = layout.icc.clone();
            BandedImage::open(tiff::TiffBands::open(path, layout), icc, budget)?
        }
        Opener::Png => png::open(path, budget)?,
    };

    Ok(Some(decoded))
}

/// Builds the filmstrip thumbnail of an image whose pixels exceed `budget`, or
/// returns `None` when the usual decoders should read it
pub(super) fn thumbnail(
    path: &Path,
    format: Option<ImageFormat>,
    budget: Budget,
) -> Result<Option<ColorImage>> {
    let Some(probe) = Probe::oversized(path, format, budget) else {
        return Ok(None);
    };
    let opener = probe
        .opener
        .ok_or_else(|| budget.limit_error(probe.bytes))?;

    let thumbnail = match opener {
        Opener::Jpeg(header) => {
            let icc = header.icc.clone();
            sampled_thumbnail(&jpeg::JpegBands::open(path, header)?, icc.as_deref())?
        }
        Opener::Tiff(layout) => {
            let icc = layout.icc.clone();
            sampled_thumbnail(&tiff::TiffBands::open(path, layout), icc.as_deref())?
        }
        Opener::Png => png::thumbnail(path)?,
    };

    Ok(Some(thumbnail))
}

/// Builds a thumbnail from one row of each of evenly spaced bands
fn sampled_thumbnail(
    source: &dyn BandSource,
    icc: Option<&[u8]>,
) -> Result<ColorImage> {
    let [width, height] = source.size();
    let thumbnail_size = size::shrink_to_fit(source.size(), THUMBNAIL_SIZE);

    // No more samples than bands, so no band decodes twice
    let bands = height.div_ceil(source.band_rows());
    let samples = thumbnail_size[1].min(bands).max(1);
    let mut rows = Pixels::new(width, samples, source.channels());
    let row_bytes = rows.row_bytes();

    fill_parallel(rows.data.chunks_mut(row_bytes).collect(), |sample, row| {
        let sample = u64::try_from(sample)?;
        let y = (sample * 2 + 1) * u64::from(height) / (u64::from(samples) * 2);
        let y = u32::try_from(y)?;

        row.copy_from_slice(&source.decode_rows(y..y + 1)?.data);
        Ok(())
    })?;

    let mut small = rows.downscale(None, thumbnail_size)?;
    small.convert_color(icc);

    Ok(color_image(&small.into_rgba()))
}

/// A huge image viewed through a reduced copy and bands decoded on demand
pub struct BandedImage {
    source: Box<dyn BandSource>,
    icc: Option<Vec<u8>>,
    /// The whole image shrunk by `pyramid_stride`, which coarse tiles are cut from
    pyramid: Pixels,
    pyramid_stride: u32,
    cache: Mutex<BandCache>,
}

impl BandedImage {
    /// Builds the reduced copy by decoding every band in parallel
    fn open(
        source: impl BandSource + 'static,
        icc: Option<Vec<u8>>,
        budget: Budget,
    ) -> Result<Decoded> {
        let stride = pyramid_stride(source.size(), source.channels(), budget.0 / 2);
        let rows = 0..source.size()[1];
        let pyramid = decode_band(&source, icc.as_deref(), rows, stride)?;

        Self::finish(Box::new(source), icc, pyramid, stride, budget)
    }

    /// Wraps a source and its reduced copy as a decoded image with a preview
    fn finish(
        source: Box<dyn BandSource>,
        icc: Option<Vec<u8>>,
        pyramid: Pixels,
        pyramid_stride: u32,
        budget: Budget,
    ) -> Result<Decoded> {
        let color = ColorConversion::new(icc.as_deref()).label;
        let preview_size =
            size::shrink_to_fit([pyramid.width, pyramid.height], [PREVIEW_EDGE; 2]);
        let preview = pyramid.downscale(None, preview_size)?.into_rgba();

        let image = Self {
            source,
            icc,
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

    fn read_pyramid(&self, region: Region, stride: u32) -> Result<Pixels> {
        let bounds = [self.pyramid.width, self.pyramid.height];
        let scaled = scale_region(region, self.pyramid_stride, bounds);
        let stride = stride / self.pyramid_stride;

        if stride == 1 {
            return Ok(self.pyramid.crop(scaled));
        }

        let size = [scaled.width, scaled.height].map(|edge| edge.div_ceil(stride));
        self.pyramid.downscale(Some(scaled), size)
    }

    /// Crops a region from the cached band of rows it spans
    fn read_band(&self, region: Region, stride: u32) -> Result<Pixels> {
        let band = self.band(region.y..region.y + region.height, stride)?;
        let first = region.x / stride;
        let end = (region.x + region.width).div_ceil(stride).min(band.width);

        Ok(band.crop_columns(first..end))
    }

    fn band(&self, rows: Range<u32>, stride: u32) -> Result<Arc<Pixels>> {
        let key = BandKey {
            rows: rows.clone(),
            stride,
        };

        if let Some(band) = self.lock_cache().get(&key) {
            return Ok(band);
        }

        // Decode outside the lock; tiles come from one worker, so nothing waits on it
        let band =
            decode_band(self.source.as_ref(), self.icc.as_deref(), rows, stride)?;
        let band = Arc::new(band);
        self.lock_cache().insert(key, Arc::clone(&band));

        Ok(band)
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, BandCache> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl RegionSource for BandedImage {
    fn size(&self) -> [u32; 2] {
        self.source.size()
    }

    /// The reduced copy plus the most that cached bands may hold
    fn memory_bytes(&self) -> u64 {
        self.pyramid.byte_len() + self.lock_cache().limit + self.source.memory_bytes()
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

        Ok(pixels.into_rgba())
    }
}

/// Decodes `rows` across the full width on every core, shrunk by `stride` and
/// converted to sRGB
fn decode_band(
    source: &dyn BandSource,
    icc: Option<&[u8]>,
    rows: Range<u32>,
    stride: u32,
) -> Result<Pixels> {
    let width = source.size()[0].div_ceil(stride);
    let row_count = rows.end - rows.start;
    let pieces = pieces(rows, piece_rows(source, row_count, stride), stride);

    let mut band = Pixels::new(width, row_count.div_ceil(stride), source.channels());
    let row_bytes = band.row_bytes();

    // Each piece fills the output rows its samples land in
    let mut outputs = Vec::with_capacity(pieces.len());
    let mut rest = band.data.as_mut_slice();
    for piece in &pieces {
        let output_rows = (piece.end - piece.start).div_ceil(stride) as usize;
        let (output, tail) = rest.split_at_mut(output_rows * row_bytes);

        outputs.push(output);
        rest = tail;
    }

    fill_parallel(outputs, |index, output| {
        let piece = pieces[index].clone();
        let pixels = source.decode_rows(piece.clone())?;

        let mut pixels = if stride == 1 {
            pixels
        } else {
            let output_rows = (piece.end - piece.start).div_ceil(stride);
            pixels.downscale(None, [width, output_rows])?
        };

        pixels.convert_color(icc);
        output.copy_from_slice(&pixels.data);
        Ok(())
    })?;

    Ok(band)
}

/// Splits `rows` at multiples of `piece_rows`, so pieces start on band boundaries
/// whenever `rows` starts on a whole sample
fn pieces(rows: Range<u32>, piece_rows: u32, stride: u32) -> Vec<Range<u32>> {
    let origin = if rows.start.is_multiple_of(stride) {
        0
    } else {
        rows.start
    };

    let mut pieces = Vec::new();
    let mut start = rows.start;
    while start < rows.end {
        let next_boundary = origin + ((start - origin) / piece_rows + 1) * piece_rows;
        let end = next_boundary.min(rows.end);

        pieces.push(start..end);
        start = end;
    }

    pieces
}

/// Rows each worker decodes at once: an even share within the memory per piece,
/// rounded to whole bands and whole samples
fn piece_rows(source: &dyn BandSource, rows: u32, stride: u32) -> u32 {
    let threads = thread::available_parallelism().map_or(1, NonZero::get) as u32;
    let row_bytes = u64::from(source.size()[0]) * source.channels() as u64;
    let memory_cap = (PIECE_BYTES / row_bytes).max(1) as u32;

    let band_rows = source.band_rows();
    let unit = band_rows / gcd(u64::from(band_rows), u64::from(stride)) as u32 * stride;

    rows.div_ceil(threads)
        .min(memory_cap)
        .max(1)
        .next_multiple_of(unit)
}

/// Decodes the bands covering `rows`, plus `context` bands on each side, and keeps
/// exactly `rows`; `decode` returns bands starting at the first one it is given
fn rows_from_bands(
    rows: Range<u32>,
    band_rows: u32,
    bands: usize,
    context: usize,
    decode: impl FnOnce(Range<usize>) -> Result<Pixels>,
) -> Result<Pixels> {
    let first = (rows.start / band_rows) as usize;
    let end = rows.end.div_ceil(band_rows) as usize;
    let decode_first = first.saturating_sub(context);
    let decode_end = (end + context).min(bands);

    let decoded = decode(decode_first..decode_end)?;
    let top = decode_first as u32 * band_rows;

    Ok(decoded.keep_rows(rows.start - top..rows.end - top))
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }

    a
}

/// The smallest power-of-two reduction whose pixels fit within `limit` bytes
fn pyramid_stride(size: [u32; 2], channels: usize, limit: u64) -> u32 {
    let mut stride = 2_u32;

    while stride < 1 << 12 {
        let [width, height] = size.map(|edge| u64::from(edge.div_ceil(stride)));
        if width * height * channels as u64 <= limit {
            break;
        }

        stride *= 2;
    }

    stride
}

/// Maps a full-resolution region onto an image shrunk by `stride`
fn scale_region(region: Region, stride: u32, bounds: [u32; 2]) -> Region {
    let x = region.x / stride;
    let y = region.y / stride;
    let end_x = (region.x + region.width).div_ceil(stride).min(bounds[0]);
    let end_y = (region.y + region.height).div_ceil(stride).min(bounds[1]);

    Region {
        x,
        y,
        width: end_x.saturating_sub(x).max(1),
        height: end_y.saturating_sub(y).max(1),
    }
}

/// Fills every chunk on a pool of threads, stopping at the first error
fn fill_parallel(
    chunks: Vec<&mut [u8]>,
    job: impl Fn(usize, &mut [u8]) -> Result<()> + Sync,
) -> Result<()> {
    let chunks = Mutex::new(chunks.into_iter().enumerate());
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
    entries: VecDeque<(BandKey, Arc<Pixels>)>,
    limit: u64,
}

impl BandCache {
    fn new(limit: u64) -> Self {
        Self {
            entries: VecDeque::new(),
            limit,
        }
    }

    fn get(&mut self, key: &BandKey) -> Option<Arc<Pixels>> {
        let position = self.entries.iter().position(|(cached, _)| cached == key)?;
        let entry = self.entries.remove(position)?;
        let band = Arc::clone(&entry.1);
        self.entries.push_back(entry);

        Some(band)
    }

    fn insert(&mut self, key: BandKey, band: Arc<Pixels>) {
        self.entries.push_back((key, band));

        while self.entries.len() > MIN_CACHED_BANDS && self.bytes() > self.limit {
            self.entries.pop_front();
        }
    }

    fn bytes(&self) -> u64 {
        self.entries.iter().map(|(_, band)| band.byte_len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::{BandCache, BandKey, Pixels, gcd, pyramid_stride};

    #[test]
    fn reductions_fit_their_share_of_the_limit() {
        assert_eq!(gcd(5710, 5710), 5710);
        assert_eq!(gcd(4, 10), 2);
        assert_eq!(pyramid_stride([45680, 28406], 3, 512 << 20), 4);
        assert_eq!(pyramid_stride([45680, 28406], 3, 2048 << 20), 2);
        assert_eq!(pyramid_stride([45680, 28406], 4, 1024 << 20), 4);
    }

    #[test]
    fn pieces_start_on_band_boundaries() {
        assert_eq!(
            super::pieces(7998..8600, 256, 2),
            [7998..8192, 8192..8448, 8448..8600]
        );
        assert_eq!(super::pieces(0..300, 256, 4), [0..256, 256..300]);

        // An odd start keeps whole samples by measuring pieces from the start
        assert_eq!(super::pieces(3..520, 256, 2), [3..259, 259..515, 515..520]);
    }

    #[test]
    fn the_band_cache_keeps_a_minimum_and_evicts_the_oldest() {
        let mut cache = BandCache::new(0);
        let key = |start| BandKey {
            rows: start..start + 1,
            stride: 1,
        };

        for start in 0..6 {
            let band = std::sync::Arc::new(Pixels::new(1, 1, 3));
            cache.insert(key(start), band);
        }

        assert_eq!(cache.entries.len(), super::MIN_CACHED_BANDS);
        assert!(cache.get(&key(0)).is_none());
        assert!(cache.get(&key(5)).is_some());
    }
}
