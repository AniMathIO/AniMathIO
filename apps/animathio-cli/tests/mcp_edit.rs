//! End-to-end MCP test for the high-level edit tools: `describe_timeline`,
//! `add_title`, `cut_at`, `remove_range`, `batch` and `set_export_preset`.

use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{ChildStdin, ChildStdout, Command, Stdio},
};

use animathio_media::MediaBackend;
use serde_json::{Value, json};
use tempfile::tempdir;

struct Session {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Session {
    #[allow(clippy::needless_pass_by_value)]
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let request =
            json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params});
        writeln!(self.stdin, "{request}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        assert!(
            self.stdout.read_line(&mut line).unwrap() > 0,
            "server closed"
        );
        serde_json::from_str(&line).unwrap()
    }

    /// Call a tool and return its first text block.
    #[allow(clippy::needless_pass_by_value)]
    fn tool(&mut self, name: &str, arguments: Value) -> String {
        let response = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        assert!(response.get("error").is_none(), "{response}");
        assert_ne!(response["result"]["isError"], true, "{response}");
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn json_tool(&mut self, name: &str, arguments: Value) -> Value {
        serde_json::from_str(&self.tool(name, arguments)).unwrap()
    }
}

fn empty_project(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("project.json");
    animathio_format::write_json(
        std::fs::File::create(&path).unwrap(),
        &animathio_core::Project::default(),
    )
    .unwrap();
    path
}

