//! Repeatable CPU-render benchmark and leak-cycle harness (not part of CI).
//!
//! Renders either the built-in sample project (`--scene sample`) or a 1080p
//! still-image + multi-line vector text + path scene (`--scene rich`), printing
//! wall time per frame. Run with:
//!
//! ```bash
//! cargo run --release -p animathio-render --example render_bench --locked -- --scene rich --frames 60
//! ```

use animathio_core::{
    ClipId, ClipKind, Color, CoordinateSpace, Fit, PathVerb, Point, Scene, SceneClip, StrokeStyle,
    TICKS_PER_SECOND, TextAlignment, TextElement, Time, TrackId, Transform, VectorElement,
    VectorScene, evaluate,
};
use animathio_render::{Frame, RenderCtx, render};
use std::collections::BTreeMap;
use std::time::Instant;

fn arg_value(args: &mut impl Iterator<Item = String>, default: usize) -> usize {
    args.next()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
        .max(1)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn rich_backdrop() -> Vec<u8> {
    let (w, h) = (1920_u32, 1080_u32);
    let mut pixels = vec![0_u8; w as usize * h as usize * 4];
    for (idx, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = idx % w as usize;
        let y = idx / w as usize;
        px[0] = ((x * 255) / w as usize) as u8;
        px[1] = ((y * 255) / h as usize) as u8;
        px[2] = 180;
        px[3] = 220;
    }
    let mut encoded = Vec::new();
    Frame {
        size: (w, h),
        pixels,
    }
    .write_png(&mut encoded)
    .expect("encode 1080p backdrop");
    encoded
}

#[allow(clippy::cast_precision_loss)]
fn rich_scene(image_id: animathio_core::AssetId, frame: usize) -> Scene {
    let phase = (frame as f64) * 0.08;
    let vector = VectorScene {
        coordinate_space: CoordinateSpace::Canvas,
        elements: vec![
            VectorElement::FillPath {
                path: vec![
                    PathVerb::MoveTo(Point::new(120.0, 120.0)),
                    PathVerb::LineTo(Point::new(960.0, 120.0)),
                    PathVerb::LineTo(Point::new(960.0, 520.0)),
                    PathVerb::LineTo(Point::new(120.0, 520.0)),
                    PathVerb::Close,
                ],
                color: Color::rgba(20, 30, 55, 210),
            },
            VectorElement::StrokePath {
                path: vec![
                    PathVerb::MoveTo(Point::new(160.0, 720.0)),
                    PathVerb::CubicTo(
                        Point::new(500.0, 380.0 + phase.sin() * 60.0),
                        Point::new(900.0, 920.0 - phase.cos() * 60.0),
                        Point::new(1720.0, 680.0),
                    ),
                ],
                style: StrokeStyle {
                    width: 6.0,
                    color: Color::rgb(251, 146, 60),
                    ..StrokeStyle::default()
                },
            },
            VectorElement::TextRun(TextElement {
                align: TextAlignment::Left,
                text: "AniMathIO 2.x Benchmark\n∫₀^∞ e^{-x²} dx = √π / 2\nα + β = γ".into(),
                font_size: 48.0,
                x: 160.0,
                y: 180.0,
                color: Color::rgb(240, 245, 255),
            }),
        ],
    };
    Scene {
        canvas: (1920, 1080),
        background: [17, 24, 39, 255],
        clips: vec![
            SceneClip {
                track: TrackId(0),
                id: ClipId(1),
                kind: ClipKind::Image(image_id),
                source_time: Time(0),
                source_taps: Vec::new(),
                transform: Transform {
                    opacity: 0.9,
                    ..Transform::default()
                },
                fit: Fit::Stretch,
                params: BTreeMap::new(),
                effects: Vec::new(),
                transition: None,
            },
            SceneClip {
                track: TrackId(1),
                id: ClipId(2),
                kind: ClipKind::Vector(vector),
                source_time: Time(0),
                source_taps: Vec::new(),
                transform: Transform::default(),
                fit: Fit::Stretch,
                params: BTreeMap::new(),
                effects: Vec::new(),
                transition: None,
            },
        ],
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss
)]
fn main() {
    let mut args = std::env::args().skip(1);
    let mut frames = 60_usize;
    let mut warmup = 10_usize;
    let mut width = 1280_u32;
    let mut height = 720_u32;
    let mut repeats = 1_usize;
    let mut scene_kind = String::from("sample");
    let mut dump = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--frames" => frames = arg_value(&mut args, frames),
            "--warmup" => warmup = arg_value(&mut args, warmup),
            "--width" => width = arg_value(&mut args, width as usize) as u32,
            "--height" => height = arg_value(&mut args, height as usize) as u32,
            "--repeats" => repeats = arg_value(&mut args, repeats),
            "--scene" => scene_kind = args.next().expect("--scene sample|rich"),
            "--dump" => dump = Some(args.next().expect("--dump DIR")),
            other => {
                eprintln!("unknown arg {other}");
                std::process::exit(2);
            }
        }
    }

    let sample = animathio_render::sample::build().expect("sample project");
    let total_ticks = TICKS_PER_SECOND * 3;
    let mut ctx = RenderCtx::from_assets(sample.assets.clone()).expect("sample assets");
    let rich_id = (scene_kind == "rich").then(|| ctx.resources.add(rich_backdrop()));
    if scene_kind == "rich" && width == 1280 && height == 720 {
        width = 1920;
        height = 1080;
    }
    let size = (width, height);

    for repeat in 0..repeats {
        let mut per_frame = Vec::with_capacity(frames);
        for frame in 0..frames {
            let scene = if let Some(ref id) = rich_id {
                rich_scene(id.clone(), frame)
            } else {
                let ticks = Time(frame as i64 * total_ticks / frames.max(1) as i64);
                evaluate(&sample.project, ticks)
            };
            let start = Instant::now();
            let rendered = render(&scene, &mut ctx, size).expect("render");
            let elapsed = start.elapsed();
            if let Some(dir) = &dump {
                let path = std::path::Path::new(dir).join(format!("frame-{frame:04}.png"));
                rendered.save_png(&path).expect("save png");
            }
            drop(rendered);
            if frame >= warmup {
                per_frame.push(elapsed.as_secs_f64() * 1000.0);
            }
        }
        per_frame.sort_by(|a, b| a.partial_cmp(b).expect("finite times"));
        let n = per_frame.len();
        let mean = per_frame.iter().sum::<f64>() / n.max(1) as f64;
        let median = per_frame.get(n / 2).copied().unwrap_or(mean);
        let min = per_frame.first().copied().unwrap_or(0.0);
        println!(
            "repeat {repeat} ({scene_kind}): frames {frames} ({width}x{height}): min {min:.2} ms median {median:.2} ms mean {mean:.2} ms"
        );
    }
    animathio_core::timing::report();
}
