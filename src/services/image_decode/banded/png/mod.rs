//! PNGs too large to hold in memory, decoded once and then resumed from checkpoints
//!
//! PNG image data is one compressed stream, so no band decodes on its own. One pass
//! decodes it on this thread and checkpoints the decompressor at the start of every
//! band, while workers shrink each band into the reduced copy. Zoomed tiles resume
//! from the checkpoint at the start of their band, so nothing is written to disk

mod rows;
mod stream;

use std::{
    fs::File,
    io::BufReader,
    num::NonZero,
    ops::Range,
    path::Path,
    sync::{Mutex, mpsc},
    thread,
};

use anyhow::{Context, Result, anyhow};
use egui::ColorImage;

use super::{BandSource, BandedImage, Opener, Probe, pixels::Pixels, pyramid_stride};
use crate::services::{
    image_decode::{Budget, Decoded, color_image, size},
    thumbnails::THUMBNAIL_SIZE,
};
use rows::RowFormat;
use stream::{Checkpoint, IdatStream, RowDecoder};

/// Unfiltered bytes per band, which sets how far a tile may decode beyond its rows
/// and how many checkpoints the image keeps
const BAND_BYTES: usize = 16 << 20;

/// Raw rows of one band, sent from the decoding thread to a worker
struct RawBand {
    index: usize,
    rows: u32,
    data: Vec<u8>,
}

pub(super) fn probe(path: &Path) -> Option<Probe> {
    let reader = read_info(path).ok()?;
    let info = reader.info();

    // Animations keep the usual decoder and its frame limits
    if info.animation_control.is_some() {
        return None;
    }

    // The usual decoder keeps one byte per sample, or two at 16 bits
    let bytes = info.raw_row_length() as u64 * u64::from(info.height);

    Some(Probe {
        bytes,
        opener: (!info.interlaced).then_some(Opener::Png),
    })
}

/// Decodes the PNG once into a reduced copy that fits half of `budget`, keeping a
/// checkpoint at the start of every band
pub(super) fn open(path: &Path, budget: Budget) -> Result<Decoded> {
    let (format, icc) = read_format(path)?;
    let stream = IdatStream::open(path)?;
    let size = [format.width, format.height];

    let stride = pyramid_stride(size, format.channels, budget.0 / 2);
    let band_rows = band_rows(format.raw_row_bytes(), stride);

    let mut pyramid = Pixels::new(
        size[0].div_ceil(stride),
        size[1].div_ceil(stride),
        format.channels,
    );
    let pyramid_width = pyramid.width;
    let pyramid_band_bytes = (band_rows / stride) as usize * pyramid.row_bytes();
    let slots: Mutex<Vec<Option<&mut [u8]>>> = Mutex::new(
        pyramid
            .data
            .chunks_mut(pyramid_band_bytes)
            .map(Some)
            .collect(),
    );

    // Workers convert each band and shrink it into its slot of the reduced copy
    let finish_band = |band: RawBand| -> Result<()> {
        let pixels = convert_rows(&format, &band.data, band.rows);
        let small_size = [pyramid_width, band.rows.div_ceil(stride)];
        let mut small = pixels.downscale(None, small_size)?;
        small.convert_color(icc.as_deref());

        let slot = slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[band.index]
            .take()
            .context("A band was decoded twice")?;
        slot.copy_from_slice(&small.data);

        Ok(())
    };

    let checkpoints = decode_in_bands(&stream, &format, band_rows, finish_band)?;
    drop(slots);

    let source = PngBands {
        stream,
        format,
        band_rows,
        checkpoints,
    };
    BandedImage::finish(Box::new(source), icc, pyramid, stride, budget)
}

/// Builds a filmstrip thumbnail from evenly spaced rows, decoding the whole stream
pub(super) fn thumbnail(path: &Path) -> Result<ColorImage> {
    let (format, icc) = read_format(path)?;
    let stream = IdatStream::open(path)?;
    let [width, height] = [format.width, format.height];
    let thumbnail_size = size::shrink_to_fit([width, height], THUMBNAIL_SIZE);

    let samples = (thumbnail_size[1] * 2).min(height);
    let mut sampled = Pixels::new(width, samples, format.channels);
    let row_bytes = sampled.row_bytes();
    let mut decoder = RowDecoder::start(&stream, &format);

    for sample in 0..samples {
        let row =
            (u64::from(sample) * 2 + 1) * u64::from(height) / (u64::from(samples) * 2);

        while u64::from(decoder.row()) < row {
            decoder.next_row(None)?;
        }

        let start = sample as usize * row_bytes;
        let raw = decoder.next_row(None)?;
        format.convert(raw, &mut sampled.data[start..start + row_bytes]);
    }

    let mut small = sampled.downscale(None, thumbnail_size)?;
    small.convert_color(icc.as_deref());

    Ok(color_image(&small.into_rgba()))
}

