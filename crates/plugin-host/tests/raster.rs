//! ABI 1.4 raster-source plugins: loading, sandbox limits, caching and scene resolution.
use std::collections::BTreeMap;

use animathio_core::{ClipId, ClipKind, ParamValue, Scene, SceneClip, Time, TrackId, Transform};
use animathio_plugin_api::{PluginKind, PluginPackage};
use animathio_plugin_host::{HostError, PluginHost, SandboxLimits, test_support};
use serde_json::json;

const SPHERE: &str = "com.example.orbit-sphere";

fn sphere_package() -> PluginPackage {
    test_support::packages_for_tests()
        .iter()
        .find(|package| package.manifest.id == SPHERE)
        .expect("orbit-sphere example is built for tests")
        .clone()
}

fn limited_host(limits: SandboxLimits) -> (tempfile::TempDir, PluginHost) {
    let cache = tempfile::tempdir().unwrap();
    let mut host = PluginHost::with_limits(cache.path(), limits).unwrap();
    host.load_plugin_package(sphere_package()).unwrap();
    (cache, host)
}

fn render(
    host: &mut PluginHost,
    params: &BTreeMap<String, ParamValue>,
    time: i64,
) -> Result<animathio_core::RasterFrame, HostError> {
    host.render_raster_clip(SPHERE, params, &json!({}), time, (96, 64))
}

fn scene_with(kind: ClipKind) -> Scene {
    Scene {
        background: [0, 0, 0, 255],
        canvas: (96, 64),
        clips: vec![SceneClip {
            track: TrackId(1),
            id: ClipId(1),
            kind,
            source_time: Time(0),
            source_taps: Vec::new(),
            transform: Transform::default(),
            fit: animathio_core::Fit::default(),
            params: BTreeMap::new(),
            effects: Vec::new(),
            transition: None,
        }],
    }
}

#[test]
fn orbit_sphere_loads_as_a_raster_source_with_a_keyframeable_schema() {
    let host = test_support::host();
    assert!(host.is_raster_source(SPHERE));
    assert!(!host.is_raster_source("org.animathio.text"));
    let plugin = host.get_plugin(SPHERE).unwrap();
    assert_eq!(plugin.manifest.api_version, "1.4.0");
    assert_eq!(plugin.manifest.kinds, [PluginKind::RasterSource]);
    assert_eq!(plugin.wit_manifest.kinds, ["raster-source"]);
    let schema = host.get_inspector_schema(SPHERE).unwrap();
    let ids: Vec<_> = schema.params.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["yaw", "pitch", "spin", "radius", "color", "grid"]);
    assert!(schema.params.iter().all(|p| p.keyframeable));
}

#[test]
fn frames_are_deterministic_cached_and_follow_params_and_time() {
    let mut host = test_support::host();
    let mut other = test_support::host();
    let params = BTreeMap::from([("spin".to_owned(), ParamValue::Number(90.0))]);
    let first = render(&mut host, &params, 0).unwrap();
    assert_eq!(first.size(), (96, 64));
    assert_eq!(first.pixels().len(), 96 * 64 * 4);
    // Corners are transparent, the centre is an opaque, lit sphere.
    assert_eq!(&first.pixels()[..4], &[0, 0, 0, 0]);
    let centre = (32 * 96 + 48) * 4;
    assert_eq!(first.pixels()[centre + 3], 255);
    assert!(first.pixels()[centre + 2] > 0);

    // A second host (a fresh sandbox) renders the same bytes.
    assert_eq!(render(&mut other, &params, 0).unwrap(), first);

    let misses = host.cache_misses();
    let hits = host.cache_hits();
    let again = render(&mut host, &params, 0).unwrap();
    assert_eq!(again, first);
    assert_eq!(host.cache_misses(), misses);
    assert_eq!(host.cache_hits(), hits + 1);
    // The cached frame shares its pixels instead of copying them.
    assert!(std::sync::Arc::ptr_eq(
        again.shared_pixels(),
        first.shared_pixels()
    ));

    // Spin turns the grid over time; yaw does the same at a fixed time.
    let later = render(&mut host, &params, 705_600_000 / 4).unwrap();
    assert_ne!(later, first);
    let yawed = BTreeMap::from([
        ("spin".to_owned(), ParamValue::Number(90.0)),
        ("yaw".to_owned(), ParamValue::Number(52.5)),
    ]);
    // 30 deg default + 90 deg/s * 0.25 s == 52.5 deg at t = 0.
    assert_eq!(render(&mut host, &yawed, 0).unwrap(), later);

    host.clear_output_cache();
    let misses = host.cache_misses();
    assert_eq!(render(&mut host, &params, 0).unwrap(), first);
    assert_eq!(host.cache_misses(), misses + 1);
}

