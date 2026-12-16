//! End-to-end tests for the Manim importer: ported v1 parser cases, value
//! mapping, animation timings, positioning, warnings, malformed input and
//! image asset resolution.
#![allow(
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    clippy::assert_is_empty
)]

use animathio_core::AssetMap;
use animathio_core::{
    AssetId, Clip, ClipKind, FrameRate, Project, TICKS_PER_SECOND, Target, Time, TrackId,
    TransformProperty,
};
use animathio_import_manim::{ManimOptions, import_manim, import_manim_with_options};
use std::fmt::Write as _;
use std::fs;

const FRAME_WIDTH: f64 = 14.22;
const FRAME_HEIGHT: f64 = 8.0;

/// A minimal valid 1x1 transparent PNG (67 bytes).
const MINIMAL_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

fn ticks(seconds: f64) -> i64 {
    (seconds * TICKS_PER_SECOND as f64).round() as i64
}

fn tracks(project: &Project) -> Vec<(TrackId, Clip)> {
    let mut out = Vec::new();
    for track in project.tracks() {
        for clip in track.clips().values() {
            out.push((track.id(), clip.clone()));
        }
    }
    out
}

fn animation(project: &Project, name: &str, target: &Target) -> Option<animathio_core::Animation> {
    let clips = tracks(project);
    for (track, clip) in &clips {
        let track_name = project
            .tracks()
            .iter()
            .find(|t| t.id() == *track)
            .map_or_default(|t| t.name().to_owned());
        if track_name != name {
            continue;
        }
        return clip
            .animations
            .iter()
            .find(|a| &a.target == target)
            .cloned();
    }
    None
}

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

fn import_image_scene(
    source: &str,
    dir: &std::path::Path,
) -> (
    Project,
    Vec<animathio_import_manim::Asset>,
    animathio_import_manim::Report,
) {
    let options = ManimOptions {
        scene: None,
        script_dir: Some(dir.to_path_buf()),
        files: None,
    };
    import_manim_with_options(source, &options).unwrap()
}

#[test]
fn imports_a_write_then_fade_out_math_tex_scene() {
    let source = r#"
from manim import *

class LatexScene(Scene):
    def construct(self):
        formula = MathTex(r"E = mc^2", color=YELLOW)
        self.play(Write(formula), run_time=2)
        self.play(FadeOut(formula), run_time=1)
        self.wait(1)
"#;
    let (project, assets, report) =
        import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    assert!(assets.is_empty());

    // Default Manim settings: 1920x1080, 30 fps, black background.
    assert_eq!(project.frame_rate(), FrameRate::new(30, 1).unwrap());
    assert_eq!(project.width(), 1920);
    assert_eq!(project.height(), 1080);
    assert_eq!(project.background(), [0, 0, 0, 255]);
    assert_eq!(project.duration(), Time(ticks(4.0)));

    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    let formula = &clips[0].1;
    assert_eq!(formula.range.start, Time(0));
    assert_eq!(formula.range.end, Time(ticks(3.0)));

    let ClipKind::Plugin { plugin_id, params } = &formula.kind else {
        panic!("expected a plugin clip");
    };
    assert_eq!(plugin_id, "org.animathio.latex");
    assert_eq!(params["source"], "E = mc^2");
    assert_eq!(params["mode"], "mathtex");
    assert_eq!(params["size"], 48.0);
    assert_eq!(params["color"], "#FFFF00");
    assert_eq!(
        formula.params["reveal"],
        animathio_core::ParamValue::Number(1.0)
    );

    // Write: reveal 0 -> 1 over 2 seconds.
    let reveal = animation(&project, "formula", &Target::Param("reveal".to_owned())).unwrap();
    let keys: Vec<_> = reveal.keys.keys().keys().collect();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], &Time(0));
    assert_eq!(reveal.keys.keys()[&Time(0)].value.as_number().unwrap(), 0.0);
    assert_eq!(keys[1], &Time(ticks(2.0)));
    assert_eq!(
        reveal.keys.keys()[&Time(ticks(2.0))]
            .value
            .as_number()
            .unwrap(),
        1.0
    );

    // FadeOut: opacity 1 -> 0 over the third second.
    let opacity = animation(
        &project,
        "formula",
        &Target::Transform(TransformProperty::Opacity),
    )
    .unwrap();
    let keys: Vec<_> = opacity.keys.keys().keys().collect();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], &Time(ticks(2.0)));
    assert_eq!(
        opacity.keys.keys()[&Time(ticks(2.0))]
            .value
            .as_number()
            .unwrap(),
        1.0
    );
    assert_eq!(keys[1], &Time(ticks(3.0)));
    assert_eq!(
        opacity.keys.keys()[&Time(ticks(3.0))]
            .value
            .as_number()
            .unwrap(),
        0.0
    );
}

#[test]
fn imports_an_animate_shift_scene_with_position_keyframes() {
    let source = r"
from manim import *

class ShiftScene(Scene):
    def construct(self):
        sq = Square(side_length=2)
        self.add(sq)
        self.play(sq.animate.shift(RIGHT * 2), run_time=2)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    assert_eq!(project.duration(), Time(ticks(3.0)));

    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    let sq = &clips[0].1;
    assert_eq!(sq.range.start, Time(0));
    assert_eq!(sq.range.end, Time(ticks(3.0)));

    // Base position after the shift, mapped to normalized coordinates.
    assert_close(sq.transform.x, 0.5 + 2.0 / FRAME_WIDTH);
    assert_close(sq.transform.y, 0.5);
    assert_close(sq.transform.scale_x, 2.0 / FRAME_WIDTH);
    assert_close(sq.transform.scale_y, 2.0 / FRAME_HEIGHT);

    let x = animation(&project, "sq", &Target::Transform(TransformProperty::X)).unwrap();
    let keys: Vec<_> = x.keys.keys().keys().collect();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], &Time(0));
    assert_close(x.keys.keys()[&Time(0)].value.as_number().unwrap(), 0.5);
    assert_eq!(keys[1], &Time(ticks(2.0)));
    assert_close(
        x.keys.keys()[&Time(ticks(2.0))].value.as_number().unwrap(),
        0.5 + 2.0 / FRAME_WIDTH,
    );

    // Y is unchanged, so no Y keyframes are emitted.
    assert!(animation(&project, "sq", &Target::Transform(TransformProperty::Y)).is_none());
}

#[test]
fn imports_a_multi_mobject_scene_with_next_to() {
    let source = r"
from manim import *

class MultiScene(Scene):
    def construct(self):
        a = Circle(radius=1, color=BLUE)
        b = Square(side_length=2, color=RED)
        b.next_to(a, RIGHT)
        self.add(a, b)
        self.wait(2)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());

    let clips = tracks(&project);
    assert_eq!(clips.len(), 2);

    let a = &clips[0].1;
    assert_close(a.transform.x, 0.5);
    assert_close(a.transform.y, 0.5);
    assert_close(a.transform.scale_x, 2.0 / FRAME_WIDTH);
    assert_close(a.transform.scale_y, 2.0 / FRAME_HEIGHT);

    let b = &clips[1].1;
    // next_to(a, RIGHT): centre = a.centre + (half widths + buff) to the right.
    let expected_x = f64::midpoint(2.0, 2.0) + 0.25;
    assert_close(b.transform.x, 0.5 + expected_x / FRAME_WIDTH);
    assert_close(b.transform.y, 0.5);
    assert_eq!(b.range.start, Time(0));
    assert_eq!(b.range.end, Time(ticks(2.0)));
}

#[test]
fn reports_unsupported_constructs_as_warnings() {
    let source = r#"
from manim import *

class UnsupportedScene(Scene):
    def construct(self):
        x = Text("hi")
        self.play(ApplyMethod(x.shift, UP))
        for i in range(3):
            self.wait(1)
"#;
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    project.validate().unwrap();

    let messages: Vec<&str> = report
        .warnings()
        .iter()
        .map(|w| w.message.as_str())
        .collect();
    assert!(
        messages.iter().any(|m| m.contains("ApplyMethod")),
        "expected an ApplyMethod warning: {messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("for_statement")),
        "expected a for_statement warning: {messages:?}"
    );
    // The declared-but-never-added mobject is also reported.
    assert!(
        messages.iter().any(|m| m.contains("never added")),
        "expected a never-added warning: {messages:?}"
    );
}

#[test]
fn malformed_python_does_not_panic() {
    let source = "class BrokenScene(Scene):\n    def construct(self):\n        self.play(Write(\n";
    let result = import_manim_with_options(source, &ManimOptions::default());
    let (project, _, report) = result.expect("malformed Python should import leniently");
    project.validate().unwrap();
    assert!(
        report
            .warnings()
            .iter()
            .any(|w| w.message.contains("parse error")),
        "expected a parse-error warning: {:?}",
        report.warnings()
    );
}

#[test]
fn round_trips_through_the_amio_container() {
    let source = r#"
class S(Scene):
    def construct(self):
        t = Text("hello", color=WHITE)
        self.play(Write(t))
        self.wait(1)
"#;
    let (project, assets) = import_manim(source).unwrap();
    let asset_bytes: AssetMap = assets.into_iter().map(|a| (a.id, a.bytes.into())).collect();
    let mut cursor =
        animathio_format::write_amio(std::io::Cursor::new(Vec::new()), &project, &asset_bytes)
            .unwrap();
    cursor.set_position(0);
    let bundle = animathio_format::read_amio(cursor, animathio_format::Limits::default()).unwrap();
    assert_eq!(bundle.project, project);
    assert!(bundle.assets.is_empty());
}

#[test]
fn resolves_image_mobjects_and_places_placeholders_when_missing() {
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("photo.png");
    fs::write(&png, MINIMAL_PNG).unwrap();

    let source = r#"
class S(Scene):
    def construct(self):
        img = ImageMobject("photo.png")
        gone = ImageMobject("missing.png")
        self.add(img, gone)
        self.wait(1)
"#;
    let (project, assets, report) = import_image_scene(source, dir.path());

    let id = AssetId::of(MINIMAL_PNG);
    assert_eq!(assets.len(), 1);
    assert_eq!(assets[0].id, id);
    assert_eq!(assets[0].media_type, "image/png");
    assert_eq!(assets[0].name, "photo.png");
    assert_eq!(
        project.assets().get(&id).map(|a| a.media_type.as_str()),
        Some("image/png")
    );

    let clips = tracks(&project);
    assert_eq!(clips.len(), 2);
    assert_eq!(clips[0].1.kind, ClipKind::Image(id.clone()));
    assert!(
        matches!(&clips[1].1.kind, ClipKind::Error(message) if message.contains("missing.png"))
    );

    assert!(
        report
            .warnings()
            .iter()
            .any(|w| w.message.contains("missing.png")),
        "expected a missing-image warning: {:?}",
        report.warnings()
    );
    assert!(
        report
            .infos()
            .iter()
            .any(|i| i.message.contains("photo.png") && i.message.contains("image/png")),
        "expected an embedded-image info entry: {:?}",
        report.infos()
    );
}

