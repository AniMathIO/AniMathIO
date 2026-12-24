//! Click-to-edit (ux-audit 2.10): selecting a clip leads the Inspector with a
//! Quick edit section, flashes it, scrolls to the top, and labels the selected
//! clip in the viewer.

use std::time::{Duration, Instant};

use animathio_core::{ParamValue, Target};
use gpui::{Focusable as _, px};

use super::fixtures::sample;
use super::helpers::bounds_of;
use super::{
    Clip, ClipId, ClipKind, Command, TICKS_PER_SECOND, TestAppContext, Time, TimeRange, Track,
    TrackId, Ui, require_plugins,
};
use crate::editor::actions::{Redo, Undo};

/// The quick section's rows read top to bottom: Fit (media only), Position,
/// Scale, Rotation, Opacity — above the full parameter list.
#[gpui::test]
fn selecting_an_image_clip_leads_with_quick_edit(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|e, _, cx| e.select_only(ClipId(2), cx));
    ui.update(|_, window, _| window.refresh());

    let quick = bounds_of(&mut ui, "section-quick".into()).expect("Quick edit section");
    let transform = bounds_of(&mut ui, "section-transform".into()).expect("Transform section");
    assert!(quick.top() < transform.top());
    // The full list keeps its own Transform rows below the quick ones.
    let full_position = bounds_of(&mut ui, "param-Position".into()).expect("full Position row");
    assert!(full_position.top() > quick.top());

    let mut previous = quick.top();
    for selector in [
        "quick-param-Fit",
        "quick-param-Position",
        "quick-param-Scale",
        "quick-param-Rotation",
        "quick-param-Opacity",
    ] {
        let row =
            bounds_of(&mut ui, selector.to_owned()).unwrap_or_else(|| panic!("missing {selector}"));
        assert!(row.top() >= previous, "{selector} out of order");
        previous = row.top();
    }
}

/// A new selection flashes the Quick edit section and scrolls the Inspector to
/// the top; re-selecting the same clip does neither again.
#[gpui::test]
fn a_new_selection_flashes_and_scrolls_to_top(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let mut ui = Ui::open_sized(
        cx,
        project,
        assets,
        super::test_env(),
        Some(gpui::size(px(1280.), px(720.))),
    );
    ui.update(|e, _, cx| e.select_only(ClipId(2), cx));
    ui.update(|_, window, _| window.refresh());
    assert!(ui.read(|e| e.quick_edit_flash.is_some()));
    assert_eq!(ui.read(|e| e.inspector_scroll.offset().y), px(0.));

    // Scroll down, then pick a different clip: scrolls back to the top.
    ui.update(|e, _, _| {
        e.inspector_scroll.set_offset(gpui::point(px(0.), px(-50.)));
    });
    ui.update(|_, window, _| window.refresh());
    assert!(ui.read(|e| e.inspector_scroll.offset().y) < px(0.));

    ui.update(|e, _, cx| e.select_only(ClipId(4), cx));
    assert_eq!(ui.read(|e| e.inspector_scroll.offset().y), px(0.));

    // The same clip again: no new flash, no scroll.
    let before = ui.read(|e| e.quick_edit_flash);
    ui.update(|e, _, _| {
        e.inspector_scroll.set_offset(gpui::point(px(0.), px(-50.)));
    });
    ui.update(|_, window, _| window.refresh());
    let scrolled = ui.read(|e| e.inspector_scroll.offset().y);
    assert!(scrolled < px(0.));
    ui.update(|e, _, cx| e.select_only(ClipId(4), cx));
    assert_eq!(ui.read(|e| e.quick_edit_flash), before);
    assert_eq!(ui.read(|e| e.inspector_scroll.offset().y), scrolled);
}

/// The window point at `(x, y)` of the viewer's canvas, as fractions of its size.
fn viewer_point(ui: &Ui, x: f32, y: f32) -> gpui::Point<gpui::Pixels> {
    let canvas = ui.read(|e| e.viewer_state.bounds());
    assert!(canvas.size.width > px(0.), "canvas measured");
    gpui::point(
        canvas.origin.x + canvas.size.width * x,
        canvas.origin.y + canvas.size.height * y,
    )
}

