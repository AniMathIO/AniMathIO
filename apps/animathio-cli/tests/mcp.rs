//! End-to-end MCP test: spawn `animathio-cli mcp --project …`, speak the MCP
//! stdio protocol, add a clip and render a frame.

use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::OnceLock,
};

use serde_json::{Value, json};
use tempfile::tempdir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_animathio-cli")
}

fn spawn_mcp(project: &Path) -> (Child, BufReader<ChildStdout>, ChildStdin) {
    spawn_mcp_with_env(project, &[])
}

/// [`spawn_mcp`] with extra environment variables for the server process.
fn spawn_mcp_with_env(
    project: &Path,
    env: &[(&str, &Path)],
) -> (Child, BufReader<ChildStdout>, ChildStdin) {
    let mut child = Command::new(bin())
        .envs(env.iter().copied())
        .env(
            "ANIMATHIO_ASSET_CACHE",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/asset-cache"),
        )
        .args(["mcp", "--project"])
        .arg(project)
        // Export fails for plugin clips without their plugins, so give every spawned
        // server the built first-party bundles.
        .env(
            "ANIMATHIO_PLUGIN_DIR",
            animathio_plugin_host::test_support::plugin_dir(),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let stdin = child.stdin.take().unwrap();
    (child, stdout, stdin)
}

fn send(stdin: &mut ChildStdin, id: u64, method: &str, params: impl serde::Serialize) {
    let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    writeln!(stdin, "{request}").unwrap();
    stdin.flush().unwrap();
}

fn recv(stdout: &mut BufReader<ChildStdout>) -> Value {
    let mut line = String::new();
    let read = stdout.read_line(&mut line).unwrap();
    assert!(read > 0, "MCP server closed stdout early");
    serde_json::from_str(&line).unwrap()
}

#[test]
#[allow(clippy::too_many_lines)]
fn lists_tools_adds_a_clip_and_renders_a_frame() {
    let dir = tempdir().unwrap();
    let archive = dir.path().join("demo.amio");

    let sample = Command::new(bin())
        .env(
            "ANIMATHIO_ASSET_CACHE",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/asset-cache"),
        )
        .args(["new-sample", "-o"])
        .arg(&archive)
        .output()
        .unwrap();
    assert!(
        sample.status.success(),
        "{}",
        String::from_utf8_lossy(&sample.stderr)
    );

    let (mut child, mut stdout, mut stdin) = spawn_mcp(&archive);

    initialize(&mut stdin, &mut stdout);

    // tools/list exposes the v1-parity surface plus the v2 additions
    send(&mut stdin, 2, "tools/list", json!({}));
    let response = recv(&mut stdout);
    let tools = response["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    for expected in [
        "get_project_state",
        "list_templates",
        "create_from_template",
        "add_text",
        "add_math",
        "add_math_object",
        "add_graph",
        "import_manim_scene",
        "add_media",
        "add_media_sequence",
        "add_animation",
        "update_element",
        "remove_element",
        "set_canvas",
        "seek",
        "set_playing",
        "set_selection",
        "save_project",
        "open_project",
        "export_video",
        "render_frame",
        "render_status",
        "render_wait_presented",
        "undo",
        "redo",
        "import_v1",
        "add_transition",
        "list_transitions",
        "add_keyframe",
        "remove_keyframe",
        "move_keyframe",
        "move_clip",
        "merge_clips",
        "set_clip_link",
        "list_effects",
        "add_effect",
        "list_audio_effects",
        "add_audio_effect",
        "list_animation_presets",
        "apply_animation_preset",
        "list_plugins",
        "remove_effect",
        "move_effect",
        "update_effect",
        "remove_audio_effect",
        "move_audio_effect",
        "update_audio_effect",
        "add_track",
        "remove_track",
        "rename_track",
        "move_track",
        "set_track_state",
        "remove_transition",
        "update_transition",
        "save_template",
        "delete_template",
    ] {
        assert!(
            names.contains(&expected),
            "missing tool {expected}: {names:?}"
        );
    }

    // add_text creates a clip through the control command path
    send(
        &mut stdin,
        3,
        "tools/call",
        json!({"name": "add_text", "arguments": {"text": "hello", "x": 32.0, "y": 16.0}}),
    );
    let response = recv(&mut stdout);
    assert_ne!(response["result"]["isError"], true, "{response}");

    // list_plugins is read-only and reports the global community switch
    send(
        &mut stdin,
        30,
        "tools/call",
        json!({"name": "list_plugins", "arguments": {}}),
    );
    let response = recv(&mut stdout);
    assert_ne!(response["result"]["isError"], true, "{response}");
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    let listing: Value = serde_json::from_str(text).unwrap();
    assert!(listing["community_enabled"].is_boolean(), "{listing}");
    assert!(listing["plugins"].is_array(), "{listing}");

    // render_frame returns a base64 PNG
    send(
        &mut stdin,
        4,
        "tools/call",
        json!({"name": "render_frame", "arguments": {"frame": 0, "width": 32, "height": 32}}),
    );
    let response = recv(&mut stdout);
    assert_ne!(response["result"]["isError"], true, "{response}");
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    let result: Value = serde_json::from_str(text).unwrap();
    assert!(result.get("base64").is_none(), "{result}");
    let base64 = response["result"]["content"][1]["data"]
        .as_str()
        .expect("render_frame must return an inline image block");
    let decoded = base64_decode(base64);
    assert_eq!(&decoded[..8], b"\x89PNG\r\n\x1a\n");

    // undo/redo round-trip through history
    send(
        &mut stdin,
        5,
        "tools/call",
        json!({"name": "undo", "arguments": {}}),
    );
    let response = recv(&mut stdout);
    assert_ne!(response["result"]["isError"], true, "{response}");

    drop(stdin);
    let _ = child.wait();
}

fn initialize(stdin: &mut ChildStdin, stdout: &mut BufReader<ChildStdout>) {
    send(
        stdin,
        1,
        "initialize",
        json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"animathio-mcp-test","version":"0.0.0"}}),
    );
    let response = recv(stdout);
    assert!(response["result"]["serverInfo"].is_object(), "{response}");
}

