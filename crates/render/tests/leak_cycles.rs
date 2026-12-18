//! Heap-flatness regression tests for repeated render cycles and image-cache bounds.
//!
//! Rendering is a pure function: no per-frame state may be retained between
//! calls, engine caches (decoded images, encoded media, glyph atlas) must stay
//! bounded, and `ResourcePool::gc` must allow backend image caches to release
//! unused assets. Run with `cargo test -p animathio-render --test leak_cycles`.
use animathio_core::{
    AssetId, ClipId, ClipKind, Color, CoordinateSpace, Fit, PathVerb, Point, Project, Scene,
    SceneClip, StrokeStyle, TICKS_PER_SECOND, TextAlignment, TextElement, Time, TrackId, Transform,
    VectorElement, VectorScene, evaluate,
};
use animathio_render::{Frame, RenderCtx, render, sample};
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

/// Render cycles measured after the warm-up pass: 1,440 frames total.
const RENDER_CYCLES: usize = 120;
const FRAMES_PER_CYCLE: usize = 12;
/// Distinct 128x128 RGBA images (64 KiB decoded, below glibc's mmap threshold)
/// churned past the 32-entry backend paint cache per pass.
const IMAGE_CHURN_COUNT: usize = 256;
/// Number of churn+GC passes after warmup. If `CpuBackend::images` cap is broken,
/// RSS climbs by ~16 MiB per pass.
const IMAGE_CHURN_PASSES: usize = 3;

const MAX_RSS_GROWTH_BYTES: usize = 4 * 1024 * 1024;

#[cfg(target_os = "linux")]
/// Anonymous memory the process owns: resident (`RssAnon`) plus swapped out (`VmSwap`), so
/// pages swapped out at the baseline and back in later under load do not read as growth.
fn rss_anon_bytes() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.split_whitespace().next()?.parse::<usize>().ok())
    };
    let resident = field("RssAnon:").expect("RssAnon missing from /proc/self/status");
    (resident + field("VmSwap:").unwrap_or(0)) * 1024
}

/// Only Linux reports this; elsewhere the memory check compares two zeros.
#[cfg(not(target_os = "linux"))]
fn rss_anon_bytes() -> usize {
    0
}

fn text_and_vector_clip(step: usize) -> SceneClip {
    let size = 18.0 + f64::from(u32::try_from(step % 9).expect("small")) * 3.0;
    let scene = VectorScene {
        coordinate_space: CoordinateSpace::Canvas,
        elements: vec![
            VectorElement::FillPath {
                path: vec![
                    PathVerb::MoveTo(Point::new(40.0, 40.0)),
                    PathVerb::LineTo(Point::new(280.0, 40.0)),
                    PathVerb::LineTo(Point::new(280.0, 160.0)),
                    PathVerb::Close,
                ],
                color: Color::rgba(42, 186, 170, 200),
            },
            VectorElement::StrokePath {
                path: vec![
                    PathVerb::MoveTo(Point::new(60.0, 200.0)),
                    PathVerb::CubicTo(
                        Point::new(140.0, 100.0),
                        Point::new(220.0, 300.0),
                        Point::new(340.0, 200.0),
                    ),
                ],
                style: StrokeStyle {
                    width: 4.0,
                    color: Color::rgb(251, 146, 60),
                    ..StrokeStyle::default()
                },
            },
            VectorElement::TextRun(TextElement {
                align: TextAlignment::Left,
                text: format!("Frame {step} α+β=γ"),
                font_size: size,
                x: 64.0,
                y: 80.0,
                color: Color::rgb(240, 245, 255),
            }),
        ],
    };
    SceneClip {
        track: TrackId(9),
        id: ClipId(99),
        kind: ClipKind::Vector(scene),
        source_time: Time(0),
        source_taps: Vec::new(),
        transform: Transform::default(),
        fit: Fit::Stretch,
        params: BTreeMap::new(),
        effects: Vec::new(),
        transition: None,
    }
}

fn synthetic_png(seed: u16, width: u32, height: u32) -> Vec<u8> {
    let mut pixels = vec![0_u8; width as usize * height as usize * 4];
    for (idx, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        px[0] = u8::try_from(seed & 0xff)
            .expect("masked")
            .wrapping_add(u8::try_from(idx & 0xff).expect("masked"));
        px[1] = u8::try_from((seed >> 4) & 0xff)
            .expect("masked")
            .wrapping_add(u8::try_from((idx >> 8) & 0xff).expect("masked"));
        px[2] = 200;
        px[3] = 255;
    }
    let frame = Frame {
        size: (width, height),
        pixels,
    };
    let mut encoded = Vec::new();
    frame.write_png(&mut encoded).expect("encode png");
    encoded
}