/// Let the editor resolve a viewer press that waits for plugin ink. The ink worker is a real
/// thread, so a cold plugin can outlive the 50 ms a press waits for it.
fn finish_viewer_press(ui: &mut Ui) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while ui.read(crate::editor::Editor::viewer_press_waiting) {
        assert!(Instant::now() < deadline, "the ink query did not finish");
        std::thread::sleep(Duration::from_millis(5));
        ui.advance_clock(Duration::from_millis(25));
    }
}

/// Clicking a clip in the viewer selects it, shows its name on the canvas and
/// leads the Inspector with the Quick edit section.
#[gpui::test]
fn clicking_a_viewer_clip_shows_its_name_and_quick_edit(cx: &mut TestAppContext) {
    if !require_plugins("clicking_a_viewer_clip_shows_its_name_and_quick_edit") {
        return;
    }
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    // The sample image sits at 24 % / 58 % of the canvas.
    let target = viewer_point(&ui, 0.24, 0.58);
    ui.click(target, gpui::Modifiers::default());
    finish_viewer_press(&mut ui);
    assert_eq!(ui.read(|e| e.selected), Some(ClipId(2)));
    ui.update(|_, window, _| window.refresh());
    bounds_of(&mut ui, "viewer-selection-label".into()).expect("selection label");
    bounds_of(&mut ui, "section-quick".into()).expect("Quick edit section");
    // The hover outline never duplicates the selection: whatever it holds, it
    // is not the clip the click just picked.
    let hover = ui.read(|e| e.viewer_state.hover());
    assert!(hover.is_none_or(|(id, _)| id != ClipId(2)));
}

/// The text clip above the image has a canvas-sized box but draws nothing over the image. While
/// its ink is still being computed, a click on the image selects nothing yet, and then the
/// image: never the text the user did not point at.
#[gpui::test]
fn a_viewer_click_waits_for_slow_plugin_ink(cx: &mut TestAppContext) {
    if !require_plugins("a_viewer_click_waits_for_slow_plugin_ink") {
        return;
    }
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|e, _, _| e.make_ink_slow());
    let image = viewer_point(&ui, 0.24, 0.58);
    ui.click(image, gpui::Modifiers::default());
    assert_eq!(ui.read(|e| e.selected), None, "no guess while ink is open");
    finish_viewer_press(&mut ui);
    assert_eq!(ui.read(|e| e.selected), Some(ClipId(2)));
}

/// Dragging the image while the text's ink is still being computed moves the image, by the
/// whole distance since the press, as one undo step. The text stays where it is.
#[gpui::test]
fn a_viewer_drag_with_slow_plugin_ink_moves_the_pressed_clip(cx: &mut TestAppContext) {
    if !require_plugins("a_viewer_drag_with_slow_plugin_ink_moves_the_pressed_clip") {
        return;
    }
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|e, _, _| {
        e.make_ink_slow();
        e.snapping = false;
    });
    let transform = |ui: &Ui, id| ui.read(|e| e.find_clip(id).expect("clip").transform);
    let (image, text) = (transform(&ui, ClipId(2)), transform(&ui, ClipId(6)));
    let none = gpui::Modifiers::default();
    let left = gpui::MouseButton::Left;

    let press = viewer_point(&ui, 0.24, 0.58);
    ui.cx.simulate_mouse_down(press, left, none);
    let halfway = viewer_point(&ui, 0.29, 0.58);
    ui.cx.simulate_mouse_move(halfway, left, none);
    assert_eq!(transform(&ui, ClipId(6)), text, "the text is not dragged");
    finish_viewer_press(&mut ui);
    let end = viewer_point(&ui, 0.34, 0.58);
    ui.cx.simulate_mouse_move(end, left, none);
    ui.cx.simulate_mouse_up(end, left, none);
    ui.settle();

    assert_eq!(ui.read(|e| e.selected), Some(ClipId(2)));
    let moved = transform(&ui, ClipId(2));
    assert!((moved.x - image.x - 0.1).abs() < 1e-3, "{}", moved.x);
    assert_eq!(transform(&ui, ClipId(6)), text);
    ui.dispatch(Undo);
    assert_eq!(transform(&ui, ClipId(2)), image, "one undo step");
}