#[test]
fn selects_the_requested_scene_class() {
    let source = r"
class First(Scene):
    def construct(self):
        self.wait(1)

class Second(Scene):
    def construct(self):
        self.wait(2)
";
    let options = ManimOptions {
        scene: Some("Second".to_owned()),
        script_dir: None,
        files: None,
    };
    let (project, _, report) = import_manim_with_options(source, &options).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    assert_eq!(project.duration(), Time(ticks(2.0)));

    let missing = ManimOptions {
        scene: Some("Nope".to_owned()),
        script_dir: None,
        files: None,
    };
    let error = import_manim_with_options(source, &missing).unwrap_err();
    assert!(matches!(
        error,
        animathio_import_manim::ImportError::SceneNotFound(name) if name == "Nope"
    ));
}

#[test]
fn parses_text_and_shape_plugin_kinds() {
    let source = r#"
class S(Scene):
    def construct(self):
        t = Text("hi", color=RED)
        c = Circle(radius=2)
        self.add(t, c)
        self.wait(1)
"#;
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());

    let clips = tracks(&project);
    assert_eq!(clips.len(), 2);
    let ClipKind::Plugin { plugin_id, params } = &clips[0].1.kind else {
        panic!("text plugin")
    };
    assert_eq!(plugin_id, "org.animathio.text");
    assert_eq!(params["text"], "hi");
    assert_eq!(params["color"], serde_json::json!([252, 98, 85, 255]));
    let ClipKind::Plugin { plugin_id, params } = &clips[1].1.kind else {
        panic!("shapes plugin")
    };
    assert_eq!(plugin_id, "org.animathio.shapes");
    assert_eq!(params["shape"], "ellipse");
}

#[test]
fn rejects_absolute_image_paths() {
    let dir = tempfile::tempdir().unwrap();
    let paths = ["/etc/passwd", "/photo.png"];
    #[cfg(windows)]
    let paths =
        paths
            .into_iter()
            .chain([r"C:\photo.png", r"\photo.png", r"\\server\share\photo.png"]);
    for path in paths {
        let source = format!(
            r#"
class S(Scene):
    def construct(self):
        img = ImageMobject(r"{path}")
        self.add(img)
        self.wait(1)
"#
        );
        let (project, assets, report) = import_image_scene(&source, dir.path());
        assert!(assets.is_empty());
        let clips = tracks(&project);
        assert_eq!(clips.len(), 1);
        assert!(matches!(&clips[0].1.kind, ClipKind::Error(message) if message.contains(path)));
        assert!(
            report
                .warnings()
                .iter()
                .any(|w| w.message.contains("absolute path")),
            "expected an absolute-path warning for {path}: {:?}",
            report.warnings()
        );
        assert!(report.infos().is_empty());
    }
}

#[test]
fn requires_a_script_directory_for_images() {
    let source = r#"
class S(Scene):
    def construct(self):
        img = ImageMobject("photo.png")
        self.add(img)
        self.wait(1)
"#;
    let (project, assets, report) =
        import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(assets.is_empty());
    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    assert!(matches!(&clips[0].1.kind, ClipKind::Error(message) if message.contains("photo.png")));
    assert!(
        report
            .warnings()
            .iter()
            .any(|w| w.message.contains("no script directory")),
        "expected a no-script-directory warning: {:?}",
        report.warnings()
    );
}

#[test]
fn rejects_parent_directory_traversal() {
    let dir = tempfile::tempdir().unwrap();
    let source = r#"
class S(Scene):
    def construct(self):
        img = ImageMobject("../secret.png")
        self.add(img)
        self.wait(1)
"#;
    let (_, assets, report) = import_image_scene(source, dir.path());
    assert!(assets.is_empty());
    assert!(
        report.warnings().iter().any(|w| w.message.contains("`..`")),
        "expected a parent-directory warning: {:?}",
        report.warnings()
    );
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_escaping_the_script_directory() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret.png");
    fs::write(&secret, MINIMAL_PNG).unwrap();
    std::os::unix::fs::symlink(&secret, dir.path().join("escape.png")).unwrap();

    let source = r#"
class S(Scene):
    def construct(self):
        img = ImageMobject("escape.png")
        self.add(img)
        self.wait(1)
"#;
    let (_, assets, report) = import_image_scene(source, dir.path());
    assert!(assets.is_empty());
    assert!(
        report
            .warnings()
            .iter()
            .any(|w| w.message.contains("outside the script directory")),
        "expected an escaping-symlink warning: {:?}",
        report.warnings()
    );
}

#[test]
fn rejects_non_image_extensions() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("notes.txt"), b"not an image").unwrap();
    let source = r#"
class S(Scene):
    def construct(self):
        img = ImageMobject("notes.txt")
        self.add(img)
        self.wait(1)
"#;
    let (_, assets, report) = import_image_scene(source, dir.path());
    assert!(assets.is_empty());
    assert!(
        report
            .warnings()
            .iter()
            .any(|w| w.message.contains("unsupported extension")),
        "expected an unsupported-extension warning: {:?}",
        report.warnings()
    );
}

#[test]
fn rejects_files_whose_magic_bytes_do_not_match_the_extension() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("fake.png"), b"this is not a png").unwrap();
    let source = r#"
class S(Scene):
    def construct(self):
        img = ImageMobject("fake.png")
        self.add(img)
        self.wait(1)
"#;
    let (_, assets, report) = import_image_scene(source, dir.path());
    assert!(assets.is_empty());
    assert!(
        report
            .warnings()
            .iter()
            .any(|w| w.message.contains("does not match")),
        "expected a magic-byte warning: {:?}",
        report.warnings()
    );
}

#[test]
fn rejects_images_exceeding_the_size_limit() {
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big.png");
    fs::File::create(&big)
        .unwrap()
        .set_len(64 * 1024 * 1024 + 1)
        .unwrap();
    let source = r#"
class S(Scene):
    def construct(self):
        img = ImageMobject("big.png")
        self.add(img)
        self.wait(1)
"#;
    let (_, assets, report) = import_image_scene(source, dir.path());
    assert!(assets.is_empty());
    assert!(
        report
            .warnings()
            .iter()
            .any(|w| w.message.contains("size limit")),
        "expected a size-limit warning: {:?}",
        report.warnings()
    );
}

#[test]
fn imports_an_inline_add_expression() {
    let source = r"
class S(Scene):
    def construct(self):
        self.add(Circle(radius=1))
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());

    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    let name = project.tracks()[0].name();
    assert!(
        name.starts_with("_anon_"),
        "expected a synthetic id, got {name:?}"
    );
    assert_eq!(clips[0].1.range.start, Time(0));
    assert_eq!(clips[0].1.range.end, Time(ticks(1.0)));
    let ClipKind::Plugin { plugin_id, params } = &clips[0].1.kind else {
        panic!("shapes plugin")
    };
    assert_eq!(plugin_id, "org.animathio.shapes");
    assert_eq!(params["shape"], "ellipse");
}

#[test]
fn imports_an_inline_write_math_tex() {
    let source = r#"
class S(Scene):
    def construct(self):
        self.play(Write(MathTex("x^2")))
"#;
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());

    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    let name = project.tracks()[0].name();
    assert!(name.starts_with("_anon_"), "unexpected track name {name:?}");
    let ClipKind::Plugin { plugin_id, params } = &clips[0].1.kind else {
        panic!("expected a plugin clip");
    };
    assert_eq!(plugin_id, "org.animathio.latex");
    assert_eq!(params["source"], "x^2");
    assert_eq!(params["mode"], "mathtex");

    let reveal = animation(&project, name, &Target::Param("reveal".to_owned())).unwrap();
    let keys: Vec<_> = reveal.keys.keys().keys().collect();
    assert_eq!(keys, vec![&Time(0), &Time(ticks(1.0))]);
}

#[test]
fn imports_an_inline_chained_transform() {
    let source = r"
class S(Scene):
    def construct(self):
        self.add(Circle(radius=1).shift(RIGHT))
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());

    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    assert!(project.tracks()[0].name().starts_with("_anon_"));
    // Shift RIGHT moves the centre one scene unit to the right.
    assert_close(clips[0].1.transform.x, 0.5 + 1.0 / FRAME_WIDTH);
    assert_close(clips[0].1.transform.y, 0.5);
}

#[test]
fn imports_a_vgroup_with_arrange_and_group_fade_in() {
    let source = r"
class S(Scene):
    def construct(self):
        a = Circle(radius=1)
        b = Square(side_length=2)
        g = VGroup(a, b).arrange(DOWN)
        self.play(FadeIn(g))
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());

    // The group itself is not a track; its two members are.
    let clips = tracks(&project);
    assert_eq!(clips.len(), 2);
    assert_eq!(project.tracks()[0].name(), "a");
    assert_eq!(project.tracks()[1].name(), "b");

    // `arrange(DOWN)` lays `b` out one `b` height below `a` plus a buffer.
    assert_close(clips[0].1.transform.y, 0.5);
    let expected_b_y = 0.5 + (2.0 / 2.0 + 2.0 / 2.0 + 0.25) / FRAME_HEIGHT;
    assert_close(clips[1].1.transform.y, expected_b_y);

    // Animating the group fades both members in.
    for name in ["a", "b"] {
        let opacity = animation(
            &project,
            name,
            &Target::Transform(TransformProperty::Opacity),
        )
        .unwrap();
        let keys: Vec<_> = opacity.keys.keys().keys().collect();
        assert_eq!(
            keys,
            vec![&Time(0), &Time(ticks(1.0))],
            "opacity keys for {name}"
        );
    }
}

