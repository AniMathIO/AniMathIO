//! Click-to-edit (ux-audit 2.10): selecting a clip leads the Inspector with a
//! Quick edit section, flashes it, scrolls to the top, and labels the selected
//! clip in the viewer.

use gpui::px;

use super::fixtures::sample;
use super::helpers::bounds_of;
use super::{
    Clip, ClipId, ClipKind, Command, TICKS_PER_SECOND, TestAppContext, Time, TimeRange, Track,
    TrackId, Ui, require_plugins,
};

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
    let canvas = ui.read(|e| e.viewer_state.bounds());
    assert!(canvas.size.width > px(0.), "canvas measured");
    let target = gpui::point(
        canvas.origin.x + canvas.size.width * 0.24,
        canvas.origin.y + canvas.size.height * 0.58,
    );
    ui.click(target, gpui::Modifiers::default());
    assert_eq!(ui.read(|e| e.selected), Some(ClipId(2)));
    ui.update(|_, window, _| window.refresh());
    bounds_of(&mut ui, "viewer-selection-label".into()).expect("selection label");
    bounds_of(&mut ui, "section-quick".into()).expect("Quick edit section");
    // The hover outline never duplicates the selection: whatever it holds, it
    // is not the clip the click just picked.
    let hover = ui.read(|e| e.viewer_state.hover());
    assert!(hover.is_none_or(|(id, _)| id != ClipId(2)));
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

/// A math 3D clip's Quick edit leads with its object, size, colour, camera
/// angles and the axes switch.
#[gpui::test]
fn a_math_3d_clip_quick_edit_shows_object_camera_and_axes(cx: &mut TestAppContext) {
    if !require_plugins("a_math_3d_clip_quick_edit_shows_object_camera_and_axes") {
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
    for selector in [
        "quick-param-object",
        "quick-param-size",
        "quick-param-color",
        "quick-param-phi",
        "quick-param-theta",
        "quick-param-axes",
    ] {
        bounds_of(&mut ui, selector.to_owned()).unwrap_or_else(|| panic!("missing {selector}"));
    }
}
