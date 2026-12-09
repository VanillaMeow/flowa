//! Byte offsets of the restart markers that start each independently decodable band

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use anyhow::{Result, ensure};

const BLOCK_BYTES: usize = 8 << 20;
const EOI: u8 = 0xD9;

/// Where each band's entropy-coded data begins in the file
pub(super) struct RestartIndex {
    starts: Vec<u64>,
    /// Where the last band's data ends, at the EOI marker or the end of the file
    end: u64,
}

impl RestartIndex {
    /// Scans the scan data from `data_start`, where every `intervals_per_band`
    /// restart intervals begin a band, expecting `bands` of them
    pub fn scan(
        path: &Path,
        data_start: u64,
        intervals_per_band: u64,
        bands: usize,
    ) -> Result<Self> {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(data_start))?;

        let mut scanner = Scanner {
            starts: vec![data_start],
            intervals: 0,
            intervals_per_band,
            bands,
            end: None,
        };
        let mut block = vec![0; BLOCK_BYTES];
        let mut offset = data_start;
        let mut carried_ff = false;

        while scanner.end.is_none() {
            let read = file.read(&mut block)?;
            if read == 0 {
                break;
            }

            carried_ff = scanner.block(&block[..read], offset, carried_ff)?;
            offset += read as u64;
        }

        ensure!(
            scanner.starts.len() == bands,
            "The JPEG has {} restart bands where its size needs {bands}",
            scanner.starts.len()
        );

        Ok(Self {
            starts: scanner.starts,
            end: scanner.end.unwrap_or(offset),
        })
    }

    pub fn len(&self) -> usize {
        self.starts.len()
    }

    /// The file bytes holding bands `first..end`, without the marker after the last one
    pub fn byte_range(&self, first: usize, end: usize) -> (u64, u64) {
        let stop = match self.starts.get(end) {
            Some(next) => next - 2,
            None => self.end,
        };

        (self.starts[first], stop)
    }
}

struct Scanner {
    starts: Vec<u64>,
    intervals: u64,
    intervals_per_band: u64,
    bands: usize,
    end: Option<u64>,
}

impl Scanner {
    /// Records markers in `block`, returning whether it ended on a marker's first byte
    fn block(&mut self, block: &[u8], offset: u64, carried_ff: bool) -> Result<bool> {
        if carried_ff && let Some(&code) = block.first() {
            self.marker(code, offset - 1)?;
        }

        for position in memchr::memchr_iter(0xFF, block) {
            let Some(&code) = block.get(position + 1) else {
                return Ok(true);
            };

            self.marker(code, offset + position as u64)?;

            if self.end.is_some() {
                break;
            }
        }

        Ok(false)
    }

    /// Handles the byte after a 0xFF found at `position`
    fn marker(&mut self, code: u8, position: u64) -> Result<()> {
        match code {
            // A stuffed zero byte, or a fill byte before the next marker
            0x00 | 0xFF => {}
            0xD0..=0xD7 => {
                self.intervals += 1;

                let starts_band =
                    self.intervals.is_multiple_of(self.intervals_per_band);
                if starts_band && self.starts.len() < self.bands {
                    self.starts.push(position + 2);
                }
            }
            EOI => self.end = Some(position),
            _ => anyhow::bail!("The JPEG has more than one scan"),
        }

        Ok(())
    }
}
