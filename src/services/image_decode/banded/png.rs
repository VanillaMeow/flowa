//! PNGs too large to hold in memory, read in one streaming pass
//!
//! PNG data is one compressed stream, so no band can be decoded alone. The pass hands
//! each band to worker threads, which shrink it into the reduced copy and spool it to
//! disk for zoomed tiles, while this thread keeps decoding

use std::{
    fs::File,
    io::BufReader,
    num::NonZero,
    path::Path,
    sync::{Mutex, mpsc},
    thread,
};

use anyhow::{Context, Result, anyhow};
use egui::ColorImage;
use png::{ColorType, Transformations};

use super::{
    BandedImage, Opener, Probe,
    pixels::{Pixels, expand_gray},
    pyramid_stride,
    spool::SpoolWriter,
};
use crate::services::{
    image_decode::{Budget, Decoded, color_image, size},
    thumbnails::THUMBNAIL_SIZE,
};

type PngReader = png::Reader<BufReader<File>>;

/// Uncompressed bytes per spooled band, large enough to compress well and small
/// enough that a tile decodes little beyond what it shows
const SPOOL_BAND_BYTES: u64 = 16 << 20;

pub(super) fn probe(path: &Path) -> Option<Probe> {
    let reader = read_info(path).ok()?;
    let info = reader.info();

    // Animations keep the usual decoder and its frame limits
    if info.animation_control.is_some() {
        return None;
    }

    Some(Probe {
        size: [info.width, info.height],
        opener: (!info.interlaced).then_some(Opener::Png),
    })
}

/// Streams the PNG into a reduced copy that fits half of `budget` and a spool of
/// full-resolution bands
pub(super) fn open(path: &Path, budget: Budget) -> Result<Decoded> {
    let mut rows = PngRows::open(path)?;
    let size = rows.size;
    let channels = rows.channels;
    let icc = rows.icc.clone();

    let stride = pyramid_stride(size, channels, budget.0 / 2);
    let band_rows = spool_band_rows(size[0], channels, stride);
    let spool = SpoolWriter::create(size[1].div_ceil(band_rows) as usize)?;

    let mut pyramid =
        Pixels::new(size[0].div_ceil(stride), size[1].div_ceil(stride), channels);
    let pyramid_band_bytes = (band_rows / stride) as usize * pyramid.row_bytes();
    let pyramid_width = pyramid.width;
    let slots: Mutex<Vec<Option<&mut [u8]>>> = Mutex::new(
        pyramid
            .data
            .chunks_mut(pyramid_band_bytes)
            .map(Some)
            .collect(),
    );

    // Each band is spooled as is and shrunk into its slot of the reduced copy
    let finish_band = |index: usize, band: Pixels| -> Result<()> {
        spool.write(index, &band)?;

        let small_size = [pyramid_width, band.height.div_ceil(stride)];
        let mut small = band.downscale(None, small_size)?;
        small.convert_color(icc.as_deref());

        let slot = slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[index]
            .take()
            .context("A band was decoded twice")?;
        slot.copy_from_slice(&small.data);

        Ok(())
    };

    stream_bands(&mut rows, band_rows, finish_band)?;
    drop(slots);

    let source = spool.finish(size, channels, band_rows)?;
    BandedImage::finish(Box::new(source), icc, pyramid, stride, budget)
}

/// Builds a filmstrip thumbnail from evenly spaced rows, decoding the whole stream
pub(super) fn thumbnail(path: &Path) -> Result<ColorImage> {
    let mut rows = PngRows::open(path)?;
    let [width, height] = rows.size;
    let thumbnail_size = size::shrink_to_fit(rows.size, THUMBNAIL_SIZE);

    let samples = (thumbnail_size[1] * 2).min(height);
    let mut sampled = Pixels::new(width, samples, rows.channels);
    let mut scratch = vec![0; sampled.row_bytes()];
    let row_bytes = sampled.row_bytes();

    let mut next = 0;
    for y in 0..height {
        let sample_row =
            (u64::from(next) * 2 + 1) * u64::from(height) / (u64::from(samples) * 2);

        if next < samples && u64::from(y) == sample_row {
            let start = next as usize * row_bytes;
            rows.read_into(&mut sampled.data[start..start + row_bytes])?;
            next += 1;
        } else {
            rows.read_into(&mut scratch)?;
        }
    }

    let mut small = sampled.downscale(None, thumbnail_size)?;
    small.convert_color(rows.icc.as_deref());

    Ok(color_image(&small.into_rgba()))
}