#[test]
fn resolve_turns_raster_clips_into_transient_frames() {
    let mut host = test_support::host();
    let scene = scene_with(ClipKind::Plugin {
        plugin_id: SPHERE.into(),
        params: json!({ "grid": false }),
    });
    let resolved = host.resolve(&scene, (96, 64));
    let ClipKind::Raster(frame) = &resolved.clips[0].kind else {
        panic!("expected a raster frame, got {:?}", resolved.clips[0].kind);
    };
    assert_eq!(frame.size(), (96, 64));
    // Raster frames never serialize, so they cannot leak into saved projects.
    assert!(serde_json::to_string(&resolved.clips[0].kind).is_err());
    // A raster plugin is not a vector source.
    let error = host
        .render_clip(SPHERE, &BTreeMap::new(), &json!({}), 0, (96, 64))
        .unwrap_err();
    assert!(error.to_string().contains("raster-source"), "{error}");
}

#[test]
fn canvas_over_the_pixel_limit_fails_before_running_the_plugin() {
    let (_cache, mut host) = limited_host(SandboxLimits {
        max_raster_pixels: 96 * 64 - 1,
        ..SandboxLimits::default()
    });
    let error = render(&mut host, &BTreeMap::new(), 0).unwrap_err();
    assert!(error.to_string().contains("limit-exceeded"), "{error}");
    // Smaller canvases still render.
    host.render_raster_clip(SPHERE, &BTreeMap::new(), &json!({}), 0, (32, 32))
        .unwrap();
}

#[test]
fn fuel_and_memory_exhaustion_trap_and_resolve_to_error_clips() {
    let (_cache, mut host) = limited_host(SandboxLimits {
        fuel_per_call: 200_000,
        raster_fuel_per_pixel: 0,
        ..SandboxLimits::default()
    });
    let error = render(&mut host, &BTreeMap::new(), 0).unwrap_err();
    assert!(matches!(error, HostError::Trapped(_)), "{error}");
    let scene = scene_with(ClipKind::Plugin {
        plugin_id: SPHERE.into(),
        params: json!({}),
    });
    let resolved = host.resolve(&scene, (96, 64));
    assert!(
        matches!(&resolved.clips[0].kind, ClipKind::Error(message) if message.contains(SPHERE)),
        "{:?}",
        resolved.clips[0].kind
    );

    // The per-pixel fuel allowance is what pays for a frame: the same base budget succeeds
    // once each pixel brings its own fuel.
    let (_cache, mut host) = limited_host(SandboxLimits {
        fuel_per_call: 200_000,
        ..SandboxLimits::default()
    });
    render(&mut host, &BTreeMap::new(), 0).unwrap();

    // A memory ceiling below the guest's needs traps too instead of growing.
    let (_cache, mut host) = limited_host(SandboxLimits {
        raster_memory_bytes: 64 * 1024,
        ..SandboxLimits::default()
    });
    let error = render(&mut host, &BTreeMap::new(), 0).unwrap_err();
    assert!(matches!(error, HostError::Trapped(_)), "{error}");
}

#[test]
fn raster_source_kind_must_match_describe_and_the_abi() {
    let cache = tempfile::tempdir().unwrap();
    let mut host = PluginHost::new(cache.path()).unwrap();
    // A 1.4 raster component claiming to be a vector source fails the source contract.
    let mut package = sphere_package();
    package.manifest.kinds = vec![PluginKind::ClipSource];
    assert!(host.load_plugin_package(package).is_err());
    // The raster-source kind needs api_version 1.4.0.
    let mut package = sphere_package();
    package.manifest.api_version = "1.3.0".into();
    assert!(host.load_plugin_package(package).is_err());
    assert!(host.loaded_plugin_ids().is_empty());
    host.load_plugin_package(sphere_package()).unwrap();
    assert!(host.unload_plugin(SPHERE));
    assert!(!host.is_raster_source(SPHERE));
}

/// The frozen ABI 1.4 build of the sphere and today's 1.5 build of the same source draw
/// the same bytes: the 1.5 bump changed nothing a 1.4 raster source relies on.
#[test]
fn frozen_1_4_sphere_matches_the_current_build() {
    let cache = tempfile::tempdir().unwrap();
    let mut frozen = PluginHost::new(cache.path()).unwrap();
    let id = frozen
        .load_plugin_package(
            PluginPackage::from_bytes(include_bytes!("fixtures/orbit-sphere-1.0.0.amplugin"))
                .unwrap(),
        )
        .unwrap();
    assert_eq!(id, SPHERE);
    let params = BTreeMap::from([("spin".to_owned(), ParamValue::Number(45.0))]);
    let old = frozen
        .render_raster_clip(SPHERE, &params, &json!({}), 705_600_000, (96, 64))
        .unwrap();
    let mut current = test_support::host();
    assert_eq!(render(&mut current, &params, 705_600_000).unwrap(), old);
}
