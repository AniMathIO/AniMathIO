//! ABI 1.5 `asset-read`: the `gltf-viewer` raster source and the `import-gltf` importer.
//!
//! Covers the opt-in capability, the read caps, cache behaviour when an asset arrives late,
//! deterministic orbit goldens and replay of an imported `.gltf` with external files.
use std::collections::BTreeMap;
use std::path::Path;

use animathio_core::{AssetId, AssetMap, ClipKind, ParamValue, RasterFrame, Time, evaluate};
use animathio_plugin_host::{HostError, ImportRequest, PluginHost, SandboxLimits, test_support};
use serde_json::{Value, json};

const VIEWER: &str = "com.example.gltf-viewer";
const IMPORTER: &str = "com.example.import-gltf";
const SECOND: i64 = 705_600_000;

/// A unit cube turned 30 degrees about y by its node, with a red top and a blue body.
/// Returns the glTF JSON (without `buffers`) and its binary buffer.
fn cube() -> (Value, Vec<u8>) {
    let positions: [[f32; 3]; 8] = [
        [-0.5, -0.5, -0.5],
        [0.5, -0.5, -0.5],
        [0.5, 0.5, -0.5],
        [-0.5, 0.5, -0.5],
        [-0.5, -0.5, 0.5],
        [0.5, -0.5, 0.5],
        [0.5, 0.5, 0.5],
        [-0.5, 0.5, 0.5],
    ];
    // Top face (y = +0.5) as its own primitive, then the other five faces.
    let top: [u16; 6] = [3, 7, 6, 3, 6, 2];
    let body: [u16; 30] = [
        0, 2, 1, 0, 3, 2, // back
        4, 5, 6, 4, 6, 7, // front
        0, 4, 7, 0, 7, 3, // left
        1, 2, 6, 1, 6, 5, // right
        0, 1, 5, 0, 5, 4, // bottom
    ];
    let mut bin = Vec::new();
    for p in positions {
        for c in p {
            bin.extend_from_slice(&c.to_le_bytes());
        }
    }
    let top_offset = bin.len();
    for i in top {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    let body_offset = bin.len();
    for i in body {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let (s, c) = (15_f64.to_radians().sin(), 15_f64.to_radians().cos());
    let json = json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0, "rotation": [0.0, s, 0.0, c]}],
        "meshes": [{"primitives": [
            {"attributes": {"POSITION": 0}, "indices": 1, "material": 0},
            {"attributes": {"POSITION": 0}, "indices": 2, "material": 1},
        ]}],
        "materials": [
            {"pbrMetallicRoughness": {"baseColorFactor": [0.8, 0.05, 0.05, 1.0]}},
            {"pbrMetallicRoughness": {"baseColorFactor": [0.1, 0.25, 0.8, 1.0]}},
        ],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 8, "type": "VEC3",
             "min": [-0.5, -0.5, -0.5], "max": [0.5, 0.5, 0.5]},
            {"bufferView": 1, "componentType": 5123, "count": 6, "type": "SCALAR"},
            {"bufferView": 2, "componentType": 5123, "count": 30, "type": "SCALAR"},
        ],
        "bufferViews": [
            {"buffer": 0, "byteOffset": 0, "byteLength": top_offset},
            {"buffer": 0, "byteOffset": top_offset, "byteLength": body_offset - top_offset},
            {"buffer": 0, "byteOffset": body_offset, "byteLength": 60},
        ],
    });
    (json, bin)
}

fn glb(mut json: Value, bin: &[u8]) -> Vec<u8> {
    json["buffers"] = json!([{"byteLength": bin.len()}]);
    let mut text = serde_json::to_vec(&json).unwrap();
    while !text.len().is_multiple_of(4) {
        text.push(b' ');
    }
    let total = 12 + 8 + text.len() + 8 + bin.len();
    let mut out = Vec::new();
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2_u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&text);
    out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(bin);
    out
}

fn cube_glb() -> Vec<u8> {
    let (json, bin) = cube();
    glb(json, &bin)
}

fn assets_of(bytes: &[u8]) -> (AssetId, AssetMap) {
    let id = AssetId::of(bytes);
    let mut assets = AssetMap::new();
    assets.insert(id.clone(), bytes.to_vec().into());
    (id, assets)
}

fn viewer_host(limits: SandboxLimits) -> (tempfile::TempDir, PluginHost) {
    let cache = tempfile::tempdir().unwrap();
    let mut host = PluginHost::with_limits(cache.path(), limits).unwrap();
    host.load_plugin_package(test_support::example_package("examples/gltf-viewer"))
        .unwrap();
    (cache, host)
}

