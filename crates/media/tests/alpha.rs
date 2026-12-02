//! Alpha video decoding checks for VP9-alpha WebM and ProRes 4444 MOV.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::many_single_char_names,
    clippy::similar_names,
    clippy::doc_markdown
)]

use std::path::Path;
use std::sync::Arc;

use animathio_core::{FrameRate, Rounding};
use animathio_media::{FilmCraftBackend, MediaBackend, MediaKind};

fn fixture(name: &str) -> Arc<[u8]> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    Arc::from(std::fs::read(&path).unwrap())
}

fn check_alpha_stream(name: &str, expected_container: &str) {
    let bytes = fixture(name);
    let backend = FilmCraftBackend::new();
    let info = backend.probe_bytes(name, bytes.clone()).expect("probe");
    assert_eq!(info.kind, MediaKind::Movie, "{name}");
    assert_eq!(info.container, expected_container, "{name}");
    let video = info.video.expect("video stream");
    assert_eq!((video.width, video.height), (64, 32), "{name}");
    assert!(
        video.has_alpha,
        "{name}: expected has_alpha = true, pixel_format={}",
        video.pixel_format
    );
    assert_eq!(
        video.frame_rate,
        FrameRate::new(10, 1).unwrap(),
        "{name} frame rate"
    );

    let decoder = backend.open_video_bytes(name, bytes).expect("open video");
    assert!(decoder.info().has_alpha, "{name}: decoder info has_alpha");

    // Verify frame 0, seek to frame 3, then back to frame 1.
    let mut g_values = Vec::new();
    for idx in [0_i64, 3, 1, 2] {
        let t = video
            .frame_rate
            .frame_to_time(idx, Rounding::Floor)
            .unwrap();
        let frame = decoder.frame_at(t).expect("decode frame");
        assert_eq!((frame.width, frame.height), (64, 32));
        assert_eq!(frame.pixels.len(), 64 * 32 * 4);

        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let p = (y * 64 + x) * 4;
            [
                frame.pixels[p],
                frame.pixels[p + 1],
                frame.pixels[p + 2],
                frame.pixels[p + 3],
            ]
        };

        // Left half (x=8, y=8): opaque red (alpha ~ 255).
        let left = pixel(8, 8);
        assert!(left[3] >= 250, "{name} frame {idx} left alpha: {left:?}");
        assert!(
            left[0] > 200 && left[1] < 40 && left[2] < 40,
            "{name} frame {idx} left rgb: {left:?}"
        );

        // Top-right quadrant (x=48, y=8): semi-transparent (alpha ~ 128), blue/green.
        let top_right = pixel(48, 8);
        assert!(
            (115..=142).contains(&top_right[3]),
            "{name} frame {idx} top-right alpha expected ~128, got {top_right:?}"
        );
        assert!(
            top_right[2] > 180,
            "{name} frame {idx} top-right blue expected >180, got {top_right:?}"
        );
        g_values.push((idx, top_right[1]));

        // Bottom-right quadrant (x=48, y=24): fully transparent (alpha ~ 0).
        let bottom_right = pixel(48, 24);
        assert!(
            bottom_right[3] <= 5,
            "{name} frame {idx} bottom-right alpha expected ~0, got {bottom_right:?}"
        );
    }

    // Frame 3 should have noticeably higher green than frame 0 (40 + N*60).
    let g0 = g_values.iter().find(|(i, _)| *i == 0).unwrap().1;
    let g3 = g_values.iter().find(|(i, _)| *i == 3).unwrap().1;
    assert!(
        g3 > g0 + 100,
        "{name}: expected frame 3 green ({g3}) > frame 0 ({g0}) + 100"
    );
}

#[test]
fn vp9_webm_decodes_with_alpha() {
    check_alpha_stream("alpha_vp9.webm", "WebM");
}

#[test]
fn prores_4444_mov_decodes_with_alpha() {
    check_alpha_stream("alpha_prores4444.mov", "QuickTime");
}
