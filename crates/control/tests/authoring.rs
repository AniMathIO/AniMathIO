//! Authoring calls share validation, commands and undo with ordinary edits.

use animathio_control::{Call, ControlHandler, HeadlessHandler};
use animathio_core::{ClipKind, TICKS_PER_SECOND, Time, evaluate};
use serde_json::{Value, json};

fn invoke(
    handler: &mut HeadlessHandler,
    method: &str,
    params: &Value,
) -> Result<Value, animathio_control::ControlError> {
    handler.handle(
        serde_json::from_value(json!({"method":method,"params":{"params":params}})).unwrap(),
    )
}

/// A handler on the first-party plugins built for this test process.
fn plugin_handler() -> HeadlessHandler {
    HeadlessHandler::new().with_plugin_host(animathio_plugin_host::test_support::host())
}

#[test]
fn manim_import_needs_the_importer_plugin() {
    let cache = tempfile::tempdir().unwrap();
    let host = animathio_plugin_host::PluginHost::new(cache.path()).unwrap();
    let mut handler = HeadlessHandler::new().with_plugin_host(host);
    let error = invoke(
        &mut handler,
        "import.manim",
        &json!({"source":"class S(Scene):\n    def construct(self):\n        self.wait(1)\n"}),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("org.animathio.import-manim"),
        "{error}"
    );
}

#[test]
fn animation_presets_apply_as_one_undo_step() {
    let mut handler = plugin_handler();
    let presets = handler.animations_list().unwrap();
    assert!(
        presets
            .iter()
            .any(|p| p.preset == "fade-in" && p.role == "in")
    );
    assert!(
        presets
            .iter()
            .any(|p| p.preset == "breathe" && p.role == "emphasis")
    );
    let added = invoke(&mut handler, "graph.add", &json!({})).unwrap();
    let clip: animathio_core::ClipId = serde_json::from_value(added["clip_id"].clone()).unwrap();
    let before = handler.project().clone();
    let applied = handler
        .animations_apply(animathio_control::AnimationApplyParams {
            clip,
            preset: "slide-in".into(),
            plugin: None,
            duration: Some(Time(TICKS_PER_SECOND)),
            options: [
                ("direction".to_owned(), json!("top")),
                ("fade".to_owned(), json!(true)),
            ]
            .into_iter()
            .collect(),
        })
        .unwrap();
    assert!(applied.keyframes >= 4);
    assert_ne!(handler.project(), &before);
    assert!(handler.history_undo().unwrap());
    assert_eq!(handler.project(), &before);
    for (preset, options) in [
        ("nope", json!({})),
        ("slide-in", json!({"direction":"diagonal"})),
        ("typewriter-in", json!({})),
    ] {
        let result = handler.handle(
            serde_json::from_value(json!({"method":"animations.apply","params":{"params":{
                "clip": clip, "preset": preset, "options": options
            }}}))
            .unwrap(),
        );
        assert!(result.is_err(), "{preset}");
        assert_eq!(handler.project(), &before);
    }
}

#[test]
fn plugin_parameters_timing_and_clip_local_animations_match_plugins() {
    let mut handler = HeadlessHandler::new();
    let second = TICKS_PER_SECOND;
    invoke(&mut handler, "math.add", &json!({"latex":"x^2","size":36,"color":[1,2,3,255],"x":0.25,"y":0.75,"start":second,"duration":2*second,"reveal_duration":second})).unwrap();
    let clip = handler.project().tracks()[0]
        .clips()
        .values()
        .next()
        .unwrap();
    assert_eq!(clip.range.start, Time(second));
    assert_eq!(clip.range.end, Time(3 * second));
    assert!((clip.transform.x - 0.25).abs() < f64::EPSILON);
    assert!((clip.transform.y - 0.75).abs() < f64::EPSILON);
    let ClipKind::Plugin { plugin_id, params } = &clip.kind else {
        panic!("expected plugin");
    };
    assert_eq!(plugin_id, "org.animathio.latex");
    assert_eq!(params["source"], "x^2");
    assert_eq!(params["size"], 36.0);
    assert_eq!(params["color"], json!([1, 2, 3, 255]));
    let scene = evaluate(handler.project(), Time(second + second / 2));
    assert!((scene.clips[0].params["reveal"].as_number().unwrap() - 0.5).abs() < f64::EPSILON);
    invoke(&mut handler, "graph.add", &json!({"items":"plot y=x^2","x_min":-2,"x_max":2,"duration":2*second,"draw_duration":second})).unwrap();
    let scene = evaluate(handler.project(), Time(second / 2));
    assert!((scene.clips[0].params["draw"].as_number().unwrap() - 0.5).abs() < f64::EPSILON);
    // The track, clip and animation keyframes of one call are a single undo step.
    assert!(handler.history_undo().unwrap());
    assert_eq!(handler.project().tracks().len(), 1);
    assert!(handler.history_redo().unwrap());
    assert_eq!(handler.project().tracks().len(), 2);
    assert!(handler.history_undo().unwrap());
    assert!(handler.history_undo().unwrap());
    assert_eq!(handler.project().tracks().len(), 0);
    assert!(!handler.history_undo().unwrap());
}