/// A press that still waits for ink is dropped once the user has moved on: a late answer must
/// not replace a newer selection or pick from a frame that is no longer shown.
#[gpui::test]
fn a_waiting_viewer_press_yields_to_newer_input(cx: &mut TestAppContext) {
    if !require_plugins("a_waiting_viewer_press_yields_to_newer_input") {
        return;
    }
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|e, _, _| e.make_ink_slow());
    let image = viewer_point(&ui, 0.24, 0.58);
    ui.click(image, gpui::Modifiers::default());
    assert!(ui.read(crate::editor::Editor::viewer_press_waiting));
    ui.update(|e, _, cx| e.select_only(ClipId(4), cx));
    finish_viewer_press(&mut ui);
    assert_eq!(ui.read(|e| e.selected), Some(ClipId(4)));

    // A new frame needs new ink, so this press waits again; the seek makes it obsolete.
    super::helpers::seek(&mut ui, 500);
    ui.click(image, gpui::Modifiers::default());
    assert!(ui.read(crate::editor::Editor::viewer_press_waiting));
    super::helpers::seek(&mut ui, 1000);
    finish_viewer_press(&mut ui);
    assert_eq!(ui.read(|e| e.selected), Some(ClipId(4)));
}

/// A text clip's Quick edit leads with its content, font size and colour.
#[gpui::test]
fn a_text_clip_quick_edit_shows_content_size_and_colour(cx: &mut TestAppContext) {
    if !require_plugins("a_text_clip_quick_edit_shows_content_size_and_colour") {
        return;
    }
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|e, _, cx| e.select_only(ClipId(6), cx));
    ui.update(|_, window, _| window.refresh());
    for selector in [
        "quick-param-text",
        "quick-param-font_size",
        "quick-param-color",
    ] {
        bounds_of(&mut ui, selector.to_owned()).unwrap_or_else(|| panic!("missing {selector}"));
    }
}

/// A math 3D clip's Quick edit leads with its object, size, colour and the
/// object's Rotate X/Y/Z, keeps the camera angles after them and the axes
/// switch last, and labels the clip's own 2D rotation "Clip rotation" so it
/// is not mistaken for the object spin.
#[gpui::test]
fn a_math_3d_clip_quick_edit_shows_object_rotation_camera_and_axes(cx: &mut TestAppContext) {
    if !require_plugins("a_math_3d_clip_quick_edit_shows_object_rotation_camera_and_axes") {
        return;
    }
    let (mut project, assets) = sample();
    Command::AddTrack {
        track: Track::new(TrackId(9), "Math 3D"),
        index: 6,
    }
    .apply(&mut project)
    .expect("add track");
    Command::AddClip {
        track: TrackId(9),
        clip: Clip::new(
            ClipId(9),
            ClipKind::Plugin {
                plugin_id: "org.animathio.math-3d".into(),
                params: serde_json::json!({}),
            },
            TimeRange::new(Time(0), Time(TICKS_PER_SECOND)).expect("range"),
        ),
    }
    .apply(&mut project)
    .expect("add clip");
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|e, _, cx| e.select_only(ClipId(9), cx));
    ui.update(|_, window, _| window.refresh());
    let quick = bounds_of(&mut ui, "section-quick".into()).expect("Quick edit section");
    let mut previous = quick.top();
    for selector in [
        "quick-param-object",
        "quick-param-size",
        "quick-param-color",
        "quick-param-rotate_x",
        "quick-param-rotate_y",
        "quick-param-rotate_z",
        "quick-param-phi",
        "quick-param-theta",
        "quick-param-axes",
    ] {
        let row =
            bounds_of(&mut ui, selector.to_owned()).unwrap_or_else(|| panic!("missing {selector}"));
        assert!(row.top() >= previous, "{selector} out of order");
        previous = row.top();
    }
    // The clip transform's 2D rotation stays, under a name that says what it
    // turns; a bare "Rotation" row would read as the object spin again.
    bounds_of(&mut ui, "quick-param-Clip rotation".into())
        .expect("the 2D rotation row under its own name");
    assert!(
        bounds_of(&mut ui, "quick-param-Rotation".into()).is_none(),
        "a bare Rotation row would read as the object spin"
    );
}