#[test]
fn warns_on_unsupported_inline_mobjects() {
    let source = r"
class S(Scene):
    def construct(self):
        self.add(CustomMobject())
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    project.validate().unwrap();
    assert!(
        report
            .warnings()
            .iter()
            .any(|w| w.message.contains("unsupported mobject expression")
                && w.message.contains("CustomMobject")),
        "expected an unsupported-inline-mobject warning: {:?}",
        report.warnings()
    );
    assert!(tracks(&project).is_empty());
}

// ---------- ThreeDScene: the `math-3d` mapping ----------

/// The sample `ThreeDScene` script behind the replay and golden tests.
const THREE_D_SCENE: &str = r"
from manim import *

class Orbit(ThreeDScene):
    def construct(self):
        self.set_camera_orientation(phi=75 * DEGREES, theta=-45 * DEGREES, zoom=1.5)
        axes = ThreeDAxes(x_range=[-3, 3, 1], y_range=[-3, 3, 1], z_range=[-2, 2, 1])
        ball = Sphere(radius=1.2).shift([0, 0, 1.5])
        box = Cube(side_length=1).move_to([2.5, 2.5, 0.5])
        ring = Torus(major_radius=2, minor_radius=0.4)
        wave = Surface(
            lambda u, v: (u, v, 0.5 * np.sin(u) * np.cos(v)),
            u_range=[-3, 3],
            v_range=[-3, 3],
        )
        self.add(axes)
        self.play(Create(ball))
        self.add(box)
        self.play(Create(ring), Create(wave))
        self.wait(1)
";

/// The sample scene with every `Create` under `rate_func=smooth`: an eased
/// fade cannot share a depth-buffer entry, so every mobject keeps its own
/// clip. The committed golden frame below was rendered from that per-clip
/// mapping and must stay byte-identical.
const THREE_D_SCENE_PER_CLIP: &str = r"
from manim import *

class Orbit(ThreeDScene):
    def construct(self):
        self.set_camera_orientation(phi=75 * DEGREES, theta=-45 * DEGREES, zoom=1.5)
        axes = ThreeDAxes(x_range=[-3, 3, 1], y_range=[-3, 3, 1], z_range=[-2, 2, 1])
        ball = Sphere(radius=1.2).shift([0, 0, 1.5])
        box = Cube(side_length=1).move_to([2.5, 2.5, 0.5])
        ring = Torus(major_radius=2, minor_radius=0.4)
        wave = Surface(
            lambda u, v: (u, v, 0.5 * np.sin(u) * np.cos(v)),
            u_range=[-3, 3],
            v_range=[-3, 3],
        )
        self.play(Create(axes), Create(ball), rate_func=smooth)
        self.play(Create(box), Create(ring), Create(wave), rate_func=smooth)
        self.wait(1)
";

/// The plugin json of the single clip on the track named `name`.
fn plugin_params(project: &Project, name: &str) -> (String, serde_json::Value) {
    for track in project.tracks() {
        if track.name() != name {
            continue;
        }
        let clip = track.clips().values().next().expect("one clip");
        let ClipKind::Plugin { plugin_id, params } = &clip.kind else {
            panic!("track {name}: expected a plugin clip, got {:?}", clip.kind);
        };
        return (plugin_id.clone(), params.clone());
    }
    panic!("no track named {name}");
}

/// The parsed `objects` list of a shared-depth math-3d clip's plugin json.
fn group_objects(params: &serde_json::Value) -> Vec<serde_json::Value> {
    serde_json::from_str(params["objects"].as_str().expect("an objects list"))
        .expect("valid objects JSON")
}

/// One `ThreeDScene` mobject per clip, shown one after another.
fn one_at_a_time(declarations: &[(&str, &str)]) -> String {
    let mut body = String::new();
    for (name, constructor) in declarations {
        let _ = write!(
            body,
            "        {name} = {constructor}\n        self.add({name})\n        self.wait(1)\n        self.remove({name})\n"
        );
    }
    format!("\nclass S(ThreeDScene):\n    def construct(self):\n{body}")
}

#[test]
fn three_d_shapes_import_with_the_fill_manim_draws() {
    let source = one_at_a_time(&[
        ("ball", "Sphere()"),
        ("box", "Cube()"),
        ("tip", "Cone()"),
        ("dot", "Dot3D()"),
    ]);
    let (project, _, report) =
        import_manim_with_options(&source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();

    // Manim's Surface checkerboard is math-3d's own default, so nothing is set.
    let (_, ball) = plugin_params(&project, "ball");
    for key in ["color", "color2", "checkerboard", "resolution"] {
        assert!(ball.get(key).is_none(), "{key}: {ball}");
    }
    // A Cube is solid BLUE at 0.75, a Cone solid BLUE_D, a Dot3D white.
    for (name, color) in [
        ("box", [88, 196, 221, 191]),
        ("tip", [41, 171, 202, 255]),
        ("dot", [255, 255, 255, 255]),
    ] {
        let (_, params) = plugin_params(&project, name);
        assert_eq!(params["color"], serde_json::json!(color), "{name}");
        assert_eq!(params["checkerboard"], false, "{name}");
    }
}

#[test]
fn three_d_colour_opacity_and_resolution_kwargs_are_applied() {
    let source = one_at_a_time(&[
        (
            "ball",
            "Sphere(checkerboard_colors=[RED_D, RED_E], fill_opacity=0.5, resolution=(40, 12))",
        ),
        ("ring", "Torus(checkerboard_colors=False, fill_color=GREEN)"),
        ("box", "Cube(fill_color=\"#ff0000\", fill_opacity=1)"),
        ("beam", "Line3D(color=YELLOW)"),
        (
            "sheet",
            "Surface(lambda u, v: (u, v, 0), resolution=16, checkerboard_colors=[TEAL_A, TEAL_E, BLUE])",
        ),
    ]);
    let (project, _, report) =
        import_manim_with_options(&source, &ManimOptions::default()).unwrap();
    project.validate().unwrap();

    let (_, ball) = plugin_params(&project, "ball");
    assert_eq!(ball["color"], serde_json::json!([230, 90, 76, 128]));
    assert_eq!(ball["color2"], serde_json::json!([207, 80, 68, 128]));
    assert_eq!(ball["resolution"], 20.0);
    let (_, ring) = plugin_params(&project, "ring");
    assert_eq!(ring["color"], serde_json::json!([131, 193, 103, 255]));
    assert_eq!(ring["checkerboard"], false);
    let (_, cube) = plugin_params(&project, "box");
    assert_eq!(cube["color"], serde_json::json!([255, 0, 0, 255]));
    let (_, beam) = plugin_params(&project, "beam");
    assert_eq!(beam["color"], serde_json::json!([255, 255, 0, 255]));
    assert_eq!(beam["checkerboard"], false);
    let (_, sheet) = plugin_params(&project, "sheet");
    assert_eq!(sheet["color"], serde_json::json!([172, 234, 215, 255]));
    assert_eq!(sheet["color2"], serde_json::json!([73, 168, 143, 255]));
    assert_eq!(sheet["resolution"], 16.0);

    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].message.contains("first two"),
        "{}",
        warnings[0].message
    );
}

#[test]
fn three_d_fill_arguments_manim_would_not_show_are_reported() {
    let source = one_at_a_time(&[
        ("ball", "Sphere(color=RED)"),
        ("ring", "Torus(fill_color=RED)"),
    ]);
    let (project, _, report) =
        import_manim_with_options(&source, &ManimOptions::default()).unwrap();
    for name in ["ball", "ring"] {
        let (_, params) = plugin_params(&project, name);
        assert!(params.get("color").is_none(), "{name}: {params}");
    }
    let messages: Vec<_> = report
        .warnings()
        .iter()
        .map(|w| w.message.as_str())
        .collect();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages[0].contains("use `fill_color`"), "{messages:?}");
    assert!(
        messages[1].contains("checkerboard_colors=False"),
        "{messages:?}"
    );
}

#[test]
fn shared_depth_entries_keep_fill_opacity_beside_the_fade() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        ball = Sphere(fill_opacity=0.5)
        box = Cube()
        self.add(ball)
        self.play(FadeIn(box), rate_func=linear)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    let (_, params) = plugin_params(&project, "ball + box");
    let objects = group_objects(&params);
    assert_eq!(objects[0]["color"], serde_json::json!([41, 171, 202, 128]));
    assert_eq!(objects[0]["color2"], serde_json::json!([35, 107, 142, 128]));
    assert!(objects[0].get("opacity").is_none());
    assert_eq!(objects[1]["color"], serde_json::json!([88, 196, 221, 191]));
    assert_eq!(objects[1]["opacity"], "(t - 0) / 1");
}

