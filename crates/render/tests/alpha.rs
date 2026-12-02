//! Alpha video compositing goldens (VP9-alpha `WebM`, `ProRes` 4444 MOV, and PNG sequence)
//! plus sequence seek and retime verification through `RenderCtx::from_assets`.

use animathio_core::*;
use animathio_media::encode_png_sequence;
use animathio_render::{RenderCtx, render};
use image::{ImageFormat, Rgba, RgbaImage};
use std::{collections::BTreeMap, io::Cursor, path::Path};

fn build_bg_png() -> (AssetId, Vec<u8>) {
    let mut bg_img = RgbaImage::new(64, 32);
    for y in 0..32 {
        for x in 0..64 {
            let px = if y < 16 {
                Rgba([240, 220, 40, 255])
            } else {
                Rgba([40, 140, 220, 255])
            };
            bg_img.put_pixel(x, y, px);
        }
    }
    let mut bg_png = Vec::new();
    bg_img
        .write_to(&mut Cursor::new(&mut bg_png), ImageFormat::Png)
        .unwrap();
    (AssetId::of(&bg_png), bg_png)
}

fn setup_two_track_project(
    overlay_bytes: Vec<u8>,
    overlay_media_type: &str,
    fps: FrameRate,
    duration: Time,
) -> (Project, BTreeMap<AssetId, Vec<u8>>) {
    let (bg_id, bg_png) = build_bg_png();
    let overlay_id = AssetId::of(&overlay_bytes);

    let mut project = Project::new(fps);
    Command::SetSettings {
        frame_rate: fps,
        width: 64,
        height: 32,
        background: [0, 0, 0, 255],
        duration: Time(0),
    }
    .apply(&mut project)
    .unwrap();
    Command::AddAsset {
        id: bg_id.clone(),
        asset: Asset {
            name: "bg.png".into(),
            media_type: "image/png".into(),
        },
    }
    .apply(&mut project)
    .unwrap();
    Command::AddAsset {
        id: overlay_id.clone(),
        asset: Asset {
            name: "overlay".into(),
            media_type: overlay_media_type.into(),
        },
    }
    .apply(&mut project)
    .unwrap();
    Command::AddTrack {
        track: Track::new(TrackId(1), "bottom"),
        index: 0,
    }
    .apply(&mut project)
    .unwrap();
    Command::AddTrack {
        track: Track::new(TrackId(2), "top"),
        index: 1,
    }
    .apply(&mut project)
    .unwrap();

    let range = TimeRange::new(Time(0), duration).unwrap();
    Command::AddClip {
        track: TrackId(1),
        clip: Clip::new(ClipId(1), ClipKind::Image(bg_id.clone()), range),
    }
    .apply(&mut project)
    .unwrap();
    Command::AddClip {
        track: TrackId(2),
        clip: Clip::new(ClipId(2), ClipKind::Video(overlay_id.clone()), range),
    }
    .apply(&mut project)
    .unwrap();

    let mut assets = BTreeMap::new();
    assets.insert(bg_id, bg_png);
    assets.insert(overlay_id, overlay_bytes);
    (project, assets)
}

fn check_golden(actual: &animathio_render::Frame, name: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("{name}.png"));
    if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
        actual.save_png(&path).unwrap();
    }
    let expected = image::open(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; regenerate with UPDATE_GOLDEN=1", path.display()))
        .to_rgba8();
    assert_eq!(expected.dimensions(), actual.size);
    let diffs = expected
        .as_raw()
        .iter()
        .zip(&actual.pixels)
        .filter(|(a, b)| a != b)
        .count();
    if diffs != 0 {
        let output = std::env::temp_dir().join(format!("animathio-{name}-actual.png"));
        actual.save_png(&output).unwrap();
        panic!(
            "{diffs} channels differed from CPU golden; actual frame: {}",
            output.display()
        );
    }
}

fn pixel(frame: &animathio_render::Frame, x: u32, y: u32) -> [u8; 4] {
    let p = (y as usize * frame.size.0 as usize + x as usize) * 4;
    [
        frame.pixels[p],
        frame.pixels[p + 1],
        frame.pixels[p + 2],
        frame.pixels[p + 3],
    ]
}

