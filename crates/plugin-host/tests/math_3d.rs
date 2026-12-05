//! The first-party `math-3d` raster-source plugin: schema, deterministic orbit goldens,
//! the spin/theta equivalence, error reporting and the sandbox budget at full HD.
use std::collections::BTreeMap;
use std::path::Path;

use animathio_core::{ClipId, ClipKind, Scene, SceneClip, Time, TrackId, Transform};
use animathio_plugin_api::PluginKind;
use animathio_plugin_host::{PluginHost, test_support};
use serde_json::{Value, json};

const MATH_3D: &str = "org.animathio.math-3d";
const SECOND: i64 = 705_600_000;

fn frame(host: &mut PluginHost, value: Value, time: i64, size: (u32, u32)) -> Vec<u8> {
    host.render_raster_clip(MATH_3D, &BTreeMap::new(), &value, time, size)
        .unwrap()
        .pixels()
        .to_vec()
}

fn golden(name: &str, size: (u32, u32), pixels: &[u8]) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("math-3d-{name}.png"));
    if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
        image::RgbaImage::from_raw(size.0, size.1, pixels.to_vec())
            .unwrap()
            .save(&path)
            .unwrap();
    }
    let expected = image::open(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; regenerate with UPDATE_GOLDEN=1", path.display()))
        .to_rgba8();
    assert_eq!(expected.dimensions(), size);
    let differences = expected
        .as_raw()
        .iter()
        .zip(pixels)
        .filter(|(a, b)| a.abs_diff(**b) > 2)
        .count();
    if differences != 0 {
        let output = std::env::temp_dir().join(format!("animathio-math-3d-{name}-actual.png"));
        image::RgbaImage::from_raw(size.0, size.1, pixels.to_vec())
            .unwrap()
            .save(&output)
            .unwrap();
        panic!(
            "{name}: {differences} channels exceeded tolerance 2; actual frame: {}",
            output.display()
        );
    }
}

#[test]
fn math_3d_is_a_shipped_raster_source_with_the_documented_schema() {
    let host = test_support::host();
    assert!(host.is_raster_source(MATH_3D));
    let plugin = host.get_plugin(MATH_3D).unwrap();
    assert_eq!(plugin.manifest.api_version, "1.4.0");
    assert_eq!(plugin.manifest.kinds, [PluginKind::RasterSource]);
    let schema = host.get_inspector_schema(MATH_3D).unwrap();
    let ids: Vec<_> = schema.params.iter().map(|p| p.id.as_str()).collect();
    // docs/plugins.md documents these ids for the manim importer; keep them stable.
    assert_eq!(
        ids,
        [
            "phi",
            "theta",
            "spin",
            "zoom",
            "focal_distance",
            "object",
            "size",
            "height",
            "tube_radius",
            "center_x",
            "center_y",
            "center_z",
            "color",
            "color2",
            "checkerboard",
            "opacity",
            "resolution",
            "mesh",
            "x_expr",
            "y_expr",
            "z_expr",
            "u_range",
            "v_range",
            "axes",
            "x_range",
            "y_range",
            "z_range",
            "axis_color",
            "vectors",
            "vector_color",
            "vector_scale",
            "quality",
        ]
    );
    let keyframeable: Vec<_> = schema
        .params
        .iter()
        .filter(|p| p.keyframeable)
        .map(|p| p.id.as_str())
        .collect();
    for id in [
        "phi",
        "theta",
        "spin",
        "zoom",
        "size",
        "opacity",
        "vector_scale",
    ] {
        assert!(keyframeable.contains(&id), "{id} should be keyframeable");
    }
}