/// Committing text into a Quick edit number field: focus, replace, Enter —
/// the same keys a person presses.
fn commit_quick_field(ui: &mut Ui, input_key: &str, text: &str) {
    let state = ui
        .read(|editor| editor.fields.input_state(input_key))
        .unwrap_or_else(|| panic!("missing quick edit input {input_key}"));
    ui.update(|_, window, cx| {
        let handle = state.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        state.update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
    });
    ui.press("enter");
    ui.update(|_, window, _| window.refresh());
    ui.settle();
}

/// The Quick edit Rotate fields edit the object's own `rotate_x`, `rotate_y`
/// and `rotate_z` parameters through the full inspector's plugin-param path:
/// the numeric field refuses a non-number with the parameter left alone, a
/// number commits in one undo step, and once the curve is started from the
/// row's keyframe diamond an edit auto-keys it at the playhead.
#[gpui::test]
fn quick_edit_rotate_edits_follow_the_plugin_param_path(cx: &mut TestAppContext) {
    if !require_plugins("quick_edit_rotate_edits_follow_the_plugin_param_path") {
        return;
    }
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|e, _, cx| e.add_plugin_clip_by_id("org.animathio.math-3d", cx));
    let id = ui
        .read(|e| e.selected)
        .expect("the Math 3D clip is selected after adding it");
    ui.update(|_, window, _| window.refresh());
    ui.settle();
    let rotate_x = Target::Param("rotate_x".into());
    let stored = |ui: &Ui| {
        ui.read(|e| {
            e.find_clip(id)
                .and_then(|clip| clip.params.get("rotate_x").cloned())
        })
        .expect("the clip carries the parameter")
    };
    let field = format!("c{}:q:pn:rotate_x", id.0);
    assert_eq!(stored(&ui), ParamValue::Number(0.), "the unedited default");

    // The numeric field refuses text that is not a number, so nothing is
    // committed and the parameter keeps its default.
    commit_quick_field(&mut ui, &field, "half a turn");
    let shown = ui
        .cx
        .update(|_, cx| ui.editor.read(cx).fields.input_text(&field, cx));
    assert_eq!(shown.as_deref(), Some("0"), "the field refused the text");
    assert_eq!(stored(&ui), ParamValue::Number(0.), "invalid edit ignored");

    // A number commits to the plugin parameter, and one undo reverts it.
    commit_quick_field(&mut ui, &field, "30");
    assert_eq!(stored(&ui), ParamValue::Number(30.));
    ui.dispatch(Undo);
    assert_eq!(stored(&ui), ParamValue::Number(0.), "one undo reverts it");
    ui.dispatch(Redo);
    assert_eq!(
        stored(&ui),
        ParamValue::Number(30.),
        "and redo reapplies it"
    );

    // Starting the curve from the Quick edit row's diamond makes the next
    // edit write a keyframe at the playhead instead of the base value.
    let diamond = format!(r#"kf-{}-q-Param("rotate_x")"#, id.0);
    let bounds = bounds_of(&mut ui, diamond).expect("quick edit Rotate X diamond");
    ui.click(bounds.center(), gpui::Modifiers::default());
    ui.read(|e| {
        let clip = e.find_clip(id).expect("clip exists");
        assert!(
            clip.animations.iter().any(|a| a.target == rotate_x),
            "the diamond started the curve"
        );
    });
    commit_quick_field(&mut ui, &field, "45");
    ui.read(|e| {
        let clip = e.find_clip(id).expect("clip exists");
        let keys = clip
            .animations
            .iter()
            .find(|a| a.target == rotate_x)
            .map(|a| a.keys.keys())
            .expect("the started rotate_x curve");
        assert!(
            keys.values()
                .any(|key| key.value == ParamValue::Number(45.)),
            "the quick edit auto-keyed the curve: {keys:?}"
        );
    });
}