fn params(model: &AssetId, extra: &[(&str, f64)]) -> BTreeMap<String, ParamValue> {
    let mut params = BTreeMap::from([(
        "model".to_owned(),
        ParamValue::AssetRef(Some(model.clone())),
    )]);
    for (id, value) in extra {
        params.insert((*id).to_owned(), ParamValue::Number(*value));
    }
    params
}

fn render(
    host: &mut PluginHost,
    params: &BTreeMap<String, ParamValue>,
    time: i64,
    size: (u32, u32),
) -> Result<RasterFrame, HostError> {
    host.render_raster_clip(VIEWER, params, &json!({}), time, size)
}

/// Compare with `tests/golden/<name>.png` exactly; `UPDATE_GOLDEN=1` rewrites it.
fn golden(frame: &RasterFrame, name: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("{name}.png"));
    let (width, height) = frame.size();
    let actual = image::RgbaImage::from_raw(width, height, frame.pixels().to_vec()).unwrap();
    if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
        actual.save(&path).unwrap();
    }
    let expected = image::open(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; regenerate with UPDATE_GOLDEN=1", path.display()))
        .to_rgba8();
    if expected != actual {
        let output = std::env::temp_dir().join(format!("animathio-{name}-actual.png"));
        actual.save(&output).unwrap();
        panic!(
            "{name} differs from its golden; actual frame: {}",
            output.display()
        );
    }
}

#[test]
fn viewer_declares_asset_read_and_takes_a_model_asset() {
    let (_cache, host) = viewer_host(SandboxLimits::default());
    let plugin = host.get_plugin(VIEWER).unwrap();
    assert_eq!(plugin.manifest.api_version, "1.5.0");
    assert_eq!(plugin.manifest.capabilities, ["asset-read"]);
    assert!(host.is_raster_source(VIEWER));
    let schema = host.get_inspector_schema(VIEWER).unwrap();
    let ids: Vec<_> = schema.params.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "model",
            "yaw",
            "pitch",
            "spin",
            "zoom",
            "color",
            "antialias"
        ]
    );
}

#[test]
fn undeclared_asset_read_import_is_refused_at_load() {
    let mut package = test_support::example_package("examples/gltf-viewer");
    package.manifest.capabilities.clear();
    // Still a valid 1.5 raster-source manifest; only the import gives it away.
    package.manifest.validate().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let mut host = PluginHost::new(cache.path()).unwrap();
    let error = host.load_plugin_package(package).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("without declaring the asset-read capability"),
        "{error}"
    );
    assert!(host.loaded_plugin_ids().is_empty());
}

#[test]
fn orbit_goldens_are_deterministic_across_hosts() {
    let model = cube_glb();
    let (id, assets) = assets_of(&model);
    let (_a, mut host) = viewer_host(SandboxLimits::default());
    let (_b, mut other) = viewer_host(SandboxLimits::default());
    host.set_assets(assets.clone());
    other.set_assets(assets);

    let front = render(&mut host, &params(&id, &[]), 0, (160, 120)).unwrap();
    assert_eq!(front.size(), (160, 120));
    // Transparent corners, an opaque model in the middle.
    assert_eq!(&front.pixels()[..4], &[0, 0, 0, 0]);
    assert_eq!(front.pixels()[(60 * 160 + 80) * 4 + 3], 255);
    golden(&front, "gltf-cube-default");
    assert_eq!(
        render(&mut other, &params(&id, &[]), 0, (160, 120)).unwrap(),
        front
    );

    let below = params(&id, &[("yaw", -60.0), ("pitch", -35.0), ("zoom", 0.8)]);
    let frame = render(&mut host, &below, 0, (160, 120)).unwrap();
    golden(&frame, "gltf-cube-below");
    assert_eq!(render(&mut other, &below, 0, (160, 120)).unwrap(), frame);

    // Spin is a keyframe-free orbit: 30 deg + 90 deg/s * 0.5 s == yaw 75 at t = 0.
    let spun = render(
        &mut host,
        &params(&id, &[("spin", 90.0)]),
        SECOND / 2,
        (160, 120),
    )
    .unwrap();
    let yawed = render(&mut host, &params(&id, &[("yaw", 75.0)]), 0, (160, 120)).unwrap();
    assert_eq!(spun, yawed);
    assert_ne!(spun, front);
}