/// Evaluate an entry `opacity` expression the importer emits, at clip-local
/// `t`, the way `plugins/math-3d` would: its expression grammar for the
/// subset the importer emits (numbers, `t`, `+ - * /`, parentheses, unary
/// minus, `abs(...)`), then the plugin's per-object clamp of the finished
/// value to the schema range 0..1. The plugin crate is its own workspace, so
/// tests cannot call its evaluator directly.
#[allow(clippy::too_many_lines)] // A grammar in one place beats its parts scattered.
fn eval_entry_opacity(expression: &str, t: f64) -> f64 {
    struct Eval<'a> {
        chars: &'a [char],
        pos: usize,
        t: f64,
        text: &'a str,
    }
    impl Eval<'_> {
        fn skip_spaces(&mut self) {
            let chars = self.chars;
            while matches!(chars.get(self.pos), Some(' ')) {
                self.pos += 1;
            }
        }
        /// Addition and subtraction, lowest precedence.
        fn sum(&mut self) -> f64 {
            let mut value = self.product();
            loop {
                self.skip_spaces();
                let chars = self.chars;
                match chars.get(self.pos) {
                    Some('+') => {
                        self.pos += 1;
                        value += self.product();
                    }
                    Some('-') => {
                        self.pos += 1;
                        value -= self.product();
                    }
                    _ => return value,
                }
            }
        }
        /// Multiplication and division.
        fn product(&mut self) -> f64 {
            let mut value = self.unary();
            loop {
                self.skip_spaces();
                let chars = self.chars;
                match chars.get(self.pos) {
                    Some('*') => {
                        self.pos += 1;
                        value *= self.unary();
                    }
                    Some('/') => {
                        self.pos += 1;
                        value /= self.unary();
                    }
                    _ => return value,
                }
            }
        }
        fn unary(&mut self) -> f64 {
            self.skip_spaces();
            let chars = self.chars;
            if chars.get(self.pos) == Some(&'-') {
                self.pos += 1;
                return -self.unary();
            }
            self.atom()
        }
        fn atom(&mut self) -> f64 {
            self.skip_spaces();
            let chars = self.chars;
            match chars.get(self.pos) {
                Some('(') => {
                    self.pos += 1;
                    let inner = self.sum();
                    self.skip_spaces();
                    assert_eq!(
                        self.chars.get(self.pos),
                        Some(&')'),
                        "missing `)` in `{}`",
                        self.text
                    );
                    self.pos += 1;
                    inner
                }
                Some('a') => {
                    assert!(
                        chars[self.pos..].starts_with(&['a', 'b', 's']),
                        "unknown name in `{}`",
                        self.text
                    );
                    self.pos += 3;
                    self.skip_spaces();
                    assert_eq!(
                        self.chars.get(self.pos),
                        Some(&'('),
                        "`abs` needs `(` in `{}`",
                        self.text
                    );
                    self.pos += 1;
                    let inner = self.sum();
                    self.skip_spaces();
                    assert_eq!(
                        self.chars.get(self.pos),
                        Some(&')'),
                        "missing `)` after `abs` in `{}`",
                        self.text
                    );
                    self.pos += 1;
                    inner.abs()
                }
                Some('t') => {
                    self.pos += 1;
                    self.t
                }
                Some(c) if c.is_ascii_digit() || *c == '.' => {
                    let start = self.pos;
                    while let Some(&c) = chars.get(self.pos) {
                        if c.is_ascii_digit() || c == '.' {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    chars[start..self.pos]
                        .iter()
                        .collect::<String>()
                        .parse()
                        .expect("a valid number in the opacity expression")
                }
                other => panic!("unexpected {other:?} in `{}`", self.text),
            }
        }
    }
    let chars: Vec<char> = expression.chars().collect();
    let mut parser = Eval {
        chars: &chars,
        pos: 0,
        t,
        text: expression,
    };
    let value = parser.sum();
    parser.skip_spaces();
    assert!(
        parser.chars.get(parser.pos).is_none(),
        "trailing input in `{expression}`"
    );
    value.clamp(0.0, 1.0)
}

/// Assert an entry `opacity` expression evaluates to `expected` at `t`, after
/// the plugin's per-object clamp.
fn assert_entry_opacity(expression: &str, t: f64, expected: f64) {
    let actual = eval_entry_opacity(expression, t);
    assert!(
        (actual - expected).abs() < 1e-9,
        "`{expression}` at t = {t}: expected {expected}, got {actual}"
    );
}

fn assert_json_close(params: &serde_json::Value, pointer: &str, expected: f64) {
    let actual = params
        .pointer(pointer)
        .and_then(serde_json::Value::as_f64)
        .unwrap_or_else(|| panic!("{pointer}: missing or not a number: {params}"));
    assert!(
        (actual - expected).abs() < 1e-9,
        "{pointer}: expected {expected}, got {actual}"
    );
}

#[test]
fn imports_three_d_axes_onto_a_math_3d_clip() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        axes = ThreeDAxes(x_range=[-3, 3, 1], y_range=[-3, 3.5], z_range=[-2, 2])
        self.add(axes)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    let (plugin_id, params) = plugin_params(&project, "axes");
    assert_eq!(plugin_id, "org.animathio.math-3d");
    assert_eq!(params["object"], "none");
    assert_eq!(params["axes"], true);
    assert_eq!(params["x_range"], "-3, 3, 1");
    assert_eq!(params["y_range"], "-3, 3.5");
    assert_eq!(params["z_range"], "-2, 2");
    // Manim's ThreeDCamera starts looking straight down.
    assert_json_close(&params, "/phi", 0.0);
    assert_json_close(&params, "/theta", -90.0);
    assert_json_close(&params, "/zoom", 1.0);
    assert_json_close(&params, "/spin", 0.0);
    // Raster clips keep a neutral transform; the timeline still matches `self.wait`.
    assert_eq!(
        clips[0].1.range,
        animathio_core::TimeRange::new(Time(0), Time(ticks(1.0))).unwrap()
    );
    assert_close(clips[0].1.transform.x, 0.5);
    assert_close(clips[0].1.transform.scale_x, 1.0);
}

#[test]
fn maps_sphere_cube_and_torus_sizes_and_positions() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        ball = Sphere(radius=1.2).shift([0, 0, 1.5])
        box = Cube(side_length=1).move_to([2.5, -2.5, 0.5])
        ring = Torus(major_radius=2, minor_radius=0.4).shift(OUT)
        grown = Sphere(radius=1).scale(2)
        self.add(ball, box, ring, grown)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    // All four are on screen together, so they share one depth-buffer clip.
    assert_eq!(tracks(&project).len(), 1);

    let (plugin_id, params) = plugin_params(&project, "ball + box + ring + grown");
    assert_eq!(plugin_id, "org.animathio.math-3d");
    let objects = group_objects(&params);
    assert_eq!(objects.len(), 4);
    // The list replaces the flat single-object parameters.
    assert!(params.get("object").is_none());
    assert_eq!(objects[0]["object"], "sphere");
    assert_json_close(&objects[0], "/size", 1.2);
    assert_json_close(&objects[0], "/center_x", 0.0);
    assert_json_close(&objects[0], "/center_y", 0.0);
    assert_json_close(&objects[0], "/center_z", 1.5);

    assert_eq!(objects[1]["object"], "cube");
    assert_json_close(&objects[1], "/size", 1.0);
    assert_json_close(&objects[1], "/center_x", 2.5);
    assert_json_close(&objects[1], "/center_y", -2.5);
    assert_json_close(&objects[1], "/center_z", 0.5);

    assert_eq!(objects[2]["object"], "torus");
    assert_json_close(&objects[2], "/size", 2.0);
    assert_json_close(&objects[2], "/tube_radius", 0.4);
    assert_json_close(&objects[2], "/center_z", 1.0);

    // A static `scale` multiplies the mapped size.
    assert_eq!(objects[3]["object"], "sphere");
    assert_json_close(&objects[3], "/size", 2.0);
    // Nothing animates, so no entry carries an opacity expression.
    for object in &objects {
        assert!(object.get("opacity").is_none());
    }
}

#[test]
fn maps_a_surface_lambda_onto_parametric_expressions() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        wave = Surface(
            lambda u, v: (u, v, 0.5 * np.sin(u) * np.cos(v)),
            u_range=[-3, 3],
            v_range=[-3, 3],
        )
        self.add(wave)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    let (plugin_id, params) = plugin_params(&project, "wave");
    assert_eq!(plugin_id, "org.animathio.math-3d");
    assert_eq!(params["object"], "parametric");
    assert_eq!(params["x_expr"], "u");
    assert_eq!(params["y_expr"], "v");
    assert_eq!(params["z_expr"], "0.5 * sin(u) * cos(v)");
    assert_eq!(params["u_range"], "-3, 3");
    assert_eq!(params["v_range"], "-3, 3");
    assert_eq!(params["axes"], false);
}

#[test]
fn warns_when_a_surface_lambda_cannot_be_translated() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        bad = Surface(lambda u, v: (u, v, np.maximum(u, v)))
        self.add(bad)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].message.contains("Surface") && warnings[0].message.contains("maximum"),
        "expected a clear lambda warning: {:?}",
        warnings[0].message
    );
    assert!(tracks(&project).is_empty());
}

#[test]
fn keeps_one_clean_warning_for_unmapped_3d_mobjects() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        curve = ParametricFunction(lambda t: (t, t, t))
        self.add(curve)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .message
            .contains("3D mobject `ParametricFunction` is not supported by the math-3d mapping"),
        "got {:?}",
        warnings[0].message
    );
    assert!(tracks(&project).is_empty());
}

#[test]
fn maps_camera_orientation_and_ambient_rotation_onto_the_3d_clips() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        self.set_camera_orientation(phi=75 * DEGREES, theta=-45 * DEGREES, zoom=1.5, gamma=0)
        self.begin_ambient_camera_rotation(rate=0.05)
        a = Sphere(radius=1)
        b = Cube(side_length=1)
        self.add(a, b)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    // `gamma` (camera roll) is named explicitly in the warning.
    assert_eq!(report.warnings().len(), 1, "{:?}", report.warnings());
    assert!(
        report.warnings()[0].message.contains("gamma"),
        "got {:?}",
        report.warnings()[0].message
    );
    // Both mobjects are on screen together, so one shared-depth clip carries
    // the scene camera and its ambient rotation.
    assert_eq!(tracks(&project).len(), 1);
    let expected_rate = 0.05 * 180.0 / std::f64::consts::PI;
    let (_, params) = plugin_params(&project, "a + b");
    assert_json_close(&params, "/phi", 75.0);
    assert_json_close(&params, "/theta", -45.0);
    assert_json_close(&params, "/zoom", 1.5);
    assert_json_close(&params, "/spin", 0.0);
    let theta = animation(&project, "a + b", &Target::Param("theta".to_owned()))
        .expect("ambient rotation produces theta keyframes");
    assert_close(
        theta
            .keys
            .sample(Time(0))
            .and_then(|v| v.as_number())
            .unwrap(),
        -45.0,
    );
    assert_close(
        theta
            .keys
            .sample(Time(ticks(1.0)))
            .and_then(|v| v.as_number())
            .unwrap(),
        -45.0 + expected_rate,
    );
}

