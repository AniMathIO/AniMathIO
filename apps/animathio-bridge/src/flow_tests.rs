//! End-to-end tool tests with fake renderers (shell scripts), so CI needs neither
//! Blender nor manim. The fakes parse the real command lines the bridge builds and
//! write PNG frames where the real programs would.

use std::{
    fs,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};

use animathio_control::{Call, ControlHandler, HeadlessHandler};
use animathio_core::ParamValue;
use rmcp::handler::server::wrapper::Parameters;
use serde_json::Value;

use super::*;

/// A tiny RGBA PNG (a transparent frame with one opaque pixel).
fn write_fixture(path: &Path) {
    let mut image = image::RgbaImage::new(8, 8);
    image.put_pixel(3, 3, image::Rgba([255, 0, 0, 255]));
    image.save(path).unwrap();
}

/// Write an executable script through a child process.
///
/// Writing it here would race with the other tests: a renderer they spawn at that moment
/// briefly inherits the open write descriptor, and starting the script then fails with
/// `ETXTBSY` ("text file busy"). Only the child ever holds this one.
fn executable(path: &Path, body: &str) {
    let mut writer = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = writer.stdin.take().unwrap();
    write!(stdin, "#!/bin/sh\n{body}").unwrap();
    drop(stdin);
    assert!(writer.wait().unwrap().success());
}

/// Fake `blender`: honours `-o .../frame_####`, `-s`/`-e` and `-f`, prints the marker.
fn fake_blender(dir: &Path, fixture: &Path) -> PathBuf {
    let path = dir.join("fake-blender");
    executable(
        &path,
        &format!(
            r#"out=""; s=1; e=3; f=""
for a in "$@"; do echo "arg: $a" >> "{log}"; done
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift;;
    -s) s="$2"; shift;;
    -e) e="$2"; shift;;
    -f) f="$2"; shift;;
  esac
  shift
done
echo "ANIMATHIO_BRIDGE fps=24/1.0 size=8x8"
if [ -n "$f" ]; then s=$f; e=$f; fi
i=$s
while [ $i -le $e ]; do
  n=$(printf %04d $i)
  cp "{fixture}" "$(echo "$out" | sed "s/####/$n/").png"
  i=$((i+1))
done
"#,
            log = dir.join("blender-args.log").display(),
            fixture = fixture.display()
        ),
    );
    path
}

/// Fake `manim render`: writes `<media_dir>/images/<module>/<Scene>NNNN.png` or a movie.
fn fake_manim(dir: &Path, fixture: &Path) -> PathBuf {
    let path = dir.join("fake-manim");
    executable(
        &path,
        &format!(
            r#"media=""; format=png; script=""; scene=""; transparent=no
while [ $# -gt 0 ]; do
  case "$1" in
    --media_dir) media="$2"; shift;;
    --format) format="$2"; shift;;
    --transparent) transparent=yes;;
    -q|--progress_bar|--fps) shift;;
    render) ;;
    *) if [ -z "$script" ]; then script="$1"; else scene="$1"; fi;;
  esac
  shift
done
[ "$transparent" = yes ] || {{ echo "not transparent" >&2; exit 2; }}
module=$(basename "$script" .py)
if [ "$format" = png ]; then
  mkdir -p "$media/images/$module"
  for n in 0000 0001 0002 0003 0004; do cp "{fixture}" "$media/images/$module/$scene$n.png"; done
else
  mkdir -p "$media/videos/$module/480p15/partial_movie_files/$scene"
  echo part > "$media/videos/$module/480p15/partial_movie_files/$scene/a.$format"
  echo movie > "$media/videos/$module/480p15/$scene.$format"
fi
"#,
            fixture = fixture.display()
        ),
    );
    path
}

struct Fixture {
    dir: tempfile::TempDir,
    config: BridgeConfig,
    script: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("fixture.png");
    write_fixture(&png);
    let script = dir.path().join("scene.py");
    fs::write(&script, "print('build the scene')\n").unwrap();
    let config = BridgeConfig {
        blender: fake_blender(dir.path(), &png),
        manim: fake_manim(dir.path(), &png),
        output_root: dir.path().join("renders"),
    };
    Fixture {
        dir,
        config,
        script,
    }
}

