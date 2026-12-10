//! Tiles of the visible image region at the resolution the zoom needs

use std::sync::Arc;

use egui::{ColorImage, Pos2, Rect, Vec2, pos2, vec2};
use image::{DynamicImage, RgbaImage};

use super::{
    image_decode::color_image,
    resize::{self, Region},
    worker::{Generation, Tagged, Worker},
};
use crate::viewer::{
    image_session::{DecodedImage, ImageFrame, RegionSource},
    vector::VectorImage,
};

pub const TILE_SIZE: u32 = 1024;

/// The finest tile level, which only vectors reach, at 512 samples per image pixel
const FINEST_LEVEL: i8 = -9;
const COARSEST_LEVEL: i8 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub generation: u64,
    pub frame: usize,
    pub level: i8,
    pub x: u32,
    pub y: u32,
}

impl TileKey {
    /// The image region this tile paints, clipped to an image of `size`
    pub fn core(self, size: Vec2) -> Rect {
        let span = tile_span(self.level);
        let min = pos2(self.x as f32 * span, self.y as f32 * span);

        Rect::from_min_max(min, (min + Vec2::splat(span)).min(size.to_pos2()))
    }

    /// The tile `levels` coarser that contains this one
    pub fn ancestor(self, levels: u8) -> Option<Self> {
        let level = self.level.checked_add(i8::try_from(levels).ok()?)?;

        (level <= COARSEST_LEVEL).then_some(Self {
            level,
            x: self.x >> levels,
            y: self.y >> levels,
            ..self
        })
    }

    /// The four tiles one level finer that this one covers
    pub fn children(self) -> Option<[Self; 4]> {
        let level = self
            .level
            .checked_sub(1)
            .filter(|level| *level >= FINEST_LEVEL)?;

        Some([(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| Self {
            level,
            x: self.x * 2 + dx,
            y: self.y * 2 + dy,
            ..self
        }))
    }

    /// The core with a one-sample overlap, which prevents seams in bilinear filtering
    fn bounds(self, size: Vec2) -> Rect {
        let image = Rect::from_min_size(Pos2::ZERO, size);

        self.core(size)
            .expand(sample_stride(self.level))
            .intersect(image)
    }
}

/// Image pixels covered by one tile edge at `level`
pub fn tile_span(level: i8) -> f32 {
    TILE_SIZE as f32 * sample_stride(level)
}

/// The coarsest level that still supplies `density` samples per image pixel
pub fn tile_level(density: f32) -> i8 {
    let level = (1.0 / density).log2().floor();

    level.clamp(f32::from(FINEST_LEVEL), f32::from(COARSEST_LEVEL)) as i8
}

/// Image pixels per tile sample: each level doubles it, and negative levels enlarge
fn sample_stride(level: i8) -> f32 {
    2_f32.powi(i32::from(level))
}

/// What tiles are cut from: decoded pixels, or an SVG rendered at each tile's level
#[derive(Clone)]
pub enum TileSource {
    Raster(Arc<DynamicImage>),
    Vector(Arc<VectorImage>),
    Regions(Arc<dyn RegionSource>),
}

impl TileSource {
    pub fn new(image: &DecodedImage, frame: &ImageFrame) -> Self {
        if let Some(source) = &image.regions {
            return Self::Regions(Arc::clone(source));
        }

        match &image.vector {
            Some(vector) => Self::Vector(Arc::clone(vector)),
            None => Self::Raster(Arc::clone(&frame.pixels)),
        }
    }

    /// Samples per image pixel beyond which tiles add no detail
    pub fn max_density(&self) -> f32 {
        match self {
            Self::Raster(_) | Self::Regions(_) => 1.0,
            Self::Vector(_) => 1.0 / sample_stride(FINEST_LEVEL),
        }
    }

    fn size(&self) -> Vec2 {
        let [width, height] = match self {
            Self::Raster(pixels) => [pixels.width(), pixels.height()],
            Self::Vector(vector) => vector.size(),
            Self::Regions(source) => source.size(),
        };

        vec2(width as f32, height as f32)
    }

