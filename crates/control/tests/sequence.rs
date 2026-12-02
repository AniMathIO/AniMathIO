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