#[test]
fn replays_a_three_d_scene_into_deterministic_math_3d_clips() {
    let import = || import_manim_with_options(THREE_D_SCENE, &ManimOptions::default()).unwrap();
    let (project, assets, report) = import();
    assert!(assets.is_empty());
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();

    // All five mobjects are on screen together from t = 1 s, so they share one
    // depth-buffer clip spanning the whole scene, in declaration order.
    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    assert_eq!(
        project.tracks()[0].name(),
        "axes + ball + box + ring + wave"
    );
    let clip = &clips[0].1;
    assert_eq!(
        clip.range,
        animathio_core::TimeRange::new(Time(0), Time(ticks(3.0))).unwrap()
    );
    let ClipKind::Plugin { plugin_id, params } = &clip.kind else {
        panic!("expected a plugin clip, got {:?}", clip.kind);
    };
    assert_eq!(plugin_id, "org.animathio.math-3d");

    // The documented manim mapping, verbatim in the `objects` list.
    let objects = group_objects(params);
    assert_eq!(objects.len(), 5);
    // The axes mobject configures the clip-level axes instead of an object.
    assert_eq!(params["axes"], true);
    assert_eq!(params["x_range"], "-3, 3, 1");
    assert_eq!(params["z_range"], "-2, 2, 1");
    assert_eq!(objects[0]["object"], "none");
    assert_eq!(objects[1]["object"], "sphere");
    assert_json_close(&objects[1], "/size", 1.2);
    assert_json_close(&objects[1], "/center_z", 1.5);
    // `ball` fades in linearly over the first second: an exact entry ramp.
    assert_eq!(objects[1]["opacity"], "(t - 0) / 1");
    assert_eq!(objects[2]["object"], "cube");
    // `box` joins one second in: a steep window hides it before that.
    assert_eq!(objects[2]["opacity"], "(t - 1) * 1000000 + 1");
    assert_eq!(objects[3]["object"], "torus");
    assert_json_close(&objects[3], "/tube_radius", 0.4);
    assert_eq!(objects[3]["opacity"], "(t - 1) / 1");
    assert_eq!(objects[4]["object"], "parametric");
    assert_eq!(objects[4]["z_expr"], "0.5 * sin(u) * cos(v)");
    assert_eq!(objects[4]["opacity"], "(t - 1) / 1");
    // The scene camera rides on the shared clip.
    assert_json_close(params, "/phi", 75.0);
    assert_json_close(params, "/theta", -45.0);
    assert_json_close(params, "/zoom", 1.5);

    // Re-importing the same script produces byte-identical commands.
    let (again, _, _) = import();
    let json = serde_json::to_string(&project.rebuild_commands()).unwrap();
    let json_again = serde_json::to_string(&again.rebuild_commands()).unwrap();
    assert_eq!(json, json_again);
}

/// Render the resolved frame of the imported sample scene and compare it to a
/// committed golden, like the `math-3d` plugin goldens do. The scene keeps
/// every mobject on its own clip (eased fades cannot share an entry), because
/// the committed frame is the per-clip composite from before shared-depth
/// grouping; regenerating it needs a render run. No mobject here can share
/// with anybody, so the per-clip fallback stays silent: those clips are
/// exactly the pre-grouping output, with nothing given up.
#[test]
fn renders_the_imported_three_d_scene_to_the_golden_frame() {
    let (project, _, report) =
        import_manim_with_options(THREE_D_SCENE_PER_CLIP, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    let size = (320, 180);
    let time = Time(ticks(2.0));
    let scene = animathio_core::evaluate(&project, time);
    let resolved = animathio_plugin_host::test_support::resolve(&scene, size);
    assert_eq!(resolved.clips.len(), 5);
    for clip in &resolved.clips {
        assert!(
            matches!(&clip.kind, ClipKind::Raster(_)),
            "expected every 3D clip to resolve to a raster frame, got {:?}",
            clip.kind
        );
    }
    // Render the resolved scene through the CPU renderer, as preview does.
    let mut ctx = animathio_render::RenderCtx::new(
        animathio_render::CpuBackend::default(),
        animathio_render::PlaceholderFrameSource::default(),
    );
    let frame = animathio_render::render(&resolved, &mut ctx, size)
        .unwrap()
        .pixels;

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join("math-3d-import-three-d-scene.png");
    if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        image::RgbaImage::from_raw(size.0, size.1, frame.clone())
            .unwrap()
            .save(&path)
            .unwrap();
    }
    let expected = image::open(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; regenerate with UPDATE_GOLDEN=1", path.display()))
        .to_rgba8();
    assert_eq!(expected.dimensions(), size);
    let differences = expected
        .as_raw()
        .iter()
        .zip(&frame)
        .filter(|(a, b)| a.abs_diff(**b) > 2)
        .count();
    assert_eq!(
        differences, 0,
        "golden mismatch; regenerate with UPDATE_GOLDEN=1"
    );
}

#[test]
fn maps_height_fields_stops_and_empty_camera_calls() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        self.set_camera_orientation()
        self.begin_ambient_camera_rotation(rate=0.1)
        self.stop_ambient_camera_rotation()
        hill = Surface(lambda u, v: np.sin(u) * v, u_range=[0, TAU], v_range=[0, 2])
        self.add(hill)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    let (_, params) = plugin_params(&project, "hill");
    // A single-expression lambda is a height field z(u, v) over the square.
    assert_eq!(params["object"], "parametric");
    assert_eq!(params["x_expr"], "u");
    assert_eq!(params["y_expr"], "v");
    assert_eq!(params["z_expr"], "sin(u) * v");
    assert_eq!(params["u_range"], "0, 6.283185307179586");
    assert_eq!(params["v_range"], "0, 2");
    // Stopping the ambient rotation returns the spin to zero.
    assert_json_close(&params, "/spin", 0.0);
}

#[test]
fn move_camera_keeps_a_clean_warning() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        ball = Sphere(radius=1)
        self.add(ball)
        self.move_camera(phi=60 * DEGREES, run_time=1)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .message
            .contains("unsupported self method: self.move_camera"),
        "got {:?}",
        warnings[0].message
    );
    // The sphere itself still imports.
    let (_, params) = plugin_params(&project, "ball");
    assert_eq!(params["object"], "sphere");
}

#[test]
fn timed_camera_rotation_stop_step_and_phase_sync() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        self.set_camera_orientation(phi=75 * DEGREES, theta=-90 * DEGREES, zoom=1.0)
        self.begin_ambient_camera_rotation(rate=PI / 6)
        early = Sphere(radius=1)
        late = Cube(side_length=1)
        self.add(early)
        self.wait(1)
        # An eased fade cannot share a depth-buffer entry, so `late` keeps its
        # own clip and its own clip-local clock; the play takes one second, so
        # the following wait shortens to keep the scene schedule unchanged.
        self.play(Create(late), rate_func=smooth)
        self.wait(1)
        self.stop_ambient_camera_rotation()
        self.wait(1)
        self.set_camera_orientation(phi=30 * DEGREES, theta=10 * DEGREES, zoom=2.0)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert_eq!(report.warnings().len(), 1, "{:?}", report.warnings());
    assert!(
        report.warnings()[0]
            .message
            .contains("keeps its own math-3d clip"),
        "{:?}",
        report.warnings()[0].message
    );
    project.validate().unwrap();

    let sample = |clip: &str, param: &str, local_sec: f64| -> f64 {
        animation(&project, clip, &Target::Param(param.to_owned()))
            .unwrap_or_else(|| panic!("{clip}: missing {param} keyframes"))
            .keys
            .sample(Time(ticks(local_sec)))
            .and_then(|v| v.as_number())
            .unwrap()
    };

    for name in ["early", "late"] {
        let (_, params) = plugin_params(&project, name);
        assert_json_close(&params, "/spin", 0.0);
    }
    // `late` enters at t = 1s after 30 degrees of rotation, so its base theta is -60.
    let (_, late_params) = plugin_params(&project, "late");
    assert_json_close(&late_params, "/theta", -60.0);

    // At scene t = 2s (`early` local 2s, `late` local 1s), both clips orbit in phase at -30 deg.
    assert_close(sample("early", "theta", 2.0), -30.0);
    assert_close(sample("late", "theta", 1.0), -30.0);
    // Rotation stops at scene t = 3s at 0 deg and holds through t = 3.5s.
    assert_close(sample("early", "theta", 3.5), 0.0);
    assert_close(sample("late", "theta", 2.5), 0.0);
    // Late `set_camera_orientation` at scene t = 4s is an instant step, not an overwrite from t = 0.
    assert_close(sample("early", "phi", 3.99), 75.0);
    assert_close(sample("early", "phi", 4.0), 30.0);
    assert_close(sample("late", "phi", 2.99), 75.0);
    assert_close(sample("late", "phi", 3.0), 30.0);
    assert_close(sample("early", "zoom", 3.99), 1.0);
    assert_close(sample("early", "zoom", 4.0), 2.0);
    assert_close(sample("early", "theta", 3.99), 0.0);
    assert_close(sample("early", "theta", 4.0), 10.0);
    assert_close(sample("late", "theta", 3.0), 10.0);
}

#[test]
fn timed_camera_orientation_jump_during_ambient_rotation() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        self.set_camera_orientation(theta=0)
        self.begin_ambient_camera_rotation(rate=PI / 2)
        ball = Sphere(radius=1)
        self.add(ball)
        self.wait(2)
        self.set_camera_orientation(theta=-45 * DEGREES)
        self.wait(2)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();

    let theta =
        animation(&project, "ball", &Target::Param("theta".to_owned())).expect("theta keyframes");
    let at = |t: Time| theta.keys.sample(t).and_then(|v| v.as_number()).unwrap();
    assert_close(at(Time(0)), 0.0);
    assert_close(at(Time(ticks(1.0))), 90.0);
    // 1 tick before the jump at t = 2s, theta is still at the end of the ramp (~180 deg).
    assert!((at(Time(ticks(2.0) - 1)) - 180.0).abs() < 1e-5);
    assert_close(at(Time(ticks(2.0))), -45.0);
    assert_close(at(Time(ticks(3.0))), 45.0);
    assert_close(at(Time(ticks(4.0))), 135.0);
}

/// A single 3D mobject cannot share a depth buffer with anything, so its clip
/// must stay exactly the flat one-object clip from before the grouping.
#[test]
fn single_3d_mobject_imports_exactly_as_before_shared_depth() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        ball = Sphere(radius=1)
        self.add(ball)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    assert_eq!(project.tracks()[0].name(), "ball");
    let (plugin_id, params) = plugin_params(&project, "ball");
    assert_eq!(plugin_id, "org.animathio.math-3d");
    assert_eq!(params["object"], "sphere");
    assert!(params.get("objects").is_none());
}

/// Touching ranges share no frame (`self.remove` at t = 1, then a new mobject
/// at t = 1), so no depth-buffer group forms and both clips stay flat.
#[test]
fn disjoint_3d_mobjects_stay_on_separate_flat_clips() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        first = Sphere(radius=1)
        second = Cube(side_length=1)
        self.add(first)
        self.wait(1)
        self.remove(first)
        self.add(second)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    assert_eq!(tracks(&project).len(), 2);
    for name in ["first", "second"] {
        let (plugin_id, params) = plugin_params(&project, name);
        assert_eq!(plugin_id, "org.animathio.math-3d");
        assert!(params.get("objects").is_none());
    }
}

