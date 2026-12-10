//! A PNG's compressed image data, decoded row by row from the start or from any
//! checkpoint taken along the way
//!
//! The image data is one zlib stream split across IDAT chunks. A checkpoint copies the
//! decompressor's state, the last 32 KiB it produced, which back-references may reach,
//! and the previous unfiltered row, so decoding can resume there later

use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use miniz_oxide::inflate::{
    TINFLStatus,
    core::{DecompressorOxide, decompress_with_limit, inflate_flags},
};

use super::rows::{RowFormat, unfilter};

/// Output kept for back-references; powers of two let the decompressor wrap around it
const RING_BYTES: usize = 1 << 20;
/// The farthest a deflate back-reference reaches
const WINDOW_BYTES: usize = 32 << 10;
const INPUT_BYTES: usize = 1 << 20;

/// Where each IDAT chunk's data sits in the file and in the joined stream
pub(super) struct IdatStream {
    file: File,
    /// Stream offset, file offset, and length of each chunk
    chunks: Vec<(u64, u64, u64)>,
    len: u64,
}

impl IdatStream {
    /// Lists the IDAT chunks by reading only chunk headers
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let mut reader = BufReader::with_capacity(1 << 16, file.try_clone()?);
        reader.seek(SeekFrom::Start(8))?;

        let mut chunks = Vec::new();
        let mut len = 0;
        let mut offset = 8_u64;

        loop {
            let mut header = [0; 8];
            if reader.read_exact(&mut header).is_err() {
                break;
            }

            let chunk_len = u64::from(u32::from_be_bytes([
                header[0], header[1], header[2], header[3],
            ]));
            let kind = &header[4..];

            if kind == b"IDAT" {
                chunks.push((len, offset + 8, chunk_len));
                len += chunk_len;
            } else if kind == b"IEND" {
                break;
            }

            // Skip the data and its checksum
            reader.seek_relative(i64::try_from(chunk_len + 4)?)?;
            offset += 8 + chunk_len + 4;
        }

        ensure!(!chunks.is_empty(), "The PNG has no image data");

        Ok(Self { file, chunks, len })
    }

    /// Copies stream bytes from `offset` into `buffer`, returning how many there were
    fn read(&self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        let mut index = self
            .chunks
            .partition_point(|&(start, _, _)| start <= offset)
            - 1;
        let mut offset = offset;
        let mut filled = 0;

        while filled < buffer.len() && index < self.chunks.len() {
            let (start, file_offset, len) = self.chunks[index];
            let skip = offset - start;
            let take = (len - skip).min((buffer.len() - filled) as u64) as usize;

            read_exact_at(
                &self.file,
                &mut buffer[filled..filled + take],
                file_offset + skip,
            )?;
            filled += take;
            offset += take as u64;
            index += 1;
        }

        Ok(filled)
    }
}

/// Everything needed to resume decoding at the start of `row`
pub(super) struct Checkpoint {
    pub row: u32,
    input_offset: u64,
    decompressor: Box<DecompressorOxide>,
    ring_position: usize,
    window: Vec<u8>,
    /// The unfiltered row above, which filters refer to
    previous: Vec<u8>,
}

impl Checkpoint {
    pub fn memory_bytes(&self) -> u64 {
        (size_of::<DecompressorOxide>() + self.window.len() + self.previous.len())
            as u64
    }
}

/// Decodes unfiltered rows one at a time
pub(super) struct RowDecoder<'a> {
    stream: &'a IdatStream,
    format: &'a RowFormat,
    decompressor: Box<DecompressorOxide>,
    finished: bool,

    input: Vec<u8>,
    input_start: usize,
    input_end: usize,
    /// The stream offset of `input[input_start]`
    input_offset: u64,

    ring: Vec<u8>,
    ring_position: usize,
    /// Bytes produced so far, which bounds how much of the ring is history
    produced: u64,
    pending_start: usize,
    pending_len: usize,

    /// The filter type byte followed by the row being assembled
    current: Vec<u8>,
    filled: usize,
    previous: Vec<u8>,
    row: u32,
}

impl<'a> RowDecoder<'a> {
    pub fn start(stream: &'a IdatStream, format: &'a RowFormat) -> Self {
        let raw = format.raw_row_bytes();

        Self {
            stream,
            format,
            decompressor: Box::default(),
            finished: false,
            input: vec![0; INPUT_BYTES],
            input_start: 0,
            input_end: 0,
            input_offset: 0,
            ring: vec![0; RING_BYTES],
            ring_position: 0,
            produced: 0,
            pending_start: 0,
            pending_len: 0,
            current: vec![0; raw + 1],
            filled: 0,
            previous: vec![0; raw],
            row: 0,
        }
    }