#[test]
fn invalid_authoring_calls_preserve_project_and_history() {
    let mut handler = HeadlessHandler::new();
    for (method, params) in [
        ("math.add", json!({"latex":"\\frac{"})),
        ("math.add", json!({"latex":"x","mode":"unknown"})),
        ("math.add", json!({"latex":"x","size":-1})),
        ("math.add", json!({"latex":"x","duration":0})),
        ("math.add", json!({"latex":"x","reveal_duration":-1})),
        ("graph.add", json!({"x_min":2,"x_max":-2})),
        ("graph.add", json!({"draw_duration":-1})),
        ("graph.add", json!({"start":i64::MAX,"duration":1})),
        ("import.manim", json!({})),
        ("import.manim", json!({"path":"missing.py","source":"x"})),
    ] {
        let before = handler.project().clone();
        assert!(invoke(&mut handler, method, &params).is_err(), "{method}");
        assert_eq!(handler.project(), &before);
        assert!(!handler.history_undo().unwrap());
    }
}

#[test]
fn manim_paths_and_script_directories_follow_filesystem_rules() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("scene.py");
    std::fs::write(&script, "from manim import *\nclass Demo(Scene):\n    def construct(self):\n        c = Circle()\n        self.add(c)\n        self.wait(1)\n").unwrap();
    let mut handler = plugin_handler();
    let report = invoke(&mut handler, "import.manim", &json!({"path":script})).unwrap();
    assert_eq!(report["tracks"], 1);
    let before = handler.project().clone();
    for params in [
        json!({"path":dir.path()}),
        json!({"path":script,"script_dir":script}),
        json!({"path":dir.path().join("missing.py")}),
    ] {
        assert!(invoke(&mut handler, "import.manim", &params).is_err());
        assert_eq!(handler.project(), &before);
    }
    // Appending does not collide with existing identities.
    invoke(&mut handler, "import.manim", &json!({"path":script})).unwrap();
    handler.project().validate().unwrap();
    assert_eq!(handler.project().tracks().len(), 2);
    handler.handle(Call::HistoryUndo).unwrap();
}

#[test]
fn replacing_with_manim_resets_session_and_embeds_relative_assets() {
    let dir = tempfile::tempdir().unwrap();
    // The importer probes magic bytes; the bundle preserves the original bytes.
    let png = b"\x89PNG\r\n\x1a\nembedded image";
    std::fs::write(dir.path().join("image.png"), png).unwrap();
    let source = "from manim import *\nclass Demo(Scene):\n    def construct(self):\n        img = ImageMobject(\"image.png\")\n        self.add(img)\n        self.wait(1)\n";
    let mut handler = plugin_handler();
    invoke(&mut handler, "graph.add", &json!({})).unwrap();
    handler
        .project_save(Some(dir.path().join("old.amio")))
        .unwrap();
    handler.playback_seek(Time(TICKS_PER_SECOND)).unwrap();
    handler.playback_play().unwrap();
    let report = invoke(
        &mut handler,
        "import.manim",
        &json!({"source":source,"script_dir":dir.path(),"replace":true}),
    )
    .unwrap();
    assert_eq!(report["assets"], 1);
    assert_eq!(report["warnings"].as_array().unwrap().len(), 0);
    assert_eq!(report["infos"].as_array().unwrap().len(), 1);
    let state = handler.project_get().unwrap();
    assert!(state.path.is_none());
    assert_eq!(state.playhead, Time(0));
    assert!(!state.playing);
    assert!(!handler.history_undo().unwrap());
    assert_eq!(
        handler.assets()[&animathio_core::AssetId::of(png)]
            .in_memory()
            .unwrap()
            .as_ref(),
        png
    );
    let archive = dir.path().join("imported.amio");
    handler.project_save(Some(archive.clone())).unwrap();
    let reopened = HeadlessHandler::load(&archive).unwrap();
    assert_eq!(reopened.project(), handler.project());
    assert_eq!(reopened.assets(), handler.assets());
}