/// A member that joins the group one second in is hidden before that by a
/// steep window expression; the group spans the union of the member ranges.
#[test]
fn groups_a_late_static_member_through_an_appear_window() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        a = Sphere(radius=1)
        b = Cube(side_length=1)
        self.add(a)
        self.wait(1)
        self.add(b)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();
    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    assert_eq!(
        clips[0].1.range,
        animathio_core::TimeRange::new(Time(0), Time(ticks(2.0))).unwrap()
    );
    let (_, params) = plugin_params(&project, "a + b");
    let objects = group_objects(&params);
    assert_eq!(objects.len(), 2);
    assert!(objects[0].get("opacity").is_none());
    assert_eq!(objects[1]["opacity"], "(t - 1) * 1000000 + 1");
}

/// A member removed while the group continues is hidden from its removal
/// frame on by a steep window expression.
#[test]
fn cuts_a_member_that_leaves_before_the_group() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        a = Sphere(radius=1)
        b = Cube(side_length=1)
        self.add(a, b)
        self.wait(1)
        self.remove(a)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();
    let (_, params) = plugin_params(&project, "a + b");
    let objects = group_objects(&params);
    assert_eq!(objects[0]["opacity"], "(1 - t) * 1000000");
    assert!(objects[1].get("opacity").is_none());
}

/// A linear fade-in is an exact entry ramp: the plugin clamps per-object
/// `opacity` to its 0..1 range every frame, so the entry hides itself before
/// the ramp and holds 1 after it.
#[test]
fn groups_a_linear_fade_as_an_exact_entry_ramp() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        a = Sphere(radius=1)
        b = Cube(side_length=1)
        self.add(a)
        self.play(Create(b))
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();
    let (_, params) = plugin_params(&project, "a + b");
    let objects = group_objects(&params);
    assert!(objects[0].get("opacity").is_none());
    assert_eq!(objects[1]["opacity"], "(t - 0) / 1");
}

/// A fade-out on a member that joined later composes its appear window with
/// the ramp. The window is clamped to 1 (`min` via `abs`), because the plugin
/// clamps the finished expression's value per frame, not its factors: an
/// unclamped window would swamp the ramp and hard-cut at the fade's end.
#[test]
fn composes_an_appear_window_with_a_fade_out() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        a = Sphere(radius=1)
        b = Sphere(radius=0.5)
        self.add(a)
        self.wait(1)
        self.add(b)
        self.play(FadeOut(b))
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();
    let (_, params) = plugin_params(&project, "a + b");
    let objects = group_objects(&params);
    assert!(objects[0].get("opacity").is_none());
    let expression = objects[1]["opacity"].as_str().unwrap();
    assert_eq!(
        expression,
        "((t - 1) * 1000000 + 1 + 1 - abs((t - 1) * 1000000 + 1 - 1)) / 2 * (1 - (t - 1) / 1)"
    );
    // The expression must fade, not just stay sign-correct: hidden before
    // the appear tick, 1 at the fade's start, half-way through the fade,
    // gone after it.
    assert_entry_opacity(expression, 0.5, 0.0);
    assert_entry_opacity(expression, 1.0, 1.0);
    assert_entry_opacity(expression, 1.5, 0.5);
    assert_entry_opacity(expression, 2.0, 0.0);
    assert_entry_opacity(expression, 2.5, 0.0);
}

/// A member whose fade-in ends before the clip does is hidden again from its
/// removal frame on by a clamped end window: without it, the ramp clamps to
/// 1 and the removed mobject would stay on screen for the whole group.
#[test]
fn cuts_a_fade_in_that_leaves_before_the_group() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        a = Sphere(radius=1)
        b = Cube(side_length=1)
        self.add(a)
        self.play(Create(b))
        self.remove(b)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();
    let (_, params) = plugin_params(&project, "a + b");
    let objects = group_objects(&params);
    assert!(objects[0].get("opacity").is_none());
    let expression = objects[1]["opacity"].as_str().unwrap();
    assert_eq!(
        expression,
        "(t - 0) / 1 * ((1 - t) * 1000000 + 1 - abs((1 - t) * 1000000 - 1)) / 2"
    );
    // Fading in, half-way, gone from the removal tick on.
    assert_entry_opacity(expression, 0.25, 0.25);
    assert_entry_opacity(expression, 0.5, 0.5);
    assert_entry_opacity(expression, 1.0, 0.0);
    assert_entry_opacity(expression, 1.5, 0.0);
}

/// An eased fade cannot be one entry (the schema holds linear numbers only),
/// so that mobject keeps the old per-clip output, with a warning saying why.
#[test]
fn eased_fades_keep_their_own_clips_with_a_warning() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        a = Sphere(radius=1)
        b = Cube(side_length=1)
        self.add(a)
        self.play(Create(b), rate_func=smooth)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].message.contains("keeps its own math-3d clip")
            && warnings[0].message.contains("eased"),
        "got {:?}",
        warnings[0].message
    );
    // `a` is alone, so it stays a flat clip too; `b` keeps its fade keyframes.
    assert_eq!(tracks(&project).len(), 2);
    let (_, params) = plugin_params(&project, "a");
    assert_eq!(params["object"], "sphere");
    let (_, params) = plugin_params(&project, "b");
    assert_eq!(params["object"], "cube");
    let fade = animation(
        &project,
        "b",
        &Target::Transform(TransformProperty::Opacity),
    )
    .expect("the eased fade stays a keyframe track");
    assert_eq!(fade.keys.keys().len(), 2);
}

/// Stacked fades and animated centres cannot be one entry either; the mobject
/// keeps its own clip and keyframes, and the rest still groups.
#[test]
fn stacked_fades_and_animated_centers_keep_their_own_clips() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        a = Sphere(radius=1)
        b = Cube(side_length=1)
        c = Torus(major_radius=1, minor_radius=0.2)
        self.add(c)
        self.play(FadeIn(a))
        self.play(FadeOut(a))
        self.play(b.animate.shift(RIGHT))
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[0].message.contains("`a`") && warnings[0].message.contains("opacity fades"),
        "got {:?}",
        warnings[0].message
    );
    assert!(
        warnings[1].message.contains("`b`") && warnings[1].message.contains("center"),
        "got {:?}",
        warnings[1].message
    );
    // `c` is alone: a flat clip, no warning.
    assert_eq!(tracks(&project).len(), 3);
    for name in ["a", "b", "c"] {
        let (_, params) = plugin_params(&project, name);
        assert!(params.get("objects").is_none());
    }
    let fade = animation(
        &project,
        "a",
        &Target::Transform(TransformProperty::Opacity),
    )
    .expect("stacked fades stay keyframes");
    // Four fade events, but the FadeIn end and the FadeOut start share one
    // boundary tick, so the second insert overwrites the first (same value 1)
    // and three keys hold the whole 0 -> 1 -> 0 cycle.
    let values: Vec<_> = fade
        .keys
        .keys()
        .values()
        .map(|key| key.value.as_number().unwrap())
        .collect();
    assert_eq!(values.len(), 3);
    assert_close(values[0], 0.0);
    assert_close(values[1], 1.0);
    assert_close(values[2], 0.0);
    animation(&project, "b", &Target::Param("center_x".to_owned()))
        .expect("the animated centre stays keyframes");
}

/// Seventeen on-screen mobjects exceed the 16-object `objects` list the
/// plugin accepts, so the group splits into two same-camera clips, with one
/// warning noting that occlusion is then only correct within each clip.
#[test]
fn splits_a_group_past_the_objects_limit_and_warns() {
    let names: Vec<String> = (0..17).map(|i| format!("ball{i}")).collect();
    let mut script = String::from("class S(ThreeDScene):\n    def construct(self):\n");
    for name in &names {
        let _ = writeln!(script, "        {name} = Sphere(radius=0.2)");
    }
    let _ = writeln!(script, "        self.add({})", names.join(", "));
    let _ = writeln!(script, "        self.wait(1)");
    let (project, _, report) =
        import_manim_with_options(&script, &ManimOptions::default()).unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].message.contains("at most 16 objects")
            && warnings[0].message.contains("split into 2 clips"),
        "got {:?}",
        warnings[0].message
    );
    project.validate().unwrap();
    let clips = tracks(&project);
    assert_eq!(clips.len(), 2);
    let (first, second) = (
        plugin_params(
            &project,
            "ball0 + ball1 + ball2 + ball3 + ball4 + ball5 + ball6 + ball7 + ball8 + ball9 + ball10 + ball11 + ball12 + ball13 + ball14 + ball15",
        ),
        plugin_params(&project, "ball16"),
    );
    assert_eq!(group_objects(&first.1).len(), 16);
    assert_eq!(group_objects(&second.1).len(), 1);
    // Both chunks carry the same scene camera.
    assert_json_close(&first.1, "/phi", 0.0);
    assert_json_close(&second.1, "/phi", 0.0);
}

/// A group draws one axes set: the first axes mobject configures the clip's
/// axes, a second one keeps its own flat clip with its own ranges.
#[test]
fn only_the_first_axes_in_a_group_draws_the_axes() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        axes1 = ThreeDAxes(x_range=[-3, 3, 1])
        axes2 = ThreeDAxes(x_range=[-2, 2])
        ball = Sphere(radius=0.5)
        self.add(axes1, axes2, ball)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].message.contains("`axes2`") && warnings[0].message.contains("one axes set"),
        "got {:?}",
        warnings[0].message
    );
    project.validate().unwrap();
    let (_, params) = plugin_params(&project, "axes1 + ball");
    assert_eq!(params["axes"], true);
    assert_eq!(params["x_range"], "-3, 3, 1");
    let objects = group_objects(&params);
    assert_eq!(objects.len(), 2);
    assert_eq!(objects[0]["object"], "none");
    assert_eq!(objects[1]["object"], "sphere");
    let (_, params) = plugin_params(&project, "axes2");
    assert_eq!(params["axes"], true);
    assert_eq!(params["x_range"], "-2, 2");
}

