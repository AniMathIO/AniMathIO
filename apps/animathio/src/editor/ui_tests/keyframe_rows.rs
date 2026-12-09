//! Timeline per-property keyframe rows: the disclosure triangle on a keyed clip, one
//! thin labelled row per animated property under it, and per-property diamond hits.

use gpui::{Modifiers, point, px};

use super::fixtures::{MS, sample};
use super::{
    BTreeSet, ClipId, Command, Editor, EffectId, Interpolation, KeyframeDrag, Project, Target,
    TestAppContext, Time, TransformProperty, Ui,
};
use crate::editor::support::{
    KEYFRAME_PANEL_PAD, KEYFRAME_ROW_HEIGHT, KEYFRAME_ROWS_GAP, KEYFRAME_ROWS_MIN_WIDTH,
    keyframe_row_center_y, keyframe_rows_rect, keyframe_target_label,
};
use crate::timeline;

/// The sample's image clip (display row 4): animated, with its own Rotation keys at
/// 0 and 2 s. Used for the handler-level tests, which need no visible row.
const IMAGE: ClipId = ClipId(2);
/// The sample's text clip: display row 0, so clicks on it always land inside the
/// scrolled track viewport (the dock caps that viewport well below the window height).
const TEXT: ClipId = ClipId(6);
/// Its own keys animate Opacity at 0 and 2 s, so it is keyed too.

/// A linear key at `ms` on `clip`'s transform `property`.
fn add_key(project: &mut Project, clip: ClipId, property: TransformProperty, ms: i64, value: f64) {
    Command::AddKeyframe {
        id: clip,
        target: Target::Transform(property),
        time: Time(ms * MS),
        keyframe: animathio_core::Keyframe {
            value: value.into(),
            interpolation: Interpolation::Linear,
        },
    }
    .apply(project)
    .expect("add keyframe");
}

/// Select `clip` and expand its per-property rows.
fn expand(ui: &mut Ui, clip: ClipId) {
    ui.update(|e, _, cx| {
        e.select_only(clip, cx);
        e.toggle_keyframe_rows(clip, cx);
    });
}

/// `clip`'s display row, its range, and its number of keyed properties.
fn row_of(e: &Editor, clip: ClipId) -> (usize, Time, Time, usize) {
    timeline::display_tracks(&e.project)
        .into_iter()
        .enumerate()
        .find_map(|(row, track)| track.clips().get(&clip).map(|clip| (row, clip)))
        .map(|(row, clip)| {
            let count = clip
                .animations
                .iter()
                .filter(|animation| !animation.keys.keys().is_empty())
                .count();
            (row, clip.range.start, clip.range.end, count)
        })
        .expect("the clip")
}

/// [`row_of`] through the [`Ui`] handle.
fn row(ui: &Ui, clip: ClipId) -> (usize, Time, Time, usize) {
    ui.read(|e| row_of(e, clip))
}

/// `clip`'s expanded per-property panel, in canvas coordinates.
fn panel(ui: &Ui, clip: ClipId) -> (f32, f32, f32, f32) {
    ui.read(|e| {
        let layout = e.current_layout();
        let (row, start, end, count) = row_of(e, clip);
        keyframe_rows_rect(&layout, row, start, end, count).expect("the panel")
    })
}

/// Window position of a tracks-canvas point (vertical scroll starts at zero, so the
/// canvas origin is the timeline origin; the same mapping `timeline_relative` inverts).
fn canvas_point(ui: &Ui, x: f32, y: f32) -> gpui::Point<gpui::Pixels> {
    ui.read(|e| {
        point(
            e.timeline_bounds.origin.x + px(x),
            e.timeline_bounds.origin.y + px(y),
        )
    })
}