#[test]
#[allow(clippy::too_many_lines)]
fn describe_cut_remove_batch_and_preset() {
    let dir = tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_animathio-cli"))
        .env(
            "ANIMATHIO_ASSET_CACHE",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/asset-cache"),
        )
        .env(
            "ANIMATHIO_PLUGIN_DIR",
            animathio_plugin_host::test_support::plugin_dir(),
        )
        .args(["mcp", "--project"])
        .arg(empty_project(dir.path()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut session = Session {
        stdout: BufReader::new(child.stdout.take().unwrap()),
        stdin: child.stdin.take().unwrap(),
        next: 0,
    };
    let init = session.request(
        "initialize",
        json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"mcp-edit-test","version":"0.0.0"}}),
    );
    assert!(init["result"]["serverInfo"].is_object(), "{init}");

    let tools = session.request("tools/list", json!({}));
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    for expected in [
        "describe_timeline",
        "cut_at",
        "remove_range",
        "ripple_delete",
        "trim_silence",
        "auto_subtitles",
        "auto_reframe",
        "detect_scenes",
        "split_at_scenes",
        "export_subtitles",
        "import_subtitles",
        "add_title",
        "batch",
        "set_export_preset",
    ] {
        assert!(names.iter().any(|name| name == expected), "{names:?}");
    }

    let library = session.json_tool("list_title_presets", json!({}));
    assert_eq!(library.as_array().unwrap().len(), 18);
    let before_title = session.json_tool("get_project_state", json!({}))["project"].clone();
    let composition = session.json_tool(
        "add_title",
        json!({
            "preset":"lower_third", "fields":{"name":"Jane Doe","role":"Researcher"},
            "start_ms":5000, "duration_ms":3000
        }),
    );
    assert!(composition["clip_id"].as_u64().is_some());
    let titled = session.json_tool("get_project_state", json!({}))["project"].clone();
    let clips: Vec<_> = titled["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|t| t["clips"].as_object().unwrap().values())
        .collect();
    assert_eq!(clips.len(), 3);
    assert!(
        clips
            .iter()
            .all(|c| c["link_group"] == clips[0]["link_group"])
    );
    assert!(
        clips
            .iter()
            .any(|c| c["kind"]["Plugin"]["params"]["text"] == "Jane Doe")
    );
    session.json_tool("undo", json!({}));
    assert_eq!(
        session.json_tool("get_project_state", json!({}))["project"],
        before_title
    );
    session.json_tool("redo", json!({}));
    assert_eq!(
        session.json_tool("get_project_state", json!({}))["project"],
        titled
    );
    session.json_tool("undo", json!({}));

    let preset = session.json_tool("set_export_preset", json!({"preset": "youtube_1080p"}));
    assert_eq!(preset["width"], 1920);

    let added = session.json_tool(
        "add_title",
        json!({"text": "Welcome", "start_ms": 0, "duration_ms": 3000, "style": "title"}),
    );
    let clip = added["clip_id"].as_u64().unwrap();

    let text = session.tool("describe_timeline", json!({}));
    assert!(text.contains("1920x1080 @ 30 fps"), "{text}");
    assert!(text.contains("\"Titles\""), "{text}");
    assert!(
        text.contains(&format!(
            "clip {clip} 00:00:00.000 - 00:00:03.000 text \"Welcome\""
        )),
        "{text}"
    );

    let cut = session.json_tool("cut_at", json!({"times_ms": [1000, 5000]}));
    assert_eq!(cut["new_clips"], 1, "{cut}");
    let text = session.tool("describe_timeline", json!({}));
    assert!(text.contains("00:00:00.000 - 00:00:01.000"), "{text}");
    assert!(text.contains("00:00:01.000 - 00:00:03.000"), "{text}");

    session.json_tool("remove_range", json!({"from_ms": 500, "to_ms": 1500}));
    let text = session.tool("describe_timeline", json!({}));
    assert!(text.contains("duration 00:00:02.000"), "{text}");

    // Two ripple deletes in one batch are one undo step.
    let state = session.json_tool("get_project_state", json!({}));
    let ids: Vec<u64> = state["project"]["tracks"][0]["clips"]
        .as_object()
        .unwrap()
        .values()
        .map(|clip| clip["id"].as_u64().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    let ops: Vec<_> = ids
        .iter()
        .map(|id| json!({"RemoveClip": {"id": id}}))
        .collect();
    session.json_tool("batch", json!({ "ops": ops }));
    assert!(
        session
            .tool("describe_timeline", json!({}))
            .contains("0 clip(s)")
    );
    session.json_tool("undo", json!({}));
    assert!(
        session
            .tool("describe_timeline", json!({}))
            .contains("2 clip(s)")
    );

    // Importing media is one user edit, including its asset and track.
    let media = dir.path().join("sample.mp4");
    std::fs::write(
        &media,
        include_bytes!("../../../crates/media/tests/fixtures/sample.mp4"),
    )
    .unwrap();
    let before = session.json_tool("get_project_state", json!({}))["project"].clone();
    session.json_tool("add_media", json!({"path": media}));
    let imported = session.json_tool("get_project_state", json!({}))["project"].clone();
    session.json_tool("undo", json!({}));
    assert_eq!(
        session.json_tool("get_project_state", json!({}))["project"],
        before
    );
    session.json_tool("redo", json!({}));
    assert_eq!(
        session.json_tool("get_project_state", json!({}))["project"],
        imported
    );

    let count = session.json_tool("auto_reframe", json!({"aspect":"9:16", "smoothness":0.7}));
    assert_eq!(count["clips"], 1);
    session.json_tool("undo", json!({}));
    assert_eq!(
        session.json_tool("get_project_state", json!({}))["project"],
        imported
    );

    drop(session);
    assert!(child.wait().unwrap().success());
}

/// Exercise real container media through the public MCP surface, without external codecs.
#[test]
#[allow(clippy::too_many_lines)]
fn media_edit_save_reopen_and_export() {
    let dir = tempdir().unwrap();
    let media = dir.path().join("source.mp4");
    std::fs::write(
        &media,
        include_bytes!("../../../crates/media/tests/fixtures/sample.mp4"),
    )
    .unwrap();
    // A tiny PCM WAV generated in-process: mono, 48 kHz, two seconds.
    let mut wav = Vec::new();
    let data_len = 48_000_u32 * 2 * 2;
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend_from_slice(&48_000_u32.to_le_bytes());
    wav.extend_from_slice(&96_000_u32.to_le_bytes());
    wav.extend_from_slice(b"\x02\0\x10\0data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for sample in 0..96_000 {
        let value: i16 = if sample % 100 < 50 { 2000 } else { -2000 };
        wav.extend_from_slice(&value.to_le_bytes());
    }
    let audio = dir.path().join("tone.wav");
    std::fs::write(&audio, wav).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_animathio-cli"))
        .env(
            "ANIMATHIO_ASSET_CACHE",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/asset-cache"),
        )
        .env(
            "ANIMATHIO_PLUGIN_DIR",
            animathio_plugin_host::test_support::plugin_dir(),
        )
        .args(["mcp", "--project"])
        .arg(empty_project(dir.path()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut session = Session {
        stdout: BufReader::new(child.stdout.take().unwrap()),
        stdin: child.stdin.take().unwrap(),
        next: 0,
    };
    session.request("initialize", json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"workflow","version":"1"}}));
    let initial = session.json_tool("get_project_state", json!({}))["project"].clone();
    session.json_tool(
        "set_canvas",
        json!({"width":160,"height":90,"max_time_ms":2000}),
    );
    session.json_tool("add_media", json!({"path": media}));
    let imported = session.json_tool("get_project_state", json!({}));
    let clips: Vec<_> = imported["project"]["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|t| t["clips"].as_object().unwrap().values())
        .collect();
    assert!(
        clips.iter().any(|c| c["kind"].get("Audio").is_some()),
        "MP4 companion audio missing: {imported}"
    );
    let companion_export = dir.path().join("companion.mp4");
    session.json_tool("export_video", json!({"path":companion_export}));
    let decoder = animathio_media::FilmCraftBackend::new()
        .open_audio(&companion_export)
        .unwrap();
    assert!(
        decoder
            .samples(animathio_core::Time(0), 48000)
            .unwrap()
            .iter()
            .any(|sample| sample.abs() > 0.0001)
    );
    let sound = session.json_tool("add_media", json!({"path": audio}));
    let sound_id = sound["clip_id"].as_u64().unwrap().to_string();
    session.json_tool(
        "add_keyframe",
        json!({"id":sound_id,"target":"gain","time_ms":0,"value":1}),
    );
    session.json_tool(
        "add_keyframe",
        json!({"id":sound_id,"target":"gain","time_ms":2000,"value":0}),
    );
    session.json_tool("cut_at", json!({"times_ms":[1000]}));
    session.json_tool(
        "add_transition",
        json!({"track":"1","at_time_ms":1000,"duration_ms":200,"kind":"cross_dissolve"}),
    );
    session.json_tool("remove_range", json!({"from_ms":1500,"to_ms":1750}));
    session.json_tool(
        "add_title",
        json!({"text":"Real edit","start_ms":0,"duration_ms":1750}),
    );
    let edited = session.json_tool("get_project_state", json!({}))["project"].clone();
    assert!(
        edited["tracks"].as_array().unwrap().iter().any(|track| {
            track["clips"]
                .as_object()
                .unwrap()
                .values()
                .any(|clip| clip["kind"]["Plugin"]["plugin_id"] == "org.animathio.text")
        }),
        "title must be backed by the text plugin"
    );
    // Every edit round-trips through the command history, including compound edits.
    let mut undo_count = 0;
    loop {
        let result = session.json_tool("undo", json!({}));
        if result["undone"] == false {
            break;
        }
        undo_count += 1;
        assert!(undo_count < 32, "history failed to reach its initial state");
    }
    assert_eq!(
        session.json_tool("get_project_state", json!({}))["project"],
        initial
    );
    for _ in 0..undo_count {
        session.json_tool("redo", json!({}));
    }
    assert_eq!(
        session.json_tool("get_project_state", json!({}))["project"],
        edited
    );
    let archive = dir.path().join("edit.amio");
    session.tool("save_project", json!({"path":archive}));
    let first = dir.path().join("first.mp4");
    session.tool("export_video", json!({"path":first}));
    let image_path = dir.path().join("portrait.png");
    image::RgbaImage::from_pixel(9, 16, image::Rgba([20, 80, 180, 255]))
        .save(&image_path)
        .unwrap();
    session.json_tool(
        "set_canvas",
        json!({"width":90,"height":160,"max_time_ms":200}),
    );
    session.json_tool("add_media", json!({"path":image_path}));
    let portrait = dir.path().join("portrait.mp4");
    session.tool("export_video", json!({"path":portrait}));
    let portrait_info =
        animathio_media::MediaBackend::probe(&animathio_media::FilmCraftBackend::new(), &portrait)
            .unwrap()
            .video
            .unwrap();
    assert_eq!((portrait_info.width, portrait_info.height), (90, 160));
    // WebM through the same tool: chosen by extension or by `format`, and clear errors otherwise.
    let portrait_webm = dir.path().join("portrait.webm");
    session.tool("export_video", json!({"path": portrait_webm}));
    let webm = animathio_media::MediaBackend::probe(
        &animathio_media::FilmCraftBackend::new(),
        &portrait_webm,
    )
    .unwrap();
    assert_eq!(webm.container, "WebM");
    let webm_video = webm.video.unwrap();
    assert_eq!(webm_video.codec, "VP9");
    assert_eq!((webm_video.width, webm_video.height), (90, 160));
    let by_format = dir.path().join("by-format.bin");
    session.tool("export_video", json!({"path": by_format, "format": "webm"}));
    assert!(
        std::fs::read(&by_format)
            .unwrap()
            .starts_with(&[0x1a, 0x45, 0xdf, 0xa3])
    );
    for (arguments, needle) in [
        (
            json!({"path": dir.path().join("a.webm"), "format": "mp4"}),
            "ends in .webm",
        ),
        (
            json!({"path": dir.path().join("b.mp4"), "format": "webm"}),
            "ends in .mp4",
        ),
        (
            json!({"path": dir.path().join("c.mp4"), "format": "avi"}),
            "mp4 and webm",
        ),
    ] {
        let response = session.request(
            "tools/call",
            json!({"name": "export_video", "arguments": arguments}),
        );
        let text = response.to_string();
        assert!(
            response.get("error").is_some() || response["result"]["isError"] == true,
            "{text}"
        );
        assert!(text.contains(needle), "{text}");
    }
    assert!(!dir.path().join("a.webm").exists());
    drop(session);
    assert!(child.wait().unwrap().success());
    let info = animathio_media::FilmCraftBackend::new()
        .probe(&first)
        .unwrap();
    let video = info.video.unwrap();
    assert_eq!((video.width, video.height), (160, 90));
    assert_eq!(
        video.frame_rate,
        animathio_core::FrameRate::new(30, 1).unwrap()
    );
    assert_eq!(info.audio.len(), 1);
    assert!(
        (info.duration.0 - animathio_core::TICKS_PER_SECOND * 7 / 4).abs()
            <= animathio_core::TICKS_PER_SECOND / 30
    );
    let reopened = animathio_format::read_amio(
        std::fs::File::open(&archive).unwrap(),
        animathio_format::Limits::default(),
    )
    .unwrap();
    assert_eq!(serde_json::to_value(reopened.project).unwrap(), edited);
    let second = dir.path().join("second.mp4");
    let result = Command::new(env!("CARGO_BIN_EXE_animathio-cli"))
        .env(
            "ANIMATHIO_ASSET_CACHE",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/asset-cache"),
        )
        .env(
            "ANIMATHIO_PLUGIN_DIR",
            animathio_plugin_host::test_support::plugin_dir(),
        )
        .arg("export")
        .arg(&archive)
        .arg("-o")
        .arg(&second)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        std::fs::read(first).unwrap(),
        std::fs::read(second).unwrap()
    );
}

