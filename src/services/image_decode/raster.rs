//! Still and animated raster formats decoded through the image crate

use std::{fs::File, io::BufReader, path::Path, time::Duration};

use anyhow::{Result, ensure};
use egui::ColorImage;
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader,
    codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder},
    metadata::Orientation,
};

use super::{
    Budget, Decoded, PREVIEW_EDGE, THUMBNAIL_SIZE, banded, color::ColorConversion,
    color_image_of, frame_bytes, frame_pixels, jpeg_header::JpegHeader, make_frame,
    resize, rgba_bytes, size,
};

const MAX_ANIMATION_FRAMES: usize = 2000;

type FileReader = BufReader<File>;

/// Memory needed to preload one image, estimated from its header
#[derive(Clone, Copy, Debug)]
pub struct PreloadEstimate {
    /// Pixels, preview, and thumbnail kept in the cache after decoding
    pub retained: u64,
    /// Peak memory while decoding, including conversion buffers
    pub working: u64,
}

impl PreloadEstimate {
    /// Estimates from the decoder's own output, the 8-bit frame it narrows to, and any
    /// input the decoder reads into memory first
    fn new(size: [u32; 2], decoded: u64, frame: u64, input: u64) -> Self {
        let preview = preview_bytes(size);
        let thumbnail = rgba_bytes([
            size[0].min(THUMBNAIL_SIZE[0]),
            size[1].min(THUMBNAIL_SIZE[1]),
        ]);
        let retained = frame.saturating_add(preview).saturating_add(thumbnail);

        // Decoding holds the input, the decoded pixels, and a narrowed or rotated copy
        let working = input
            .saturating_add(decoded)
            .saturating_add(frame)
            .saturating_add(preview)
            .saturating_add(thumbnail);

        Self { retained, working }
    }
}

/// One raster file, decoded within a memory budget
pub(super) struct RasterFile<'a> {
    path: &'a Path,
    budget: Budget,
}

impl<'a> RasterFile<'a> {
    pub fn new(path: &'a Path, budget: Budget) -> Self {
        Self { path, budget }
    }

    /// Decodes every frame of animated GIF, WebP, and PNG files, and stills otherwise
    pub fn decode(&self) -> Result<Decoded> {
        let reader = self.reader()?;

        // Images over the budget open band by band when their format allows it
        if let Some(decoded) = banded::open(self.path, reader.format(), self.budget)? {
            return Ok(decoded);
        }

        match reader.format() {
            Some(ImageFormat::Gif) => {
                let decoder = self.gif()?;
                let size = decoder.dimensions().into();
                self.budget.check(size, rgba_bytes(size))?;

                self.animation(decoder.into_frames(), ColorConversion::new(None))
            }
            Some(ImageFormat::WebP) => {
                let mut decoder = self.webp()?;

                if !decoder.has_animation() {
                    return self.still(reader.into_decoder()?);
                }

                let conversion =
                    ColorConversion::new(decoder.icc_profile()?.as_deref());
                self.animation(decoder.into_frames(), conversion)
            }
            Some(ImageFormat::Png) => {
                let mut decoder = self.png()?;

                if !decoder.is_apng()? {
                    return self.still(decoder);
                }

                let conversion =
                    ColorConversion::new(decoder.icc_profile()?.as_deref());
                self.animation(decoder.apng()?.into_frames(), conversion)
            }
            _ => self.still(reader.into_decoder()?),
        }
    }

    /// Decodes the first frame straight to filmstrip size, converting only the small copy
    pub fn thumbnail(&self) -> Result<ColorImage> {
        let reader = self.reader()?;

        if let Some(thumbnail) =
            banded::thumbnail(self.path, reader.format(), self.budget)?
        {
            return Ok(thumbnail);
        }

        let (pixels, conversion) = self.upright(reader.into_decoder()?)?;
        let full = [pixels.width(), pixels.height()];
        let thumbnail_size = size::shrink_to_fit(full, THUMBNAIL_SIZE);
        let mut small = resize::downscale_image(&pixels, None, thumbnail_size)?;

        conversion.apply_image(&mut small);
        Ok(color_image_of(&small))
    }

    /// Only static JPEG, PNG, WebP, BMP, and QOI images qualify, since their headers
    /// report reliable sizes and decoding them has no unbounded animation cost
    pub fn preload_estimate(&self) -> Result<Option<PreloadEstimate>> {
        let reader = self.reader()?;

        let estimate = match reader.format() {
            Some(ImageFormat::Png) => {
                let decoder = self.png()?;

                if decoder.is_apng()? {
                    return Ok(None);
                }

                decoder_estimate(&decoder, 0)
            }
            Some(ImageFormat::WebP) => {
                let decoder = self.webp()?;

                if decoder.has_animation() {
                    return Ok(None);
                }

                decoder_estimate(&decoder, 0)
            }
            Some(ImageFormat::Jpeg) if let Ok(header) = JpegHeader::read(self.path) => {
                // The image crate reads the whole file before decoding, and CMYK
                // becomes RGB
                let channels = header.components.min(3);
                let decoded = frame_bytes(header.size, header.components);
                let frame = frame_bytes(header.size, channels);
                let input = self.path.metadata()?.len();

                if header.size.contains(&0) {
                    return Ok(None);
                }

                Some(PreloadEstimate::new(header.size, decoded, frame, input))
            }
            Some(ImageFormat::Jpeg | ImageFormat::Bmp | ImageFormat::Qoi) => {
                decoder_estimate(&reader.into_decoder()?, 0)
            }
            _ => return Ok(None),
        };

        Ok(estimate)
    }

