//! Unit tests for the viewer area

mod adjustments {
    use crate::viewer::adjustments::Adjustments;

    fn close(actual: [f32; 3], expected: [f32; 3]) -> bool {
        actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| (actual - expected).abs() < 1e-5)
    }

    #[test]
    fn neutral_adjustments_leave_colors_unchanged() {
        let color = [0.2, 0.5, 0.9];

        assert!(Adjustments::NEUTRAL.is_neutral());
        assert!(close(Adjustments::NEUTRAL.apply(color), color));
    }

    #[test]
    fn contrast_scales_from_black_and_brightness_lifts_every_channel() {
        let adjustments = Adjustments {
            brightness: 0.1,
            contrast: 0.5,
            ..Adjustments::NEUTRAL
        };

        assert!(close(adjustments.apply([0., 0.4, 1.]), [0.1, 0.3, 0.6]));
    }

    #[test]
    fn zero_saturation_is_gray_and_gamma_above_one_brightens_midtones() {
        let gray = Adjustments {
            saturation: 0.,
            ..Adjustments::NEUTRAL
        }
        .apply([1., 0., 0.]);
        assert!(close(gray, [0.2126; 3]));

        let brighter = Adjustments {
            gamma: 2.,
            ..Adjustments::NEUTRAL
        }
        .apply([0.25; 3]);
        assert!(close(brighter, [0.5; 3]));
    }

    #[test]
    fn clamping_keeps_values_in_range_and_replaces_invalid_ones() {
        let clamped = Adjustments {
            brightness: 3.,
            contrast: f32::NAN,
            saturation: -1.,
            gamma: 100.,
        }
        .clamped();

        assert_eq!(clamped.brightness, 0.5);
        assert_eq!(clamped.contrast, 1.);
        assert_eq!(clamped.saturation, 0.);
        assert_eq!(clamped.gamma, 4.);
    }
}

mod catalog {
    use crate::viewer::catalog::next_index;

    #[test]
    fn navigation_handles_edges_and_empty_folders() {
        assert_eq!(next_index(0, 0, 1, true), None);
        assert_eq!(next_index(0, 3, -1, true), Some(2));
        assert_eq!(next_index(2, 3, 1, false), Some(2));
    }
}

mod formats {
    use std::path::Path;

    use crate::viewer::formats::{MediaKind, kind, label, supported};

    #[test]
    fn extensions_are_case_insensitive_and_video_is_feature_gated() {
        assert_eq!(kind(Path::new("clip.MP4")), Some(MediaKind::Video));
        assert_eq!(kind(Path::new("clip.mkv")), Some(MediaKind::Video));
        assert_eq!(kind(Path::new("photo.png")), Some(MediaKind::Raster));
        assert_eq!(kind(Path::new("mp4")), None);
        assert_eq!(supported(Path::new("clip.MP4")), cfg!(video_playback));
    }

    #[test]
    fn svg_is_vector_and_labels_come_from_the_extension() {
        assert_eq!(kind(Path::new("logo.SVGZ")), Some(MediaKind::Vector));
        assert_eq!(label(Path::new("clip.mkv")).as_deref(), Some("MKV"));
        assert_eq!(label(Path::new("README")), None);
    }
}

mod browser {
    use std::{path::PathBuf, time::SystemTime};

    use crate::{
        settings::SortOrder,
        viewer::{
            browser::Browser,
            catalog::{Entry, ScannedFolder},
            formats::MediaKind,
        },
    };

    #[test]
    fn sorting_keeps_the_selected_path() {
        let selected = PathBuf::from("a.png");
        let entries = ["a.png", "b.png"].map(|name| Entry {
            path: name.into(),
            name: name.into(),
            kind: MediaKind::Raster,
            size: 0,
            modified: SystemTime::UNIX_EPOCH,
        });
        let mut browser = Browser::new();
        browser.replace(
            ScannedFolder {
                folder: PathBuf::from("."),
                selected: Some(selected.clone()),
                entries: entries.into(),
            },
            SortOrder::Name,
            false,
        );

        browser.sort(SortOrder::Name, true);

        assert_eq!(browser.current().map(|entry| &entry.path), Some(&selected));
        assert_eq!(browser.index(), 1);
    }
}

mod image_session {
    use std::{sync::Arc, time::Duration};

    use crate::viewer::image_session::{DecodedImage, ImageFrame, ImageSession};