#[test]
fn orbit_goldens_are_deterministic() {
    let mut host = test_support::host();
    let mut other = test_support::host();
    let size = (192, 108);
    let cases = [
        ("sphere-orbit-0", json!({ "spin": 60.0 }), 0),
        ("sphere-orbit-1", json!({ "spin": 60.0 }), SECOND),
        ("sphere-orbit-2", json!({ "spin": 60.0 }), 2 * SECOND),
        (
            "torus-top",
            json!({ "object": "torus", "phi": 30.0, "theta": -90.0, "size": 2.0,
                    "tube_radius": 0.6, "color": [252, 98, 85, 255], "checkerboard": false }),
            0,
        ),
        (
            "cube-translucent",
            json!({ "object": "cube", "size": 2.0, "opacity": 0.6, "axes": false }),
            0,
        ),
        (
            "parametric-vectors",
            json!({ "object": "parametric", "z_expr": "0.4 sin(u + t) cos(v)",
                    "vectors": "2, 1, 1; 0, -2, 2 #83C167", "phi": 60.0, "theta": -45.0 }),
            SECOND / 2,
        ),
        (
            "axes-only",
            json!({ "object": "none", "x_range": "0, 5", "phi": 0.0, "theta": -90.0 }),
            0,
        ),
    ];
    for (name, value, time) in cases {
        let pixels = frame(&mut host, value.clone(), time, size);
        // A second host (a fresh sandbox and compiled component) renders the same bytes.
        assert_eq!(frame(&mut other, value, time, size), pixels, "{name}");
        golden(name, size, &pixels);
    }
}

#[test]
fn spin_over_time_equals_theta_at_time_zero() {
    let mut host = test_support::host();
    let size = (96, 64);
    let spun = frame(&mut host, json!({ "spin": 90.0 }), SECOND / 2, size);
    // -60 deg default + 90 deg/s * 0.5 s == -15 deg.
    let turned = frame(&mut host, json!({ "theta": -15.0 }), 0, size);
    assert_eq!(spun, turned);
    assert_ne!(spun, frame(&mut host, json!({}), 0, size));
    // A whole turn later the frame repeats exactly.
    let full = frame(
        &mut host,
        json!({ "spin": 90.0 }),
        4 * SECOND + SECOND / 2,
        size,
    );
    assert_eq!(full, spun);
}

#[test]
fn bad_parameters_are_diagnostics_and_error_clips() {
    let mut host = test_support::host();
    for (value, needle) in [
        (
            json!({ "object": "parametric", "z_expr": "sin(u" }),
            "z_expr",
        ),
        (json!({ "object": "parametric", "u_range": "1" }), "u_range"),
        (json!({ "x_range": "a, b" }), "x_range"),
        (json!({ "vectors": "1, 2" }), "vectors"),
        (json!({ "vectors": "1, 2, 3 #zz0000" }), "vectors"),
    ] {
        let error = host
            .render_raster_clip(MATH_3D, &BTreeMap::new(), &value, 0, (32, 32))
            .unwrap_err();
        assert!(error.to_string().contains(needle), "{needle}: {error}");
    }
    let scene = Scene {
        background: [0, 0, 0, 255],
        canvas: (32, 32),
        clips: vec![SceneClip {
            track: TrackId(1),
            id: ClipId(1),
            kind: ClipKind::Plugin {
                plugin_id: MATH_3D.into(),
                params: json!({ "object": "parametric", "x_expr": "w" }),
            },
            source_time: Time(0),
            source_taps: Vec::new(),
            transform: Transform::default(),
            fit: animathio_core::Fit::default(),
            params: BTreeMap::new(),
            effects: Vec::new(),
            transition: None,
        }],
    };
    let resolved = host.resolve(&scene, (32, 32));
    assert!(
        matches!(&resolved.clips[0].kind, ClipKind::Error(message) if message.contains(MATH_3D)),
        "{:?}",
        resolved.clips[0].kind
    );
}

#[test]
fn dense_full_hd_frames_fit_the_default_sandbox_budget() {
    let mut host = test_support::host();
    // The densest objects at the highest resolution, with axes and vectors.
    for object in ["torus", "parametric"] {
        let pixels = frame(
            &mut host,
            json!({ "object": object, "resolution": 96.0, "quality": "high",
                    "vectors": "1, 1, 1; -1, 2, 0; 0, 0, 3", "zoom": 1.5 }),
            0,
            (1920, 1080),
        );
        assert_eq!(pixels.len(), 1920 * 1080 * 4);
        assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
    }
}
