//! GPU preview backend vs the CPU reference on the golden fixtures.
//! Skipped (with a message) when no GPU adapter is available, as on CI.
#![cfg(feature = "gpu")]
mod common;
use animathio_core::AssetMap;
use animathio_core::{
    AssetId, ClipId, ClipKind, EffectId, EffectInstance, Rounding, Scene, SceneClip, Time, TrackId,
    Transform, evaluate,
};
use animathio_format::{Bundle, Limits, read_amio, read_json};
use animathio_render::{CpuBackend, Frame, GpuBackend, PlaceholderFrameSource, RenderCtx};
use common::render;
use std::{collections::BTreeMap, fs::File, path::Path};

/// Antialiasing differs slightly between the CPU and GPU rasterizers, so compare with
/// a mean-error bound plus a cap on the share of clearly different channels.
const MAX_MEAN_ERROR: f64 = 1.5;
const LARGE_ERROR: u8 = 24;
const MAX_LARGE_SHARE: f64 = 0.01;

fn gpu() -> Option<GpuBackend> {
    match GpuBackend::new() {
        Ok(gpu) => Some(gpu),
        Err(error) => {
            eprintln!("skipping GPU comparison: {error}");
            None
        }
    }
}

fn load(project: &str) -> Bundle {
    let input = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(project);
    if project.ends_with("amio") {
        return read_amio(File::open(input).unwrap(), Limits::default()).unwrap();
    }
    let project = read_json(File::open(&input).unwrap()).unwrap();
    let assets = project
        .assets()
        .keys()
        .map(|id| {
            let path = input.parent().unwrap().join("assets").join(id.as_str());
            (id.clone(), std::fs::read(path).unwrap().into())
        })
        .collect();
    Bundle { project, assets }
}

fn ctx(assets: &AssetMap, gpu: Option<GpuBackend>) -> RenderCtx {
    let mut ctx = match gpu {
        Some(gpu) => RenderCtx::new(gpu, PlaceholderFrameSource::default()),
        None => RenderCtx::new(CpuBackend::default(), PlaceholderFrameSource::default()),
    };
    for (id, bytes) in assets {
        ctx.resources.insert(id.clone(), bytes.clone()).unwrap();
    }
    ctx.set_effect_processor(animathio_plugin_host::test_support::effect_processor());
    ctx
}

fn compare(name: &str, cpu: &Frame, gpu: &Frame) {
    assert_eq!(cpu.size, gpu.size, "{name}: size");
    let mut total = 0u64;
    let mut large = 0usize;
    for (a, b) in cpu.pixels.iter().zip(&gpu.pixels) {
        let diff = a.abs_diff(*b);
        total += u64::from(diff);
        if diff > LARGE_ERROR {
            large += 1;
        }
    }
    #[allow(clippy::cast_precision_loss)]
    let (mean, share) = (
        total as f64 / cpu.pixels.len() as f64,
        large as f64 / cpu.pixels.len() as f64,
    );
    eprintln!("{name}: mean error {mean:.3}, large-error share {share:.5}");
    if mean > MAX_MEAN_ERROR || share > MAX_LARGE_SHARE {
        let dir = std::env::temp_dir();
        cpu.save_png(dir.join(format!("animathio-gpu-{name}-cpu.png")))
            .unwrap();
        gpu.save_png(dir.join(format!("animathio-gpu-{name}-gpu.png")))
            .unwrap();
        panic!("{name}: GPU frame differs from CPU (mean {mean:.3}, large share {share:.5})");
    }
}

#[test]
fn gpu_matches_cpu_on_golden_fixtures() {
    let Some(gpu) = gpu() else { return };
    let mut gpu_ctx = None;
    let mut gpu = Some(gpu);
    for (project, frame, name) in [
        ("sample.amio", 0, "sample-start"),
        ("sample.amio", 30, "sample-midpoint"),
        ("sample.amio", 60, "sample-last-keyframe"),
        ("sample.amio", 90, "sample-end"),
        ("media.json", 15, "media-placeholders"),
    ] {
        let bundle = load(project);
        let time = bundle
            .project
            .frame_rate()
            .frame_to_time(frame, Rounding::Nearest)
            .unwrap();
        let scene = evaluate(&bundle.project, time);
        // Reuse one GPU backend (device, renderer, target) across all fixtures.
        let gpu_ctx = gpu_ctx.get_or_insert_with(|| ctx(&bundle.assets, gpu.take()));
        for (id, bytes) in &bundle.assets {
            gpu_ctx.resources.insert(id.clone(), bytes.clone()).unwrap();
        }
        let mut cpu_ctx = ctx(&bundle.assets, None);
        for size in [(320, 180), (333, 187)] {
            let expected = render(&scene, &mut cpu_ctx, size).unwrap();
            let actual = render(&scene, gpu_ctx, size).unwrap();
            compare(&format!("{name}-{}x{}", size.0, size.1), &expected, &actual);
        }
    }
}