    pub fn resume(
        stream: &'a IdatStream,
        format: &'a RowFormat,
        checkpoint: &Checkpoint,
    ) -> Self {
        let mut decoder = Self::start(stream, format);
        decoder.decompressor = checkpoint.decompressor.clone();
        decoder.input_offset = checkpoint.input_offset;
        decoder.ring_position = checkpoint.ring_position;
        decoder.produced = checkpoint.window.len() as u64;
        decoder.previous.copy_from_slice(&checkpoint.previous);
        decoder.row = checkpoint.row;

        // Put the history back where the decompressor expects it, just behind the cursor
        for (back, &byte) in checkpoint.window.iter().rev().enumerate() {
            let position =
                (checkpoint.ring_position + RING_BYTES - 1 - back) % RING_BYTES;
            decoder.ring[position] = byte;
        }

        decoder
    }

    /// The row that `next_row` returns next
    pub fn row(&self) -> u32 {
        self.row
    }

    /// Captures the state at the start of the current row
    pub fn checkpoint(&self) -> Checkpoint {
        debug_assert!(self.filled == 0 && self.pending_len == 0);

        let window_len = (self.produced as usize).min(WINDOW_BYTES);
        let window = (0..window_len)
            .map(|index| {
                let position =
                    (self.ring_position + RING_BYTES - window_len + index) % RING_BYTES;
                self.ring[position]
            })
            .collect();

        Checkpoint {
            row: self.row,
            input_offset: self.input_offset + self.input_start as u64,
            decompressor: self.decompressor.clone(),
            ring_position: self.ring_position,
            window,
            previous: self.previous.clone(),
        }
    }

    /// Decodes the next row, stopping output at `boundary` rows so a checkpoint can be
    /// taken there
    pub fn next_row(&mut self, boundary: Option<u32>) -> Result<&[u8]> {
        ensure!(self.row < self.format.height, "Read past the last PNG row");

        while self.filled < self.current.len() {
            if self.pending_len > 0 {
                self.take_pending();
                continue;
            }

            self.inflate(boundary)?;
        }

        let filter = self.current[0];
        let distance = self.format.filter_distance();
        unfilter(filter, distance, &self.previous, &mut self.current[1..])?;

        self.previous.copy_from_slice(&self.current[1..]);
        self.filled = 0;
        self.row += 1;

        Ok(&self.previous)
    }

    /// Moves produced bytes into the row being assembled
    fn take_pending(&mut self) {
        let take = self.pending_len.min(self.current.len() - self.filled);
        let source = &self.ring[self.pending_start..self.pending_start + take];

        self.current[self.filled..self.filled + take].copy_from_slice(source);
        self.filled += take;
        self.pending_start += take;
        self.pending_len -= take;
    }

    /// Produces more bytes into the ring, never past the end of row `boundary`
    fn inflate(&mut self, boundary: Option<u32>) -> Result<()> {
        ensure!(!self.finished, "The PNG image data ended early");

        if self.input_start == self.input_end {
            self.refill()?;
        }

        // Stop at the boundary row, and at the end of the ring so output stays contiguous
        let row_bytes = self.current.len() as u64;
        let until_boundary = boundary
            .map(|row| u64::from(row) * row_bytes)
            .map_or(u64::MAX, |end| end.saturating_sub(self.stream_position()));
        let limit = (RING_BYTES - self.ring_position)
            .min(until_boundary.try_into().unwrap_or(usize::MAX));
        ensure!(limit > 0, "A PNG checkpoint was missed");

        let more_input = self.input_offset + (self.input_end as u64) < self.stream.len;
        let mut flags = inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER
            | inflate_flags::TINFL_FLAG_IGNORE_ADLER32;
        if more_input {
            flags |= inflate_flags::TINFL_FLAG_HAS_MORE_INPUT;
        }

        let (status, consumed, written) = decompress_with_limit(
            &mut self.decompressor,
            &self.input[self.input_start..self.input_end],
            &mut self.ring,
            self.ring_position,
            limit,
            flags,
        );

        self.input_start += consumed;
        self.pending_start = self.ring_position;
        self.pending_len = written;
        self.ring_position = (self.ring_position + written) % RING_BYTES;
        self.produced += written as u64;

        match status {
            TINFLStatus::Done => self.finished = true,
            TINFLStatus::HasMoreOutput => {}
            TINFLStatus::NeedsMoreInput => {
                ensure!(more_input, "The PNG image data ended early");
                self.refill()?;
            }
            failure => bail!("Could not decompress the PNG: {failure:?}"),
        }

        Ok(())
    }

    /// The offset in the decompressed stream that the next produced byte will have
    fn stream_position(&self) -> u64 {
        u64::from(self.row) * self.current.len() as u64
            + self.filled as u64
            + self.pending_len as u64
    }

    /// Keeps unread input and appends the next stream bytes after it
    fn refill(&mut self) -> Result<()> {
        self.input.copy_within(self.input_start..self.input_end, 0);
        self.input_offset += self.input_start as u64;
        self.input_end -= self.input_start;
        self.input_start = 0;

        let read_from = self.input_offset + self.input_end as u64;
        if read_from >= self.stream.len {
            return Ok(());
        }

        let read = self
            .stream
            .read(read_from, &mut self.input[self.input_end..])
            .context("Could not read the PNG image data")?;
        self.input_end += read;

        Ok(())
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset)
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