fn assert_alpha_composite_quadrants(frame: &animathio_render::Frame, label: &str) {
    // Left half (8, 8): opaque red from upper track covers yellow lower track.
    let left = pixel(frame, 8, 8);
    assert!(
        left[0] > 200 && left[1] < 40 && left[2] < 40 && left[3] == 255,
        "{label} opaque left expected red, got {left:?}"
    );
    // Top-right (48, 8): semi-transparent blue/green over yellow lower track [240, 220, 40].
    let top_right = pixel(frame, 48, 8);
    assert!(
        top_right[0] > 90 && top_right[0] < 160 && top_right[2] > 100 && top_right[3] == 255,
        "{label} semi-transparent top-right expected blend over yellow, got {top_right:?}"
    );
    // Bottom-right (48, 24): alpha=0 shows lower track blue [40, 140, 220] unmodified.
    let bottom_right = pixel(frame, 48, 24);
    assert!(
        bottom_right[0].abs_diff(40) <= 5
            && bottom_right[1].abs_diff(140) <= 5
            && bottom_right[2].abs_diff(220) <= 5
            && bottom_right[3] == 255,
        "{label} transparent bottom-right expected lower track [40, 140, 220], got {bottom_right:?}"
    );
}

#[test]
fn vp9_alpha_composites_over_lower_track_golden() {
    let bytes = std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../media/tests/fixtures/alpha_vp9.webm"),
    )
    .unwrap();
    let fps = FrameRate::new(10, 1).unwrap();
    let duration = fps.frame_to_time(4, Rounding::Floor).unwrap();
    let (project, assets) = setup_two_track_project(bytes, "video/webm", fps, duration);
    let mut ctx = RenderCtx::from_assets(assets).unwrap();

    let t2 = fps.frame_to_time(2, Rounding::Floor).unwrap();
    let frame = render(&evaluate(&project, t2), &mut ctx, (64, 32)).unwrap();
    assert_alpha_composite_quadrants(&frame, "vp9-alpha");
    check_golden(&frame, "alpha-vp9-composite");
}

#[test]
fn prores_4444_alpha_composites_over_lower_track_golden() {
    let bytes = std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../media/tests/fixtures/alpha_prores4444.mov"),
    )
    .unwrap();
    let fps = FrameRate::new(10, 1).unwrap();
    let duration = fps.frame_to_time(4, Rounding::Floor).unwrap();
    let (project, assets) = setup_two_track_project(bytes, "video/quicktime", fps, duration);
    let mut ctx = RenderCtx::from_assets(assets).unwrap();

    let t2 = fps.frame_to_time(2, Rounding::Floor).unwrap();
    let frame = render(&evaluate(&project, t2), &mut ctx, (64, 32)).unwrap();
    assert_alpha_composite_quadrants(&frame, "prores-4444");
    check_golden(&frame, "alpha-prores4444-composite");
}

/// Four 64x32 PNG frames: opaque red left half, a translucent top-right quadrant whose
/// green steps by 60 per frame, and a transparent bottom-right quadrant.
fn test_sequence(fps: FrameRate) -> Vec<u8> {
    let mut png_frames = Vec::new();
    for idx in 0..4_u8 {
        let mut img = RgbaImage::new(64, 32);
        for y in 0..32 {
            for x in 0..64 {
                let px = if x < 32 {
                    Rgba([240, 0, 0, 255])
                } else if y < 16 {
                    Rgba([0, 40 + idx * 60, 220, 128])
                } else {
                    Rgba([0, 0, 0, 0])
                };
                img.put_pixel(x, y, px);
            }
        }
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        png_frames.push(buf);
    }
    let slices: Vec<&[u8]> = png_frames.iter().map(Vec::as_slice).collect();
    encode_png_sequence(&slices, fps).unwrap()
}

/// Source frame indices the renderer reads on track 2 at output time `t`: one point
/// sample, or the box-filter taps when the retimed source outruns the output frame rate.
fn source_frames_at(project: &Project, fps: FrameRate, t: Time) -> Vec<i64> {
    let scene = evaluate(project, t);
    let clip = scene
        .clips
        .iter()
        .find(|c| c.track == TrackId(2))
        .expect("sequence clip present in evaluated scene");
    let times = if clip.source_taps.is_empty() {
        vec![clip.source_time]
    } else {
        clip.source_taps.clone()
    };
    times
        .into_iter()
        .map(|time| fps.time_to_frame(time, Rounding::Floor).unwrap())
        .collect()
}