#[test]
fn effects_come_from_loaded_plugins_and_render() {
    let dir = tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_animathio-cli"))
        .env(
            "ANIMATHIO_ASSET_CACHE",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/asset-cache"),
        )
        .env(
            "ANIMATHIO_PLUGIN_DIR",
            animathio_plugin_host::test_support::plugin_dir(),
        )
        .args(["mcp", "--project"])
        .arg(empty_project(dir.path()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut session = Session {
        stdout: BufReader::new(child.stdout.take().unwrap()),
        stdin: child.stdin.take().unwrap(),
        next: 0,
    };
    session.request(
        "initialize",
        json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"effects-test","version":"0.0.0"}}),
    );

    let listed = session.json_tool("list_effects", json!({}));
    let effects = listed["effects"].as_array().unwrap();
    let ids: Vec<_> = effects
        .iter()
        .map(|e| e["effect"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "grayscale",
            "sepia",
            "invert",
            "saturate",
            "brightness",
            "contrast",
            "blur",
            "opacity",
            "slide"
        ]
    );
    assert!(
        effects
            .iter()
            .all(|e| e["plugin"] == "org.animathio.effects-basic")
    );
    assert_eq!(effects[6]["params"][0]["id"], "radius");

    let title = session.json_tool(
        "add_title",
        json!({"text": "fx", "start_ms": 0.0, "duration_ms": 1000.0}),
    );
    let clip = title["clip_id"].as_u64().unwrap().to_string();
    let added = session.json_tool(
        "add_effect",
        json!({"id": clip, "plugin": "org.animathio.effects-basic", "effect": "saturate", "params": {"amount": 0.0}}),
    );
    assert_eq!(added["effect_id"], 0);
    let state = session.json_tool("get_project_state", json!({}));
    assert!(state.to_string().contains("saturate"), "{state}");

    // Unknown effects and parameters are rejected with a message naming the fix.
    for arguments in [
        json!({"id": clip, "plugin": "org.animathio.effects-basic", "effect": "vignette"}),
        json!({"id": clip, "plugin": "org.animathio.effects-basic", "effect": "blur", "params": {"amount": 1.0}}),
    ] {
        let response = session.request(
            "tools/call",
            json!({"name": "add_effect", "arguments": arguments}),
        );
        assert!(
            response.get("error").is_some() || response["result"]["isError"] == true,
            "{response}"
        );
    }

    // The effect runs through the sandbox when the frame renders.
    let frame = session.request(
        "tools/call",
        json!({"name": "render_frame", "arguments": {"frame": 0, "width": 64, "height": 36}}),
    );
    assert_ne!(frame["result"]["isError"], true, "{frame}");
    assert!(
        frame["result"]["content"][1]["data"]
            .as_str()
            .is_some_and(|b| !b.is_empty()),
        "{frame}"
    );

    // Undo removes the effect again.
    session.json_tool("undo", json!({}));
    let state = session.json_tool("get_project_state", json!({}));
    assert!(!state.to_string().contains("saturate"), "{state}");
    drop(session);
    let _ = child.wait();
}