/// A scene with an image, three shapes and two tracks' worth of clips.
const IMAGE_SCENE: &str = "from manim import *\nclass Demo(Scene):\n    def construct(self):\n        img = ImageMobject(\"image.png\")\n        self.add(img, Circle(), Square(), Triangle())\n        self.wait(1)\n";

#[test]
fn an_appended_manim_scene_is_one_undo_step() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("image.png"), b"\x89PNG\r\n\x1a\nimage").unwrap();
    let mut handler = plugin_handler();
    invoke(&mut handler, "graph.add", &json!({})).unwrap();
    let before = handler.project().clone();
    let params = json!({"source":IMAGE_SCENE,"script_dir":dir.path()});
    invoke(&mut handler, "import.manim", &params).unwrap();
    let imported = handler.project().clone();
    let clips = |project: &animathio_core::Project| -> usize {
        project.tracks().iter().map(|t| t.clips().len()).sum()
    };
    assert!(clips(&imported) >= clips(&before) + 4);
    assert_eq!(imported.assets().len(), 1);
    assert!(handler.history_undo().unwrap());
    assert_eq!(handler.project(), &before);
    handler.handle(Call::HistoryRedo).unwrap();
    assert_eq!(handler.project(), &imported);
}

#[test]
fn a_failed_manim_import_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("image.png"), b"\x89PNG\r\n\x1a\nimage").unwrap();
    // No track identity is left for the imported scene.
    let mut project = animathio_core::Project::default();
    animathio_core::Command::AddTrack {
        track: animathio_core::Track::new(animathio_core::TrackId(u64::MAX - 1), "last"),
        index: 0,
    }
    .apply(&mut project)
    .unwrap();
    let bundle = animathio_format::Bundle {
        project: project.clone(),
        assets: animathio_core::AssetMap::new(),
    };
    let mut handler = HeadlessHandler::from_bundle(bundle, None)
        .with_plugin_host(animathio_plugin_host::test_support::host());
    let params = json!({"source":IMAGE_SCENE,"script_dir":dir.path()});
    let error = invoke(&mut handler, "import.manim", &params).unwrap_err();
    assert!(error.to_string().contains("identity overflow"), "{error}");
    assert_eq!(handler.project(), &project);
    assert_eq!(handler.assets().len(), 0);
    assert!(!handler.history_undo().unwrap(), "nothing to undo");
}

/// Imports that would make a project too large to open again are refused by every path, and
/// nothing is added. The media is one small buffer registered under many ids.
#[test]
fn imports_past_the_project_media_limit_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("image.png");
    std::fs::write(&image, b"\x89PNG\r\n\x1a\nimage").unwrap();
    let mut project = animathio_core::Project::default();
    let mut assets = animathio_core::AssetMap::new();
    let shared = animathio_core::AssetBytes::from(vec![0_u8; 60 << 20]);
    for n in 0_u32..68 {
        let id = animathio_core::AssetId::of(&n.to_le_bytes());
        animathio_core::Command::AddAsset {
            id: id.clone(),
            asset: animathio_core::Asset {
                name: "large.mp4".into(),
                media_type: "video/mp4".into(),
            },
        }
        .apply(&mut project)
        .unwrap();
        assets.insert(id, shared.clone());
    }
    let bundle = animathio_format::Bundle {
        project: project.clone(),
        assets,
    };
    let mut handler = HeadlessHandler::from_bundle(bundle, None)
        .with_plugin_host(animathio_plugin_host::test_support::host());
    for call in [
        json!({"method":"media.add","params":{"path":image}}),
        json!({"method":"assets.import","params":{"path":image}}),
        json!({"method":"import.manim","params":{"params":{
            "source":IMAGE_SCENE,"script_dir":dir.path()}}}),
    ] {
        let error = handler
            .handle(serde_json::from_value(call.clone()).unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("limit for one project"), "{call}: {error}");
        assert_eq!(handler.project(), &project);
        assert_eq!(handler.assets().len(), 68);
    }
}
