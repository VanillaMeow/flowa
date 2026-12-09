//! SIMD box-filter downscaling for previews, thumbnails, and zoom tiles
//!
//! Box filtering averages every covered source pixel, like `image::imageops::thumbnail`,
//! but runs about three times faster on large photos

use anyhow::Result;
use egui::ColorImage;
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use image::{RgbImage, RgbaImage};

/// A rectangle of source pixels
#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

fn box_filter() -> ResizeOptions {
    ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Box))
}

/// Shrinks straight-alpha pixels, optionally from a region of the source
///
/// Colors are premultiplied while averaging so transparent pixels do not leave fringes
pub fn downscale(
    pixels: &RgbaImage,
    region: Option<Region>,
    size: [u32; 2],
) -> Result<RgbaImage> {
    let mut output = RgbaImage::new(size[0], size[1]);
    Resizer::new().resize(pixels, &mut output, &cropped_box_filter(region))?;

    Ok(output)
}

/// Shrinks opaque RGB pixels, optionally from a region of the source
pub fn downscale_rgb(
    pixels: &RgbImage,
    region: Option<Region>,
    size: [u32; 2],
) -> Result<RgbImage> {
    let mut output = RgbImage::new(size[0], size[1]);
    Resizer::new().resize(pixels, &mut output, &cropped_box_filter(region))?;

    Ok(output)
}

fn cropped_box_filter(region: Option<Region>) -> ResizeOptions {
    let Some(region) = region else {
        return box_filter();
    };

    box_filter().crop(
        f64::from(region.x),
        f64::from(region.y),
        f64::from(region.width),
        f64::from(region.height),
    )
}

/// Shrinks pixels that are already premultiplied, such as a decoded preview
pub fn downscale_premultiplied(
    image: &ColorImage,
    size: [u32; 2],
) -> Result<ColorImage> {
    let [width, height] = size;
    let source = ImageRef::new(
        u32::try_from(image.size[0])?,
        u32::try_from(image.size[1])?,
        image.as_raw(),
        PixelType::U8x4,
    )?;
    let mut output = Image::new(width, height, PixelType::U8x4);
    Resizer::new().resize(&source, &mut output, &box_filter().use_alpha(false))?;

    Ok(ColorImage::from_rgba_premultiplied(
        [width as usize, height as usize],
        output.buffer(),
    ))
}
