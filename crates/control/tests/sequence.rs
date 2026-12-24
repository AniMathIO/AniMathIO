//! Control protocol round trips for `media.add_sequence`, source metadata,
//! sequence trim limits, and save/reopen under schema v8.

use animathio_control::{
    Call, ControlHandler, ControlServer, HeadlessHandler, MediaAddSequenceParams, SocketSpec,
};
use animathio_core::{ClipId, FrameRate, ParamValue, Rounding, Time, TimeRange};
use animathio_format::{Limits, SCHEMA_VERSION, read_amio};
use image::{ImageFormat, Rgba, RgbaImage};
use std::{io::Cursor, path::Path};

fn write_png(path: &Path, rgba: [u8; 4]) {
    let img = RgbaImage::from_pixel(16, 16, Rgba(rgba));
    let mut bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .unwrap();
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn control_sequence_round_trip_source_metadata_and_trim_limits() {
    let dir = tempfile::tempdir().unwrap();
    let seq_dir = dir.path().join("frames");
    std::fs::create_dir(&seq_dir).unwrap();
    write_png(&seq_dir.join("render_0001.png"), [255, 0, 0, 255]);
    write_png(&seq_dir.join("render_0002.png"), [0, 255, 0, 255]);
    write_png(&seq_dir.join("render_0003.png"), [0, 0, 255, 128]);
    write_png(&seq_dir.join("render_0004.png"), [255, 255, 0, 0]);

    let mut handler = HeadlessHandler::new();
    let fps = FrameRate::new(12, 1).unwrap();
    let added = handler
        .handle(Call::MediaAddSequence {
            params: MediaAddSequenceParams {
                directory: seq_dir,
                pattern: "render_%04d.png".into(),
                start_number: Some(1),
                frame_rate: Some(fps),
                source_script: Some("shots/orbit.blend".into()),
                source_hash: Some("blake3:0123456789abcdef".into()),
            },
        })
        .unwrap();

    let clip_id = ClipId(added["clip_id"].as_u64().unwrap());
    let expected_duration = fps.frame_to_time(4, Rounding::Ceil).unwrap();
    assert_eq!(added["frames"], 4);
    assert_eq!(added["duration"], expected_duration.0);
    assert_eq!(added["has_alpha"], true);

    // Extending past the sequence duration must be blocked by SourceLimits.
    let too_long = animathio_core::Command::TrimClip {
        id: clip_id,
        range: TimeRange::new(Time(0), Time(expected_duration.0 + 1_000_000)).unwrap(),
        source_offset: Time(0),
    };
    assert!(handler.command_apply(too_long).is_err());

    // Save .amio archive, verify schemaVersion stays 8, reopen, and check params + frame render.
    let amio_path = dir.path().join("scene.amio");
    handler
        .handle(Call::ProjectSave {
            path: Some(amio_path.clone()),
            overwrite: false,
        })
        .unwrap();
    let bundle = read_amio(std::fs::File::open(&amio_path).unwrap(), Limits::default()).unwrap();
    let clip = &bundle.project.tracks()[0].clips()[&clip_id];
    assert_eq!(
        clip.params.get("source_script"),
        Some(&ParamValue::String("shots/orbit.blend".into()))
    );
    assert_eq!(
        clip.params.get("source_hash"),
        Some(&ParamValue::String("blake3:0123456789abcdef".into()))
    );

    // Verify project.json serializes with schemaVersion == 8 and round-trips via read_amio.
    assert_eq!(SCHEMA_VERSION, 8);
    let mut json_buf = Vec::new();
    animathio_format::write_json(&mut json_buf, &bundle.project).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
    assert_eq!(json["schemaVersion"], 8);

    // Reopen through a fresh handler and render frame 2.
    let mut reopened = HeadlessHandler::new();
    reopened
        .handle(Call::ProjectOpen { path: amio_path })
        .unwrap();
    let t2 = fps.frame_to_time(2, Rounding::Floor).unwrap();
    let out_png = dir.path().join("frame2.png");
    reopened
        .handle(Call::RenderFrame {
            params: animathio_control::RenderFrameParams {
                time: t2,
                width: 16,
                height: 16,
                output: Some(out_png.clone()),
                overwrite: false,
            },
        })
        .unwrap();
    let rendered = image::open(&out_png).unwrap().to_rgba8();
    assert_eq!(rendered.get_pixel(0, 0).0, [0, 0, 255, 128]);
}

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

#[test]
fn control_socket_round_trip_handles_media_add_sequence() {
    let runtime = private_dir();
    let media_dir = tempfile::tempdir().unwrap();
    write_png(&media_dir.path().join("img_0000.png"), [10, 20, 30, 255]);
    write_png(&media_dir.path().join("img_0001.png"), [40, 50, 60, 255]);

    let spec = SocketSpec {
        path: runtime.path().join("control.sock"),
        token_file: runtime.path().join("control.token"),
    };
    let server = ControlServer::bind(spec.clone()).unwrap();
    let mut running = server.spawn(HeadlessHandler::new()).unwrap();
    let mut client = animathio_control::ControlClient::connect(&spec).unwrap();
    let result = client
        .call(Call::MediaAddSequence {
            params: MediaAddSequenceParams {
                directory: media_dir.path().to_path_buf(),
                pattern: "img_%04d.png".into(),
                start_number: None,
                frame_rate: Some(FrameRate::new(24, 1).unwrap()),
                source_script: Some("manim_scene.py".into()),
                source_hash: None,
            },
        })
        .unwrap();
    assert_eq!(result["frames"], 2);
    drop(client);
    running.shutdown();
    running.join();
}

fn assert_preview_export_parity(label: &str, handler: &HeadlessHandler, frames: &[i64]) {
    let mut exporter =
        animathio_export::Exporter::new(handler.project(), handler.assets()).unwrap();
    let mut preview_ctx =
        animathio_render::RenderCtx::from_assets(handler.assets().clone()).unwrap();
    for &frame_idx in frames {
        let t = handler
            .project()
            .frame_rate()
            .frame_to_time(frame_idx, Rounding::Floor)
            .unwrap();
        let preview = animathio_render::render(
            &animathio_core::evaluate(handler.project(), t),
            &mut preview_ctx,
            (64, 32),
        )
        .unwrap();
        let export_input = exporter
            .render_frame(handler.project(), t, &mut |s| s)
            .unwrap();
        assert_eq!(
            preview.pixels, export_input.pixels,
            "{label} preview vs export input diverged at frame {frame_idx}"
        );
    }
}

#[test]
fn preview_and_export_match_pixel_for_pixel_for_alpha_videos_and_sequences() {
    let dir = tempfile::tempdir().unwrap();
    let bg_path = dir.path().join("bg.png");
    write_png(&bg_path, [240, 220, 40, 255]);
    let seq_dir = dir.path().join("seq");
    std::fs::create_dir(&seq_dir).unwrap();
    for (idx, rgba) in [
        [240, 0, 0, 255],
        [0, 120, 220, 128],
        [40, 200, 80, 128],
        [0, 0, 0, 0],
    ]
    .iter()
    .enumerate()
    {
        let mut img = RgbaImage::new(64, 32);
        for pixel in img.pixels_mut() {
            *pixel = Rgba(*rgba);
        }
        img.save(seq_dir.join(format!("f_{idx:04}.png"))).unwrap();
    }

    let vp9_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../media/tests/fixtures/alpha_vp9.webm");
    let mov_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../media/tests/fixtures/alpha_prores4444.mov");

    let mut seq_handler = HeadlessHandler::new();
    seq_handler
        .handle(Call::MediaAdd {
            path: bg_path.clone(),
            source_script: None,
            source_hash: None,
        })
        .unwrap();
    let seq_res = seq_handler
        .handle(Call::MediaAddSequence {
            params: MediaAddSequenceParams {
                directory: seq_dir,
                pattern: "f_%04d.png".into(),
                start_number: Some(0),
                frame_rate: Some(FrameRate::new(10, 1).unwrap()),
                source_script: None,
                source_hash: None,
            },
        })
        .unwrap();
    let seq_clip = ClipId(seq_res["clip_id"].as_u64().unwrap());
    seq_handler
        .command_apply(animathio_core::Command::SetClipSpeed {
            id: seq_clip,
            speed: animathio_core::ClipSpeed::new(2, 1).unwrap(),
            reverse: true,
            ramps: vec![],
            ripple: false,
        })
        .unwrap();
    seq_handler
        .command_apply(animathio_core::Command::SetSettings {
            frame_rate: FrameRate::new(10, 1).unwrap(),
            width: 64,
            height: 32,
            background: [0, 0, 0, 255],
            duration: Time(0),
        })
        .unwrap();
    assert_preview_export_parity("retimed-sequence", &seq_handler, &[0, 1]);

    for (name, path) in [("vp9", vp9_path), ("prores4444", mov_path)] {
        let mut handler = HeadlessHandler::new();
        handler
            .handle(Call::MediaAdd {
                path: bg_path.clone(),
                source_script: None,
                source_hash: None,
            })
            .unwrap();
        handler
            .handle(Call::MediaAdd {
                path,
                source_script: None,
                source_hash: None,
            })
            .unwrap();
        handler
            .command_apply(animathio_core::Command::SetSettings {
                frame_rate: FrameRate::new(10, 1).unwrap(),
                width: 64,
                height: 32,
                background: [0, 0, 0, 255],
                duration: Time(0),
            })
            .unwrap();
        assert_preview_export_parity(name, &handler, &[0, 1, 2]);
    }
}

fn render_pixel(handler: &mut HeadlessHandler, time: Time, out: &Path) -> [u8; 4] {
    handler
        .handle(Call::RenderFrame {
            params: animathio_control::RenderFrameParams {
                time,
                width: 16,
                height: 16,
                output: Some(out.to_owned()),
                overwrite: true,
            },
        })
        .unwrap();
    image::open(out).unwrap().to_rgba8().get_pixel(0, 0).0
}

/// With an asset cache, sequences are disk-backed from import through save, reload (archive
/// and folder project) and render, and survive the source archive being saved over and
/// deleted.
#[test]
fn cached_sequences_stay_on_disk_through_save_reload_and_render() {
    let dir = tempfile::tempdir().unwrap();
    let seq_dir = dir.path().join("frames");
    std::fs::create_dir(&seq_dir).unwrap();
    let colors = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 128]];
    for (i, rgba) in colors.iter().enumerate() {
        write_png(&seq_dir.join(format!("f_{i:04}.png")), *rgba);
    }
    let cache = animathio_format::AssetCache::open(dir.path().join("cache")).unwrap();
    let mut handler = HeadlessHandler::new().with_asset_cache(cache.clone());
    let fps = FrameRate::new(12, 1).unwrap();
    let added = handler
        .handle(Call::MediaAddSequence {
            params: MediaAddSequenceParams {
                directory: seq_dir,
                pattern: "f_%04d.png".into(),
                start_number: Some(0),
                frame_rate: Some(fps),
                source_script: None,
                source_hash: None,
            },
        })
        .unwrap();
    let id =
        animathio_core::AssetId::try_from(added["asset_id"].as_str().unwrap().to_owned()).unwrap();
    let disk_backed = |handler: &HeadlessHandler| handler.assets()[&id].in_memory().is_none();
    assert!(disk_backed(&handler), "the import packs into the cache");
    let frame2 = fps.frame_to_time(2, Rounding::Floor).unwrap();
    let out = dir.path().join("frame.png");
    assert_eq!(render_pixel(&mut handler, frame2, &out), colors[2]);

    let amio = dir.path().join("scene.amio");
    handler
        .handle(Call::ProjectSave {
            path: Some(amio.clone()),
            overwrite: false,
        })
        .unwrap();
    let mut reopened = HeadlessHandler::load_cached(&amio, Some(cache.clone())).unwrap();
    assert!(disk_backed(&reopened));
    // Saving over the open archive, then deleting it, leaves the frames readable.
    reopened
        .handle(Call::ProjectSave {
            path: None,
            overwrite: false,
        })
        .unwrap();
    std::fs::remove_file(&amio).unwrap();
    let frame1 = fps.frame_to_time(1, Rounding::Floor).unwrap();
    assert_eq!(render_pixel(&mut reopened, frame1, &out), colors[1]);

    // A folder project reads the same asset into the cache, or into memory without one.
    let folder = dir.path().join("folder");
    std::fs::create_dir_all(folder.join("assets")).unwrap();
    let json = folder.join("project.json");
    animathio_format::write_json(std::fs::File::create(&json).unwrap(), reopened.project())
        .unwrap();
    let mut file = std::fs::File::create(folder.join("assets").join(id.as_str())).unwrap();
    reopened.assets()[&id].write_to(&mut file).unwrap();
    drop(file);
    let mut cached = HeadlessHandler::load_cached(&json, Some(cache)).unwrap();
    assert!(disk_backed(&cached));
    assert_eq!(render_pixel(&mut cached, frame2, &out), colors[2]);
    let mut in_memory = HeadlessHandler::load(&json).unwrap();
    assert!(!disk_backed(&in_memory));
    assert_eq!(render_pixel(&mut in_memory, frame2, &out), colors[2]);
}