#[test]
fn missing_assets_fail_and_are_not_served_stale_once_added() {
    let model = cube_glb();
    let (id, assets) = assets_of(&model);
    let (_cache, mut host) = viewer_host(SandboxLimits::default());
    // No model picked: a clear error, not an empty frame.
    let error = host
        .render_raster_clip(VIEWER, &BTreeMap::new(), &json!({}), 0, (32, 32))
        .unwrap_err();
    assert!(error.to_string().contains("pick a glTF model"), "{error}");

    let error = render(&mut host, &params(&id, &[]), 0, (32, 32)).unwrap_err();
    assert!(error.to_string().contains("not in the project"), "{error}");
    host.set_assets(assets);
    let frame = render(&mut host, &params(&id, &[]), 0, (32, 32)).unwrap();
    assert_eq!(frame.pixels()[(16 * 32 + 16) * 4 + 3], 255);
}

#[test]
fn read_asset_caps_are_enforced() {
    let model = cube_glb();
    let (id, assets) = assets_of(&model);
    let (_cache, mut host) = viewer_host(SandboxLimits {
        max_asset_read_bytes: model.len() as u64 - 1,
        ..SandboxLimits::default()
    });
    host.set_assets(assets.clone());
    let error = render(&mut host, &params(&id, &[]), 0, (32, 32)).unwrap_err();
    assert!(error.to_string().contains("limit-exceeded"), "{error}");

    let (_cache, mut host) = viewer_host(SandboxLimits {
        max_asset_read_total_bytes: model.len() as u64 - 1,
        ..SandboxLimits::default()
    });
    host.set_assets(assets.clone());
    let error = render(&mut host, &params(&id, &[]), 0, (32, 32)).unwrap_err();
    assert!(error.to_string().contains("limit-exceeded"), "{error}");

    let (_cache, mut host) = viewer_host(SandboxLimits {
        max_asset_reads: 0,
        ..SandboxLimits::default()
    });
    host.set_assets(assets.clone());
    let error = render(&mut host, &params(&id, &[]), 0, (32, 32)).unwrap_err();
    assert!(
        error.to_string().contains("too many read-asset calls"),
        "{error}"
    );

    // Exactly at the caps it renders.
    let (_cache, mut host) = viewer_host(SandboxLimits {
        max_asset_read_bytes: model.len() as u64,
        max_asset_read_total_bytes: model.len() as u64,
        max_asset_reads: 1,
        ..SandboxLimits::default()
    });
    host.set_assets(assets);
    render(&mut host, &params(&id, &[]), 0, (32, 32)).unwrap();
}

#[test]
fn asset_bytes_bring_their_own_fuel() {
    // A model padded with 1 MiB of JSON `extras` costs far more to parse than a tiny frame
    // and a small base budget allow, unless every byte read adds fuel.
    let (mut json, bin) = cube();
    json["extras"] = json!({ "padding": "x".repeat(1 << 20) });
    let model = glb(json, &bin);
    let (id, assets) = assets_of(&model);
    let starved = SandboxLimits {
        fuel_per_call: 5_000_000,
        raster_fuel_per_pixel: 0,
        asset_read_fuel_per_byte: 0,
        ..SandboxLimits::default()
    };
    let (_cache, mut host) = viewer_host(starved);
    host.set_assets(assets.clone());
    let error = render(&mut host, &params(&id, &[]), 0, (8, 8)).unwrap_err();
    assert!(matches!(error, HostError::Trapped(_)), "{error}");

    let (_cache, mut host) = viewer_host(SandboxLimits {
        asset_read_fuel_per_byte: SandboxLimits::default().asset_read_fuel_per_byte,
        ..starved
    });
    host.set_assets(assets);
    render(&mut host, &params(&id, &[]), 0, (8, 8)).unwrap();
}

fn importer_host() -> (tempfile::TempDir, PluginHost) {
    let (cache, mut host) = viewer_host(SandboxLimits::default());
    host.load_plugin_package(test_support::example_package("examples/import-gltf"))
        .unwrap();
    (cache, host)
}

/// Write `cube.gltf` with its buffer in `cube.bin` and a texture image beside it.
fn write_split_gltf(dir: &Path) -> Vec<u8> {
    let (mut json, bin) = cube();
    json["buffers"] = json!([{"uri": "cube%20data.bin", "byteLength": bin.len()}]);
    json["images"] = json!([{"uri": "skin.png"}]);
    json["textures"] = json!([{"source": 0}]);
    json["materials"][1]["pbrMetallicRoughness"]["baseColorTexture"] = json!({"index": 0});
    std::fs::write(dir.join("cube data.bin"), &bin).unwrap();
    std::fs::write(dir.join("skin.png"), b"\x89PNG not really").unwrap();
    let text = serde_json::to_vec_pretty(&json).unwrap();
    std::fs::write(dir.join("cube.gltf"), &text).unwrap();
    text
}

