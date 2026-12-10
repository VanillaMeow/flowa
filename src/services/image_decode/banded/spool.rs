//! Bands that a streaming decoder cannot revisit, kept QOI-compressed on disk
//!
//! The file is created unnamed or already deleted, so the system frees it when the
//! image is dropped, even after a crash

use std::{fs::File, io, ops::Range, path::PathBuf, sync::Mutex};

use anyhow::{Context, Result, ensure};

use super::{BandSource, pixels::Pixels, rows_from_bands};

/// Writes encoded bands at increasing offsets from any number of threads
pub(super) struct SpoolWriter {
    file: File,
    end: Mutex<u64>,
    /// The byte range of each band, filled in as bands finish in any order
    ranges: Mutex<Vec<Option<(u64, usize)>>>,
}

impl SpoolWriter {
    pub fn create(bands: usize) -> Result<Self> {
        let directory = spool_directory();
        std::fs::create_dir_all(&directory)?;

        let file = tempfile::tempfile_in(&directory).with_context(|| {
            format!("Could not create a cache file in {}", directory.display())
        })?;

        Ok(Self {
            file,
            end: Mutex::new(0),
            ranges: Mutex::new(vec![None; bands]),
        })
    }

    pub fn write(&self, band: usize, pixels: &Pixels) -> Result<()> {
        let encoded = qoi::encode_to_vec(&pixels.data, pixels.width, pixels.height)?;

        // Reserve the bytes first so threads write side by side without waiting
        let offset = {
            let mut end = lock(&self.end);
            let offset = *end;
            *end += encoded.len() as u64;
            offset
        };

        write_all_at(&self.file, &encoded, offset)?;
        lock(&self.ranges)[band] = Some((offset, encoded.len()));

        Ok(())
    }

    pub fn finish(
        self,
        size: [u32; 2],
        channels: usize,
        band_rows: u32,
    ) -> Result<SpooledBands> {
        let ranges = self
            .ranges
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .context("A band was never written to the cache")?;

        Ok(SpooledBands {
            file: self.file,
            size,
            channels,
            band_rows,
            ranges,
        })
    }
}

pub(super) struct SpooledBands {
    file: File,
    size: [u32; 2],
    channels: usize,
    band_rows: u32,
    ranges: Vec<(u64, usize)>,
}

impl SpooledBands {
    fn decode_bands(&self, bands: Range<usize>) -> Result<Pixels> {
        let mut data = Vec::new();
        let mut encoded = Vec::new();

        for &(offset, len) in &self.ranges[bands.clone()] {
            encoded.resize(len, 0);
            read_exact_at(&self.file, &mut encoded, offset)?;

            let (header, decoded) = qoi::decode_to_vec(&encoded)?;
            ensure!(
                usize::from(header.channels.as_u8()) == self.channels,
                "The cache file holds the wrong pixel format"
            );
            data.extend_from_slice(&decoded);
        }

        let height = (data.len() / (self.size[0] as usize * self.channels)) as u32;
        Pixels::from_raw(self.size[0], height, self.channels, data)
    }
}

impl BandSource for SpooledBands {
    fn size(&self) -> [u32; 2] {
        self.size
    }

    fn channels(&self) -> usize {
        self.channels
    }

    fn band_rows(&self) -> u32 {
        self.band_rows
    }

    fn decode_rows(&self, rows: Range<u32>) -> Result<Pixels> {
        rows_from_bands(rows, self.band_rows, self.ranges.len(), 0, |bands| {
            self.decode_bands(bands)
        })
    }
}

/// The user cache folder, rather than a temporary folder that may live in memory
fn spool_directory() -> PathBuf {
    directories::ProjectDirs::from("", "", "flowa")
        .map(|directories| directories.cache_dir().join("bands"))
        .unwrap_or_else(|| std::env::temp_dir().join("flowa-bands"))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(unix)]
fn read_exact_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset)
}

#[cfg(unix)]
fn write_all_at(file: &File, buffer: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buffer, offset)
}

#[cfg(windows)]
fn read_exact_at(
    file: &File,
    mut buffer: &mut [u8],
    mut offset: u64,
) -> io::Result<()> {
    use std::os::windows::fs::FileExt;

    while !buffer.is_empty() {
        let read = file.seek_read(buffer, offset)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }

        buffer = &mut buffer[read..];
        offset += read as u64;
    }

    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buffer: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;

    while !buffer.is_empty() {
        let written = file.seek_write(buffer, offset)?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }

        buffer = &buffer[written..];
        offset += written as u64;
    }

    Ok(())
}
