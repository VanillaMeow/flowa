//! Unit tests for the services area

mod folder_scan {
    use anyhow::Result;

    use crate::{services::folder_scan::scan, settings::SortOrder, viewer::catalog};

    #[test]
    fn folder_scan_is_natural_and_ignores_unrelated_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for name in ["image10.PNG", "image2.png", "image1.jpg", "notes.txt"] {
            std::fs::write(dir.path().join(name), b"fixture")?;
        }
        let mut files = scan(dir.path())?;
        catalog::sort(&mut files, SortOrder::Name, false);
        assert_eq!(
            files.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["image1.jpg", "image2.png", "image10.PNG"]
        );
        Ok(())
    }
}

mod image_decode {
    use std::{fs::File, time::Duration};

    use crate::utils::units::MIB;

    use anyhow::Result;
    use image::{ColorType, DynamicImage, ImageBuffer, Luma, Rgb, RgbaImage};

    use crate::{
        services::image_decode::{decode, export, thumbnail},
        viewer::transform::View,
    };

    #[test]
    fn frames_add_an_alpha_channel_only_when_the_image_has_one() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let rgb =
            ImageBuffer::from_fn(6, 4, |x, y| Rgb([x as u8 * 40, y as u8 * 60, 90]));
        let deep =
            ImageBuffer::from_fn(6, 4, |x, _| Rgb([x as u16 * 9000, 300, 65535]));
        let gray = ImageBuffer::from_fn(6, 4, |x, y| Luma([(x + y) as u8 * 30]));

        let cases = [
            (
                "opaque.jpg",
                DynamicImage::ImageRgb8(rgb.clone()),
                ColorType::Rgb8,
            ),
            (
                "opaque.png",
                DynamicImage::ImageRgb8(rgb.clone()),
                ColorType::Rgb8,
            ),
            ("deep.png", DynamicImage::ImageRgb16(deep), ColorType::Rgb8),
            ("gray.png", DynamicImage::ImageLuma8(gray), ColorType::L8),
            (
                "alpha.png",
                DynamicImage::ImageRgba8(RgbaImage::new(6, 4)),
                ColorType::Rgba8,
            ),
        ];

        for (name, image, expected) in cases {
            let path = dir.path().join(name);
            image.save(&path)?;

            let decoded = decode(&path, 32 * MIB)?;
            let pixels = &decoded.frames[0].pixels;
            assert_eq!(pixels.color(), expected, "{name}");
            assert_eq!(decoded.frames[0].preview.size, [6, 4]);
        }

        // Lossless RGB keeps its exact values, and 16 bits keep their high byte
        let opaque = decode(&dir.path().join("opaque.png"), 32 * MIB)?;
        assert_eq!(opaque.frames[0].pixels.as_rgb8(), Some(&rgb));

        let deep = decode(&dir.path().join("deep.png"), 32 * MIB)?;
        let deep = deep.frames[0].pixels.to_rgb8();
        assert_eq!(deep.get_pixel(5, 0).0, [175, 1, 255]);