#[test]
fn import_packs_external_files_and_replays_deterministically() {
    let dir = tempfile::tempdir().unwrap();
    let source = write_split_gltf(dir.path());
    let (_cache, mut host) = importer_host();
    let importers = host.importers();
    let gltf = importers
        .iter()
        .find(|i| i.plugin_id == IMPORTER)
        .expect("import-gltf lists its format");
    assert_eq!(gltf.extensions, ["glb", "gltf"]);

    let request = || ImportRequest {
        file_name: "cube.gltf".into(),
        bytes: source.clone(),
        sibling_dir: Some(dir.path().to_owned()),
        params: BTreeMap::from([("duration".to_owned(), ParamValue::Number(2.0))]),
    };
    let imported = host.import(IMPORTER, "gltf", request()).unwrap();
    // Replay is deterministic: the same document, assets and messages every time.
    let again = host.import(IMPORTER, "gltf", request()).unwrap();
    assert_eq!(
        serde_json::to_value(&imported.project).unwrap(),
        serde_json::to_value(&again.project).unwrap()
    );
    assert_eq!(imported.assets, again.assets);
    assert_eq!(imported.messages, again.messages);

    assert_eq!(imported.assets.len(), 1);
    let asset = &imported.assets[0];
    assert_eq!(asset.name, "cube.glb");
    assert_eq!(asset.media_type, "model/gltf-binary");
    assert_eq!(&asset.bytes[..4], b"glTF");
    // The image was embedded as a buffer view, so no external file is left.
    let packed = String::from_utf8_lossy(&asset.bytes);
    assert!(!packed.contains("skin.png") && !packed.contains(".bin"));
    assert!(packed.contains("image/png"));
    assert!(
        imported
            .warnings()
            .iter()
            .any(|w| w.contains("textures are ignored")),
        "{:?}",
        imported.warnings()
    );
    assert!(imported.infos().iter().any(|i| i == "12 triangles"));

    // One 2 s viewer clip whose model is the packed asset.
    let clips: Vec<_> = imported
        .project
        .tracks()
        .iter()
        .flat_map(|t| t.clips().values())
        .collect();
    assert_eq!(clips.len(), 1);
    let ClipKind::Plugin { plugin_id, .. } = &clips[0].kind else {
        panic!("expected a plugin clip");
    };
    assert_eq!(plugin_id, VIEWER);
    assert_eq!(clips[0].range.end, Time(2 * SECOND));
    assert_eq!(
        clips[0].params.get("model"),
        Some(&ParamValue::AssetRef(Some(asset.id.clone())))
    );

    // Rendering the imported project shows the same pixels as the hand-built GLB: packing
    // kept the geometry and materials.
    let mut assets = AssetMap::new();
    assets.insert(asset.id.clone(), asset.bytes.clone().into());
    host.set_assets(assets);
    let scene = host.resolve(&evaluate(&imported.project, Time(0)), (160, 120));
    let ClipKind::Raster(frame) = &scene.clips[0].kind else {
        panic!("expected a raster frame, got {:?}", scene.clips[0].kind);
    };
    let (id, direct) = assets_of(&cube_glb());
    let (_c, mut reference) = viewer_host(SandboxLimits::default());
    reference.set_assets(direct);
    assert_eq!(
        frame,
        &render(&mut reference, &params(&id, &[]), 0, (160, 120)).unwrap()
    );
}

#[test]
fn self_contained_glb_is_kept_byte_for_byte() {
    let model = cube_glb();
    let (_cache, host) = importer_host();
    let imported = host
        .import(
            IMPORTER,
            "gltf",
            ImportRequest {
                file_name: "cube.glb".into(),
                bytes: model.clone(),
                ..ImportRequest::default()
            },
        )
        .unwrap();
    assert_eq!(imported.assets[0].bytes, model);
    assert_eq!(imported.assets[0].id, AssetId::of(&model));
    assert!(imported.warnings().is_empty(), "{:?}", imported.warnings());
}

#[test]
fn import_without_external_files_fails_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let source = write_split_gltf(dir.path());
    let (_cache, host) = importer_host();
    // No directory granted: the external buffer cannot be read.
    let error = host
        .import(
            IMPORTER,
            "gltf",
            ImportRequest {
                file_name: "cube.gltf".into(),
                bytes: source.clone(),
                ..ImportRequest::default()
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("buffer 0"), "{error}");
    // A broken file is an error, never a partial project.
    let error = host
        .import(
            IMPORTER,
            "gltf",
            ImportRequest {
                file_name: "broken.glb".into(),
                bytes: b"glTF\x02\x00\x00\x00\xff\xff\x00\x00".to_vec(),
                ..ImportRequest::default()
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("invalid-input"), "{error}");
}
