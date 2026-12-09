//! JPEG headers, read without loading the entropy-coded image data
//!
//! The image crate reads a whole JPEG into memory before reporting its size, so
//! oversized files are measured here first

use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use image::metadata::Orientation;

const SOI: u8 = 0xD8;
const SOS: u8 = 0xDA;
const DRI: u8 = 0xDD;
const APP1: u8 = 0xE1;
const APP2: u8 = 0xE2;

/// Headers past this size are not worth reading for a size check
const MAX_PREFIX: usize = 16 << 20;
const ICC_SIGNATURE: &[u8] = b"ICC_PROFILE\0";
const EXIF_SIGNATURE: &[u8] = b"Exif\0\0";

/// How the frame's DCT coefficients are coded
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coding {
    /// Baseline or extended sequential, coded in one top-to-bottom pass
    Sequential,
    Progressive,
    /// Lossless, hierarchical, or arithmetic coding
    Other,
}

pub struct JpegHeader {
    pub size: [u32; 2],
    pub coding: Coding,
    pub components: u8,
    /// The largest horizontal and vertical sampling factors, which set the MCU size
    pub max_sampling: [u8; 2],
    /// MCUs between restart markers, or zero without them
    pub restart_interval: u16,
    pub icc: Option<Vec<u8>>,
    pub orientation: Orientation,
    /// Every byte from SOI through the first SOS segment
    pub prefix: Vec<u8>,
    /// Where the frame height sits in `prefix`, so decoders can be given fewer rows
    pub height_offset: usize,
    /// The file offset where the first scan's entropy-coded data begins
    pub data_offset: u64,
}

impl JpegHeader {
    pub fn read(path: &Path) -> Result<Self> {
        let mut reader = BufReader::new(File::open(path)?);
        let mut prefix = vec![0; 2];
        reader.read_exact(&mut prefix)?;
        ensure!(prefix == [0xFF, SOI], "Not a JPEG file");

        let mut builder = HeaderBuilder::default();
        let mut offset = 2_u64;

        loop {
            ensure!(prefix.len() <= MAX_PREFIX, "The JPEG header is too large");

            let (marker, skipped) = next_marker(&mut reader)?;
            offset += skipped;
            let start = prefix.len();
            prefix.extend([0xFF, marker]);

            if is_standalone(marker) {
                continue;
            }

            let mut length_bytes = [0; 2];
            reader.read_exact(&mut length_bytes)?;
            let length = usize::from(u16::from_be_bytes(length_bytes));
            ensure!(length >= 2, "Invalid JPEG segment length");

            prefix.extend(length_bytes);
            let payload_start = prefix.len();
            prefix.resize(payload_start + length - 2, 0);
            reader.read_exact(&mut prefix[payload_start..])?;
            offset += length as u64;

            builder.segment(marker, start, &prefix[payload_start..])?;

            if marker == SOS {
                return builder.finish(prefix, offset);
            }
        }
    }

    /// Pixel rows covered by one row of MCUs
    pub fn mcu_height(&self) -> u32 {
        u32::from(self.max_sampling[1]) * 8
    }

    /// MCUs in one row across the image
    pub fn mcus_per_row(&self) -> u32 {
        self.size[0].div_ceil(u32::from(self.max_sampling[0]) * 8)
    }
}

/// Collects what the segments before the first scan describe
#[derive(Default)]
struct HeaderBuilder {
    frame: Option<Frame>,
    restart_interval: u16,
    icc_chunks: Vec<(u8, Vec<u8>)>,
    orientation: Option<Orientation>,
}

struct Frame {
    size: [u32; 2],
    coding: Coding,
    components: u8,
    max_sampling: [u8; 2],
    height_offset: usize,
}

impl HeaderBuilder {
    fn segment(&mut self, marker: u8, start: usize, payload: &[u8]) -> Result<()> {
        match marker {
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                ensure!(self.frame.is_none(), "The JPEG has more than one frame");
                self.frame = Some(Frame::parse(marker, start, payload)?);
            }
            DRI => {
                let interval = payload.get(..2).context("Invalid restart interval")?;
                self.restart_interval = u16::from_be_bytes([interval[0], interval[1]]);
            }
            APP1 if payload.starts_with(EXIF_SIGNATURE) => {
                self.orientation = exif_orientation(&payload[EXIF_SIGNATURE.len()..]);
            }
            APP2 if payload.starts_with(ICC_SIGNATURE) => {
                // Each chunk carries its sequence number and the chunk count
                let chunk = &payload[ICC_SIGNATURE.len()..];
                if let [sequence, _count, data @ ..] = chunk {
                    self.icc_chunks.push((*sequence, data.to_vec()));
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn finish(mut self, prefix: Vec<u8>, data_offset: u64) -> Result<JpegHeader> {
        let frame = self.frame.context("The JPEG has no frame header")?;

        self.icc_chunks.sort_by_key(|(sequence, _)| *sequence);
        let icc = (!self.icc_chunks.is_empty()).then(|| {
            self.icc_chunks
                .into_iter()
                .flat_map(|(_, data)| data)
                .collect()
        });

        Ok(JpegHeader {
            size: frame.size,
            coding: frame.coding,
            components: frame.components,
            max_sampling: frame.max_sampling,
            restart_interval: self.restart_interval,
            icc,
            orientation: self.orientation.unwrap_or(Orientation::NoTransforms),
            prefix,
            height_offset: frame.height_offset,
            data_offset,
        })
    }
}

impl Frame {
    fn parse(marker: u8, start: usize, payload: &[u8]) -> Result<Self> {
        let [
            _precision,
            height_hi,
            height_lo,
            width_hi,
            width_lo,
            components,
            rest @ ..,
        ] = payload
        else {
            bail!("Invalid JPEG frame header");
        };

        let coding = match marker {
            0xC0 | 0xC1 => Coding::Sequential,
            0xC2 => Coding::Progressive,
            _ => Coding::Other,
        };

        // Each component lists its id, its packed sampling factors, and its table
        let sampling = rest
            .as_chunks::<3>()
            .0
            .iter()
            .take(usize::from(*components))
            .map(|[_id, factors, _table]| [factors >> 4, factors & 0x0F]);
        let max_sampling = sampling.fold([1, 1], |max, factors| {
            [max[0].max(factors[0]), max[1].max(factors[1])]
        });

        Ok(Self {
            size: [
                u32::from(u16::from_be_bytes([*width_hi, *width_lo])),
                u32::from(u16::from_be_bytes([*height_hi, *height_lo])),
            ],
            coding,
            components: *components,
            max_sampling,
            // The marker, the length, and the precision byte come before the height
            height_offset: start + 5,
        })
    }
}

/// Reads the next marker code, skipping the fill bytes that may precede it, and
/// returns it with the number of bytes read
fn next_marker(reader: &mut impl Read) -> Result<(u8, u64)> {
    let mut byte = [0; 1];
    reader.read_exact(&mut byte)?;
    ensure!(byte[0] == 0xFF, "Invalid JPEG marker");

    let mut read = 1;
    while byte[0] == 0xFF {
        reader.read_exact(&mut byte)?;
        read += 1;
    }

    Ok((byte[0], read))
}

/// Markers that carry no length or payload
fn is_standalone(marker: u8) -> bool {
    matches!(marker, 0x01 | 0xD0..=0xD8)
}

fn exif_orientation(tiff: &[u8]) -> Option<Orientation> {
    let exif = exif::Reader::new().read_raw(tiff.to_vec()).ok()?;
    let field = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
    let value = field.value.get_uint(0)?;

    Orientation::from_exif(u8::try_from(value).ok()?)
}