        Ok(())
    }

    #[test]
    fn rgb_frames_export_without_an_alpha_channel() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("opaque.png");
        ImageBuffer::from_fn(6, 4, |x, y| Rgb([x as u8 * 40, y as u8 * 60, 90]))
            .save(&input)?;
        let loaded = decode(&input, 32 * MIB)?;

        for name in ["copy.png", "copy.jpg", "copy.webp"] {
            let output = dir.path().join(name);
            export(&loaded.frames[0].pixels, &output, &View::default())?;

            let written = image::open(&output)?;
            assert!(!written.color().has_alpha(), "{name}");
            assert_eq!([written.width(), written.height()], [6, 4]);
        }

        Ok(())
    }

    #[test]
    fn static_decode_and_export_preserve_alpha_and_apply_rotation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("source.png");
        let output = dir.path().join("export.png");
        let pixels = RgbaImage::from_fn(3, 2, |x, y| {
            image::Rgba([x as u8 * 50, y as u8 * 80, 90, 40 + (x + y * 3) as u8 * 30])
        });
        pixels.save(&input)?;
        let original = std::fs::read(&input)?;
        let loaded = decode(&input, 32 * MIB)?;
        assert_eq!(loaded.frames[0].pixels.to_rgba8(), pixels);

        // Source rows are ABC / DEF; a clockwise turn produces DA / EB / FC
        for (flip_x, flip_y, expected) in [
            (false, false, [3, 0, 4, 1, 5, 2]),
            (true, false, [5, 2, 4, 1, 3, 0]),
            (false, true, [0, 3, 1, 4, 2, 5]),
        ] {
            let view = View {
                rotation: 1,
                flip_x,
                flip_y,
                ..View::default()
            };
            export(&loaded.frames[0].pixels, &output, &view)?;
            let result = image::open(&output)?.into_rgba8();
            assert_eq!(result.dimensions(), (2, 3));
            let expected: Vec<_> = expected
                .into_iter()
                .map(|index| *pixels.get_pixel(index % 3, index / 3))
                .collect();
            assert_eq!(result.pixels().copied().collect::<Vec<_>>(), expected);
        }

        assert_eq!(std::fs::read(input)?, original);
        assert_eq!(loaded.frames[0].pixels.to_rgba8(), pixels);

        Ok(())
    }

    #[test]
    fn corrupt_images_fail_without_panicking() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bad.png");
        std::fs::write(&path, b"not an image")?;
        assert!(decode(&path, 32 * MIB).is_err());
        Ok(())
    }

    #[test]
    fn decode_respects_memory_budget_and_sizes_previews() -> Result<()> {
        let dir = tempfile::tempdir()?;
        // BMP has no bands, so exceeding the budget fails instead of opening in bands
        let path = dir.path().join("wide.bmp");
        RgbaImage::new(640, 320).save(&path)?;

        let error = decode(&path, 1024)
            .err()
            .expect("Decode exceeded its budget");
        assert!(format!("{error:#}").to_ascii_lowercase().contains("limit"));

        let loaded = decode(&path, 32 * MIB)?;
        assert_eq!(loaded.frames[0].preview.size, [640, 320]);
        assert_eq!(loaded.thumbnail.size, [192, 96]);

        Ok(())
    }

    #[test]
    fn svg_alpha_is_unpremultiplied() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("transparent.svg");
        std::fs::write(
            &path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="20" height="10" fill="#ff0000" opacity="0.5"/></svg>"##,
        )?;
        let decoded = decode(&path, 32 * MIB)?;
        let px = *decoded.frames[0].pixels.to_rgba8().get_pixel(5, 5);
        assert_eq!(px[0], 255);
        assert!((126..=129).contains(&px[3]));
        Ok(())
    }

    const SPLIT_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="10" height="10" fill="#ff0000"/><rect x="10" width="10" height="10" fill="#0000ff"/></svg>"##;

    #[test]
    fn small_svg_keeps_its_size_with_an_enlarged_preview() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("small.svg");
        std::fs::write(&path, SPLIT_SVG)?;

        let decoded = decode(&path, 32 * MIB)?;
        assert_eq!(decoded.size, [20, 10]);
        assert!(decoded.vector.is_some());
        assert_eq!(decoded.frames[0].preview.size, [2048, 1024]);
        assert_eq!(decoded.thumbnail.size, [192, 96]);
        assert_eq!(thumbnail(&path, 32 * MIB)?.size, [192, 96]);

        Ok(())
    }

    #[test]
    fn vector_rendering_stays_sharp_when_enlarged() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("split.svg");
        std::fs::write(&path, SPLIT_SVG)?;
        let decoded = decode(&path, 32 * MIB)?;
        let vector = decoded
            .vector
            .expect("SVG decodes keep their vector source");

        // Sixty-four samples per image pixel around the color boundary at x = 10
        let pixels = vector.render(egui::pos2(9.5, 0.0), 64.0, [64, 8])?;
        assert_eq!(pixels.get_pixel(31, 4).0, [255, 0, 0, 255]);
        assert_eq!(pixels.get_pixel(32, 4).0, [0, 0, 255, 255]);

        Ok(())
    }

    #[test]
    fn gif_animation_retains_frame_delays() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("animated.gif");
        let mut encoder = image::codecs::gif::GifEncoder::new(File::create(&path)?);
        for c in [40, 200] {
            encoder.encode_frame(image::Frame::from_parts(
                RgbaImage::from_pixel(8, 8, image::Rgba([c, 0, 0, 255])),
                0,
                0,
                image::Delay::from_numer_denom_ms(100, 1),
            ))?;
        }
        drop(encoder);
        let decoded = decode(&path, MIB)?;
        assert_eq!(decoded.frames.len(), 2);
        assert_eq!(decoded.frames[0].delay, Duration::from_millis(100));
        Ok(())
    }
}