/// Decodes rows on this thread and finishes each band on a pool of workers
fn stream_bands(
    rows: &mut PngRows,
    band_rows: u32,
    finish_band: impl Fn(usize, Pixels) -> Result<()> + Sync,
) -> Result<()> {
    let threads = thread::available_parallelism().map_or(1, NonZero::get);
    let (sender, receiver) = mpsc::sync_channel::<(usize, Pixels)>(threads);
    let receiver = Mutex::new(receiver);

    let work = || -> Result<()> {
        loop {
            let message = receiver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv();
            let Ok((index, band)) = message else {
                return Ok(());
            };

            finish_band(index, band)?;
        }
    };

    thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        let decoded = decode_bands(rows, band_rows, |index, band| {
            sender
                .send((index, band))
                .map_err(|_| anyhow!("The band workers stopped"))
        });

        // Closing the channel lets the workers finish the queued bands and stop
        drop(sender);
        let finished = workers.into_iter().try_for_each(|worker| {
            worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        });

        finished.and(decoded)
    })
}

fn decode_bands(
    rows: &mut PngRows,
    band_rows: u32,
    mut emit: impl FnMut(usize, Pixels) -> Result<()>,
) -> Result<()> {
    let [width, height] = rows.size;

    for (index, top) in (0..height).step_by(band_rows as usize).enumerate() {
        let mut band = Pixels::new(width, band_rows.min(height - top), rows.channels);
        let row_bytes = band.row_bytes();

        for row in band.data.chunks_exact_mut(row_bytes) {
            rows.read_into(row)?;
        }

        emit(index, band)?;
    }

    Ok(())
}

/// Rows per spooled band, a multiple of the reduced copy's stride
fn spool_band_rows(width: u32, channels: usize, stride: u32) -> u32 {
    let row_bytes = u64::from(width) * channels as u64;
    let rows = (SPOOL_BAND_BYTES / row_bytes).clamp(16, 1024) as u32;

    rows.next_multiple_of(stride)
}

/// Rows of a non-interlaced PNG as 8-bit RGB, or RGBA when it has alpha
struct PngRows {
    reader: PngReader,
    size: [u32; 2],
    channels: usize,
    gray: bool,
    icc: Option<Vec<u8>>,
    /// Gray rows before they expand to RGB
    scratch: Vec<u8>,
}

impl PngRows {
    fn open(path: &Path) -> Result<Self> {
        let reader = read_info(path)?;
        let info = reader.info();
        let (color, _) = reader.output_color_type();

        let size = [info.width, info.height];
        let icc = info.icc_profile.as_ref().map(|profile| profile.to_vec());
        let gray = matches!(color, ColorType::Grayscale | ColorType::GrayscaleAlpha);
        let channels = match color {
            ColorType::Rgba | ColorType::GrayscaleAlpha => 4,
            _ => 3,
        };
        let line = reader
            .output_line_size(size[0])
            .context("The PNG rows are too large")?;

        Ok(Self {
            reader,
            size,
            channels,
            gray,
            icc,
            scratch: vec![0; line],
        })
    }

    fn read_into(&mut self, output: &mut [u8]) -> Result<()> {
        if !self.gray {
            self.reader
                .read_row(output)?
                .context("The PNG ended early")?;
            return Ok(());
        }

        self.reader
            .read_row(&mut self.scratch)?
            .context("The PNG ended early")?;
        output.copy_from_slice(&expand_gray(&self.scratch, self.channels == 4));

        Ok(())
    }
}

fn read_info(path: &Path) -> Result<PngReader> {
    let file = BufReader::with_capacity(1 << 20, File::open(path)?);
    let mut decoder =
        png::Decoder::new_with_limits(file, png::Limits { bytes: usize::MAX });
    decoder.set_transformations(Transformations::normalize_to_color8());

    Ok(decoder.read_info()?)
}