fn call(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    name: &str,
    arguments: impl serde::Serialize,
) -> Value {
    send(
        stdin,
        10,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    );
    let response = recv(stdout);
    assert!(response.get("error").is_none(), "{response}");
    assert_ne!(response["result"]["isError"], true, "{response}");
    serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// Call a tool that returns an inline PNG image block and decode its bytes.
fn call_png(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    name: &str,
    arguments: impl serde::Serialize,
) -> Vec<u8> {
    send(
        stdin,
        10,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    );
    let response = recv(stdout);
    assert!(response.get("error").is_none(), "{response}");
    assert_ne!(response["result"]["isError"], true, "{response}");
    base64_decode(response["result"]["content"][1]["data"].as_str().unwrap())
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

/// Builds the first-party plugins once for this test binary: tests run in parallel, and a second build would rewrite the
/// packages while another test loads them.
fn build_plugins() -> Option<std::path::PathBuf> {
    static PLUGINS: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    PLUGINS.get_or_init(build_plugins_now).clone()
}

fn build_plugins_now() -> Option<std::path::PathBuf> {
    let targets = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output();
    if !targets.is_ok_and(|output| {
        output.status.success()
            && String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|target| target == "wasm32-wasip2")
    }) {
        eprintln!("skipping MCP math render test: wasm32-wasip2 is unavailable");
        return None;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    // Prefer Git Bash over the unrelated WSL launcher on Windows runners.
    #[cfg(windows)]
    let bash = std::env::var_os("ProgramFiles")
        .map(std::path::PathBuf::from)
        .map(|dir| dir.join("Git/bin/bash.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| "bash".into());
    #[cfg(not(windows))]
    let bash = "bash";
    let status = Command::new(bash)
        .arg("scripts/build-plugins.sh")
        .current_dir(root)
        .env("CARGO_BUILD_JOBS", "3")
        .env("CARGO_PROFILE_DEV_DEBUG", "line-tables-only")
        .status()
        .unwrap();
    assert!(status.success(), "failed to build first-party plugins");
    Some(root.join("target/plugins"))
}

#[test]
fn math_reveal_renders_visible_plugin_outlines_and_graph_is_added() {
    let Some(plugins) = build_plugins() else {
        return;
    };
    let dir = tempdir().unwrap();
    let project = empty_project(dir.path());
    let mut child = Command::new(bin())
        .env(
            "ANIMATHIO_ASSET_CACHE",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/asset-cache"),
        )
        .args(["mcp", "--project"])
        .arg(project)
        .env("ANIMATHIO_PLUGIN_DIR", plugins)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();
    initialize(&mut stdin, &mut stdout);
    call(
        &mut stdin,
        &mut stdout,
        "set_canvas",
        json!({"width":320,"height":180,"background_color":"#000000","max_time_ms":2000}),
    );
    call(
        &mut stdin,
        &mut stdout,
        "add_math",
        json!({"latex":"x^2 + y^2 = z^2","size":32,"x":160,"y":90,"duration_ms":2000,"reveal_duration_ms":1000}),
    );
    let first = call_png(
        &mut stdin,
        &mut stdout,
        "render_frame",
        json!({"time_ms":0,"width":320,"height":180}),
    );
    let last = call_png(
        &mut stdin,
        &mut stdout,
        "render_frame",
        json!({"time_ms":1500,"width":320,"height":180}),
    );
    let decode = |bytes: &[u8]| image::load_from_memory(bytes).unwrap().to_rgba8();
    let first = decode(&first);
    let last = decode(&last);
    assert!(
        first.pixels().all(|pixel| pixel.0[..3] == [0, 0, 0]),
        "reveal=0 should be blank; unresolved plugins must not pass"
    );
    assert!(
        last.pixels()
            .any(|pixel| pixel[0] > 100 && pixel[1] > 100 && pixel[2] > 100),
        "math should produce visible outlines"
    );
    call(
        &mut stdin,
        &mut stdout,
        "add_graph",
        json!({"x_min":-2,"x_max":2,"y_min":-1,"y_max":4,"items":"plot y=x^2","draw_duration_ms":500}),
    );
    let state = call(&mut stdin, &mut stdout, "get_project_state", json!({}));
    let serialized = state.to_string();
    assert!(serialized.contains("org.animathio.latex"));
    assert!(serialized.contains("org.animathio.graph"));
    // `export_video` must render the plugin clips through the plugin host,
    // not as placeholders, and write a playable MP4.
    let export_path = dir.path().join("math.mp4");
    let exported = call(
        &mut stdin,
        &mut stdout,
        "export_video",
        json!({ "path": export_path }),
    );
    let written = Path::new(exported["path"].as_str().unwrap());
    assert!(written.is_file(), "{exported}");
    assert!(std::fs::metadata(written).unwrap().len() > 0);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn bad_latex_is_a_tool_error_without_mutating_the_project() {
    let dir = tempdir().unwrap();
    let (mut child, mut stdout, mut stdin) = spawn_mcp(&empty_project(dir.path()));
    initialize(&mut stdin, &mut stdout);
    send(
        &mut stdin,
        1,
        "tools/call",
        json!({"name":"add_math","arguments":{"latex":"\\frac{"}}),
    );
    let response = recv(&mut stdout);
    assert_eq!(response["result"]["isError"], true, "{response}");
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("LaTeX") || text.contains("typesetting"),
        "{text}"
    );
    let state = call(&mut stdin, &mut stdout, "get_project_state", json!({}));
    assert_eq!(
        state["project"]["tracks"].as_array().unwrap().as_slice(),
        Vec::<Value>::new().as_slice()
    );
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn manim_file_and_inline_import_append_replace_and_save_round_trip() {
    let dir = tempdir().unwrap();
    let source = "from manim import *\nclass Demo(Scene):\n    def construct(self):\n        c = Circle()\n        self.play(Create(c))\n        self.wait(1)\n";
    let script = dir.path().join("scene.py");
    std::fs::write(&script, source).unwrap();
    let archive = dir.path().join("imported.amio");
    let (mut child, mut stdout, mut stdin) = spawn_mcp(&empty_project(dir.path()));
    initialize(&mut stdin, &mut stdout);
    let report = call(
        &mut stdin,
        &mut stdout,
        "import_manim_scene",
        json!({"path":script,"scene":"Demo"}),
    );
    assert_eq!(report["tracks"], 1);
    assert!(
        report["warnings"].as_array().unwrap().is_empty(),
        "{report}"
    );
    call(
        &mut stdin,
        &mut stdout,
        "import_manim_scene",
        json!({"source":source,"script_dir":dir.path()}),
    );
    let appended = call(&mut stdin, &mut stdout, "get_project_state", json!({}));
    assert_eq!(appended["project"]["tracks"].as_array().unwrap().len(), 2);
    call(
        &mut stdin,
        &mut stdout,
        "import_manim_scene",
        json!({"source":source,"replace":true}),
    );
    let replaced = call(&mut stdin, &mut stdout, "get_project_state", json!({}));
    assert_eq!(replaced["project"]["tracks"].as_array().unwrap().len(), 1);
    call(
        &mut stdin,
        &mut stdout,
        "save_project",
        json!({"path":archive}),
    );
    drop(stdin);
    assert!(child.wait().unwrap().success());
    let (mut child, mut stdout, mut stdin) = spawn_mcp(&archive);
    initialize(&mut stdin, &mut stdout);
    let reopened = call(&mut stdin, &mut stdout, "get_project_state", json!({}));
    assert_eq!(reopened["project"], replaced["project"]);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

fn base64_decode(value: &str) -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(value)
        .unwrap()
}

#[test]
fn export_video_creates_parents_and_requires_overwrite() {
    let dir = tempdir().unwrap();
    let project = empty_project(dir.path());
    let (mut child, mut stdout, mut stdin) = spawn_mcp(&project);
    initialize(&mut stdin, &mut stdout);
    call(
        &mut stdin,
        &mut stdout,
        "add_text",
        json!({"text": "export", "duration_ms": 200}),
    );

    let output = dir.path().join("mcp/nested/clip.mp4");
    let path = output.to_str().unwrap();
    let exported = call(
        &mut stdin,
        &mut stdout,
        "export_video",
        json!({"path": path}),
    );
    // The tool reports the canonical path it wrote.
    let canonical = std::fs::canonicalize(&output).unwrap();
    assert_eq!(exported["path"], canonical.to_str().unwrap());
    assert!(output.is_file());
    let entries: Vec<_> = std::fs::read_dir(output.parent().unwrap())
        .unwrap()
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "no temporary file survives a successful export"
    );

    // Without `overwrite` an existing destination is an MCP tool error.
    send(
        &mut stdin,
        21,
        "tools/call",
        json!({"name": "export_video", "arguments": {"path": path}}),
    );
    let response = recv(&mut stdout);
    let message = response["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("already exists"),
        "expected an already-exists error: {response}"
    );

    let exported = call(
        &mut stdin,
        &mut stdout,
        "export_video",
        json!({"path": path, "overwrite": true}),
    );
    // Compare canonical paths: Windows may report `\\?\` or 8.3 short forms.
    let returned = std::path::PathBuf::from(exported["path"].as_str().unwrap());
    assert_eq!(
        returned.canonicalize().unwrap(),
        output.canonicalize().unwrap()
    );
    assert!(output.is_file());

    drop(stdin);
    let _ = child.wait();
}

#[test]
fn export_video_honors_range_fps_and_crf_and_rejects_invalid_values() {
    let dir = tempdir().unwrap();
    let (mut child, mut stdout, mut stdin) = spawn_mcp(&empty_project(dir.path()));
    initialize(&mut stdin, &mut stdout);
    call(
        &mut stdin,
        &mut stdout,
        "add_text",
        json!({"text": "range", "duration_ms": 400}),
    );

    let output = dir.path().join("range.mp4");
    let path = output.to_str().unwrap();
    let exported = call(
        &mut stdin,
        &mut stdout,
        "export_video",
        json!({"path": path, "from_ms": 100.0, "to_ms": 300.0, "fps": "15", "crf": 30.0}),
    );
    assert!(output.is_file(), "{exported}");
    let info =
        animathio_media::MediaBackend::probe(&animathio_media::FilmCraftBackend::new(), &output)
            .unwrap();
    assert_eq!(
        info.video.unwrap().frame_rate,
        animathio_core::FrameRate::new(15, 1).unwrap()
    );
    // The exported range is 200 ms long (within one output frame).
    assert!(
        (info.duration.0 - animathio_core::TICKS_PER_SECOND / 5).abs()
            <= animathio_core::TICKS_PER_SECOND / 15,
        "duration {:?}",
        info.duration
    );

    // Invalid ranges and quality are JSON-RPC errors that write nothing.
    for (arguments, needle) in [
        (
            json!({"path": dir.path().join("bad.mp4"), "from_ms": 300.0, "to_ms": 300.0}),
            "to_ms must be greater than from_ms",
        ),
        (
            json!({"path": dir.path().join("bad.mp4"), "crf": 99.0}),
            "crf",
        ),
        (
            json!({"path": dir.path().join("bad.mp4"), "from_ms": -1.0}),
            "nonnegative",
        ),
    ] {
        send(
            &mut stdin,
            30,
            "tools/call",
            json!({"name": "export_video", "arguments": arguments}),
        );
        let response = recv(&mut stdout);
        let message = response["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(needle), "{response}");
    }
    assert!(!dir.path().join("bad.mp4").exists());

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn lists_templates_and_creates_projects_from_them_over_mcp() {
    let dir = tempdir().unwrap();
    let input = empty_project(dir.path());
    let output = dir.path().join("created.amio");
    let (mut child, mut stdout, mut stdin) = spawn_mcp(&input);
    initialize(&mut stdin, &mut stdout);

    let listed = call(&mut stdin, &mut stdout, "list_templates", json!({}));
    let quote = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "quote")
        .expect("bundled quote template");
    let placeholders = quote["placeholders"].as_array().unwrap();
    assert!(placeholders.iter().all(|p| p["accepts_text"].is_boolean()));
    let first = placeholders.first().expect("a placeholder")["clip"]
        .as_u64()
        .unwrap();
    let second = placeholders.get(1).map(|p| p["clip"].as_u64().unwrap());

    let photo = dir.path().join("photo.png");
    image::RgbaImage::from_pixel(8, 2, image::Rgba([255, 0, 0, 255]))
        .save(&photo)
        .unwrap();
    let mut arguments = json!({
        "template": "quote",
        "output": output,
        "media": { first.to_string(): photo },
        "cover": true,
    });
    if let Some(second) = second {
        arguments["text"] = json!({ second.to_string(): "Custom words" });
    }
    let created = call(
        &mut stdin,
        &mut stdout,
        "create_from_template",
        arguments.clone(),
    );
    assert_eq!(created["path"], json!(output));
    let bundle = animathio_format::read_amio(
        std::fs::File::open(&output).unwrap(),
        animathio_format::Limits::default(),
    )
    .unwrap();
    let clip = bundle
        .project
        .tracks()
        .iter()
        .find_map(|t| t.clips().get(&animathio_core::ClipId(first)))
        .unwrap();
    assert!(matches!(clip.kind, animathio_core::ClipKind::Image(_)));
    assert_eq!(clip.fit, animathio_core::Fit::Cover);
    assert!(!clip.params.contains_key("media_fit"));
    assert_eq!(bundle.assets.len(), 1);

    // Existing destinations are refused; so are placeholders supplied twice.
    send(
        &mut stdin,
        11,
        "tools/call",
        json!({"name": "create_from_template", "arguments": arguments}),
    );
    let response = recv(&mut stdout);
    assert!(
        response.get("error").is_some() || response["result"]["isError"] == true,
        "{response}"
    );
    send(
        &mut stdin,
        12,
        "tools/call",
        json!({"name": "create_from_template", "arguments": {
            "template": "quote",
            "output": dir.path().join("twice.amio"),
            "text": { first.to_string(): "x" },
            "media": { first.to_string(): photo },
        }}),
    );
    let response = recv(&mut stdout);
    assert!(
        response.get("error").is_some() || response["result"]["isError"] == true,
        "{response}"
    );
    assert!(!dir.path().join("twice.amio").exists());
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// Saving and deleting user templates touches the platform data directory, which only
/// Linux lets the test redirect (`XDG_DATA_HOME`) to a temporary directory.
#[cfg(target_os = "linux")]
#[test]
fn saves_fills_and_deletes_a_user_template_over_mcp() {
    let dir = tempdir().unwrap();
    let data = dir.path().join("data");
    let input = empty_project(dir.path());
    let (mut child, mut stdout, mut stdin) =
        spawn_mcp_with_env(&input, &[("XDG_DATA_HOME", data.as_path())]);
    initialize(&mut stdin, &mut stdout);

    let added = call(
        &mut stdin,
        &mut stdout,
        "add_text",
        json!({"text": "Title"}),
    );
    let clip = added["clip_id"].as_u64().unwrap();
    let saved = call(
        &mut stdin,
        &mut stdout,
        "save_template",
        json!({
            "name": "Agent template",
            "description": "Saved over MCP",
            "placeholders": [{"clip": clip, "label": "Title"}],
        }),
    );
    let id = saved["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("user-"), "{saved}");
    assert!(data.join("animathio/templates").join(&id).is_dir());

    let listed = call(&mut stdin, &mut stdout, "list_templates", json!({}));
    let template = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id.as_str())
        .expect("the saved template is listed");
    assert_eq!(template["category"], "My templates");
    assert_eq!(template["placeholders"][0]["clip"], clip);
    assert_eq!(template["placeholders"][0]["accepts_text"], true);

    let output = dir.path().join("from-user-template.amio");
    call(
        &mut stdin,
        &mut stdout,
        "create_from_template",
        json!({"template": id, "output": output, "text": {clip.to_string(): "Filled"}}),
    );
    assert!(output.is_file());

    call(
        &mut stdin,
        &mut stdout,
        "delete_template",
        json!({"template": id}),
    );
    assert!(!data.join("animathio/templates").join(&id).exists());
    let listed = call(&mut stdin, &mut stdout, "list_templates", json!({}));
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["id"] != id.as_str())
    );

    // A second delete fails: the template is gone.
    send(
        &mut stdin,
        11,
        "tools/call",
        json!({"name": "delete_template", "arguments": {"template": id}}),
    );
    let response = recv(&mut stdout);
    assert!(
        response.get("error").is_some() || response["result"]["isError"] == true,
        "{response}"
    );
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn typed_math_objects_share_panel_defaults_and_undo() {
    let dir = tempdir().unwrap();
    let (mut child, mut stdout, mut stdin) = spawn_mcp(&empty_project(dir.path()));
    initialize(&mut stdin, &mut stdout);
    for kind in [
        "latex",
        "text",
        "point",
        "line",
        "vector",
        "polygon",
        "plot",
        "circle",
        "ellipse",
        "cartesian",
        "polar",
    ] {
        let before = call(&mut stdin, &mut stdout, "get_project_state", json!({}));
        let added = call(
            &mut stdin,
            &mut stdout,
            "add_math_object",
            json!({"kind":kind}),
        );
        assert!(added["clip_id"].is_number(), "{kind}: {added}");
        let state = call(&mut stdin, &mut stdout, "get_project_state", json!({}));
        assert_eq!(state["project"]["tracks"].as_array().unwrap().len(), 1);
        call(&mut stdin, &mut stdout, "undo", json!({}));
        let after = call(&mut stdin, &mut stdout, "get_project_state", json!({}));
        assert_eq!(after["project"], before["project"], "{kind}");
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn element_kinds_math_3d_plugin_clip_and_inline_render_work_with_plugins() {
    let Some(plugins) = build_plugins() else {
        return;
    };
    let dir = tempdir().unwrap();
    let project = empty_project(dir.path());
    let mut child = Command::new(bin())
        .env(
            "ANIMATHIO_ASSET_CACHE",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/asset-cache"),
        )
        .args(["mcp", "--project"])
        .arg(project)
        .env("ANIMATHIO_PLUGIN_DIR", plugins)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();
    initialize(&mut stdin, &mut stdout);

    let kinds = call(&mut stdin, &mut stdout, "list_element_kinds", json!({}));
    assert_eq!(kinds["math_objects"].as_array().unwrap().len(), 11);
    let plugin_ids: Vec<&str> = kinds["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    for expected in [
        "org.animathio.graph",
        "org.animathio.latex",
        "org.animathio.math-3d",
        "org.animathio.shapes",
        "org.animathio.text",
    ] {
        assert!(plugin_ids.contains(&expected), "{plugin_ids:?}");
    }

    call(
        &mut stdin,
        &mut stdout,
        "set_canvas",
        json!({"width": 160, "height": 90, "background_color": "#000000", "max_time_ms": 2000}),
    );

    let shape = call(
        &mut stdin,
        &mut stdout,
        "add_plugin_clip",
        json!({"plugin": "org.animathio.shapes", "params": {"shape": "star", "fill": "#ff4444"}}),
    );
    let shape_id = shape["clip_id"].as_u64().unwrap();
    call(
        &mut stdin,
        &mut stdout,
        "set_plugin_param",
        json!({"id": shape_id, "name": "shape", "value": "rect"}),
    );

    let math3d = call(
        &mut stdin,
        &mut stdout,
        "add_math_3d",
        json!({
            "objects": [
                {"object": "sphere", "center_x": -1.0, "color": "#29abca"},
                {"object": "cube", "center_x": 1.0, "color": "#ffd166"}
            ],
            "axes": true,
            "quality": "draft",
            "duration_ms": 2000
        }),
    );
    assert!(math3d["clip_id"].as_u64().is_some());

    send(
        &mut stdin,
        99,
        "tools/call",
        json!({"name": "render_frame", "arguments": {"time_ms": 0, "width": 160, "height": 90}}),
    );
    let response = recv(&mut stdout);
    assert_ne!(response["result"]["isError"], true, "{response}");
    let content = response["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/png");
    let png = image::load_from_memory(&base64_decode(content[1]["data"].as_str().unwrap()))
        .unwrap()
        .to_rgba8();
    assert!(
        png.pixels().any(|p| p.0[..3] != [0, 0, 0]),
        "rendered math-3d + shape frame should contain visible pixels"
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());
}
