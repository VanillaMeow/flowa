//! Image decoding, color conversion, previews, and export

mod banded;
mod color;
mod export;
mod jpeg_header;
mod raster;
mod vector;

use std::{fs::File, io::BufReader, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use egui::ColorImage;
use image::{DynamicImage, RgbaImage};

pub use export::{apply_view, export};
pub use raster::PreloadEstimate;

use crate::{
    utils::{
        size::{self, rgba_bytes},
        units::MIB,
    },
    viewer::{
        formats::{self, MediaKind},
        image_session::{DecodedImage, ImageFrame, RegionSource},
        vector::VectorImage,
    },
};

use super::{resize, thumbnails::THUMBNAIL_SIZE};
use raster::RasterFile;
use vector::VectorFile;

const PREVIEW_EDGE: u32 = 2048;

/// Decodes the full image, its preview, and its thumbnail within `budget` bytes
pub fn decode(path: &Path, budget: u64) -> Result<DecodedImage> {
    ImageFile::new(path, budget).decode()?.into_image(path)
}

/// Decodes a filmstrip thumbnail within `budget` bytes
pub fn thumbnail(path: &Path, budget: u64) -> Result<ColorImage> {
    ImageFile::new(path, budget).thumbnail()
}

/// Estimates memory for speculative decoding, or `None` for formats that are never preloaded
pub fn preload_estimate(path: &Path, budget: u64) -> Result<Option<PreloadEstimate>> {
    match ImageFile::new(path, budget) {
        ImageFile::Raster(file) => file.preload_estimate(),
        ImageFile::Vector(_) => Ok(None),
    }
}

pub fn color_image(pixels: &RgbaImage) -> ColorImage {
    ColorImage::from_rgba_unmultiplied(
        [pixels.width() as usize, pixels.height() as usize],
        pixels.as_raw(),
    )
}

/// Converts 8-bit gray, RGB, or RGBA for the GPU without expanding RGB to RGBA first
pub fn color_image_of(image: &DynamicImage) -> ColorImage {
    let size = [image.width() as usize, image.height() as usize];

    match image {
        DynamicImage::ImageRgb8(rgb) => ColorImage::from_rgb(size, rgb.as_raw()),
        DynamicImage::ImageRgba8(rgba) => color_image(rgba),
        DynamicImage::ImageLuma8(gray) => ColorImage::from_gray(size, gray.as_raw()),
        other => color_image(&other.to_rgba8()),
    }
}

/// Converts pixels for the GPU, shrinking them first when they exceed `bounds`
pub fn color_image_within(pixels: &RgbaImage, bounds: [u32; 2]) -> Result<ColorImage> {
    let full = pixels.dimensions().into();
    let fitted = size::shrink_to_fit(full, bounds);

    if fitted == full {
        return Ok(color_image(pixels));
    }

    Ok(color_image(&resize::downscale(pixels, None, fitted)?))
}

/// A file chosen by format, with the decoder that reads it
enum ImageFile<'a> {
    Raster(RasterFile<'a>),
    Vector(VectorFile<'a>),
}

impl<'a> ImageFile<'a> {
    fn new(path: &'a Path, budget: u64) -> Self {
        let budget = Budget(budget);

        if formats::kind(path) == Some(MediaKind::Vector) {
            Self::Vector(VectorFile::new(path, budget))
        } else {
            Self::Raster(RasterFile::new(path, budget))
        }
    }

    fn decode(&self) -> Result<Decoded> {
        match self {
            Self::Raster(file) => file.decode(),
            Self::Vector(file) => file.decode(),
        }
    }

    fn thumbnail(&self) -> Result<ColorImage> {
        match self {
            Self::Raster(file) => file.thumbnail(),
            Self::Vector(file) => file.thumbnail(),
        }
    }
}

/// The memory, in bytes, that decoding one image may use
#[derive(Clone, Copy)]
struct Budget(u64);

impl Budget {
    fn limits(self) -> image::Limits {
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(self.0);
        limits.max_image_width = Some(131_072);
        limits.max_image_height = Some(131_072);
        limits
    }

    fn allows(self, bytes: u64) -> bool {
        bytes <= self.0
    }

    /// Fails when decoding an image of `size` into `bytes` would exceed the budget
    fn check(self, size: [u32; 2], bytes: u64) -> Result<()> {
        ensure!(size[0] > 0 && size[1] > 0, "The image has no pixels");

        if !self.allows(bytes) {
            return Err(self.limit_error(bytes));
        }

        Ok(())
    }

    /// Explains that decoding `bytes` of pixels needs a higher limit
    fn limit_error(self, bytes: u64) -> anyhow::Error {
        anyhow::anyhow!(
            "This image needs at least {} MiB of decoded memory. Increase the image memory limit in Preferences.",
            (bytes / MIB) + 1
        )
    }
}

/// What a format-specific decoder produces, before the shared details are added
struct Decoded {
    frames: Vec<ImageFrame>,
    vector: Option<Arc<VectorImage>>,
    /// The source of JPEGs too large to decode whole, whose frame holds only a preview
    regions: Option<Arc<dyn RegionSource>>,
    color: &'static str,
}

impl Decoded {
    fn into_image(self, path: &Path) -> Result<DecodedImage> {
        let first = self
            .frames
            .first()
            .context("The image contains no frames")?;
        let size = match &self.regions {
            Some(source) => source.size(),
            None => [first.pixels.width(), first.pixels.height()],
        };
        let thumbnail = thumbnail_from_preview(&first.preview)?;

        Ok(DecodedImage {
            size,
            thumbnail,
            frames: self.frames,
            vector: self.vector,
            regions: self.regions,
            format: formats::label(path).unwrap_or_else(|| "Image".to_owned()),
            file_size: path.metadata()?.len(),
            color: self.color.to_owned(),
            metadata: exif_metadata(path),
        })
    }
}

/// Pairs decoded pixels with a downscaled preview for the GPU
fn make_frame(pixels: impl Into<DynamicImage>, delay: Duration) -> Result<ImageFrame> {
    let pixels = frame_pixels(pixels.into());
    let full = [pixels.width(), pixels.height()];
    let fitted = size::shrink_to_fit(full, [PREVIEW_EDGE, PREVIEW_EDGE]);

    let preview = if fitted == full {
        color_image_of(&pixels)
    } else {
        color_image_of(&resize::downscale_image(&pixels, None, fitted)?)
    };

    Ok(ImageFrame {
        pixels: Arc::new(pixels),
        preview,
        delay,
    })
}

/// Narrows decoded pixels to the 8-bit layouts frames hold, keeping gray and opaque
/// images without the alpha channel they lack
fn frame_pixels(image: DynamicImage) -> DynamicImage {
    match image {
        DynamicImage::ImageLuma8(_)
        | DynamicImage::ImageLumaA8(_)
        | DynamicImage::ImageRgb8(_)
        | DynamicImage::ImageRgba8(_) => image,
        DynamicImage::ImageLuma16(_) => DynamicImage::ImageLuma8(image.to_luma8()),
        DynamicImage::ImageLumaA16(_) => {
            DynamicImage::ImageLumaA8(image.to_luma_alpha8())
        }
        image if image.color().has_alpha() => {
            DynamicImage::ImageRgba8(image.to_rgba8())
        }
        image => DynamicImage::ImageRgb8(image.to_rgb8()),
    }
}

/// Bytes a frame of `size` holds once narrowed to 8 bits with `channels` channels
fn frame_bytes(size: [u32; 2], channels: u8) -> u64 {
    u64::from(size[0]) * u64::from(size[1]) * u64::from(channels)
}

/// Builds the filmstrip thumbnail from a preview, which is far smaller than the source
fn thumbnail_from_preview(preview: &ColorImage) -> Result<ColorImage> {
    let full = preview.size.map(|edge| edge as u32);
    let thumbnail_size = size::shrink_to_fit(full, THUMBNAIL_SIZE);

    if thumbnail_size == full {
        return Ok(preview.clone());
    }

    resize::downscale_premultiplied(preview, thumbnail_size)
}

/// Reads photographic EXIF fields; metadata never prevents an image from opening
fn exif_metadata(path: &Path) -> Vec<(String, String)> {
    const TAGS: [exif::Tag; 8] = [
        exif::Tag::Make,
        exif::Tag::Model,
        exif::Tag::DateTimeOriginal,
        exif::Tag::ExposureTime,
        exif::Tag::FNumber,
        exif::Tag::PhotographicSensitivity,
        exif::Tag::FocalLength,
        exif::Tag::LensModel,
    ];

    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(exif) = exif::Reader::new().read_from_container(&mut BufReader::new(file))
    else {
        return Vec::new();
    };

    TAGS.into_iter()
        .filter_map(|tag| {
            let field = exif.get_field(tag, exif::In::PRIMARY)?;
            let value = field.display_value().with_unit(&exif).to_string();
            Some((tag.to_string(), value))
        })
        .collect()
}