mod banded {
    use std::path::{Path, PathBuf};

    use anyhow::Result;
    use image::{DynamicImage, ImageBuffer, Luma, LumaA, Rgb, Rgba, RgbaImage};

    use crate::{
        services::image_decode::{decode, thumbnail},
        utils::units::MIB,
    };

    /// Below the 203 × 141 fixtures' RGBA size, so they open band by band
    const SMALL_BUDGET: u64 = 60_000;
    /// Tall enough for several TIFF strips and PNG checkpoints
    const TALL: [u32; 2] = [203, 5000];

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/services/fixtures")
            .join(name)
    }

    /// A deterministic pattern that changes along both axes
    fn pattern(x: u32, y: u32) -> [u8; 4] {
        [
            (x * 7 + y * 3) as u8,
            (x * 2 + y * 11) as u8,
            (x ^ y) as u8,
            (x * 5 + y) as u8 | 0x80,
        ]
    }

    /// Reads the whole image band by band and checks it against a whole decode
    fn assert_bands_match(path: &Path) -> Result<RgbaImage> {
        let whole = decode(path, 32 * MIB)?;
        assert!(whole.regions.is_none());

        let decoded = decode(path, SMALL_BUDGET)?;
        let source = decoded.regions.as_ref().expect("Banded decode");
        assert!(!decoded.full_resolution());
        assert_eq!(decoded.size, whole.size);

        let banded = source.read([0, 0], decoded.size, 1)?;
        assert_eq!(banded, whole.frames[0].pixels.to_rgba8());

        Ok(banded)
    }

    #[test]
    fn jpeg_bands_decode_the_same_pixels_as_a_whole_image() -> Result<()> {
        // One file has two restart intervals per MCU row, the other two MCU rows per
        // interval with vertically subsampled chroma
        for name in ["restart-444.jpg", "restart-420.jpg"] {
            let path = fixture(name);
            let whole = assert_bands_match(&path)?;

            // A region read from the middle matches the same crop of the whole image
            let decoded = decode(&path, SMALL_BUDGET)?;
            let source = decoded.regions.as_ref().expect("Banded decode");
            let expected = image::imageops::crop_imm(&whole, 40, 37, 90, 61).to_image();
            assert_eq!(source.read([40, 37], [90, 61], 1)?, expected);
        }

        Ok(())
    }

    #[test]
    fn tiff_strips_and_tiles_decode_the_same_pixels_as_a_whole_image() -> Result<()> {
        let dir = tempfile::tempdir()?;

        // The image crate writes strips; the fixture holds 64 × 64 tiles
        let rgb = ImageBuffer::from_fn(TALL[0], TALL[1], |x, y| {
            let [r, g, b, _] = pattern(x, y);
            Rgb([r, g, b])
        });
        let strips = dir.path().join("strips.tif");
        rgb.save(&strips)?;

        let rgba = ImageBuffer::from_fn(TALL[0], TALL[1], |x, y| Rgba(pattern(x, y)));
        let alpha = dir.path().join("alpha.tif");
        rgba.save(&alpha)?;

        for path in [strips, alpha, fixture("tiled.tif")] {
            assert_bands_match(&path)?;
        }

        Ok(())
    }

    #[test]
    fn sixteen_bit_gray_tiffs_open_within_one_level() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("deep.tif");
        let gray = ImageBuffer::from_fn(TALL[0], TALL[1], |x, y| {
            Luma([(x * 300 + y * 17) as u16])
        });
        DynamicImage::ImageLuma16(gray).save(&path)?;

        let whole = decode(&path, 32 * MIB)?;
        let decoded = decode(&path, SMALL_BUDGET)?;
        let banded = decoded.regions.as_ref().expect("Banded decode");
        let banded = banded.read([0, 0], TALL, 1)?;

        // Both decoders drop the low byte, rounding differently
        let whole = whole.frames[0].pixels.to_rgba8();
        for (left, right) in banded.pixels().zip(whole.pixels()) {
            assert!(left.0.iter().zip(right.0).all(|(a, b)| a.abs_diff(b) <= 1));
        }

        Ok(())
    }

    #[test]
    fn png_bands_resume_from_checkpoints() -> Result<()> {
        let dir = tempfile::tempdir()?;

        let rgb = dir.path().join("rgb.png");
        ImageBuffer::from_fn(TALL[0], TALL[1], |x, y| {
            let [r, g, b, _] = pattern(x, y);
            Rgb([r, g, b])
        })
        .save(&rgb)?;

        let rgba = dir.path().join("rgba.png");
        ImageBuffer::from_fn(TALL[0], TALL[1], |x, y| Rgba(pattern(x, y)))
            .save(&rgba)?;

        let gray = dir.path().join("gray.png");
        ImageBuffer::from_fn(TALL[0], TALL[1], |x, y| {
            let [value, _, _, alpha] = pattern(x, y);
            LumaA([value, alpha])
        })
        .save(&gray)?;

        for path in [&rgb, &rgba, &gray] {
            assert_bands_match(path)?;
            assert_eq!(thumbnail(path, SMALL_BUDGET)?.size, [5, 128]);
        }

        Ok(())
    }

    /// Writes a tall PNG with the png crate, which can store every color type
    fn write_png(
        path: &Path,
        color: png::ColorType,
        depth: png::BitDepth,
        configure: impl FnOnce(&mut png::Encoder<'_, std::io::BufWriter<std::fs::File>>),
    ) -> Result<()> {
        let [width, height] = TALL;
        let samples = match color {
            png::ColorType::Grayscale | png::ColorType::Indexed => 1,
            png::ColorType::GrayscaleAlpha => 2,
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
        };
        let row_bytes = (width as usize * samples * depth as usize).div_ceil(8);
        let data: Vec<u8> = (0..height as usize * row_bytes)
            .map(|index| (index * 31 + index / row_bytes * 7) as u8)
            .collect();

        let file = std::io::BufWriter::new(std::fs::File::create(path)?);
        let mut encoder = png::Encoder::new(file, width, height);
        encoder.set_color(color);
        encoder.set_depth(depth);
        configure(&mut encoder);

        encoder.write_header()?.write_image_data(&data)?;
        Ok(())
    }

    #[test]
    fn every_png_color_type_converts_like_the_usual_decoder() -> Result<()> {
        use png::{BitDepth, ColorType};

        let dir = tempfile::tempdir()?;
        let palette: Vec<u8> = (0..=255_u8).flat_map(|i| [i, 255 - i, i / 2]).collect();
        let alphas: Vec<u8> = (0..=255_u8).map(|i| i.wrapping_mul(3)).collect();

        let cases: [(&str, ColorType, BitDepth, Option<Vec<u8>>); 7] = [
            ("palette", ColorType::Indexed, BitDepth::Eight, Some(alphas)),
            ("palette4", ColorType::Indexed, BitDepth::Four, None),
            ("gray1", ColorType::Grayscale, BitDepth::One, None),
            ("gray2", ColorType::Grayscale, BitDepth::Two, None),
            (
                "gray-key",
                ColorType::Grayscale,
                BitDepth::Eight,
                Some(vec![0, 62]),
            ),
            (
                "rgb-key",
                ColorType::Rgb,
                BitDepth::Eight,
                Some(vec![0, 31, 0, 62, 0, 93]),
            ),
            ("rgb16", ColorType::Rgb, BitDepth::Sixteen, None),
        ];

        for (name, color, depth, transparency) in cases {
            let path = dir.path().join(format!("{name}.png"));
            write_png(&path, color, depth, |encoder| {
                if color == ColorType::Indexed {
                    encoder.set_palette(palette.clone());
                }
                if let Some(transparency) = transparency {
                    encoder.set_trns(transparency);
                }
            })?;

            let whole = decode(&path, 32 * MIB)?;
            let decoded = decode(&path, SMALL_BUDGET)?;
            let source = decoded.regions.as_ref().expect("Banded decode");
            let banded = source.read([0, 0], TALL, 1)?;

            // Sixteen-bit samples may round differently when narrowed
            let whole = whole.frames[0].pixels.to_rgba8();
            let pairs = banded.pixels().zip(whole.pixels());
            for (left, right) in pairs {
                let close = left.0.iter().zip(right.0).all(|(a, b)| a.abs_diff(b) <= 1);
                assert!(close, "{name}: {left:?} differs from {right:?}");
            }
        }

        Ok(())
    }

    /// The CRC-32 that PNG chunks carry
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = u32::MAX;

        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }

        !crc
    }

    #[test]
    fn interlaced_pngs_explain_the_limit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("interlaced.png");
        write_png(&path, png::ColorType::Rgb, png::BitDepth::Eight, |_| {})?;

        // The encoder cannot interlace, so set the IHDR flag and refresh its checksum
        let mut bytes = std::fs::read(&path)?;
        bytes[28] = 1;
        let checksum = crc32(&bytes[12..29]);
        bytes[29..33].copy_from_slice(&checksum.to_be_bytes());
        std::fs::write(&path, bytes)?;

        let error = decode(&path, SMALL_BUDGET)
            .err()
            .expect("Decode exceeded its budget");
        assert!(format!("{error:#}").contains("image memory limit"));

        Ok(())
    }

    #[test]
    fn coarse_reads_and_thumbnails_come_out_at_their_sizes() -> Result<()> {
        let path = fixture("restart-444.jpg");
        let decoded = decode(&path, SMALL_BUDGET)?;
        let source = decoded.regions.as_ref().expect("Banded decode");

        for stride in [2, 4, 8] {
            let tile = source.read([0, 0], [203, 141], stride)?;
            assert_eq!(
                tile.dimensions(),
                (203_u32.div_ceil(stride), 141_u32.div_ceil(stride))
            );
        }

        // The preview comes from the copy reduced to fit half the budget
        assert_eq!(decoded.frames[0].preview.size, [102, 71]);

        for path in [path, fixture("tiled.tif")] {
            assert_eq!(thumbnail(&path, SMALL_BUDGET)?.size, [184, 128]);
        }

        Ok(())
    }

    #[test]
    fn oversized_images_without_bands_explain_the_limit() {
        let error = decode(&fixture("no-restart.jpg"), SMALL_BUDGET)
            .err()
            .expect("Decode exceeded its budget");

        assert!(format!("{error:#}").contains("image memory limit"));
    }
}