/// #418 review: a folder load that stores a sequence and then fails on a later asset leaves
/// no cache entry behind, and an import is refused (writing nothing) when the cache's disk
/// floor leaves no room for its frames.
#[test]
fn failed_folder_loads_and_short_imports_leave_the_cache_clean() {
    let dir = tempfile::tempdir().unwrap();
    let seq_dir = dir.path().join("frames");
    std::fs::create_dir(&seq_dir).unwrap();
    for i in 0..3 {
        write_png(&seq_dir.join(format!("f_{i:04}.png")), [255, 0, 0, 255]);
    }
    let import = |handler: &mut HeadlessHandler| {
        handler.handle(Call::MediaAddSequence {
            params: MediaAddSequenceParams {
                directory: seq_dir.clone(),
                pattern: "f_%04d.png".into(),
                start_number: Some(0),
                frame_rate: Some(FrameRate::new(12, 1).unwrap()),
                source_script: None,
                source_hash: None,
            },
        })
    };
    let entries =
        |cache: &animathio_format::AssetCache| std::fs::read_dir(cache.dir()).unwrap().count();

    // The import call site: no headroom above the floor is refused; 1 MiB is plenty.
    let cache = animathio_format::AssetCache::open(dir.path().join("cache")).unwrap();
    let total = 10 << 30;
    let floor = animathio_format::ASSET_CACHE_MIN_FREE_BYTES;
    let mut short = HeadlessHandler::new().with_asset_cache(cache.with_free_space(floor, total));
    let error = import(&mut short).unwrap_err().to_string();
    assert!(error.contains("not enough disk space"), "{error}");
    assert_eq!(entries(&cache), 0);
    let mut handler =
        HeadlessHandler::new().with_asset_cache(cache.with_free_space(floor + (1 << 20), total));
    let added = import(&mut handler).unwrap();
    let id =
        animathio_core::AssetId::try_from(added["asset_id"].as_str().unwrap().to_owned()).unwrap();
    assert!(handler.assets()[&id].in_memory().is_none());

    // A folder project whose second asset (by id order, so read after the sequence) is
    // missing: the load fails and the sequence entry it stored is removed again.
    let missing = (0_u32..10_000)
        .map(|i| animathio_core::AssetId::of(&i.to_le_bytes()))
        .find(|other| *other > id)
        .expect("an id sorts after");
    let mut project = handler.project().clone();
    animathio_core::Command::AddAsset {
        id: missing,
        asset: animathio_core::Asset {
            name: "gone.png".into(),
            media_type: "image/png".into(),
        },
    }
    .apply(&mut project)
    .unwrap();
    let folder = dir.path().join("folder");
    std::fs::create_dir_all(folder.join("assets")).unwrap();
    let json = folder.join("project.json");
    animathio_format::write_json(std::fs::File::create(&json).unwrap(), &project).unwrap();
    let mut file = std::fs::File::create(folder.join("assets").join(id.as_str())).unwrap();
    handler.assets()[&id].write_to(&mut file).unwrap();
    drop(file);
    let fresh = animathio_format::AssetCache::open(dir.path().join("fresh-cache")).unwrap();
    assert!(HeadlessHandler::load_cached(&json, Some(fresh.clone())).is_err());
    assert_eq!(entries(&fresh), 0, "the stored sequence was removed");
}