    fn decoded() -> DecodedImage {
        DecodedImage {
            frames: vec![ImageFrame {
                pixels: Arc::new(image::RgbaImage::new(1, 1).into()),
                preview: egui::ColorImage::filled([1, 1], egui::Color32::TRANSPARENT),
                delay: Duration::from_millis(100),
            }],
            vector: None,
            regions: None,
            thumbnail: egui::ColorImage::filled([1, 1], egui::Color32::TRANSPARENT),
            size: [1, 1],
            format: "PNG".into(),
            file_size: 0,
            color: "RGBA".into(),
            metadata: Vec::new(),
        }
    }

    #[test]
    fn only_the_current_selection_accepts_decode_results() {
        let mut session = ImageSession::new();
        let old = session.begin_load();
        let current = session.begin_load();

        assert!(!session.accept(old, Ok(decoded())));
        assert!(!session.accept(old, Err(anyhow::anyhow!("Old image failed"))));
        assert!(session.loading);
        assert!(session.error.is_none());
        assert!(session.accept(current, Ok(decoded())));
        assert!(session.current_pixels().is_some());
        assert!(!session.loading);

        session.clear();
        assert!(!session.accept(current, Ok(decoded())));
        assert!(session.decoded.is_none());
        assert!(!session.loading);
    }
}

mod transform {
    use egui::{Pos2, Rect, vec2};

    use crate::viewer::transform::View;

    #[test]
    fn zoom_keeps_the_image_point_under_the_cursor() {
        let mut v = View::default();
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        let size = vec2(1600.0, 1000.0);
        let cursor = egui::pos2(530.0, 380.0);
        let before = v.screen_to_image(cursor, size, rect);
        v.zoom_at(2.7, cursor, rect.center());
        let after = v.screen_to_image(cursor, size, rect);
        assert!((before - after).length() < 0.001);
    }

    #[test]
    fn transforms_round_trip_after_rotation_and_flips() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        let size = vec2(100.0, 60.0);

        // Top-left rotates clockwise around the image center after applying flips
        for (rotation, flip_x, flip_y, expected) in [
            (0, false, false, egui::pos2(350.0, 270.0)),
            (1, false, false, egui::pos2(430.0, 250.0)),
            (2, false, false, egui::pos2(450.0, 330.0)),
            (3, false, false, egui::pos2(370.0, 350.0)),
            (1, true, false, egui::pos2(430.0, 350.0)),
            (1, false, true, egui::pos2(370.0, 250.0)),
            (1, true, true, egui::pos2(370.0, 350.0)),
        ] {
            let view = View {
                rotation,
                flip_x,
                flip_y,
                ..Default::default()
            };
            assert_eq!(view.image_to_screen(egui::Vec2::ZERO, size, rect), expected);
            assert_eq!(view.screen_to_image(expected, size, rect), egui::Vec2::ZERO);
        }

        let view = View {
            rotation: 3,
            flip_x: true,
            zoom: 2.7,
            pan: vec2(30.0, -20.0),
            ..Default::default()
        };
        let point = vec2(17.0, 48.0);
        let screen = view.image_to_screen(point, size, rect);
        assert!((point - view.screen_to_image(screen, size, rect)).length() < 0.001);
    }

    #[test]
    fn fitting_respects_rotation_and_the_zoom_ceiling() {
        let mut view = View {
            rotation: 1,
            pan: vec2(40.0, 10.0),
            ..Default::default()
        };

        view.fit_within(vec2(800.0, 600.0), vec2(300.0, 100.0), f32::INFINITY);
        assert_eq!(view.zoom, 2.0);
        assert_eq!(view.pan, egui::Vec2::ZERO);

        view.fit_within(vec2(800.0, 600.0), vec2(300.0, 100.0), 0.5);
        assert_eq!(view.zoom, 0.5);
    }

    #[test]
    fn actual_pixels_count_physical_pixels() {
        let mut view = View::default();

        view.show_actual_pixels(2.0);
        assert_eq!(view.zoom, 0.5);
        assert!(view.is_actual_pixels(2.0));
        assert_eq!(view.pixel_scale(2.0), 1.0);

        view.set_pixel_scale(3.0, 2.0);
        assert_eq!(view.zoom, 1.5);
        assert!(!view.is_actual_pixels(2.0));
    }
}