#[cfg(target_os = "linux")]
mod system_trash {
    use crate::services::system_trash::delete;
    use anyhow::Result;

    #[test]
    fn trashing_a_symlink_does_not_trash_its_target() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let target = directory.path().join("original.png");
        let link = directory.path().join("link.png");
        std::fs::write(&target, b"Keep the original image")?;
        std::os::unix::fs::symlink(&target, &link)?;

        let error = delete(&link)
            .expect_err("A symlink must be rejected before connecting to D-Bus");
        assert!(error.to_string().contains("Could not open"));
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(target)?, b"Keep the original image");

        Ok(())
    }
}

mod resize {
    use anyhow::Result;
    use image::{Rgba, RgbaImage};

    use crate::services::resize::{Region, downscale};

    #[test]
    fn transparent_pixels_do_not_tint_their_neighbors() -> Result<()> {
        let mut pixels = RgbaImage::new(2, 1);
        pixels.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        pixels.put_pixel(1, 0, Rgba([0, 255, 0, 0]));

        let averaged = downscale(&pixels, None, [1, 1])?;
        let [red, green, _, alpha] = averaged.get_pixel(0, 0).0;

        assert!(red > 245, "Red was {red}");
        assert!(
            green < 10,
            "A transparent green pixel tinted the result: {green}"
        );
        assert!((120..=135).contains(&alpha));
        Ok(())
    }