/// #418 review: staged frames are charged exactly once by the free-space check, whether
/// they have reached the staging file (seen by the file system) or still sit in the packer's
/// write buffer (still reserved). An import needs exactly its staged frames plus the packed
/// entry above the floor: that fits, one byte less is refused and leaves nothing.
#[test]
fn imports_need_staged_frames_plus_entry_above_the_floor() {
    // Noise PNGs larger than the packer's 8 KiB write buffer reach the staging file as
    // they are pushed; small ones all stay in the buffer until the entry is packed.
    exact_import_budget(64, |len| len > 8 << 10);
    exact_import_budget(8, |len| len < 1 << 10);
}

fn exact_import_budget(side: u32, frame_size_ok: fn(usize) -> bool) {
    let dir = tempfile::tempdir().unwrap();
    let seq_dir = dir.path().join("frames");
    std::fs::create_dir(&seq_dir).unwrap();
    let mut state = 0x2545_f491_u32;
    let mut staged = 0_u64;
    for i in 0..3 {
        let img = RgbaImage::from_fn(side, side, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            Rgba(state.to_le_bytes())
        });
        let mut bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .unwrap();
        assert!(frame_size_ok(bytes.len()), "{} bytes", bytes.len());
        staged += bytes.len() as u64;
        std::fs::write(seq_dir.join(format!("f_{i:04}.png")), bytes).unwrap();
    }
    let import = |cache: animathio_format::AssetCache| {
        let mut handler = HeadlessHandler::new().with_asset_cache(cache);
        handler
            .handle(Call::MediaAddSequence {
                params: MediaAddSequenceParams {
                    directory: seq_dir.clone(),
                    pattern: "f_%04d.png".into(),
                    start_number: Some(0),
                    frame_rate: Some(FrameRate::new(12, 1).unwrap()),
                    source_script: None,
                    source_hash: None,
                },
            })
            .map(|added| {
                let id = animathio_core::AssetId::try_from(
                    added["asset_id"].as_str().unwrap().to_owned(),
                )
                .unwrap();
                handler.assets()[&id].len()
            })
    };
    let total = 10 << 30;
    let floor = animathio_format::ASSET_CACHE_MIN_FREE_BYTES;
    let open = |name: &str| animathio_format::AssetCache::open(dir.path().join(name)).unwrap();
    let packed = import(open("measure").with_free_space(floor + (1 << 30), total)).unwrap();

    let short = open("short");
    let error = import(short.with_free_space(floor + staged + packed - 1, total))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("not enough disk space"),
        "{side}px frames: {error}"
    );
    assert_eq!(std::fs::read_dir(short.dir()).unwrap().count(), 0);
    let exact = open("exact");
    assert_eq!(
        import(exact.with_free_space(floor + staged + packed, total)).unwrap(),
        packed
    );
}