/// An axes mobject that joins the group late keeps its own clip: a shared
/// clip draws its clip-level axes at full opacity for the whole clip, so a
/// partial-span axes mobject cannot ride along (its own entry draws nothing).
#[test]
fn an_axes_mobject_that_leaves_mid_group_keeps_its_own_clip() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        ball = Sphere(radius=0.5)
        axes = ThreeDAxes(x_range=[-2, 2])
        self.add(ball)
        self.wait(1)
        self.add(axes)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].message.contains("`axes`") && warnings[0].message.contains("full opacity"),
        "got {:?}",
        warnings[0].message
    );
    project.validate().unwrap();
    // The would-be group dissolved: each mobject renders on its own flat clip.
    let (_, params) = plugin_params(&project, "ball");
    assert_eq!(params["object"], "sphere");
    assert_eq!(params["axes"], false);
    let (_, params) = plugin_params(&project, "axes");
    assert_eq!(params["axes"], true);
    assert_eq!(params["x_range"], "-2, 2");
}

/// An axes mobject with an opacity fade (a linear `Create`) also keeps its
/// own clip, with its fade keyframes: the clip-level axes cannot fade.
#[test]
fn a_created_axes_keeps_its_own_clip_with_its_fade() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        axes = ThreeDAxes(x_range=[-2, 2])
        ball = Sphere(radius=0.5)
        self.play(Create(axes), Create(ball))
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].message.contains("`axes`") && warnings[0].message.contains("full opacity"),
        "got {:?}",
        warnings[0].message
    );
    project.validate().unwrap();
    let (_, params) = plugin_params(&project, "axes");
    assert_eq!(params["axes"], true);
    let fade = animation(
        &project,
        "axes",
        &Target::Transform(TransformProperty::Opacity),
    )
    .expect("the created axes keeps its fade keyframes");
    assert_eq!(fade.keys.keys().len(), 2);
    let (_, params) = plugin_params(&project, "ball");
    assert_eq!(params["object"], "sphere");
}

/// A single 3D mobject whose fade cannot share an entry keeps its own clip
/// silently: with nobody on screen to group with, per-mobject clips are the
/// unchanged baseline, not a fallback worth warning about.
#[test]
fn a_lone_ineligible_mobject_keeps_its_own_clip_silently() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        solo = Cube(side_length=1)
        self.play(Create(solo), rate_func=smooth)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();
    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    let (_, params) = plugin_params(&project, "solo");
    assert_eq!(params["object"], "cube");
    let fade = animation(
        &project,
        "solo",
        &Target::Transform(TransformProperty::Opacity),
    )
    .expect("the eased fade stays a keyframe track");
    assert_eq!(fade.keys.keys().len(), 2);
}

/// A rotation long enough to cross math-3d's ±720° `theta` limit wraps onto a
/// congruent angle and keeps rotating, instead of leaving the parameter range.
#[test]
fn wraps_ambient_rotation_that_crosses_the_theta_limit() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        self.set_camera_orientation(theta=0)
        self.begin_ambient_camera_rotation(rate=PI)
        ball = Sphere(radius=1)
        self.add(ball)
        self.wait(6)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();

    let theta =
        animation(&project, "ball", &Target::Param("theta".to_owned())).expect("theta keyframes");
    let at = |t: Time| theta.keys.sample(t).and_then(|v| v.as_number()).unwrap();

    // 180 deg/s: +720 (the math-3d limit) is reached exactly at t = 4 s, and
    // the track wraps onto the congruent angle 0 to keep rotating.
    assert_close(at(Time(0)), 0.0);
    assert!((at(Time(ticks(4.0) - 1)) - 720.0).abs() < 1e-3);
    assert_close(at(Time(ticks(4.0))), 0.0);
    assert_close(at(Time(ticks(5.0))), 180.0);
    assert_close(at(Time(ticks(6.0))), 360.0);

    // Every keyframe stays inside math-3d's [-720, 720] range.
    for (time, key) in theta.keys.keys() {
        let value = key.value.as_number().unwrap();
        assert!(
            (-720.0..=720.0).contains(&value),
            "theta keyframe at {time:?} is {value}"
        );
    }
}

/// A pathological spin rate needs more than the 256-wrap budget; the track
/// clamps at the limit for the rest of the scene and the importer warns once.
#[test]
fn clamps_a_spin_beyond_the_theta_wrap_budget_and_warns() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        self.set_camera_orientation(theta=0)
        # 18000 deg/s: one 720-degree wrap every 0.04 s, exhausting the
        # 256-wrap budget at ~10.3 s.
        self.begin_ambient_camera_rotation(rate=100 * PI)
        ball = Sphere(radius=1)
        self.add(ball)
        self.wait(12)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .message
            .contains("ambient camera rotation exceeds 256 wrap intervals")
            && warnings[0].message.contains("clamped"),
        "got {:?}",
        warnings[0].message
    );
    project.validate().unwrap();

    let theta =
        animation(&project, "ball", &Target::Param("theta".to_owned())).expect("theta keyframes");
    let at = |t: Time| theta.keys.sample(t).and_then(|v| v.as_number()).unwrap();

    // Every keyframe stays inside math-3d's [-720, 720] range.
    for (time, key) in theta.keys.keys() {
        let value = key.value.as_number().unwrap();
        assert!(
            (-720.0..=720.0).contains(&value),
            "theta keyframe at {time:?} is {value}"
        );
    }
    // After the wrap budget is spent the track holds at the clamp limit.
    assert_close(at(Time(ticks(11.0))), 720.0);
    assert_close(at(Time(ticks(12.0))), 720.0);
}

#[test]
fn scales_3d_vectors_in_shift_and_move_to() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        a = Sphere(radius=1).shift(2 * OUT)
        b = Cube(side_length=1).move_to(RIGHT + OUT / 2)
        c = Sphere(radius=1).shift(OUT * 3)
        self.add(a, b, c)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    // All three are on screen together: one shared-depth clip.
    assert_eq!(tracks(&project).len(), 1);
    let (_, params) = plugin_params(&project, "a + b + c");
    let objects = group_objects(&params);
    assert_json_close(&objects[0], "/center_z", 2.0);
    assert_json_close(&objects[1], "/center_x", 1.0);
    assert_json_close(&objects[1], "/center_z", 0.5);
    assert_json_close(&objects[2], "/center_z", 3.0);
}

#[test]
fn surface_accepts_three_element_ranges_pow_and_alphanumeric_params_and_warns_on_bad_inputs() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        ok = Surface(
            lambda u1, v1: (u1, v1, pow(u1, 2) ** 3),
            u_range=[-2, 2, 0.5],
            v_range=[-1, 1, 0.25],
        )
        bad_range = Surface(lambda u, v: (u, v, u + v), u_range=unknown_range)
        huge = Surface(lambda u, v: (u, v, 1e309))
        self.add(ok, bad_range, huge)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert_eq!(tracks(&project).len(), 1);
    let (_, params) = plugin_params(&project, "ok");
    assert_eq!(params["object"], "parametric");
    assert_eq!(params["x_expr"], "u");
    assert_eq!(params["y_expr"], "v");
    assert_eq!(params["z_expr"], "(u ^ 2) ^ 3");
    assert_eq!(params["u_range"], "-2, 2");
    assert_eq!(params["v_range"], "-1, 1");

    let warnings = report.warnings();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|w| w.message.contains("Surface") && w.message.contains("u_range")),
        "expected u_range warning: {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.message.contains("Surface") && w.message.contains("out of range")),
        "expected non-finite literal warning: {warnings:?}"
    );
}

#[test]
fn maps_cylinder_defaults_scaling_and_tilted_direction() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        default_cyl = Cylinder()
        scaled_cyl = Cylinder(radius=0.5, height=3).shift([1, 2, -1]).scale(2)
        tilted_cyl = Cylinder(radius=0.5, height=4, direction=RIGHT)
        self.add(default_cyl)
        self.wait(1)
        self.remove(default_cyl)
        self.add(scaled_cyl)
        self.wait(1)
        self.remove(scaled_cyl)
        self.add(tilted_cyl)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();

    let (_, params) = plugin_params(&project, "default_cyl");
    assert_eq!(params["object"], "cylinder");
    assert_json_close(&params, "/size", 1.0);
    assert_json_close(&params, "/height", 2.0);

    let (_, params) = plugin_params(&project, "scaled_cyl");
    assert_eq!(params["object"], "cylinder");
    assert_json_close(&params, "/size", 1.0);
    assert_json_close(&params, "/height", 6.0);
    assert_json_close(&params, "/center_x", 1.0);
    assert_json_close(&params, "/center_y", 2.0);
    assert_json_close(&params, "/center_z", -1.0);

    let (_, params) = plugin_params(&project, "tilted_cyl");
    assert_eq!(params["object"], "parametric");
    assert_eq!(params["v_range"], "0, 3");
    assert!(params["x_expr"].as_str().unwrap().contains("2 * "));
    assert!(params["y_expr"].as_str().unwrap().contains("0.5 * cos(u)"));
}

#[test]
fn maps_cone_defaults_and_tilted_direction() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        default_cone = Cone()
        tilted_cone = Cone(base_radius=1.5, height=2.5, direction=UP).shift(OUT)
        diagonal_cone = Cone(base_radius=1.2, height=2.0, direction=[3, 4, 0])
        self.add(default_cone)
        self.wait(1)
        self.remove(default_cone)
        self.add(tilted_cone)
        self.wait(1)
        self.remove(tilted_cone)
        self.add(diagonal_cone)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();

    // Manim Cone defaults to base_radius=1, height=1 (distinct from math-3d's height=2).
    // Manim's Cone is apex-at-origin: the base sits at -height * direction, so the
    // bbox center (what move_to/shift target) is at -(height/2) * direction and a
    // bare Cone() centers at (0, 0, -0.5) with apex at the origin.
    let (_, params) = plugin_params(&project, "default_cone");
    assert_eq!(params["object"], "cone");
    assert_json_close(&params, "/size", 1.0);
    assert_json_close(&params, "/height", 1.0);
    assert_json_close(&params, "/center_z", -0.5);

    let (_, params) = plugin_params(&project, "tilted_cone");
    assert_eq!(params["object"], "parametric");
    assert_eq!(params["v_range"], "0, 2");
    assert!(params["y_expr"].as_str().unwrap().contains("1.25 * "));
    assert!(params["x_expr"].as_str().unwrap().contains("1.5 * cos(u)"));
    // Natural center -(2.5/2) * UP = (0, -1.25, 0): apex at the origin, base at
    // y = -2.5, like Manim. .shift(OUT) then adds z + 1, moving the bbox center.
    assert_json_close(&params, "/center_x", 0.0);
    assert_json_close(&params, "/center_y", -1.25);
    assert_json_close(&params, "/center_z", 1.0);

    // A non-z-aligned direction keeps the parametric path; the natural center is
    // -(height/2) along the normalized direction ([3, 4, 0] -> (0.6, 0.8, 0)).
    let (_, params) = plugin_params(&project, "diagonal_cone");
    assert_eq!(params["object"], "parametric");
    assert_json_close(&params, "/center_x", -0.6);
    assert_json_close(&params, "/center_y", -0.8);
    assert_json_close(&params, "/center_z", 0.0);
}