    #[test]
    fn regions_select_source_pixels() -> Result<()> {
        let pixels = RgbaImage::from_fn(4, 2, |x, _| {
            Rgba([if x < 2 { 0 } else { 200 }, 0, 0, 255])
        });
        let region = Region {
            x: 2,
            y: 0,
            width: 2,
            height: 2,
        };

        let tile = downscale(&pixels, Some(region), [1, 1])?;

        assert_eq!(tile.get_pixel(0, 0).0, [200, 0, 0, 255]);
        Ok(())
    }
}

mod worker {
    use std::time::Duration;

    use crate::services::worker::{Generation, Tagged, Worker};

    struct Job(u64);

    impl Tagged for Job {
        fn generation(&self) -> u64 {
            self.0
        }
    }

    #[test]
    fn tagged_workers_skip_requests_from_other_generations() {
        let generation = Generation::default();
        generation.set(2);
        let worker = Worker::spawn_tagged(
            "test",
            egui::Context::default(),
            &generation,
            |job: Job| Some(job.0),
        );

        assert!(worker.request(Job(1)));
        assert!(worker.request(Job(2)));

        let received = worker.results.recv_timeout(Duration::from_secs(3));
        assert_eq!(received.ok(), Some(2));
        assert!(
            worker
                .results
                .recv_timeout(Duration::from_millis(50))
                .is_err()
        );
    }
}