fn in_memory(config: BridgeConfig) -> Bridge {
    Bridge::with_backend(
        config,
        Box::new(HeadlessHandler::new()),
        false,
        "test".to_owned(),
    )
}

fn json_of(result: &CallToolResult) -> Value {
    let text = &result.content[0].as_text().expect("text result").text;
    serde_json::from_str(text).unwrap()
}

fn blender_call(script: &Path) -> RenderBlender {
    RenderBlender {
        script: Some(script.display().to_string()),
        blend_file: None,
        frame_start: Some(1),
        frame_end: Some(3),
        frame: None,
        transparent: true,
        enable_autoexec: false,
        output_dir: None,
        timeout_s: Some(60),
        import: true,
    }
}

fn manim_call(script: &Path, format: &str, import: bool) -> RenderManim {
    RenderManim {
        script: script.display().to_string(),
        scene: "Demo".to_owned(),
        quality: Some("l".to_owned()),
        format: Some(format.to_owned()),
        fps: None,
        output_dir: None,
        timeout_s: Some(60),
        import,
    }
}

async fn clips(bridge: &Bridge) -> Vec<animathio_core::Clip> {
    bridge
        .with_project(|backend| {
            let state = backend.project_get().map_err(|e| e.to_string())?;
            Ok(state
                .project
                .tracks()
                .iter()
                .flat_map(|track| track.clips().values().cloned())
                .collect())
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn blender_range_renders_and_imports_a_sequence() {
    let fx = fixture();
    let bridge = in_memory(fx.config.clone());
    let result = bridge
        .render_blender(Parameters(blender_call(&fx.script)))
        .await
        .unwrap();
    let value = json_of(&result);
    assert_ne!(result.is_error, Some(true), "{value}");
    assert_eq!(value["output"]["kind"], "sequence");
    assert_eq!(value["output"]["pattern"], "frame_%04d.png");
    assert_eq!(value["output"]["start_number"], 1);
    assert_eq!(value["output"]["frames"], 3);
    assert_eq!(value["frame_rate"], "24/1");
    assert_eq!(value["size"], serde_json::json!([8, 8]));
    assert!(!value["imported"].is_null());

    // The real command line went to the fake: transparent setup, autoexec off, range.
    let args = fs::read_to_string(fx.dir.path().join("blender-args.log")).unwrap();
    assert!(args.contains("arg: --disable-autoexec"));
    assert!(args.contains("film_transparent = True"));
    assert!(args.contains("arg: -s\narg: 1\narg: -e\narg: 3\narg: -a"));

    let clips = clips(&bridge).await;
    assert_eq!(clips.len(), 1);
    let params = &clips[0].params;
    let Some(ParamValue::String(hash)) = params.get("source_hash") else {
        panic!("no source_hash in {params:?}");
    };
    assert_eq!(
        hash,
        &format!(
            "blake3:{}",
            blake3::hash(b"print('build the scene')\n").to_hex()
        )
    );
    assert!(matches!(
        params.get("source_script"),
        Some(ParamValue::String(s)) if s.ends_with("scene.py")
    ));
}

#[tokio::test]
async fn blender_single_frame_imports_an_image() {
    let fx = fixture();
    let bridge = in_memory(fx.config.clone());
    let mut call = blender_call(&fx.script);
    (call.frame_start, call.frame_end, call.frame) = (None, None, Some(7));
    let result = bridge.render_blender(Parameters(call)).await.unwrap();
    let value = json_of(&result);
    assert_ne!(result.is_error, Some(true), "{value}");
    assert_eq!(value["output"]["kind"], "image");
    assert!(
        value["output"]["path"]
            .as_str()
            .unwrap()
            .ends_with("frame_0007.png")
    );
    assert_eq!(clips(&bridge).await.len(), 1);
}

#[tokio::test]
async fn renderer_failure_returns_the_log_and_imports_nothing() {
    let fx = fixture();
    let failing = fx.dir.path().join("failing-blender");
    executable(&failing, "echo 'Traceback: NameError: bpy' >&2\nexit 1\n");
    let bridge = in_memory(BridgeConfig {
        blender: failing,
        ..fx.config.clone()
    });
    let result = bridge
        .render_blender(Parameters(blender_call(&fx.script)))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let value = json_of(&result);
    assert_eq!(value["renderer"]["exit_code"], 1);
    assert!(
        value["renderer"]["stderr_tail"]
            .as_str()
            .unwrap()
            .contains("Traceback")
    );
    assert_eq!(clips(&bridge).await.len(), 0);
}

#[tokio::test]
async fn renderer_timeout_is_stopped() {
    let fx = fixture();
    let slow = fx.dir.path().join("slow-blender");
    executable(&slow, "sleep 60\n");
    let bridge = in_memory(BridgeConfig {
        blender: slow,
        ..fx.config.clone()
    });
    let mut call = blender_call(&fx.script);
    call.timeout_s = Some(1);
    let started = std::time::Instant::now();
    let result = bridge.render_blender(Parameters(call)).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(result.is_error, Some(true));
    assert_eq!(json_of(&result)["renderer"]["timed_out"], true);
}

#[tokio::test]
async fn missing_renderer_is_a_tool_error() {
    let fx = fixture();
    let bridge = in_memory(BridgeConfig {
        blender: fx.dir.path().join("no-such-blender"),
        ..fx.config.clone()
    });
    let result = bridge
        .render_blender(Parameters(blender_call(&fx.script)))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(
        json_of(&result)["error"]
            .as_str()
            .unwrap()
            .contains("could not start")
    );
}

#[tokio::test]
async fn manim_png_sequence_uses_the_quality_frame_rate() {
    let fx = fixture();
    let bridge = in_memory(fx.config.clone());
    let result = bridge
        .render_manim(Parameters(manim_call(&fx.script, "png", true)))
        .await
        .unwrap();
    let value = json_of(&result);
    assert_ne!(result.is_error, Some(true), "{value}");
    assert_eq!(value["output"]["kind"], "sequence");
    assert_eq!(value["output"]["pattern"], "Demo%04d.png");
    assert_eq!(value["output"]["start_number"], 0);
    assert_eq!(value["output"]["frames"], 5);
    assert_eq!(value["frame_rate"], "15/1");
    assert_eq!(clips(&bridge).await.len(), 1);
}

#[tokio::test]
async fn manim_movie_render_then_check_then_import_render() {
    let fx = fixture();
    let bridge = in_memory(fx.config.clone());
    let result = bridge
        .render_manim(Parameters(manim_call(&fx.script, "mov", false)))
        .await
        .unwrap();
    let value = json_of(&result);
    assert_ne!(result.is_error, Some(true), "{value}");
    assert_eq!(value["output"]["kind"], "video");
    assert!(
        value["output"]["path"]
            .as_str()
            .unwrap()
            .ends_with("480p15/Demo.mov")
    );
    assert!(value["imported"].is_null());
    assert_eq!(clips(&bridge).await.len(), 0);

    // The fake movie is not decodable, so importing it reports the editor's error.
    let output_dir = value["output_dir"].as_str().unwrap().to_owned();
    let result = bridge
        .import_render(Parameters(ImportRender {
            output_dir,
            frame_rate: None,
            source_script: None,
        }))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
}

#[tokio::test]
async fn render_without_import_then_import_render_sequence() {
    let fx = fixture();
    let bridge = in_memory(fx.config.clone());
    let mut call = blender_call(&fx.script);
    call.import = false;
    let value = json_of(&bridge.render_blender(Parameters(call)).await.unwrap());
    assert!(value["imported"].is_null());

    let first = value["output"]["first_frame"].as_str().unwrap().to_owned();
    let shown = bridge
        .view_frame(Parameters(ViewFrame { path: first }))
        .await
        .unwrap();
    let image = shown.content[0].as_image().expect("image content");
    assert_eq!(image.mime_type, "image/png");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&image.data)
        .unwrap();
    assert!(bytes.starts_with(b"\x89PNG"));

    let result = bridge
        .import_render(Parameters(ImportRender {
            output_dir: value["output_dir"].as_str().unwrap().to_owned(),
            frame_rate: Some("30000/1001".to_owned()),
            source_script: Some(fx.script.display().to_string()),
        }))
        .await
        .unwrap();
    let imported = json_of(&result);
    assert_ne!(result.is_error, Some(true), "{imported}");
    let clips = clips(&bridge).await;
    assert_eq!(clips.len(), 1);
    assert!(clips[0].params.contains_key("source_hash"));
}

#[tokio::test]
async fn rejects_bad_arguments() {
    let fx = fixture();
    let bridge = in_memory(fx.config.clone());

    let mut call = blender_call(&fx.script);
    call.script = None;
    assert!(bridge.render_blender(Parameters(call)).await.is_err());

    let mut call = blender_call(&fx.script);
    call.script = Some("relative/scene.py".to_owned());
    assert!(bridge.render_blender(Parameters(call)).await.is_err());

    let busy = fx.dir.path().join("busy");
    fs::create_dir_all(&busy).unwrap();
    fs::write(busy.join("old.png"), b"x").unwrap();
    let mut call = blender_call(&fx.script);
    call.output_dir = Some(busy.display().to_string());
    let error = bridge.render_blender(Parameters(call)).await.unwrap_err();
    assert!(error.message.contains("not empty"));

    let mut call = manim_call(&fx.script, "png", true);
    call.scene = "Demo; rm".to_owned();
    assert!(bridge.render_manim(Parameters(call)).await.is_err());

    let not_png = fx.dir.path().join("scene.py").display().to_string();
    assert!(
        bridge
            .view_frame(Parameters(ViewFrame { path: not_png }))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn project_mode_saves_after_import() {
    let fx = fixture();
    let project = fx.dir.path().join("project.amio");
    let mut handler = HeadlessHandler::new();
    handler
        .handle(Call::ProjectSave {
            path: Some(project.clone()),
            overwrite: false,
        })
        .unwrap();
    // `Bridge::project` minus the shared on-disk asset cache, which tests must not touch.
    let bridge = Bridge::with_backend(
        fx.config.clone(),
        Box::new(HeadlessHandler::load(&project).unwrap()),
        true,
        "project".to_owned(),
    );
    let result = bridge
        .render_blender(Parameters(blender_call(&fx.script)))
        .await
        .unwrap();
    assert_ne!(result.is_error, Some(true), "{}", json_of(&result));

    let mut reloaded = HeadlessHandler::load(&project).unwrap();
    let state = reloaded.project_get().unwrap();
    let clips: usize = state.project.tracks().iter().map(|t| t.clips().len()).sum();
    assert_eq!(clips, 1);
}

#[tokio::test]
async fn failed_import_keeps_the_frames_for_import_render() {
    let fx = fixture();
    // An editor-mode bridge whose connection attempt fails (never the real socket in tests).
    let connect: Arc<Connect> = Arc::new(|| Err("no running editor control socket".to_owned()));
    let bridge = Bridge::new(fx.config.clone(), None, connect, false, "editor".to_owned());
    let result = bridge
        .render_blender(Parameters(blender_call(&fx.script)))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let value = json_of(&result);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("rendered, but the import failed: no running editor")
    );
    assert_eq!(value["output"]["frames"], 3);
    assert!(Path::new(value["output"]["first_frame"].as_str().unwrap()).is_file());
}

/// A real render with the Blender on `PATH`: `cargo test -p animathio-bridge -- --ignored`.
#[tokio::test]
#[ignore = "needs Blender on PATH"]
async fn real_blender_smoke() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("tiny.py");
    fs::write(
        &script,
        "import bpy\n\
         s = bpy.context.scene\n\
         s.render.engine = 'BLENDER_WORKBENCH'\n\
         s.render.resolution_x, s.render.resolution_y = 64, 36\n\
         s.render.resolution_percentage = 100\n\
         s.render.fps, s.render.fps_base = 24, 1.0\n",
    )
    .unwrap();
    let bridge = in_memory(BridgeConfig {
        output_root: dir.path().join("renders"),
        ..BridgeConfig::from_defaults()
    });
    let mut call = blender_call(&script);
    call.timeout_s = Some(300);
    let result = bridge.render_blender(Parameters(call)).await.unwrap();
    let value = json_of(&result);
    assert_ne!(result.is_error, Some(true), "{value}");
    assert_eq!(value["output"]["frames"], 3);
    assert_eq!(value["frame_rate"], "24/1");
    assert_eq!(value["size"], serde_json::json!([64, 36]));
    let first = image::open(value["output"]["first_frame"].as_str().unwrap())
        .unwrap()
        .to_rgba8();
    assert_eq!(first.dimensions(), (64, 36));
    // Transparent film: the corners show no background.
    assert_eq!(first.get_pixel(0, 0)[3], 0);
    assert_eq!(clips(&bridge).await.len(), 1);
}
