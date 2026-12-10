//! Conversion from embedded ICC profiles to sRGB

use image::{DynamicImage, RgbaImage};

const UNTAGGED: &str = "sRGB / untagged";

type SrgbTransform = lcms2::Transform<u8, u8>;

/// Converts embedded profiles to sRGB, or explains why pixels are shown unconverted
pub(super) struct ColorConversion {
    transform: Option<SrgbTransform>,
    pub label: &'static str,
}

impl ColorConversion {
    /// Converts RGBA pixels
    pub fn new(icc: Option<&[u8]>) -> Self {
        Self::for_format(icc, lcms2::PixelFormat::RGBA_8)
    }

    /// Converts packed RGB, or RGBA when `channels` is four, as band decoding keeps
    /// opaque images without an alpha channel
    pub fn for_channels(icc: Option<&[u8]>, channels: usize) -> Self {
        let format = if channels == 4 {
            lcms2::PixelFormat::RGBA_8
        } else {
            lcms2::PixelFormat::RGB_8
        };

        Self::for_format(icc, format)
    }

    fn for_format(icc: Option<&[u8]>, format: lcms2::PixelFormat) -> Self {
        match srgb_transform(icc, format) {
            Ok(transform) => Self {
                transform: Some(transform),
                label: "Embedded ICC → sRGB",
            },
            Err(label) => Self {
                transform: None,
                label,
            },
        }
    }

    /// Converts RGB or RGBA frames; gray images keep their values, since their
    /// profiles never describe RGB
    pub fn for_image(icc: Option<&[u8]>, image: &DynamicImage) -> Self {
        let channels = if image.color().has_alpha() { 4 } else { 3 };

        Self::for_channels(icc, channels)
    }

    pub fn apply_image(&self, image: &mut DynamicImage) {
        match image {
            DynamicImage::ImageRgb8(pixels) => self.apply_raw(pixels),
            DynamicImage::ImageRgba8(pixels) => self.apply_raw(pixels),
            _ => {}
        }
    }

    pub fn apply(&self, pixels: &mut RgbaImage) {
        self.apply_raw(pixels.as_mut());
    }

    /// Converts bytes in the pixel format this conversion was made for
    pub fn apply_raw(&self, bytes: &mut [u8]) {
        if let Some(transform) = &self.transform {
            transform.transform_in_place(bytes);
        }
    }
}

fn srgb_transform(
    icc: Option<&[u8]>,
    format: lcms2::PixelFormat,
) -> Result<SrgbTransform, &'static str> {
    let icc = icc.ok_or(UNTAGGED)?;
    let profile = lcms2::Profile::new_icc(icc)
        .map_err(|_| "Invalid ICC profile · displayed as sRGB")?;

    if profile.color_space() != lcms2::ColorSpaceSignature::RgbData {
        return Err("Non-RGB ICC · displayed as sRGB");
    }

    lcms2::Transform::new_flags(
        &profile,
        format,
        &lcms2::Profile::new_srgb(),
        format,
        lcms2::Intent::RelativeColorimetric,
        lcms2::Flags::COPY_ALPHA,
    )
    .map_err(|_| "ICC conversion unavailable · displayed as sRGB")
}
