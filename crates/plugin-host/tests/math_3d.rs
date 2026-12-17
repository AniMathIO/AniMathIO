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

/// The pixel at the exact middle of the frame, the world origin for every camera here.
fn center_pixel(pixels: &[u8], size: (u32, u32)) -> [u8; 4] {
    let (width, height) = size;
    let at = ((height / 2) * width + width / 2) as usize * 4;
    pixels[at..at + 4].try_into().unwrap()
}

/// A `math-3d` parameter object with `objects` set to the given JSON list.
fn with_objects(camera: &Value, objects: &Value) -> Value {
    let mut value = camera.clone();
    value["objects"] = Value::String(objects.to_string());
    value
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
    assert_eq!(plugin.manifest.version, "1.4.0");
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
            "objects",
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
            "axis_labels",
            "vectors",
            "vector_color",
            "vector_scale",
            "quality",
            "rotate_x",
            "rotate_y",
            "rotate_z",
            "k1",
            "k2",
            "k3",
            "k4",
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
        "rotate_x",
        "rotate_y",
        "rotate_z",
        "k1",
        "k4",
    ] {
        assert!(keyframeable.contains(&id), "{id} should be keyframeable");
    }
    for (id, label) in [
        ("rotate_x", "Rotate X"),
        ("rotate_y", "Rotate Y"),
        ("rotate_z", "Rotate Z"),
    ] {
        let param = schema.params.iter().find(|p| p.id == id).unwrap();
        assert_eq!(param.label, label);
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
fn controls_drive_per_object_fields_expressions_ranges_and_vectors() {
    let mut host = test_support::host();
    let size = (96, 64);
    let camera = json!({ "phi": 30.0, "theta": -90.0 });
    let scene = |x: &str, height: &str, u_max: &str| {
        let mut value = with_objects(
            &camera,
            &json!([
                { "object": "cube", "size": 1.0, "center_x": x },
                { "object": "parametric", "z_expr": height, "u_range": format!("0, {u_max}") },
            ]),
        );
        value["vectors"] = json!(format!("{x}, 1, 1"));
        value
    };
    let mut driven = scene("k1", "k2 sin(u)", "k3");
    driven["k1"] = json!(-2.0);
    driven["k2"] = json!(0.5);
    driven["k3"] = json!(3.0);
    let literal = scene("-2", "0.5 sin(u)", "3");
    let pixels = frame(&mut host, driven.clone(), 0, size);
    assert_eq!(pixels, frame(&mut host, literal, 0, size));
    // Another control value is another frame: what a keyframe on `k1` animates.
    driven["k1"] = json!(2.0);
    assert_ne!(pixels, frame(&mut host, driven, 0, size));
}

#[test]
fn translucent_surfaces_blend_by_depth_whatever_the_list_order() {
    let mut host = test_support::host();
    let size = (96, 64);
    // Looking straight down: the red cube is above the blue one.
    let camera = json!({ "phi": 0.0, "theta": -90.0, "axes": false });
    let cube = |z: f64, color: &str| {
        json!({ "object": "cube", "size": 2.0, "center_z": z, "opacity": 0.5, "mesh": false,
                "color": color, "checkerboard": false })
    };
    let (top, bottom) = (cube(2.0, "#ff0000"), cube(-2.0, "#0000ff"));
    let listed = frame(
        &mut host,
        with_objects(&camera, &json!([top, bottom])),
        0,
        size,
    );
    let reversed = frame(
        &mut host,
        with_objects(&camera, &json!([bottom, top])),
        0,
        size,
    );
    assert_eq!(listed, reversed);
    // The lower cube shows through the upper one, and the upper one dominates.
    let [r, _, b, a] = center_pixel(&listed, size);
    assert!(b > 0 && r > b && a > 200, "{r} {b} {a}");
    // An opaque surface still hides a translucent one behind it.
    let mut solid = top.clone();
    solid["opacity"] = json!(1.0);
    let hidden = frame(
        &mut host,
        with_objects(&camera, &json!([bottom, solid])),
        0,
        size,
    );
    let alone = frame(&mut host, with_objects(&camera, &json!([solid])), 0, size);
    assert_eq!(center_pixel(&hidden, size), center_pixel(&alone, size));
}

#[test]
fn many_translucent_objects_fit_the_memory_of_a_small_frame() {
    let mut host = test_support::host();
    // Over 200,000 translucent triangles and grid lines wait to be sorted. The spheres are
    // small, so the frame runs out of memory for them long before its work limit.
    let sphere = json!({ "object": "sphere", "opacity": 0.5, "resolution": 96, "mesh": true,
                         "size": 0.6 });
    let size = (960, 540);
    let pixels = frame(
        &mut host,
        with_objects(&json!({ "axes": false }), &json!(vec![sphere; 3])),
        0,
        size,
    );
    assert!(center_pixel(&pixels, size)[3] > 200);
}

#[test]
fn stacked_detailed_translucent_objects_fit_the_work_limit() {
    let mut host = test_support::host();
    // Every sphere is drawn in full, front and back, so the work grows with each one.
    let sphere = json!({ "object": "sphere", "opacity": 0.5, "resolution": 96, "mesh": false,
                         "size": 2.0 });
    let size = (320, 240);
    let pixels = frame(
        &mut host,
        with_objects(&json!({ "axes": false }), &json!(vec![sphere; 2])),
        0,
        size,
    );
    assert!(center_pixel(&pixels, size)[3] > 200);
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
        (json!({ "objects": "[" }), "objects"),
        (json!({ "objects": "42" }), "objects"),
        (
            json!({ "objects": "[{\"object\": \"wedge\"}]" }),
            "objects[0].object",
        ),
        (
            json!({ "objects": "[{\"object\": \"parametric\", \"z_expr\": \"sin(u\"}]" }),
            "objects[0].z_expr",
        ),
        (
            json!({ "objects": "[{\"rotate_z\": \"1 +\"}]" }),
            "objects[0].rotate_z",
        ),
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
fn legacy_single_object_params_render_exactly_as_before_objects() {
    let mut host = test_support::host();
    let size = (96, 64);
    let value = json!({ "object": "torus", "phi": 30.0, "theta": -90.0, "size": 2.0,
        "tube_radius": 0.6, "color": [252, 98, 85, 255], "checkerboard": false });
    let legacy = frame(&mut host, value.clone(), 0, size);
    // A project may store an empty or blank list; both keep the flat parameters.
    for text in ["", "   "] {
        let mut with_list = value.clone();
        with_list["objects"] = Value::String(text.into());
        assert_eq!(frame(&mut host, with_list, 0, size), legacy);
    }
    // A one-entry list restating the same object renders the identical frame.
    let list = json!([{ "object": "torus", "size": 2.0, "tube_radius": 0.6,
        "color": [252, 98, 85, 255], "checkerboard": false }]);
    assert_eq!(
        frame(&mut host, with_objects(&value, &list), 0, size),
        legacy
    );
}

#[test]
fn several_objects_share_one_depth_buffer() {
    let mut host = test_support::host();
    let size = (96, 64);
    // A side view (phi 90, theta -90): the camera looks along +y, so a smaller y is
    // nearer. Both objects project over the frame centre; only the nearer one may
    // colour that pixel, however the list orders them.
    let camera = json!({ "phi": 90.0, "theta": -90.0, "axes": false });
    let sphere = json!({ "object": "sphere", "size": 1.0, "color": [255, 0, 0, 255],
        "checkerboard": false, "mesh": false });
    let cube = |y: f64| {
        json!({ "object": "cube", "size": 1.0, "center_y": y,
            "color": [0, 0, 255, 255], "checkerboard": false, "mesh": false })
    };
    let frame_with = |host: &mut PluginHost, objects: &Value| {
        frame(host, with_objects(&camera, objects), 0, size)
    };

    let cube_alone = frame(
        &mut host,
        json!({ "object": "cube", "size": 1.0, "center_y": -3.0,
            "color": [0, 0, 255, 255], "checkerboard": false, "mesh": false,
            "axes": false, "phi": 90.0, "theta": -90.0 }),
        0,
        size,
    );
    let sphere_alone = frame(
        &mut host,
        json!({ "object": "sphere", "size": 1.0, "color": [255, 0, 0, 255],
            "checkerboard": false, "mesh": false,
            "axes": false, "phi": 90.0, "theta": -90.0 }),
        0,
        size,
    );

    // The cube in front of the sphere wins the centre pixel; swapping the list order
    // changes nothing (one z-buffer, not painter's order).
    let near = frame_with(&mut host, &json!([sphere.clone(), cube(-3.0)]));
    assert_eq!(
        near,
        frame_with(&mut host, &json!([cube(-3.0), sphere.clone()]))
    );
    assert_eq!(center_pixel(&near, size), center_pixel(&cube_alone, size));
    assert_ne!(center_pixel(&near, size), center_pixel(&sphere_alone, size));

    // The cube behind the sphere: the sphere wins the centre pixel instead.
    let far = frame_with(&mut host, &json!([cube(3.0), sphere]));
    assert_eq!(center_pixel(&far, size), center_pixel(&sphere_alone, size));
    assert_ne!(near, far);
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
    // Several objects sharing one depth buffer, with axes and a vector, at standard
    // quality: the composite of a typical multi-object scene fits the budget.
    let objects = json!([
        { "object": "sphere", "size": 1.5, "center_x": -1.5 },
        { "object": "torus", "size": 1.2, "tube_radius": 0.4, "center_x": 1.5 },
        { "object": "parametric", "x_expr": "u", "y_expr": "v",
          "z_expr": "0.5 sin(u) cos(v)" },
    ]);
    let pixels = frame(
        &mut host,
        json!({ "objects": Value::String(objects.to_string()),
                "vectors": "1, 1, 1", "zoom": 1.5 }),
        0,
        (1920, 1080),
    );
    assert_eq!(pixels.len(), 1920 * 1080 * 4);
    assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
}

#[test]
fn axis_labels_are_opt_in_and_respect_axes_range_and_color() {
    let mut host = test_support::host();
    let mut other = test_support::host();
    let size = (320, 180);

    // Default matches explicit `axis_labels: false` so existing renders stay unchanged.
    let default_axes = frame(&mut host, json!({ "object": "none" }), 0, size);
    let explicit_off = frame(
        &mut host,
        json!({ "object": "none", "axis_labels": false }),
        0,
        size,
    );
    assert_eq!(default_axes, explicit_off);

    // Enabling `axis_labels` adds deterministic pixels in `axis_color`.
    let orange = [255_u8, 120, 40, 255];
    let with_labels = frame(
        &mut host,
        json!({ "object": "none", "axis_labels": true, "axis_color": orange }),
        0,
        size,
    );
    assert_eq!(
        frame(
            &mut other,
            json!({ "object": "none", "axis_labels": true, "axis_color": orange }),
            0,
            size,
        ),
        with_labels
    );
    let ClipKind::Raster(prepared) = host
        .prepare_source_render(
            MATH_3D,
            BTreeMap::new(),
            json!({ "object": "none", "axis_labels": true, "axis_color": orange }),
            0,
            size,
        )
        .unwrap()()
    .unwrap() else {
        panic!("expected raster frame from prepare_source_render");
    };
    assert_eq!(prepared.pixels(), with_labels.as_slice());
    let without_labels = frame(
        &mut host,
        json!({ "object": "none", "axis_labels": false, "axis_color": orange }),
        0,
        size,
    );
    let added: Vec<[u8; 4]> = with_labels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(without_labels.as_chunks::<4>().0)
        .filter(|(with, without)| with != without)
        .map(|(with, _)| *with)
        .collect();
    assert!(!added.is_empty(), "expected tick labels to add pixels");
    assert!(
        added.contains(&orange),
        "expected opaque label pixels matching axis_color"
    );
    assert!(
        added.iter().all(|p| p[0] >= p[1] && p[1] >= p[2]),
        "expected all label pixels to share axis_color hue"
    );

    // Turning `axes` off hides labels too.
    let hidden = frame(
        &mut host,
        json!({ "object": "none", "axes": false, "axis_labels": true }),
        0,
        size,
    );
    assert!(hidden.iter().all(|&b| b == 0));

    // Labels follow range and tick spacing (step 2 draws fewer label pixels than step 1).
    let step1 = frame(
        &mut host,
        json!({
            "object": "none",
            "axis_labels": true,
            "phi": 0.0,
            "theta": -90.0,
            "x_range": "-4, 4, 1",
            "y_range": "-4, 4, 1",
        }),
        0,
        size,
    );
    let step2 = frame(
        &mut host,
        json!({
            "object": "none",
            "axis_labels": true,
            "phi": 0.0,
            "theta": -90.0,
            "x_range": "-4, 4, 2",
            "y_range": "-4, 4, 2",
        }),
        0,
        size,
    );
    let lit = |buf: &[u8]| buf.as_chunks::<4>().0.iter().filter(|p| p[3] > 0).count();
    assert!(lit(&step1) > lit(&step2));

    // Labels participate in the depth buffer: an opaque sphere in front occludes them.
    let occluded_off = frame(
        &mut host,
        json!({
            "object": "sphere",
            "size": 10.0,
            "center_y": -5.0,
            "phi": 90.0,
            "theta": -90.0,
            "axis_labels": false,
        }),
        0,
        size,
    );
    let occluded_on = frame(
        &mut host,
        json!({
            "object": "sphere",
            "size": 10.0,
            "center_y": -5.0,
            "phi": 90.0,
            "theta": -90.0,
            "axis_labels": true,
        }),
        0,
        size,
    );
    assert_eq!(occluded_on, occluded_off);

    // Full-HD high-quality frame with axis labels stays within the sandbox budget.
    let hd = frame(
        &mut host,
        json!({ "axis_labels": true, "quality": "high" }),
        0,
        (1920, 1080),
    );
    assert_eq!(hd.len(), 1920 * 1080 * 4);
}

#[test]
fn per_object_rotation_rotates_solids_and_normals_without_moving_axes() {
    let mut host = test_support::host();
    let size = (96, 64);
    let pixel = |buf: &[u8], x: u32, y: u32| -> [u8; 4] {
        let at = (y * size.0 + x) as usize * 4;
        buf[at..at + 4].try_into().unwrap()
    };

    // Default 0 (and full turns) are bit-identical to omitting rotate_x/y/z.
    let base_torus = json!({
        "object": "torus", "phi": 30.0, "theta": -90.0, "size": 2.0, "tube_radius": 0.6
    });
    let omitted = frame(&mut host, base_torus.clone(), 0, size);
    let mut explicit_zero = base_torus.clone();
    explicit_zero["rotate_x"] = json!(0.0);
    explicit_zero["rotate_y"] = json!(0.0);
    explicit_zero["rotate_z"] = json!(0.0);
    assert_eq!(frame(&mut host, explicit_zero, 0, size), omitted);
    let mut full_turn = base_torus;
    full_turn["rotate_x"] = json!(360.0);
    full_turn["rotate_y"] = json!(-360.0);
    assert_eq!(frame(&mut host, full_turn, 0, size), omitted);

    // Same bit-identity inside `objects` JSON entries.
    let camera = json!({ "phi": 70.0, "theta": -60.0 });
    assert_eq!(
        frame(
            &mut host,
            with_objects(
                &camera,
                &json!([{ "object": "cube", "center_x": 0.5, "rotate_x": 0.0, "rotate_y": 0.0, "rotate_z": 0.0 }])
            ),
            0,
            size,
        ),
        frame(
            &mut host,
            with_objects(&camera, &json!([{ "object": "cube", "center_x": 0.5 }])),
            0,
            size,
        ),
    );

    // Cube symmetry: 90 deg rotation around X, Y or Z matches the unrotated cube within tolerance
    // (uniform color so per-face checkerboard alternation does not distinguish faces), while 45 deg
    // changes the silhouette noticeably.
    let cube_unrotated = frame(
        &mut host,
        json!({
            "object": "cube", "size": 2.0, "checkerboard": false, "mesh": false,
            "axes": false, "phi": 70.0, "theta": -60.0
        }),
        0,
        size,
    );
    for axis in ["rotate_x", "rotate_y", "rotate_z"] {
        let mut params = json!({
            "object": "cube", "size": 2.0, "checkerboard": false, "mesh": false,
            "axes": false, "phi": 70.0, "theta": -60.0
        });
        params[axis] = json!(90.0);
        let cube_90 = frame(&mut host, params, 0, size);
        let max_diff = cube_unrotated
            .iter()
            .zip(&cube_90)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(
            max_diff <= 8,
            "{axis}=90 should match unrotated cube within tolerance, max channel diff {max_diff}"
        );
    }
    let cube_45 = frame(
        &mut host,
        json!({
            "object": "cube", "size": 2.0, "checkerboard": false, "mesh": false,
            "axes": false, "phi": 70.0, "theta": -60.0, "rotate_z": 45.0
        }),
        0,
        size,
    );
    let max_diff_45 = cube_unrotated
        .iter()
        .zip(&cube_45)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff_45 > 100,
        "rotate_z=45 should break cube symmetry, max diff {max_diff_45}"
    );

    // Cylinder along Z viewed side-on (phi=90, theta=-90): scale = 64 / 8 = 8 px/unit, centre (48, 32).
    // (48, 25) is z=+0.875 (on the upright cylinder); (56, 32) is x=+1.0 (off to the right).
    let cyl = |rx: f64, ry: f64, rz: f64| {
        json!({
            "object": "cylinder", "size": 0.4, "height": 2.4, "axes": false,
            "checkerboard": false, "mesh": false, "phi": 90.0, "theta": -90.0,
            "rotate_x": rx, "rotate_y": ry, "rotate_z": rz
        })
    };
    let cyl_0 = frame(&mut host, cyl(0.0, 0.0, 0.0), 0, size);
    assert_eq!(pixel(&cyl_0, 48, 25)[3], 255);
    assert_eq!(pixel(&cyl_0, 56, 32)[3], 0);

    // Rotate 90 deg about X: cylinder points along -Y (end-on), changing the frame.
    let cyl_rx90 = frame(&mut host, cyl(90.0, 0.0, 0.0), 0, size);
    assert_ne!(cyl_rx90, cyl_0);
    assert_eq!(pixel(&cyl_rx90, 48, 25)[3], 0);
    assert_eq!(pixel(&cyl_rx90, 56, 32)[3], 0);

    // Rotate 90 deg about Y: cylinder lies horizontally along +X.
    let cyl_ry90 = frame(&mut host, cyl(0.0, 90.0, 0.0), 0, size);
    assert_eq!(pixel(&cyl_ry90, 48, 25)[3], 0);
    assert_eq!(pixel(&cyl_ry90, 56, 32)[3], 255);

    // Order is X then Y then Z:
    // X(90) -> -Y, then Y(90) leaves -Y unchanged (end-on).
    let cyl_x_then_y = frame(&mut host, cyl(90.0, 90.0, 0.0), 0, size);
    assert_eq!(pixel(&cyl_x_then_y, 56, 32)[3], 0);
    // X(90) -> -Y, then Z(90) maps -Y -> +X (horizontal).
    let cyl_x_then_z = frame(&mut host, cyl(90.0, 0.0, 90.0), 0, size);
    assert_eq!(pixel(&cyl_x_then_z, 56, 32)[3], 255);

    // Rotation happens around the object's own centre before translating to center_x/y/z.
    let shifted_cyl = frame(
        &mut host,
        json!({
            "object": "cylinder", "size": 0.4, "height": 2.4, "axes": false,
            "checkerboard": false, "mesh": false, "phi": 90.0, "theta": -90.0,
            "center_x": 2.0, "center_z": 1.0, "rotate_y": 90.0
        }),
        0,
        size,
    );
    // Centre (2, 0, 1) -> (64, 24); +1 unit along X -> (72, 24) is opaque while origin is empty.
    assert_eq!(pixel(&shifted_cyl, 72, 24)[3], 255);
    assert_eq!(pixel(&shifted_cyl, 48, 24)[3], 0);
    assert_eq!(pixel(&shifted_cyl, 48, 32)[3], 0);

    // Parametric surface rotation + rotated normals/lighting:
    // Plate in z=0 viewed side-on: rx=+60 tilts its normal toward the light (-7, -9, 10),
    // whereas rx=-60 projects to the same silhouette height while tilting away from +z light.
    let plate = |rx: f64| {
        json!({
            "object": "parametric", "x_expr": "u", "y_expr": "v", "z_expr": "0",
            "u_range": "-1.5, 1.5", "v_range": "-1.5, 1.5", "rotate_x": rx,
            "checkerboard": false, "mesh": false, "axes": false, "phi": 90.0, "theta": -90.0
        })
    };
    let plate_pos = frame(&mut host, plate(60.0), 0, size);
    let plate_neg = frame(&mut host, plate(-60.0), 0, size);
    let c_pos = center_pixel(&plate_pos, size);
    let c_neg = center_pixel(&plate_neg, size);
    assert_eq!(c_pos[3], 255);
    assert_eq!(c_neg[3], 255);
    assert!(
        c_pos[0] > c_neg[0] && c_pos[1] > c_neg[1] && c_pos[2] > c_neg[2],
        "expected rotated normal facing +z light to shade brighter: {c_pos:?} vs {c_neg:?}"
    );

    // Axes, axis labels and vectors must NOT rotate.
    let axes_base = json!({
        "object": "none", "axes": true, "axis_labels": true, "vectors": "-2, 0, 1"
    });
    let mut axes_with_rot = axes_base.clone();
    axes_with_rot["rotate_x"] = json!(35.0);
    axes_with_rot["rotate_y"] = json!(50.0);
    axes_with_rot["rotate_z"] = json!(25.0);
    assert_eq!(
        frame(&mut host, axes_with_rot, 0, size),
        frame(&mut host, axes_base, 0, size)
    );

    // With a rotating cube on the right half (center_x = 3.0), all axes and vectors pixels in
    // the left half stay byte-for-byte unchanged while the cube itself rotates.
    let cube_and_axes = |rx: f64, ry: f64, rz: f64| {
        json!({
            "object": "cube", "size": 0.8, "center_x": 3.0,
            "axes": true, "vectors": "-2, 0, 1", "phi": 90.0, "theta": -90.0,
            "rotate_x": rx, "rotate_y": ry, "rotate_z": rz
        })
    };
    let scene_0 = frame(&mut host, cube_and_axes(0.0, 0.0, 0.0), 0, size);
    let scene_rot = frame(&mut host, cube_and_axes(35.0, 50.0, 25.0), 0, size);
    assert_ne!(scene_0, scene_rot);
    for y in 0..size.1 {
        for x in 0..(size.0 / 2) {
            assert_eq!(
                pixel(&scene_rot, x, y),
                pixel(&scene_0, x, y),
                "axes/vector pixel ({x}, {y}) changed when only the object rotated"
            );
        }
    }

    // `objects` JSON entries accept t-expressions for rotate_x/y/z and match flat parameters.
    let animated = frame(
        &mut host,
        with_objects(
            &json!({ "axes": false, "phi": 90.0, "theta": -90.0 }),
            &json!([{
                "object": "cylinder", "size": 0.4, "height": 2.4,
                "checkerboard": false, "mesh": false, "rotate_y": "90 * t"
            }]),
        ),
        SECOND,
        size,
    );
    assert_eq!(animated, cyl_ry90);
}

#[test]
fn source_jobs_run_on_other_threads_fill_the_cache_with_resolve_output() {
    let size = (64, 48);
    let scene = Scene {
        background: [0, 0, 0, 255],
        canvas: size,
        clips: vec![SceneClip {
            track: TrackId(1),
            id: ClipId(1),
            kind: ClipKind::Plugin {
                plugin_id: MATH_3D.into(),
                params: json!({ "object": "parametric", "spin": 30.0, "axes": true }),
            },
            source_time: Time(SECOND / 3),
            source_taps: Vec::new(),
            transform: Transform::default(),
            fit: animathio_core::Fit::default(),
            params: BTreeMap::new(),
            effects: Vec::new(),
            transition: None,
        }],
    };
    let direct = test_support::host().resolve(&scene, size);

    let mut host = test_support::host();
    let jobs = host.uncached_source_jobs(&scene, size);
    assert_eq!(jobs.len(), 1);
    for job in jobs {
        let output = std::thread::spawn(job.run).join().unwrap().unwrap();
        host.store_source_output(job.key, output);
    }
    assert_eq!(host.uncached_source_jobs(&scene, size).len(), 0);
    let resolved = host.resolve(&scene, size);
    let (ClipKind::Raster(expected), ClipKind::Raster(actual)) =
        (&direct.clips[0].kind, &resolved.clips[0].kind)
    else {
        panic!("{:?} / {:?}", direct.clips[0].kind, resolved.clips[0].kind);
    };
    assert_eq!(expected.size(), actual.size());
    assert_eq!(expected.pixels(), actual.pixels());
}

#[test]
fn ready_outputs_resolve_without_rerendering_after_cache_eviction() {
    let size = (64, 48);
    let clip = |id: u64, spin: f64| SceneClip {
        track: TrackId(1),
        id: ClipId(id),
        kind: ClipKind::Plugin {
            plugin_id: MATH_3D.into(),
            params: json!({ "object": "parametric", "spin": spin, "axes": true }),
        },
        source_time: Time(SECOND / 3),
        source_taps: Vec::new(),
        transform: Transform::default(),
        fit: animathio_core::Fit::default(),
        params: BTreeMap::new(),
        effects: Vec::new(),
        transition: None,
    };
    let scene = Scene {
        background: [0, 0, 0, 255],
        canvas: size,
        clips: vec![clip(1, 30.0), clip(2, 60.0)],
    };
    let direct = test_support::host().resolve(&scene, size);

    let mut host = test_support::host();
    // Room for one frame only: storing the second output would evict the first.
    host.set_raster_cache_budget(64 * 48 * 4);
    let jobs = host.uncached_source_jobs(&scene, size);
    assert_eq!(jobs.len(), 2);
    let mut ready = std::collections::HashMap::new();
    // Finish the jobs out of order, as the pool may.
    for job in jobs.into_iter().rev() {
        let output = std::thread::spawn(job.run).join().unwrap();
        ready.insert(job.key, output.map_err(|error| error.to_string()));
    }
    let misses = host.cache_misses();
    let resolved = host.resolve_with(&scene, size, &ready);
    assert_eq!(host.cache_misses(), misses);
    for (expected, actual) in direct.clips.iter().zip(&resolved.clips) {
        let (ClipKind::Raster(expected), ClipKind::Raster(actual)) = (&expected.kind, &actual.kind)
        else {
            panic!("{:?} / {:?}", expected.kind, actual.kind);
        };
        assert_eq!(expected.pixels(), actual.pixels());
    }
}

#[test]
fn a_ready_failure_resolves_to_an_error_without_running_the_plugin() {
    let size = (64, 48);
    let scene = Scene {
        background: [0, 0, 0, 255],
        canvas: size,
        clips: vec![SceneClip {
            track: TrackId(1),
            id: ClipId(1),
            kind: ClipKind::Plugin {
                plugin_id: MATH_3D.into(),
                params: json!({ "object": "parametric" }),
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
    let mut host = test_support::host();
    let jobs = host.uncached_source_jobs(&scene, size);
    let ready = jobs
        .iter()
        .map(|job| (job.key, Err("plugin execution trapped: boom".to_owned())))
        .collect::<std::collections::HashMap<_, _>>();
    let misses = host.cache_misses();
    let resolved = host.resolve_with(&scene, size, &ready);
    assert_eq!(host.cache_misses(), misses);
    assert_eq!(
        resolved.clips[0].kind,
        ClipKind::Error(format!(
            "Plugin '{MATH_3D}' error: plugin execution trapped: boom"
        ))
    );
}
