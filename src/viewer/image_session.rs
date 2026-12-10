//! Selected image loading and animation playback

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use egui::ColorImage;
use image::{DynamicImage, RgbaImage};

use super::{animation::Animation, vector::VectorImage};

/// Pixels too large to hold whole, read one region at a time
pub trait RegionSource: Send + Sync {
    fn size(&self) -> [u32; 2];

    /// What the source keeps in memory, including caches at their limit
    fn memory_bytes(&self) -> u64;

    /// Reads `size` pixels from `origin` with one sample for every `stride` pixels,
    /// rounding partial samples at the edges up
    fn read(&self, origin: [u32; 2], size: [u32; 2], stride: u32) -> Result<RgbaImage>;
}

/// One frame of an image; still images have exactly one
pub struct ImageFrame {
    /// 8-bit gray, RGB, or RGBA, with an alpha channel only when the image has one
    pub pixels: Arc<DynamicImage>,
    pub preview: ColorImage,
    pub delay: Duration,
}

pub struct DecodedImage {
    pub frames: Vec<ImageFrame>,
    /// The source of vector formats, which zoomed views render from instead of pixels
    pub vector: Option<Arc<VectorImage>>,
    /// The source of images too large to decode whole; their frame holds only the preview
    pub regions: Option<Arc<dyn RegionSource>>,
    pub thumbnail: ColorImage,
    pub size: [u32; 2],
    pub format: String,
    pub file_size: u64,
    pub color: String,
    pub metadata: Vec<(String, String)>,
}

impl DecodedImage {
    pub fn memory_bytes(&self) -> u64 {
        let frames: usize = self
            .frames
            .iter()
            .map(|frame| frame.pixels.as_bytes().len() + frame.preview.pixels.len() * 4)
            .sum();

        let regions = self
            .regions
            .as_ref()
            .map_or(0, |source| source.memory_bytes());

        frames as u64 + self.thumbnail.pixels.len() as u64 * 4 + regions
    }

    /// Whether the frames hold every pixel, which copying and exporting need
    pub fn full_resolution(&self) -> bool {
        self.regions.is_none()
    }

    pub fn duration(&self) -> Duration {
        self.frames.iter().map(|f| f.delay).sum()
    }
}

pub struct ImageSession {
    generation: u64,
    pub decoded: Option<DecodedImage>,
    pub loading: bool,
    loading_started: Option<Instant>,
    pub error: Option<String>,
    pub animation: Animation,
}

impl ImageSession {
    pub fn new() -> Self {
        Self {
            generation: 0,
            decoded: None,
            loading: false,
            loading_started: None,
            error: None,
            animation: Animation::new(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn begin_load(&mut self) -> u64 {
        self.clear();
        self.loading = true;
        self.loading_started = Some(Instant::now());

        self.generation
    }

    pub fn clear(&mut self) {
        // Advancing the generation prevents queued results from restoring an old image
        self.generation += 1;
        self.decoded = None;
        self.loading = false;
        self.loading_started = None;
        self.error = None;
        self.animation.frame_index = 0;
    }

    pub fn accept(&mut self, generation: u64, result: Result<DecodedImage>) -> bool {
        if generation != self.generation {
            return false;
        }

        self.loading = false;
        self.loading_started = None;

        match result {
            Ok(decoded) => {
                self.animation.start(&decoded.frames, Instant::now());
                self.decoded = Some(decoded);
                self.error = None;
            }
            Err(error) => {
                self.decoded = None;
                self.error = Some(format!("{error:#}"));
            }
        }

        true
    }

    pub fn loading_age(&self) -> Duration {
        self.loading_started
            .map(|started| started.elapsed())
            .unwrap_or_default()
    }

    /// The full pixels of the shown frame, which region sources never hold
    pub fn current_pixels(&self) -> Option<Arc<DynamicImage>> {
        let decoded = self.decoded.as_ref()?;

        if !decoded.full_resolution() {
            return None;
        }

        decoded
            .frames
            .get(self.animation.frame_index)
            .map(|frame| Arc::clone(&frame.pixels))
    }

    pub fn animated(&self) -> bool {
        self.decoded
            .as_ref()
            .is_some_and(|image| image.frames.len() > 1)
    }

    pub fn toggle_play(&mut self) {
        self.animation.toggle(Instant::now());
    }

    pub fn animate(&mut self, now: Instant) -> Option<Duration> {
        self.animation.advance(&self.decoded.as_ref()?.frames, now)
    }
}
