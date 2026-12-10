//! Packed 8-bit pixels with three channels, or four only when the image has alpha

use std::ops::Range;

use anyhow::{Result, ensure};
use image::RgbaImage;

use super::super::{color::ColorConversion, resize};
use crate::services::resize::Region;

pub(in crate::services::image_decode) struct Pixels {
    pub width: u32,
    pub height: u32,
    /// Three for RGB, four for straight-alpha RGBA
    pub channels: usize,
    pub data: Vec<u8>,
}

impl Pixels {
    pub fn new(width: u32, height: u32, channels: usize) -> Self {
        let len = width as usize * height as usize * channels;

        Self {
            width,
            height,
            channels,
            data: vec![0; len],
        }
    }

    pub fn from_raw(
        width: u32,
        height: u32,
        channels: usize,
        data: Vec<u8>,
    ) -> Result<Self> {
        ensure!(
            data.len() == width as usize * height as usize * channels,
            "Decoded {} bytes for {width} × {height} pixels",
            data.len()
        );

        Ok(Self {
            width,
            height,
            channels,
            data,
        })
    }

    pub fn row_bytes(&self) -> usize {
        self.width as usize * self.channels
    }

    pub fn byte_len(&self) -> u64 {
        self.data.len() as u64
    }

    /// Keeps only `rows`, reusing the buffer
    pub fn keep_rows(mut self, rows: Range<u32>) -> Self {
        let row_bytes = self.row_bytes();

        self.data.truncate(rows.end as usize * row_bytes);
        self.data.drain(..rows.start as usize * row_bytes);
        self.height = rows.end - rows.start;

        self
    }

    /// Copies the columns `columns` of every row
    pub fn crop_columns(&self, columns: Range<u32>) -> Self {
        let row_bytes = self.row_bytes();
        let start = columns.start as usize * self.channels;
        let end = columns.end as usize * self.channels;

        let mut data = Vec::with_capacity((end - start) * self.height as usize);
        for row in self.data.chunks_exact(row_bytes) {
            data.extend_from_slice(&row[start..end]);
        }

        Self {
            width: columns.end - columns.start,
            height: self.height,
            channels: self.channels,
            data,
        }
    }

    /// Copies `region`, which must lie within the pixels
    pub fn crop(&self, region: Region) -> Self {
        let rows = region.y..region.y + region.height;
        let row_bytes = self.row_bytes();
        let band = Self {
            width: self.width,
            height: region.height,
            channels: self.channels,
            data: self.data
                [rows.start as usize * row_bytes..rows.end as usize * row_bytes]
                .to_vec(),
        };

        band.crop_columns(region.x..region.x + region.width)
    }

    /// Box-filters `region`, or everything, down to `size`
    pub fn downscale(&self, region: Option<Region>, size: [u32; 2]) -> Result<Self> {
        let data = resize::downscale_packed(
            &self.data,
            [self.width, self.height],
            self.channels,
            region,
            size,
        )?;

        Self::from_raw(size[0], size[1], self.channels, data)
    }

    pub fn convert_color(&mut self, icc: Option<&[u8]>) {
        if icc.is_none() {
            return;
        }

        ColorConversion::for_channels(icc, self.channels).apply_raw(&mut self.data);
    }

    pub fn into_rgba(self) -> RgbaImage {
        let data = if self.channels == 4 {
            self.data
        } else {
            let mut rgba = Vec::with_capacity(self.data.len() / 3 * 4);
            for &[red, green, blue] in self.data.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[red, green, blue, u8::MAX]);
            }
            rgba
        };

        RgbaImage::from_raw(self.width, self.height, data)
            .expect("RGBA pixels match their size")
    }
}

/// Expands gray samples to RGB, or gray-alpha pairs to RGBA
pub(in crate::services::image_decode) fn expand_gray(
    samples: &[u8],
    alpha: bool,
) -> Vec<u8> {
    let mut data = Vec::with_capacity(samples.len() * if alpha { 2 } else { 3 });

    if alpha {
        for &[gray, alpha] in samples.as_chunks::<2>().0 {
            data.extend_from_slice(&[gray, gray, gray, alpha]);
        }
    } else {
        for &gray in samples {
            data.extend_from_slice(&[gray, gray, gray]);
        }
    }

    data
}
