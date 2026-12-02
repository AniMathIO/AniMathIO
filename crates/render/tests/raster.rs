//! Raster-source plugin frames (ABI 1.4) draw exactly like image clips of the same pixels,
//! so the CPU reference, and with it export, needs no special path for them.

use animathio_core::{AssetId, ClipId, ClipKind, Fit, Scene, SceneClip, Time, TrackId, Transform};
use animathio_render::{CpuBackend, Frame, PlaceholderFrameSource, RenderCtx, render};
use std::collections::BTreeMap;

const SPHERE: &str = "com.example.orbit-sphere";
const BACKGROUND: [u8; 4] = [30, 30, 40, 255];

fn sphere_scene(transform: Transform, fit: Fit) -> Scene {
    Scene {
        background: BACKGROUND,
        canvas: (0, 0),
        clips: vec![SceneClip {
            track: TrackId(0),
            id: ClipId(0),
            kind: ClipKind::Plugin {
                plugin_id: SPHERE.into(),
                params: serde_json::json!({ "spin": 45.0 }),
            },
            source_time: Time(705_600_000 / 3),
            source_taps: Vec::new(),
            transform,
            fit,
            params: BTreeMap::new(),
            effects: Vec::new(),
            transition: None,
        }],
    }
}

#[test]
fn raster_clips_draw_like_image_clips_of_the_same_pixels() {
    let size = (160, 90);
    let moved = Transform {
        x: 0.35,
        y: 0.6,
        scale_x: 0.5,
        scale_y: 0.7,
        rotation: 0.4,
        opacity: 0.7,
    };
    for (transform, fit) in [
        (Transform::default(), Fit::Contain),
        (moved, Fit::Stretch),
        (moved, Fit::Original),
    ] {
        let resolved =
            animathio_plugin_host::test_support::resolve(&sphere_scene(transform, fit), size);
        let ClipKind::Raster(raster) = &resolved.clips[0].kind else {
            panic!("expected a raster frame, got {:?}", resolved.clips[0].kind);
        };
        assert_eq!(raster.size(), size);
        let mut png = Vec::new();
        Frame {
            size: raster.size(),
            pixels: raster.pixels().to_vec(),
        }
        .write_png(&mut png)
        .unwrap();
        let id = AssetId::of(&png);
        let mut as_image = resolved.clone();
        as_image.clips[0].kind = ClipKind::Image(id.clone());

        let mut ctx = RenderCtx::new(CpuBackend::default(), PlaceholderFrameSource::default());
        ctx.resources.insert(id, png).unwrap();
        let expected = render(&as_image, &mut ctx, size).unwrap();
        let actual = render(&resolved, &mut ctx, size).unwrap();
        assert_eq!(actual, expected, "{transform:?} {fit:?}");
        // The sphere is visible over the background.
        assert!(
            actual.pixels.as_chunks::<4>().0.contains(&BACKGROUND)
                && actual
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|pixel| *pixel != BACKGROUND),
            "{transform:?} {fit:?}"
        );
    }
}