/// Decodes on this thread, checkpointing at each band, while workers finish bands
fn decode_in_bands(
    stream: &IdatStream,
    format: &RowFormat,
    band_rows: u32,
    finish_band: impl Fn(RawBand) -> Result<()> + Sync,
) -> Result<Vec<Checkpoint>> {
    let threads = thread::available_parallelism().map_or(1, NonZero::get);
    let (sender, receiver) = mpsc::sync_channel::<RawBand>(threads);
    let receiver = Mutex::new(receiver);

    let work = || -> Result<()> {
        loop {
            let message = receiver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv();
            let Ok(band) = message else {
                return Ok(());
            };

            finish_band(band)?;
        }
    };

    thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        let decoded = decode_bands(stream, format, band_rows, |band| {
            sender
                .send(band)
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
    stream: &IdatStream,
    format: &RowFormat,
    band_rows: u32,
    mut emit: impl FnMut(RawBand) -> Result<()>,
) -> Result<Vec<Checkpoint>> {
    let height = format.height;
    let raw_bytes = format.raw_row_bytes();
    let mut decoder = RowDecoder::start(stream, format);
    let mut checkpoints = Vec::new();

    for (index, top) in (0..height).step_by(band_rows as usize).enumerate() {
        checkpoints.push(decoder.checkpoint());

        // Output stops at the next band so its checkpoint lands on a row boundary
        let bottom = (top + band_rows).min(height);
        let boundary = (bottom < height).then_some(bottom);
        let mut data = vec![0; (bottom - top) as usize * raw_bytes];

        for row in data.chunks_exact_mut(raw_bytes) {
            row.copy_from_slice(decoder.next_row(boundary)?);
        }

        emit(RawBand {
            index,
            rows: bottom - top,
            data,
        })?;
    }

    Ok(checkpoints)
}

/// Rows per band: a power of two near `BAND_BYTES`, and at least one sample of the
/// reduced copy
fn band_rows(raw_row_bytes: usize, stride: u32) -> u32 {
    let rows = (BAND_BYTES / raw_row_bytes.max(1)).clamp(8, 1024) as u32;

    rows.next_power_of_two().max(stride)
}

fn convert_rows(format: &RowFormat, raw: &[u8], rows: u32) -> Pixels {
    let mut pixels = Pixels::new(format.width, rows, format.channels);
    let output_bytes = pixels.row_bytes();
    let raw_rows = raw.chunks_exact(format.raw_row_bytes());

    for (raw_row, output) in raw_rows.zip(pixels.data.chunks_exact_mut(output_bytes)) {
        format.convert(raw_row, output);
    }

    pixels
}

/// The PNG's image data and the checkpoints that let any band decode on demand
struct PngBands {
    stream: IdatStream,
    format: RowFormat,
    band_rows: u32,
    checkpoints: Vec<Checkpoint>,
}

impl BandSource for PngBands {
    fn size(&self) -> [u32; 2] {
        [self.format.width, self.format.height]
    }

    fn channels(&self) -> usize {
        self.format.channels
    }

    fn band_rows(&self) -> u32 {
        self.band_rows
    }

    fn memory_bytes(&self) -> u64 {
        self.checkpoints.iter().map(Checkpoint::memory_bytes).sum()
    }

    /// Resumes at the checkpoint of the band holding the first row
    fn decode_rows(&self, rows: Range<u32>) -> Result<Pixels> {
        let checkpoint = &self.checkpoints[(rows.start / self.band_rows) as usize];
        let mut decoder = RowDecoder::resume(&self.stream, &self.format, checkpoint);

        while decoder.row() < rows.start {
            decoder.next_row(None)?;
        }

        let mut pixels = Pixels::new(
            self.format.width,
            rows.end - rows.start,
            self.format.channels,
        );
        let output_bytes = pixels.row_bytes();

        for output in pixels.data.chunks_exact_mut(output_bytes) {
            let raw = decoder.next_row(None)?;
            self.format.convert(raw, output);
        }

        Ok(pixels)
    }
}

fn read_format(path: &Path) -> Result<(RowFormat, Option<Vec<u8>>)> {
    let reader = read_info(path)?;
    let info = reader.info();
    let icc = info.icc_profile.as_ref().map(|profile| profile.to_vec());

    Ok((RowFormat::new(info), icc))
}

fn read_info(path: &Path) -> Result<png::Reader<BufReader<File>>> {
    let file = BufReader::new(File::open(path)?);
    let decoder =
        png::Decoder::new_with_limits(file, png::Limits { bytes: usize::MAX });

    Ok(decoder.read_info()?)
}