#[test]
fn maps_prism_dimensions_and_uniform_cube_fast_path() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        default_prism = Prism()
        cubic_prism = Prism(dimensions=[2, 2, 2]).scale(0.5)
        self.add(default_prism)
        self.wait(1)
        self.remove(default_prism)
        self.add(cubic_prism)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();

    // Manim Prism defaults to dimensions=[3, 2, 1].
    let (_, params) = plugin_params(&project, "default_prism");
    assert_eq!(params["object"], "parametric");
    assert_eq!(params["u_range"], "0, 4");
    assert_eq!(params["v_range"], "0, 3");
    assert!(params["x_expr"].as_str().unwrap().starts_with("1.5 * "));
    assert!(!params["y_expr"].as_str().unwrap().starts_with("1 * "));
    assert!(params["z_expr"].as_str().unwrap().starts_with("0.5 * "));

    let (_, params) = plugin_params(&project, "cubic_prism");
    assert_eq!(params["object"], "cube");
    assert_json_close(&params, "/size", 1.0);
}

#[test]
fn maps_dot3d_point_and_radius_defaults() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        origin_dot = Dot3D()
        placed_dot = Dot3D([1, -2, 3], radius=0.15)
        self.add(origin_dot)
        self.wait(1)
        self.remove(origin_dot)
        self.add(placed_dot)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();

    let (_, params) = plugin_params(&project, "origin_dot");
    assert_eq!(params["object"], "sphere");
    assert_json_close(&params, "/size", 0.08);
    assert_json_close(&params, "/center_x", 0.0);
    assert_json_close(&params, "/center_y", 0.0);
    assert_json_close(&params, "/center_z", 0.0);

    let (_, params) = plugin_params(&project, "placed_dot");
    assert_eq!(params["object"], "sphere");
    assert_json_close(&params, "/size", 0.15);
    assert_json_close(&params, "/center_x", 1.0);
    assert_json_close(&params, "/center_y", -2.0);
    assert_json_close(&params, "/center_z", 3.0);
}

#[test]
fn maps_line3d_defaults_endpoints_and_z_aligned_fast_path() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        horiz = Line3D()
        vert = Line3D([0, 0, 0], [0, 0, 4], thickness=0.05)
        shifted = Line3D([1, 2, 3], [3, 2, 3])
        self.add(horiz)
        self.wait(1)
        self.remove(horiz)
        self.add(vert)
        self.wait(1)
        self.remove(vert)
        self.add(shifted)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();

    let (_, params) = plugin_params(&project, "horiz");
    assert_eq!(params["object"], "parametric");
    // The tilted tube is capped like the z-aligned native cylinder: v in [1, 2]
    // sweeps the wall, the outer quarters pinch the radius to zero.
    assert_eq!(params["x_expr"], "(abs(v - 1) - abs(v - 2))");
    assert_eq!(params["v_range"], "0, 3");
    assert_json_close(&params, "/center_x", 0.0);

    let (_, params) = plugin_params(&project, "vert");
    assert_eq!(params["object"], "cylinder");
    assert_json_close(&params, "/size", 0.05);
    assert_json_close(&params, "/height", 4.0);
    assert_json_close(&params, "/center_z", 2.0);

    let (_, params) = plugin_params(&project, "shifted");
    assert_eq!(params["object"], "parametric");
    assert_json_close(&params, "/center_x", 2.0);
    assert_json_close(&params, "/center_y", 2.0);
    assert_json_close(&params, "/center_z", 3.0);
}

#[test]
fn maps_arrow3d_shaft_and_cone_tip_and_warns_on_solo_animated_center() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        horiz = Arrow3D()
        vert = Arrow3D([0, 0, 0], [0, 0, 2])
        self.add(horiz)
        self.wait(1)
        self.remove(horiz)
        self.add(vert)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();

    let (_, params) = plugin_params(&project, "horiz");
    let objs = group_objects(&params);
    assert_eq!(objs.len(), 2);
    assert_eq!(objs[0]["object"], "parametric");
    assert_eq!(objs[0]["v_range"], "0, 3");
    assert_json_close(&objs[0], "/center_x", -0.15);
    assert_eq!(objs[1]["object"], "parametric");
    assert_eq!(objs[1]["v_range"], "0, 2");
    assert_json_close(&objs[1], "/center_x", 0.85);

    let (_, params) = plugin_params(&project, "vert");
    let objs = group_objects(&params);
    assert_eq!(objs.len(), 2);
    assert_eq!(objs[0]["object"], "cylinder");
    assert_json_close(&objs[0], "/size", 0.02);
    assert_json_close(&objs[0], "/height", 1.7);
    assert_json_close(&objs[0], "/center_z", 0.85);
    assert_eq!(objs[1]["object"], "cone");
    assert_json_close(&objs[1], "/size", 0.08);
    assert_json_close(&objs[1], "/height", 0.3);
    assert_json_close(&objs[1], "/center_z", 1.85);

    let animated = r"
class S(ThreeDScene):
    def construct(self):
        arr = Arrow3D()
        self.play(arr.animate.shift(RIGHT))
        self.wait(1)
";
    let (project, _, report) =
        import_manim_with_options(animated, &ManimOptions::default()).unwrap();
    project.validate().unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].message.contains("Arrow3D") && warnings[0].message.contains("position"),
        "got {:?}",
        warnings[0].message
    );
}

#[test]
fn groups_all_new_3d_primitives_with_a_sphere_and_resolves_through_math_3d() {
    let source = r"
class S(ThreeDScene):
    def construct(self):
        self.set_camera_orientation(phi=65 * DEGREES, theta=-45 * DEGREES)
        ball = Sphere(radius=0.6).shift([-2, 0, 0])
        cyl = Cylinder(radius=0.4, height=1.5, direction=RIGHT).shift([0, 2, 0])
        cone = Cone(base_radius=0.5, height=1.2).shift([2, 0, 0])
        prism = Prism(dimensions=[1.2, 0.8, 0.5]).shift([0, -2, 0])
        dot = Dot3D([1, 1, 1], radius=0.1)
        line = Line3D([-1, -1, 0], [1, 1, 1], thickness=0.03)
        arrow = Arrow3D([0, 0, -1], [0, 0, 1])
        self.add(ball, cyl, cone, prism, dot, line)
        self.play(Create(arrow))
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(source, &ManimOptions::default()).unwrap();
    assert!(report.is_empty(), "{:?}", report.warnings());
    project.validate().unwrap();

    let clips = tracks(&project);
    assert_eq!(clips.len(), 1);
    let (_, params) = plugin_params(&project, "ball + cyl + cone + prism + dot + line + arrow");
    let objs = group_objects(&params);
    // 6 single-entry primitives + 2 entries (shaft + tip) for Arrow3D.
    assert_eq!(objs.len(), 8);
    assert_eq!(objs[0]["object"], "sphere");
    assert_eq!(objs[1]["object"], "parametric");
    assert_eq!(objs[2]["object"], "cone");
    assert_eq!(objs[3]["object"], "parametric");
    assert_eq!(objs[4]["object"], "sphere");
    assert_eq!(objs[5]["object"], "parametric");
    assert_eq!(objs[6]["object"], "cylinder");
    assert_eq!(objs[7]["object"], "cone");
    assert_eq!(objs[6]["opacity"], "(t - 0) / 1");
    assert_eq!(objs[7]["opacity"], "(t - 0) / 1");

    // Verify that `org.animathio.math-3d` accepts and rasterizes every emitted entry.
    let scene = animathio_core::evaluate(&project, Time(ticks(1.5)));
    let resolved = animathio_plugin_host::test_support::resolve(&scene, (160, 90));
    assert_eq!(resolved.clips.len(), 1);
    assert!(
        matches!(&resolved.clips[0].kind, ClipKind::Raster(_)),
        "expected math-3d to render all mapped primitives, got {:?}",
        resolved.clips[0].kind
    );
}

#[test]
fn splits_arrow3d_groups_by_object_slot_count_and_warns_on_bad_args() {
    let mut script = String::from("class S(ThreeDScene):\n    def construct(self):\n");
    let names: Vec<String> = (0..9).map(|i| format!("a{i}")).collect();
    for name in &names {
        let _ = writeln!(script, "        {name} = Arrow3D()");
    }
    let _ = writeln!(script, "        self.add({})", names.join(", "));
    let _ = writeln!(script, "        self.wait(1)");
    let (project, _, report) =
        import_manim_with_options(&script, &ManimOptions::default()).unwrap();
    project.validate().unwrap();
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].message.contains("at most 16 objects")
            && warnings[0].message.contains("split into 2 clips"),
        "got {:?}",
        warnings[0].message
    );
    let clips = tracks(&project);
    assert_eq!(clips.len(), 2);
    let (_, p1) = plugin_params(&project, "a0 + a1 + a2 + a3 + a4 + a5 + a6 + a7");
    let (_, p2) = plugin_params(&project, "a8");
    assert_eq!(group_objects(&p1).len(), 16);
    assert_eq!(group_objects(&p2).len(), 2);

    let bad = r"
class S(ThreeDScene):
    def construct(self):
        c = Cylinder(direction=ORIGIN)
        p = Prism(dimensions=[1, 2])
        l = Line3D([0, 0, 0], [0, 0, 0])
        self.add(c, p, l)
        self.wait(1)
";
    let (project, _, report) = import_manim_with_options(bad, &ManimOptions::default()).unwrap();
    assert!(tracks(&project).is_empty());
    let warnings = report.warnings();
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    assert!(warnings[0].message.contains("Cylinder"));
    assert!(warnings[1].message.contains("Prism"));
    assert!(warnings[2].message.contains("Line3D"));
}