    fn still(&self, decoder: impl ImageDecoder) -> Result<Decoded> {
        let (mut pixels, conversion) = self.upright(decoder)?;
        conversion.apply_image(&mut pixels);

        Ok(Decoded {
            frames: vec![make_frame(pixels, Duration::ZERO)?],
            vector: None,
            regions: None,
            color: conversion.label,
        })
    }

    /// Decodes upright 8-bit pixels, in RGB unless the image has alpha, and the
    /// conversion that maps them to sRGB
    ///
    /// The decoder writes straight into the buffer the frame keeps; only 16-bit,
    /// float, and rotated images need a second one
    fn upright(
        &self,
        mut decoder: impl ImageDecoder,
    ) -> Result<(DynamicImage, ColorConversion)> {
        decoder.set_limits(self.budget.limits())?;
        self.budget
            .check(decoder.dimensions().into(), decoder.total_bytes())?;

        let icc = decoder.icc_profile().ok().flatten();
        let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
        let mut image = DynamicImage::from_decoder(decoder)?;
        image.apply_orientation(orientation);

        let image = frame_pixels(image);
        let conversion = ColorConversion::for_image(icc.as_deref(), &image);

        Ok((image, conversion))
    }

    fn animation(
        &self,
        frames: image::Frames<'_>,
        conversion: ColorConversion,
    ) -> Result<Decoded> {
        let mut decoded = Vec::new();
        let mut used = 0_u64;

        for frame in frames {
            ensure!(
                decoded.len() < MAX_ANIMATION_FRAMES,
                "Animation exceeds the {MAX_ANIMATION_FRAMES}-frame limit"
            );

            let frame = frame?;
            let (num, den) = frame.delay().numer_denom_ms();
            let delay = Duration::from_secs_f64(
                (f64::from(num) / f64::from(den) / 1000.0).max(0.02),
            );
            let mut pixels = frame.into_buffer();
            conversion.apply(&mut pixels);

            // Account for both source pixels and the preview retained for each frame
            let preview = preview_bytes(pixels.dimensions().into());
            used = used
                .saturating_add(pixels.as_raw().len() as u64)
                .saturating_add(preview);
            ensure!(
                self.budget.allows(used),
                "This animation exceeds the image memory limit. Increase it in Preferences."
            );

            decoded.push(make_frame(pixels, delay)?);
        }

        ensure!(!decoded.is_empty(), "The animation contains no frames");

        Ok(Decoded {
            frames: decoded,
            vector: None,
            regions: None,
            color: conversion.label,
        })
    }

    fn file(&self) -> Result<FileReader> {
        Ok(BufReader::new(File::open(self.path)?))
    }

    fn reader(&self) -> Result<ImageReader<FileReader>> {
        let mut reader = ImageReader::open(self.path)?.with_guessed_format()?;
        reader.limits(self.budget.limits());

        Ok(reader)
    }

    fn gif(&self) -> Result<GifDecoder<FileReader>> {
        let mut decoder = GifDecoder::new(self.file()?)?;
        decoder.set_limits(self.budget.limits())?;

        Ok(decoder)
    }

    fn webp(&self) -> Result<WebPDecoder<FileReader>> {
        let mut decoder = WebPDecoder::new(self.file()?)?;
        decoder.set_limits(self.budget.limits())?;

        Ok(decoder)
    }

    fn png(&self) -> Result<PngDecoder<FileReader>> {
        Ok(PngDecoder::with_limits(self.file()?, self.budget.limits())?)
    }
}

/// Estimates a still from its decoder, whose output narrows to 8 bits per channel
fn decoder_estimate(
    decoder: &impl ImageDecoder,
    input: u64,
) -> Option<PreloadEstimate> {
    let size: [u32; 2] = decoder.dimensions().into();

    if size.contains(&0) {
        return None;
    }

    let channels = decoder.color_type().channel_count();
    let frame = frame_bytes(size, channels);

    Some(PreloadEstimate::new(
        size,
        decoder.total_bytes(),
        frame,
        input,
    ))
}

/// An upper bound on the memory a frame's preview keeps
fn preview_bytes(size: [u32; 2]) -> u64 {
    rgba_bytes(size.map(|edge| edge.min(PREVIEW_EDGE)))
}