#[test]
fn marker_tools_add_list_remove_and_reject_bad_input() {
    let dir = tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_animathio-cli"))
        .env(
            "ANIMATHIO_ASSET_CACHE",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/asset-cache"),
        )
        .args(["mcp", "--project"])
        .arg(empty_project(dir.path()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut session = Session {
        stdout: BufReader::new(child.stdout.take().unwrap()),
        stdin: child.stdin.take().unwrap(),
        next: 0,
    };
    session.request(
        "initialize",
        json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"marker-test","version":"0.0.0"}}),
    );
    let tools = session.request("tools/list", json!({}));
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    for expected in [
        "list_markers",
        "add_marker",
        "remove_marker",
        "detect_beats",
        "sync_cuts_to_beats",
    ] {
        assert!(names.iter().any(|name| name == expected), "{names:?}");
    }

    let first = session.json_tool(
        "add_marker",
        json!({"time_ms": 2000, "name": "Verse", "color": "green", "note": "start"}),
    );
    session.json_tool("add_marker", json!({"time_ms": 500, "duration_ms": 250}));
    let listed = session.json_tool("list_markers", json!({}));
    let markers = listed["markers"].as_array().unwrap();
    assert_eq!(markers.len(), 2);
    assert_eq!(markers[0]["time_ms"], 500.0, "sorted by time");
    assert_eq!(markers[0]["duration_ms"], 250.0);
    assert_eq!(markers[1]["name"], "Verse");
    assert_eq!(markers[1]["color"], "green");

    for (tool, arguments) in [
        ("add_marker", json!({"time_ms": 1, "color": "magenta"})),
        ("add_marker", json!({"time_ms": -5})),
        ("remove_marker", json!({"id": 99})),
        ("detect_beats", json!({})),
        (
            "sync_cuts_to_beats",
            json!({"clips": [1], "source": "markers"}),
        ),
        (
            "sync_cuts_to_beats",
            json!({"clips": [1], "mode": "wobble"}),
        ),
    ] {
        let response = session.request("tools/call", json!({"name": tool, "arguments": arguments}));
        assert!(
            response.get("error").is_some() || response["result"]["isError"] == true,
            "{tool} {response}"
        );
    }
    session.json_tool("remove_marker", json!({"id": first["id"]}));
    session.json_tool("undo", json!({}));
    assert_eq!(
        session.json_tool("list_markers", json!({}))["markers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    drop(session);
    let _ = child.wait();
}

#[test]
#[allow(clippy::too_many_lines)]
fn add_media_sequence_imports_retimes_renders_and_preserves_source_metadata() {
    let dir = tempdir().unwrap();
    let seq_dir = dir.path().join("seq");
    std::fs::create_dir(&seq_dir).unwrap();
    for (i, rgba) in [
        [240, 20, 20, 255],
        [20, 240, 20, 255],
        [20, 20, 240, 128],
        [240, 240, 20, 0],
    ]
    .into_iter()
    .enumerate()
    {
        image::RgbaImage::from_pixel(16, 16, image::Rgba(rgba))
            .save(seq_dir.join(format!("frame_{:04}.png", i + 1)))
            .unwrap();
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_animathio-cli"))
        .env(
            "ANIMATHIO_ASSET_CACHE",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/asset-cache"),
        )
        .args(["mcp", "--project"])
        .arg(empty_project(dir.path()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut session = Session {
        stdout: BufReader::new(child.stdout.take().unwrap()),
        stdin: child.stdin.take().unwrap(),
        next: 0,
    };
    session.request(
        "initialize",
        json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"seq-test","version":"0.0.0"}}),
    );
    session.json_tool(
        "set_canvas",
        json!({"width": 16, "height": 16, "background_color": "#000000ff"}),
    );

    let added = session.json_tool(
        "add_media_sequence",
        json!({
            "directory": seq_dir,
            "pattern": "frame_%04d.png",
            "start_number": 1,
            "frame_rate": "10",
            "source_script": "scenes/orbit.blend",
            "source_hash": "sha256:cafebabe"
        }),
    );
    assert_eq!(added["frames"], 4);
    assert_eq!(added["has_alpha"], true);
    let clip_id = added["clip_id"].as_u64().unwrap().to_string();

    let state = session.json_tool("get_project_state", json!({}));
    let clip = state["project"]["tracks"][0]["clips"][&clip_id].clone();
    assert_eq!(
        clip["params"]["source_script"]["String"],
        "scenes/orbit.blend"
    );
    assert_eq!(clip["params"]["source_hash"]["String"], "sha256:cafebabe");

    // Seek to frame 1 (100 ms at 10 fps -> green).
    let frame1_png = dir.path().join("f1.png");
    session.json_tool(
        "render_frame",
        json!({"time_ms": 100, "output": frame1_png}),
    );
    assert_eq!(
        image::open(&frame1_png)
            .unwrap()
            .to_rgba8()
            .get_pixel(0, 0)
            .0,
        [20, 240, 20, 255]
    );

    // Retime 2x reversed, then check frame 0 (now the last/transparent frame over black bg).
    session.json_tool(
        "set_clip_speed",
        json!({"clip_id": clip_id, "numerator": 2, "denominator": 1, "reverse": true}),
    );
    let rev0_png = dir.path().join("rev0.png");
    session.json_tool("render_frame", json!({"time_ms": 0, "output": rev0_png}));
    assert_eq!(
        image::open(&rev0_png).unwrap().to_rgba8().get_pixel(0, 0).0,
        [0, 0, 0, 255]
    );

    // Save .amio and confirm schema stays on v8 and reloads cleanly, then undo the retime and import.
    let saved = dir.path().join("seq.amio");
    session.tool("save_project", json!({"path": saved}));
    assert_eq!(animathio_format::SCHEMA_VERSION, 8);
    let reloaded = animathio_format::read_amio(
        std::fs::File::open(&saved).unwrap(),
        animathio_format::Limits::default(),
    )
    .unwrap();
    let reloaded_clip = reloaded.project.tracks()[0]
        .clips()
        .values()
        .next()
        .unwrap();
    assert_eq!(
        reloaded_clip.params.get("source_script"),
        Some(&animathio_core::ParamValue::String(
            "scenes/orbit.blend".into()
        ))
    );
    assert_eq!(
        reloaded_clip.params.get("source_hash"),
        Some(&animathio_core::ParamValue::String(
            "sha256:cafebabe".into()
        ))
    );

    session.json_tool("undo", json!({}));
    session.json_tool("undo", json!({}));
    let after_undo = session.json_tool("get_project_state", json!({}));
    assert_eq!(after_undo["project"]["tracks"], json!([]));

    drop(session);
    assert!(child.wait().unwrap().success());
}