#[test]
fn gpu_composites_cpu_effect_layers() {
    let Some(gpu) = gpu() else { return };
    let bytes =
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/effects.png"))
            .unwrap();
    let id = AssetId::of(&bytes);
    let mut effect = EffectInstance::basic(EffectId(1), "blur");
    effect.params.insert("radius".to_owned(), 3.0);
    let scene = Scene {
        canvas: (0, 0),
        background: [0; 4],
        clips: vec![SceneClip {
            track: TrackId(0),
            id: ClipId(0),
            kind: ClipKind::Image(id.clone()),
            source_time: Time(0),
            source_taps: Vec::new(),
            fit: animathio_core::Fit::Stretch,
            transform: Transform {
                opacity: 0.75,
                ..Transform::default()
            },
            params: BTreeMap::new(),
            effects: vec![effect],
            transition: None,
        }],
    };
    let assets = AssetMap::from([(id, bytes.into())]);
    let expected = render(&scene, &mut ctx(&assets, None), (64, 64)).unwrap();
    let actual = render(&scene, &mut ctx(&assets, Some(gpu)), (64, 64)).unwrap();
    compare("effect-blur", &expected, &actual);
}

#[test]
fn gpu_matches_cpu_glyph_counters() {
    let Some(gpu) = gpu() else { return };
    let mut gpu_ctx = ctx(&BTreeMap::new(), Some(gpu));
    let mut cpu_ctx = ctx(&BTreeMap::new(), None);
    for kind in ["normalized", "canvas", "classic", "title"] {
        let scene = common::glyphs::scene(kind);
        for size in [(480, 270), (481, 271)] {
            let cpu = render(&scene, &mut cpu_ctx, size).unwrap();
            let gpu = render(&scene, &mut gpu_ctx, size).unwrap();
            compare(kind, &cpu, &gpu);
        }
    }
}

#[test]
fn gpu_matches_cpu_project_background() {
    let Some(gpu) = gpu() else { return };
    let scene = Scene {
        background: [240, 230, 210, 255],
        ..Scene::default()
    };
    let cpu = render(&scene, &mut ctx(&BTreeMap::new(), None), (32, 24)).unwrap();
    let gpu = render(&scene, &mut ctx(&BTreeMap::new(), Some(gpu)), (32, 24)).unwrap();
    compare("project-background", &cpu, &gpu);
}

#[test]
fn gpu_matches_cpu_raster_source_clips() {
    raster_gpu_matches_cpu(
        "raster-sphere",
        "com.example.orbit-sphere",
        serde_json::json!({ "spin": 45.0 }),
    );
}

#[test]
fn gpu_matches_cpu_math_3d_clips() {
    raster_gpu_matches_cpu(
        "raster-math-3d",
        "org.animathio.math-3d",
        serde_json::json!({ "spin": 45.0, "object": "parametric", "opacity": 0.7 }),
    );
}

fn raster_gpu_matches_cpu(name: &str, plugin_id: &str, params: serde_json::Value) {
    let Some(gpu) = gpu() else { return };
    let scene = Scene {
        background: [20, 20, 30, 255],
        canvas: (0, 0),
        clips: vec![SceneClip {
            track: TrackId(0),
            id: ClipId(0),
            kind: ClipKind::Plugin {
                plugin_id: plugin_id.into(),
                params,
            },
            source_time: Time(705_600_000 / 2),
            source_taps: Vec::new(),
            fit: animathio_core::Fit::Contain,
            transform: Transform {
                opacity: 0.8,
                ..Transform::default()
            },
            params: BTreeMap::new(),
            effects: Vec::new(),
            transition: None,
        }],
    };
    let mut gpu_ctx = ctx(&BTreeMap::new(), Some(gpu));
    let mut cpu_ctx = ctx(&BTreeMap::new(), None);
    for size in [(320, 180), (333, 187)] {
        let cpu = render(&scene, &mut cpu_ctx, size).unwrap();
        let gpu = render(&scene, &mut gpu_ctx, size).unwrap();
        compare(&format!("{name}-{}x{}", size.0, size.1), &cpu, &gpu);
    }
}