    fn build(&self, key: TileKey) -> Option<TileResult> {
        let bounds = key.bounds(self.size());

        if !bounds.is_positive() {
            return None;
        }

        let (tile, source) = match self {
            Self::Raster(pixels) => raster_tile(pixels, bounds, key.level)?,
            Self::Vector(vector) => vector_tile(vector, bounds, key.level)?,
            Self::Regions(source) => region_tile(source.as_ref(), bounds, key.level)?,
        };

        Some(TileResult {
            key,
            image: color_image(&tile),
            source,
        })
    }
}

pub struct TileRequest {
    pub key: TileKey,
    pub source: TileSource,
}

impl Tagged for TileRequest {
    fn generation(&self) -> u64 {
        self.key.generation
    }
}

pub struct TileResult {
    pub key: TileKey,
    pub image: ColorImage,
    /// The image region the tile's texture covers
    pub source: Rect,
}

pub type TileWorker = Worker<TileRequest, TileResult>;

impl TileWorker {
    pub fn new(ctx: egui::Context, generation: &Generation) -> Self {
        Self::spawn_tagged("tiles", ctx, generation, |request: TileRequest| {
            request.source.build(request.key)
        })
    }
}

/// Crops the tile's pixels, downsampling them at coarser levels, in RGBA for the GPU
fn raster_tile(
    pixels: &DynamicImage,
    bounds: Rect,
    level: i8,
) -> Option<(RgbaImage, Rect)> {
    let (region, stride) = pixel_region(bounds, level)?;

    let tile = if stride == 1 {
        pixels.crop_imm(region.x, region.y, region.width, region.height)
    } else {
        let size = [region.width, region.height].map(|edge| edge.div_ceil(stride));
        resize::downscale_image(pixels, Some(region), size).ok()?
    };

    Some((tile.into_rgba8(), bounds))
}

/// Reads the tile's pixels from a source too large to hold whole
fn region_tile(
    source: &dyn RegionSource,
    bounds: Rect,
    level: i8,
) -> Option<(RgbaImage, Rect)> {
    let (region, stride) = pixel_region(bounds, level)?;
    let origin = [region.x, region.y];
    let size = [region.width, region.height];

    match source.read(origin, size, stride) {
        Ok(tile) => Some((tile, bounds)),
        Err(error) => {
            log::warn!("Could not read an image tile: {error:#}");
            None
        }
    }
}

/// The whole pixels a tile covers and the pixels per sample at its level
fn pixel_region(bounds: Rect, level: i8) -> Option<(Region, u32)> {
    // Raster levels start at one sample per pixel, so the bounds are whole pixels
    let stride = 1_u32 << u32::try_from(level).ok()?;
    let region = Region {
        x: bounds.min.x as u32,
        y: bounds.min.y as u32,
        width: bounds.width() as u32,
        height: bounds.height() as u32,
    };

    Some((region, stride))
}

/// Renders the tile's region of an SVG at the level's sample density
fn vector_tile(
    vector: &VectorImage,
    bounds: Rect,
    level: i8,
) -> Option<(RgbaImage, Rect)> {
    let stride = sample_stride(level);

    // Partial samples at the image edge are rendered whole; painting clips them
    let size =
        [bounds.width(), bounds.height()].map(|edge| (edge / stride).ceil() as u32);
    let tile = vector.render(bounds.min, 1.0 / stride, size).ok()?;
    let covered = vec2(size[0] as f32, size[1] as f32) * stride;

    Some((tile, Rect::from_min_size(bounds.min, covered)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use egui::{pos2, vec2};
    use resvg::usvg::{Options, Tree};

    use super::{TileKey, TileSource, VectorImage};

    fn key(level: i8, x: u32, y: u32) -> TileKey {
        TileKey {
            generation: 0,
            frame: 0,
            level,
            x,
            y,
        }
    }

    #[test]
    fn rgb_frames_become_rgba_tiles_at_every_level() {
        let rgb =
            image::RgbImage::from_fn(300, 100, |x, _| image::Rgb([x as u8, 50, 200]));
        let source = TileSource::Raster(Arc::new(rgb.into()));

        let full = source.build(key(0, 0, 0)).expect("Full-size tile");
        assert_eq!(full.image.size, [300, 100]);
        assert_eq!(full.image.pixels[7], egui::Color32::from_rgb(7, 50, 200));

        let halved = source.build(key(1, 0, 0)).expect("Halved tile");
        assert_eq!(halved.image.size, [150, 50]);
        assert_eq!(halved.image.pixels[0].a(), 255);
    }

    #[test]
    fn tile_bounds_overlap_neighbors_by_one_sample_inside_the_image() {
        let size = vec2(300.0, 100.0);

        let first = key(-3, 0, 0).bounds(size);
        assert_eq!(first.min, pos2(0.0, 0.0));
        assert_eq!(first.max, pos2(128.125, 100.0));

        let last = key(-3, 2, 0).bounds(size);
        assert_eq!(last.min, pos2(255.875, 0.0));
        assert_eq!(last.max, pos2(300.0, 100.0));
    }

    #[test]
    fn enlarged_vector_tiles_render_at_their_level() -> anyhow::Result<()> {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"/>"#;
        let tree = Tree::from_str(svg, &Options::default())?;
        let source = TileSource::Vector(Arc::new(VectorImage::new(tree, 16384.0)));

        let tile = source.build(key(-3, 0, 0)).expect("Visible tile");
        assert_eq!(tile.image.size, [160, 80]);
        assert_eq!(tile.source.max, pos2(20.0, 10.0));

        Ok(())
    }
}