/// The expanded clip's snapshot rows as (label, key times in project time).
fn snapshot_rows(ui: &mut Ui) -> Vec<(String, Vec<Time>)> {
    ui.cx.update(|_, cx| {
        ui.editor
            .read(cx)
            .build_timeline_snapshot(cx)
            .clips
            .iter()
            .find(|clip| clip.selected)
            .expect("selected clip")
            .keyframe_rows
            .iter()
            .map(|row| {
                (
                    row.label.to_string(),
                    row.keys.iter().map(|key| key.time).collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>()
    })
}

#[gpui::test]
fn disclosure_toggles_are_per_clip_view_state(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    // Collapsed is the default, even for a clip that already carries keyframes.
    ui.update(|e, _, cx| e.select_only(IMAGE, cx));
    assert_eq!(ui.read(|e| e.expanded_keyframes.clone()), BTreeSet::new());
    ui.update(|e, _, cx| e.toggle_keyframe_rows(IMAGE, cx));
    assert_eq!(
        ui.read(|e| e.expanded_keyframes.clone()),
        BTreeSet::from([IMAGE])
    );
    // Expansion survives selection changes: it is remembered per clip, view state only.
    ui.update(|e, _, cx| e.select_only(ClipId(1), cx));
    ui.update(|e, _, cx| e.select_only(IMAGE, cx));
    assert_eq!(
        ui.read(|e| e.expanded_keyframes.clone()),
        BTreeSet::from([IMAGE])
    );
    ui.update(|e, _, cx| e.toggle_keyframe_rows(IMAGE, cx));
    assert_eq!(ui.read(|e| e.expanded_keyframes.clone()), BTreeSet::new());
}

#[gpui::test]
fn expanded_clip_gets_one_labelled_row_per_property(cx: &mut TestAppContext) {
    let (mut project, assets) = sample();
    add_key(&mut project, IMAGE, TransformProperty::X, 250, 0.5);
    add_key(&mut project, IMAGE, TransformProperty::X, 1000, 0.5);
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|e, _, cx| e.select_only(IMAGE, cx));
    // Collapsed: the clip paints the shared lane only, no property rows.
    assert_eq!(snapshot_rows(&mut ui), Vec::new());
    expand(&mut ui, IMAGE);
    // Rows follow the clip's target order; keys stay in their own property's row, in
    // project time (the clip starts at zero), with the other property's keys left out.
    // The sample's own image keys are Rotation at 0 and 2 s.
    assert_eq!(
        snapshot_rows(&mut ui),
        vec![
            (
                "Position X".to_owned(),
                vec![Time(250 * MS), Time(1000 * MS)]
            ),
            ("Rotation".to_owned(), vec![Time(0), Time(2000 * MS)]),
        ]
    );
}

#[gpui::test]
fn property_rows_panel_hangs_below_the_clip_block(cx: &mut TestAppContext) {
    let (mut project, assets) = sample();
    add_key(&mut project, IMAGE, TransformProperty::X, 250, 0.5);
    let mut ui = Ui::open(cx, project, assets);
    expand(&mut ui, IMAGE);
    ui.update(|e, _, _| {
        let layout = e.current_layout();
        let (row, start, end, count) = row_of(e, IMAGE);
        let (x0, y0, x1, y1) =
            keyframe_rows_rect(&layout, row, start, end, count).expect("the panel");
        // The panel starts at the block's bottom edge plus the gap, and is one thin row
        // per property plus padding tall.
        let block_bottom = layout.ruler_height + (row + 1) as f32 * layout.row_height - 3.0;
        assert!((y0 - (block_bottom + KEYFRAME_ROWS_GAP)).abs() < 0.001);
        let rows_height = KEYFRAME_PANEL_PAD * 2.0 + count as f32 * KEYFRAME_ROW_HEIGHT;
        assert!((y1 - y0 - rows_height).abs() < 0.001);
        // Aligned with the block's left edge, never narrower than the labels need.
        assert!((x0 - timeline::time_to_x(&layout, start).max(0.0)).abs() < 0.001);
        assert!(x1 - x0 >= KEYFRAME_ROWS_MIN_WIDTH);
        // Row centres walk down from the top padding, one row height apart.
        let first_row = keyframe_row_center_y(y0, 0);
        assert!((first_row - (y0 + KEYFRAME_PANEL_PAD + KEYFRAME_ROW_HEIGHT / 2.0)).abs() < 0.001);
        assert!((keyframe_row_center_y(y0, 1) - (first_row + KEYFRAME_ROW_HEIGHT)).abs() < 0.001);
        // A clip without keyed properties draws no panel.
        assert!(keyframe_rows_rect(&layout, row, start, end, 0).is_none());
    });
}

#[gpui::test]
fn a_property_row_diamond_hit_names_its_property(cx: &mut TestAppContext) {
    let (mut project, assets) = sample();
    add_key(&mut project, IMAGE, TransformProperty::X, 250, 0.5);
    add_key(&mut project, IMAGE, TransformProperty::Rotation, 250, 0.25);
    let mut ui = Ui::open(cx, project, assets);
    expand(&mut ui, IMAGE);
    // Both rows carry a key at 250 ms: Position X on row 0, Rotation on row 1.
    let (_, y0, ..) = panel(&ui, IMAGE);
    ui.update(|e, _, _| {
        let layout = e.current_layout();
        let x = timeline::time_to_x(&layout, Time(250 * MS));
        let position_x = e
            .hit_keyframe(&layout, x, keyframe_row_center_y(y0, 0))
            .expect("a Position X row hit");
        assert_eq!(position_x.clip_id, IMAGE);
        assert_eq!(position_x.target, Target::Transform(TransformProperty::X));
        assert_eq!(position_x.time, Time(250 * MS));
        let rotation = e
            .hit_keyframe(&layout, x, keyframe_row_center_y(y0, 1))
            .expect("a Rotation row hit");
        assert_eq!(
            rotation.target,
            Target::Transform(TransformProperty::Rotation)
        );
        assert_eq!(rotation.time, Time(250 * MS));
        // In the panel's top padding, below the block: no hit, so the panel is distinct
        // from the shared lane.
        assert!(e.hit_keyframe(&layout, x, y0 + 1.0).is_none());
        // Beside a diamond, no hit either.
        assert!(
            e.hit_keyframe(&layout, x + 30.0, keyframe_row_center_y(y0, 0))
                .is_none()
        );
    });
    // Collapsed again: the same row point hits nothing, because the panel is gone.
    ui.update(|e, _, cx| e.toggle_keyframe_rows(IMAGE, cx));
    ui.update(|e, _, _| {
        let layout = e.current_layout();
        let x = timeline::time_to_x(&layout, Time(250 * MS));
        assert!(
            e.hit_keyframe(&layout, x, keyframe_row_center_y(y0, 0))
                .is_none()
        );
    });
}

#[gpui::test]
fn clicking_a_row_diamond_selects_that_keyframe(cx: &mut TestAppContext) {
    let (mut project, assets) = sample();
    // The text clip sits on display row 0, inside the track viewport; its own keys
    // animate Opacity, so adding Position X gives it two rows.
    add_key(&mut project, TEXT, TransformProperty::X, 250, 0.5);
    let mut ui = Ui::open(cx, project, assets);
    expand(&mut ui, TEXT);
    let (_, y0, ..) = panel(&ui, TEXT);
    let (canvas_x, canvas_y) = ui.read(|e| {
        let layout = e.current_layout();
        (
            timeline::time_to_x(&layout, Time(250 * MS)),
            keyframe_row_center_y(y0, 0),
        )
    });
    ui.click(canvas_point(&ui, canvas_x, canvas_y), Modifiers::default());
    // The press lands in the expanded panel and selects the Position X key, exactly the
    // way a press on the shared lane selects a lane diamond.
    let selection = ui
        .read(|e| e.selected_keyframe.clone())
        .expect("a selected keyframe");
    assert_eq!(selection.clip_id, TEXT);
    assert_eq!(selection.target, Target::Transform(TransformProperty::X));
    assert_eq!(selection.time, Time(250 * MS));
    assert_eq!(ui.read(|e| e.selected), Some(TEXT));
}

#[gpui::test]
fn dragging_moves_only_its_own_property_row(cx: &mut TestAppContext) {
    let (mut project, assets) = sample();
    add_key(&mut project, IMAGE, TransformProperty::X, 250, 0.5);
    let mut ui = Ui::open(cx, project, assets);
    expand(&mut ui, IMAGE);
    // A mid-drag Position X key (250 ms, now at 600 ms): its row's diamond follows the
    // drag, the other property's diamonds stay put.
    ui.update(|e, _, _| {
        let (_, start, ..) = row_of(e, IMAGE);
        e.keyframe_drag = Some(KeyframeDrag {
            clip_id: IMAGE,
            target: Target::Transform(TransformProperty::X),
            clip_start: start,
            origin: Time(250 * MS),
            current: Time(600 * MS),
        });
    });
    assert_eq!(
        snapshot_rows(&mut ui),
        vec![
            ("Position X".to_owned(), vec![Time(600 * MS)]),
            ("Rotation".to_owned(), vec![Time(0), Time(2000 * MS)]),
        ]
    );
}

#[gpui::test]
fn the_disclosure_triangle_hit_band_toggles(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|e, _, cx| e.select_only(TEXT, cx));
    let (row, ..) = row(&ui, TEXT);
    let block_top = ui.read(|e| {
        let layout = e.current_layout();
        layout.ruler_height + row as f32 * layout.row_height + 3.0
    });
    ui.update(|e, _, _| {
        let layout = e.current_layout();
        // On the triangle (label row, after the kind icon): a hit.
        assert_eq!(
            e.hit_disclosure(&layout, 27.5, block_top + 11.5),
            Some(TEXT)
        );
        // Away from it: no hit, so the press keeps selecting or dragging the clip.
        assert!(e.hit_disclosure(&layout, 60.0, block_top + 11.5).is_none());
        assert!(e.hit_disclosure(&layout, 27.5, block_top + 30.0).is_none());
    });
    // A press on the triangle band really toggles the rows: the handler returns before
    // any keyframe lane hit.
    let press = canvas_point(&ui, 27.5, block_top + 11.5);
    ui.click(press, Modifiers::default());
    assert_eq!(
        ui.read(|e| e.expanded_keyframes.clone()),
        BTreeSet::from([TEXT])
    );
    ui.click(press, Modifiers::default());
    assert_eq!(ui.read(|e| e.expanded_keyframes.clone()), BTreeSet::new());
}

#[gpui::test]
fn property_labels_name_the_inspector_fields(_cx: &mut TestAppContext) {
    assert_eq!(
        keyframe_target_label(&Target::Transform(TransformProperty::X)),
        "Position X"
    );
    assert_eq!(
        keyframe_target_label(&Target::Transform(TransformProperty::Y)),
        "Position Y"
    );
    assert_eq!(
        keyframe_target_label(&Target::Transform(TransformProperty::ScaleX)),
        "Scale X"
    );
    assert_eq!(
        keyframe_target_label(&Target::Transform(TransformProperty::ScaleY)),
        "Scale Y"
    );
    assert_eq!(
        keyframe_target_label(&Target::Transform(TransformProperty::Rotation)),
        "Rotation"
    );
    assert_eq!(
        keyframe_target_label(&Target::Transform(TransformProperty::Opacity)),
        "Opacity"
    );
    assert_eq!(
        keyframe_target_label(&Target::Param("gain".to_owned())),
        "Gain"
    );
    assert_eq!(
        keyframe_target_label(&Target::Param("amplitude".to_owned())),
        "amplitude"
    );
    assert_eq!(
        keyframe_target_label(&Target::Effect {
            effect: EffectId(7),
            param: "amount".into(),
        }),
        "amount"
    );
}