fn image_scene(id: AssetId) -> Scene {
    Scene {
        canvas: (512, 512),
        background: [0, 0, 0, 255],
        clips: vec![SceneClip {
            track: TrackId(0),
            id: ClipId(1),
            kind: ClipKind::Image(id),
            source_time: Time(0),
            source_taps: Vec::new(),
            transform: Transform::default(),
            fit: Fit::Stretch,
            params: BTreeMap::new(),
            effects: Vec::new(),
            transition: None,
        }],
    }
}

/// Renders and drops `IMAGE_CHURN_COUNT` images. Returns the anonymous memory while all of them
/// are still held. After the `gc`, glibc sometimes gives the freed pages back to
/// the system and sometimes keeps them, so a reading taken there differs by about 18 MiB between
/// runs that retain nothing. At this point the pages are in use either way.
fn run_image_churn_pass(ctx: &mut RenderCtx, pass: u16) -> usize {
    let size = (128_u32, 128_u32);
    let mut weaks: Vec<Weak<Frame>> = Vec::with_capacity(IMAGE_CHURN_COUNT);
    for i in 0..IMAGE_CHURN_COUNT {
        let seed = pass * 256 + u16::try_from(i).expect("small");
        let id = ctx.resources.add(synthetic_png(seed, 128, 128));
        render(&image_scene(id.clone()), ctx, size).expect("churn image render");
        let frame = ctx.resources.image(&id).expect("decoded image present");
        weaks.push(Arc::downgrade(&frame));
    }
    let held_rss = rss_anon_bytes();
    ctx.resources.gc(&Project::default());
    render(&Scene::default(), ctx, size).expect("render after gc");

    assert_eq!(ctx.resources.decoded_images(), 0);
    assert_eq!(ctx.resources.len(), 0);
    assert!(
        weaks.iter().all(|w| w.strong_count() == 0),
        "backend image cache retained a strong Frame reference after gc"
    );
    held_rss
}

#[test]
fn repeated_render_and_image_gc_cycles_keep_heap_flat() {
    let sample = sample::build().expect("sample project");
    let mut ctx = RenderCtx::from_assets(sample.assets.clone()).expect("sample assets");
    let size = (1280_u32, 720_u32);
    let total_ticks = TICKS_PER_SECOND * 3;
    let frame_ticks = |index: usize| Time(i64::try_from(index).unwrap() * total_ticks / 12);

    // Warm up text/glyph atlas, frame-sized buffers, and two image-churn+GC passes
    // so both the render buffers and glibc's malloc/mmap arenas reach steady state.
    // The last of these passes gives the RSS baseline.
    for index in 0..FRAMES_PER_CYCLE {
        let mut scene = evaluate(&sample.project, frame_ticks(index));
        scene.clips.push(text_and_vector_clip(index));
        render(&scene, &mut ctx, size).expect("warm-up render");
    }
    let mut baseline_rss = 0;
    for pass in 0..2_u16 {
        baseline_rss = run_image_churn_pass(&mut ctx, pass);
    }
    for (id, bytes) in &sample.assets {
        ctx.resources
            .insert(id.clone(), bytes.clone())
            .expect("reinsert sample");
    }
    render(&evaluate(&sample.project, frame_ticks(0)), &mut ctx, size).expect("re-decode sample");
    ctx.resources.gc(&sample.project);

    let baseline_images = ctx.resources.decoded_images();
    let baseline_assets = ctx.resources.len();

    for cycle in 0..RENDER_CYCLES {
        for index in 0..FRAMES_PER_CYCLE {
            let mut scene = evaluate(&sample.project, frame_ticks(index));
            scene
                .clips
                .push(text_and_vector_clip(cycle * FRAMES_PER_CYCLE + index));
            let frame = render(&scene, &mut ctx, size).expect("render");
            assert_eq!(frame.size, size, "frame keeps the requested size");
        }
        ctx.resources.gc(&sample.project);
    }

    assert_eq!(
        ctx.resources.decoded_images(),
        baseline_images,
        "decoded image cache must not grow across cycles"
    );
    assert_eq!(
        ctx.resources.len(),
        baseline_assets,
        "encoded asset registry must not grow across cycles"
    );

    let mut final_rss = baseline_rss;
    for pass in 1..=IMAGE_CHURN_PASSES {
        final_rss = run_image_churn_pass(&mut ctx, u16::try_from(pass).expect("small"));
    }

    let growth = final_rss.saturating_sub(baseline_rss);
    assert!(
        growth <= MAX_RSS_GROWTH_BYTES,
        "anonymous RSS grew by {growth} B over {RENDER_CYCLES} render cycles and \
         {IMAGE_CHURN_PASSES} image-churn/gc passes \
         (baseline {baseline_rss} B, final {final_rss} B, cap {MAX_RSS_GROWTH_BYTES} B)"
    );
}