#[test]
fn png_sequence_seek_retime_and_alpha_composite_golden() {
    let fps = FrameRate::new(10, 1).unwrap();
    let seq_bytes = test_sequence(fps);
    let duration = fps.frame_to_time(4, Rounding::Floor).unwrap();

    let (mut project, assets) =
        setup_two_track_project(seq_bytes, "video/x-animathio-sequence", fps, duration);

    // Pre-render exact source frames 0..4 so seek, reverse 2x, and hold check exact frame identity.
    let mut ctx = RenderCtx::from_assets(assets.clone()).unwrap();
    let ref_frames: Vec<_> = (0..4_i64)
        .map(|i| {
            let t = fps.frame_to_time(i, Rounding::Floor).unwrap();
            render(&evaluate(&project, t), &mut ctx, (64, 32)).unwrap()
        })
        .collect();
    for pair in ref_frames.windows(2) {
        assert_ne!(pair[0].pixels, pair[1].pixels);
    }

    // Verify normal forward seek at frame 2.
    assert_alpha_composite_quadrants(&ref_frames[2], "png-seq");
    check_golden(&ref_frames[2], "alpha-sequence-composite");

    // Retime: 2x speed reversed, verify exact source-frame identity (no relative heuristics).
    let forward = project.clone();
    Command::SetClipSpeed {
        id: ClipId(2),
        speed: ClipSpeed::new(2, 1).unwrap(),
        reverse: true,
        ramps: vec![],
        ripple: false,
    }
    .apply(&mut project)
    .unwrap();

    let t1 = fps.frame_to_time(1, Rounding::Floor).unwrap();
    let t2 = fps.frame_to_time(2, Rounding::Floor).unwrap();
    let t3 = fps.frame_to_time(3, Rounding::Floor).unwrap();

    // 4 source frames at 2x reversed play in 2 output frames. Each output frame box
    // filters the two source frames it covers: output 0 covers 3 (twice, the first tap
    // clamps at the clip end), output 1 covers 2 then 1.
    assert_eq!(source_frames_at(&project, fps, Time(0)), [3, 3]);
    assert_eq!(source_frames_at(&project, fps, t1), [2, 1]);

    let rev_0 = render(&evaluate(&project, Time(0)), &mut ctx, (64, 32)).unwrap();
    let rev_1 = render(&evaluate(&project, t1), &mut ctx, (64, 32)).unwrap();
    assert_eq!(
        rev_0.pixels, ref_frames[3].pixels,
        "output frame 0 at 2x reversed must be exactly source frame 3"
    );
    // Exact CPU reference for output frame 1: the forward (1x) scene with its taps
    // pinned to source frames 2 and 1, so the pixels follow from the frame identities.
    let mut blend_scene = evaluate(&forward, Time(0));
    let clip = blend_scene
        .clips
        .iter_mut()
        .find(|c| c.id == ClipId(2))
        .unwrap();
    clip.source_taps = vec![t2, t1];
    let blend_ref = render(&blend_scene, &mut ctx, (64, 32)).unwrap();
    assert_eq!(
        rev_1.pixels, blend_ref.pixels,
        "output frame 1 at 2x reversed must be exactly the blend of source frames 2 and 1"
    );
    assert_ne!(rev_1.pixels, ref_frames[1].pixels);
    assert_ne!(rev_1.pixels, ref_frames[2].pixels);

    // Freeze the first output frame for 2 frames: the hold shows source frame 3, then
    // playback resumes where the clip started (frames 3+3, then 2+1). Lock the lower
    // track so the hold's ripple keeps the background under every compared frame.
    Command::SetTrackLocked {
        id: TrackId(1),
        locked: true,
    }
    .apply(&mut project)
    .unwrap();
    Command::InsertFrameHold {
        id: ClipId(2),
        at: Time(0),
        frames: 2,
    }
    .apply(&mut project)
    .unwrap();
    assert_eq!(source_frames_at(&project, fps, Time(0)), [3]);
    assert_eq!(source_frames_at(&project, fps, t1), [3]);
    assert_eq!(source_frames_at(&project, fps, t2), [3, 3]);
    assert_eq!(source_frames_at(&project, fps, t3), [2, 1]);
    for (t, expected, label) in [
        (
            Time(0),
            &ref_frames[3].pixels,
            "hold frame 0 = source frame 3",
        ),
        (t1, &ref_frames[3].pixels, "hold frame 1 = source frame 3"),
        (t2, &ref_frames[3].pixels, "resume frame 2 = source frame 3"),
        (
            t3,
            &blend_ref.pixels,
            "resume frame 3 = blend of source frames 2 and 1",
        ),
    ] {
        let frame = render(&evaluate(&project, t), &mut ctx, (64, 32)).unwrap();
        assert_eq!(&frame.pixels, expected, "{label}");
    }
}