mod tiles {
    use std::sync::Arc;

    use egui::vec2;

    use crate::services::tiles::{TileKey, TileSource, tile_level, tile_span};

    #[test]
    fn tile_levels_supply_at_least_the_requested_density() {
        assert_eq!(tile_level(1.0), 0);
        assert_eq!(tile_level(0.3), 1);
        assert_eq!(tile_level(40.0), -6);
        assert_eq!(tile_level(100_000.0), -9);
        assert_eq!(tile_span(-3), 128.0);
    }

    #[test]
    fn raster_tiles_stop_at_one_sample_per_pixel() {
        let raster = TileSource::Raster(Arc::new(image::RgbaImage::new(1, 1).into()));

        assert_eq!(raster.max_density(), 1.0);
    }

    #[test]
    fn neighboring_levels_cover_the_same_region() {
        let size = vec2(50_000.0, 30_000.0);
        let key = TileKey {
            generation: 3,
            frame: 0,
            level: 1,
            x: 5,
            y: 2,
        };

        // A coarser tile contains the region, and finer tiles split it into quarters
        let ancestor = key.ancestor(2).expect("Coarser level");
        assert_eq!((ancestor.level, ancestor.x, ancestor.y), (3, 1, 0));
        assert!(ancestor.core(size).contains_rect(key.core(size)));

        let children = key.children().expect("Finer level");
        let union = children
            .iter()
            .map(|child| child.core(size))
            .reduce(|a, b| a.union(b))
            .expect("Four children");
        assert_eq!(union, key.core(size));
        assert!(children.iter().all(|child| child.generation == 3));

        assert!(key.ancestor(7).is_none());
    }
}

mod drag_out {
    use std::path::PathBuf;

    use crate::services::drag_out::uri_list;

    #[test]
    fn dragged_files_become_percent_encoded_file_uris() {
        let list = uri_list(&[
            PathBuf::from("/home/me/Pictures/cat photo #1.jpg"),
            PathBuf::from("/tmp/naïve.png"),
        ]);

        assert_eq!(
            String::from_utf8(list).expect("ASCII"),
            "file:///home/me/Pictures/cat%20photo%20%231.jpg\r\nfile:///tmp/na%C3%AFve.png\r\n"
        );
    }
}
