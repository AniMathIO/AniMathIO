//! Project settings, Preferences and dialog validation.

use super::fixtures::{sample, voice_and_music};
use super::helpers::{dialog_ready, edit_dialog_field, last_error};
use super::{ClipId, Command, Editor, TestAppContext, Ui};
use crate::editor::actions::{NewProject, Undo};
use crate::editor::dialogs::ReplaceProject;
use crate::editor::support::project_size;
use gpui_component::WindowExt;

#[gpui::test]
fn enter_on_cancel_preserves_unsaved_project_for_new_and_quit(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|editor, _, _| editor.dirty = true);
    let before = ui.read(|editor| editor.project.clone());

    ui.dispatch(NewProject);
    dialog_ready(&mut ui);
    assert!(ui.cx.update(WindowExt::has_active_dialog));
    ui.press("enter");
    dialog_ready(&mut ui);
    assert!(!ui.cx.update(WindowExt::has_active_dialog));
    ui.read(|editor| {
        assert!(editor.dirty);
        assert_eq!(editor.project, before);
    });

    ui.update(|editor, window, cx| editor.replace_project(ReplaceProject::CloseWindow, window, cx));
    dialog_ready(&mut ui);
    assert!(ui.cx.update(WindowExt::has_active_dialog));
    ui.press("enter");
    dialog_ready(&mut ui);
    assert!(!ui.cx.update(WindowExt::has_active_dialog));
    ui.read(|editor| {
        assert!(editor.dirty);
        assert_eq!(editor.project, before);
    });
}

/// Typing in a multi-line field previews its edit without a history entry until the field
/// loses the focus. Replacing the project or closing the window must still ask.
#[gpui::test]
fn text_still_being_typed_is_an_unsaved_change(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    let type_text = |ui: &mut Ui| {
        ui.update(|editor, _, cx| {
            editor.dirty = false;
            let command = Command::SetSettings {
                width: editor.project.width(),
                height: editor.project.height(),
                frame_rate: editor.project.frame_rate(),
                background: [1, 2, 3, 255],
                duration: editor.project.duration(),
            };
            editor.preview_live(command, cx);
            assert!(!editor.dirty);
        });
    };

    type_text(&mut ui);
    ui.dispatch(NewProject);
    dialog_ready(&mut ui);
    assert!(ui.cx.update(WindowExt::has_active_dialog));
    ui.press("enter");
    dialog_ready(&mut ui);

    type_text(&mut ui);
    assert!(!ui.cx.simulate_close(), "the window stays open");
    dialog_ready(&mut ui);
    assert!(ui.cx.update(WindowExt::has_active_dialog));
    ui.read(|editor| {
        assert!(editor.dirty);
        assert_eq!(editor.project.background(), [1, 2, 3, 255]);
    });
}

/// Closing the window during an export asks, and on confirmation waits until the worker has
/// stopped (and removed its temporary file).
#[gpui::test]
fn closing_during_an_export_asks_and_waits_for_it_to_stop(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project.clone(), assets);
    let (worker, result) = std::sync::mpsc::channel();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let task = crate::export_worker::ExportTask {
        cancel: cancel.clone(),
        completed: std::sync::Arc::default(),
        total: std::sync::Arc::default(),
        result,
    };
    let cancelled = || cancel.load(std::sync::atomic::Ordering::Relaxed);
    let spec = crate::export_queue::JobSpec {
        project,
        assets: std::sync::Arc::default(),
        params: animathio_control::ExportParams {
            output: super::config_dir().join("close-during-export.mp4"),
            from: animathio_core::Time(0),
            to: None,
            settings: animathio_export::Settings::default(),
            overwrite: false,
        },
        summary: "1080p".into(),
    };
    ui.update(|editor, _, _| {
        assert!(!editor.dirty);
        editor.export_queue.adopt_running(&spec, task);
    });

    assert!(!ui.cx.simulate_close(), "the window stays open");
    dialog_ready(&mut ui);
    assert!(ui.cx.update(WindowExt::has_active_dialog));
    ui.press("enter");
    dialog_ready(&mut ui);
    assert!(!cancelled(), "Cancel keeps the export running");

    assert!(!ui.cx.simulate_close());
    dialog_ready(&mut ui);
    let quit = ui.cx.debug_bounds("dialog-apply").unwrap();
    ui.click(quit.center(), gpui::Modifiers::default());
    assert!(cancelled());
    assert_eq!(ui.cx.windows().len(), 1, "the worker is still stopping");
    worker.send(Err("cancelled".into())).unwrap();
    ui.advance_clock(std::time::Duration::from_millis(100));
    assert_eq!(ui.cx.windows().len(), 0);
}

#[gpui::test]
fn preferences_enter_saves_and_invalid_input_keeps_the_dialog_open(cx: &mut TestAppContext) {
    let _preferences = super::preferences_lock();
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    let original = ui.read(|editor| editor.preferences.clone());
    let edit_autosave = |ui: &mut Ui, text: &str| {
        let bounds = ui
            .cx
            .debug_bounds("preferences-autosave")
            .unwrap_or_else(|| panic!("Autosave input missing before entering {text}"));
        ui.click(bounds.center(), gpui::Modifiers::default());
        ui.press("secondary-a");
        ui.cx.simulate_input(text);
    };
    ui.update(Editor::open_preferences);
    ui.advance_clock(std::time::Duration::from_millis(400));
    edit_autosave(&mut ui, "17");
    ui.press("enter");
    ui.advance_clock(std::time::Duration::from_millis(400));
    assert_eq!(ui.read(|editor| editor.preferences.autosave_seconds), 17);
    assert_eq!(crate::preferences::Preferences::load().autosave_seconds, 17);
    assert!(ui.cx.debug_bounds("preferences-autosave").is_none());

    ui.update(Editor::open_preferences);
    ui.advance_clock(std::time::Duration::from_millis(400));
    edit_autosave(&mut ui, "-1");
    ui.press("enter");
    assert_eq!(ui.read(|editor| editor.preferences.autosave_seconds), 17);
    assert!(ui.cx.debug_bounds("preferences-autosave").is_some());
    edit_autosave(&mut ui, "23");
    let save = ui.cx.debug_bounds("dialog-apply").unwrap();
    ui.click(save.center(), gpui::Modifiers::default());
    assert_eq!(ui.read(|editor| editor.preferences.autosave_seconds), 23);
    assert_eq!(crate::preferences::Preferences::load().autosave_seconds, 23);
    original.save().unwrap();
}

#[gpui::test]
fn browsed_export_folder_keeps_tabs_until_the_field_is_edited(cx: &mut TestAppContext) {
    let _preferences = super::preferences_lock();
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    let original = ui.read(|editor| editor.preferences.clone());
    let dir = tempfile::tempdir().unwrap();
    let picked = dir.path().join("takes\t2026");
    let typed = dir.path().join("takes2026");
    ui.update(|editor, window, cx| {
        let picked = picked.clone();
        editor.open_preferences_with_picker(window, cx, move |_| Some(picked.clone()));
    });
    dialog_ready(&mut ui);
    let browse = ui
        .cx
        .debug_bounds("preferences-export-folder-browse")
        .unwrap();
    ui.click(browse.center(), gpui::Modifiers::default());
    ui.press("enter");
    dialog_ready(&mut ui);
    assert!(!ui.cx.update(WindowExt::has_active_dialog));
    assert_eq!(
        crate::preferences::Preferences::load().export_folder,
        picked
    );

    // Saving Preferences again preserves the saved path as well as a fresh pick.
    for (edit_path, expected) in [(false, &picked), (true, &typed)] {
        ui.update(Editor::open_preferences);
        dialog_ready(&mut ui);
        if edit_path {
            edit_dialog_field(
                &mut ui,
                "preferences-export-folder",
                typed.to_str().unwrap(),
            );
        }
        ui.press("enter");
        dialog_ready(&mut ui);
        assert!(!ui.cx.update(WindowExt::has_active_dialog));
        ui.read(|editor| assert_eq!(&editor.preferences.export_folder, expected));
        assert_eq!(
            &crate::preferences::Preferences::load().export_folder,
            expected
        );
    }
    original.save().unwrap();
}

#[gpui::test]
fn project_settings_dialog_enter_validates_applies_and_escape_cancels(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let before = project.clone();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(Editor::open_settings);
    dialog_ready(&mut ui);
    edit_dialog_field(&mut ui, "project-width", "0");
    ui.press("enter");
    assert_eq!(ui.read(|e| e.project.clone()), before);
    assert!(
        ui.cx.update(WindowExt::has_active_dialog),
        "project settings unexpectedly closed"
    );
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds("project-width").is_some());
    assert!(ui.cx.debug_bounds("dialog-validation-error").is_some());
    edit_dialog_field(&mut ui, "project-width", "1280");
    ui.press("enter");
    dialog_ready(&mut ui);
    assert_eq!(ui.read(|e| e.project.width()), 1280);
    assert!(ui.cx.debug_bounds("project-width").is_none());
    ui.dispatch(Undo);
    assert_eq!(ui.read(|e| e.project.clone()), before);
    ui.update(Editor::open_settings);
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds("dialog-validation-error").is_none());
    edit_dialog_field(&mut ui, "project-width", "1440");
    ui.press("escape");
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds("project-width").is_none());
    assert_eq!(ui.read(|e| e.project.clone()), before);
    ui.update(Editor::open_settings);
    dialog_ready(&mut ui);
    edit_dialog_field(&mut ui, "project-width", "960");
    let apply = ui.cx.debug_bounds("dialog-apply").unwrap();
    ui.click(apply.center(), gpui::Modifiers::default());
    assert_eq!(ui.read(|e| e.project.width()), 960);

    let applied = ui.read(|e| e.project.clone());
    ui.update(Editor::open_settings);
    dialog_ready(&mut ui);
    ui.press("enter");
    dialog_ready(&mut ui);
    assert!(!ui.cx.update(WindowExt::has_active_dialog));
    assert_eq!(ui.read(|e| e.project.clone()), applied);
}

#[gpui::test]
fn editing_either_canvas_dimension_switches_a_size_preset_to_custom(cx: &mut TestAppContext) {
    let (mut project, assets) = sample();
    Command::SetSettings {
        width: 1920,
        height: 1080,
        frame_rate: animathio_core::FrameRate::new(30, 1).unwrap(),
        background: project.background(),
        duration: project.duration(),
    }
    .apply(&mut project)
    .unwrap();
    let mut ui = Ui::open(cx, project, assets);
    for (field, value, expected) in [
        ("project-width", "1280", (1280, 2160)),
        ("project-height", "720", (3840, 720)),
    ] {
        ui.update(Editor::open_settings);
        dialog_ready(&mut ui);
        let preset = ui
            .cx
            .debug_bounds("project-size-preset")
            .expect("preset control");
        ui.click(preset.center(), gpui::Modifiers::default());
        ui.press("down enter");
        assert!(
            ui.cx
                .debug_bounds("project-size-preset-4K 3840x2160 30fps")
                .is_some()
        );

        edit_dialog_field(&mut ui, field, value);
        assert!(ui.cx.debug_bounds("project-size-preset-Custom").is_some());
        ui.press("enter");
        dialog_ready(&mut ui);
        assert_eq!(ui.read(|e| project_size(&e.project)), expected);
        ui.dispatch(Undo);
    }
}

#[gpui::test]
fn invalid_export_and_named_preset_dialogs_stay_open_on_enter(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let before = project.clone();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(Editor::open_export_dialog);
    dialog_ready(&mut ui);
    edit_dialog_field(&mut ui, "export-output", "");
    ui.press("enter");
    assert!(
        ui.cx.update(WindowExt::has_active_dialog),
        "export unexpectedly closed"
    );
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds("export-output").is_some());
    assert!(ui.cx.debug_bounds("dialog-validation-error").is_some());
    ui.press("escape");
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds("export-output").is_none());
    ui.update(Editor::open_save_caption_preset);
    dialog_ready(&mut ui);
    edit_dialog_field(&mut ui, "caption-preset-name", "  ");
    ui.press("enter");
    assert!(ui.cx.debug_bounds("caption-preset-name").is_some());
    edit_dialog_field(&mut ui, "caption-preset-name", "UI keyboard preset");
    ui.press("enter");
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds("caption-preset-name").is_none());
    assert!(ui.read(|e| {
        e.caption_presets
            .iter()
            .any(|p| p.name == "UI keyboard preset")
    }));
    ui.update(|_, window, cx| Editor::save_template_dialog(window, cx));
    ui.settle();
    dialog_ready(&mut ui);
    edit_dialog_field(&mut ui, "template-name", "");
    ui.press("enter");
    assert!(ui.cx.debug_bounds("template-name").is_some());
    assert!(ui.cx.debug_bounds("dialog-validation-error").is_some());
    ui.press("escape");
    dialog_ready(&mut ui);
    assert_eq!(ui.read(|e| e.project.clone()), before);
}

#[gpui::test]
fn fill_template_applies_with_enter_from_the_placeholder_field(cx: &mut TestAppContext) {
    let template = animathio_control::project_templates().unwrap().remove(0);
    let id = template.manifest.placeholders[0].clip;
    let selector = Box::leak(format!("placeholder-text-{}", id.0).into_boxed_str());
    let mut ui = Ui::open(cx, template.project.clone(), template.assets.clone());
    ui.update(|_, window, cx| Editor::fill_template_dialog(template, window, cx));
    dialog_ready(&mut ui);
    let replacement = "Replacement from Enter";
    edit_dialog_field(&mut ui, selector, replacement);
    ui.press("enter");
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds(selector).is_none());
    assert_eq!(
        ui.read(|e| e.find_clip(id).unwrap().params.get("text").cloned()),
        Some(animathio_core::ParamValue::String(replacement.to_owned()))
    );
}

#[gpui::test]
fn enter_cancels_the_dialog_when_the_subtitle_engine_is_unavailable(cx: &mut TestAppContext) {
    if animathio_transcribe::engine_available() {
        return;
    }
    let (project, assets) = voice_and_music();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(Editor::open_subtitles_dialog);
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds("dialog-0").is_some());
    ui.press("enter");
    dialog_ready(&mut ui);
    assert!(ui.read(|e| e.subtitle_job.is_none()));
    assert!(ui.cx.debug_bounds("dialog-0").is_none());
}

#[gpui::test]
fn preferences_save_and_every_group_fit_at_720p(cx: &mut TestAppContext) {
    let _preferences = super::preferences_lock();
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.cx
        .simulate_resize(gpui::size(gpui::px(1280.), gpui::px(720.)));
    ui.settle();
    ui.update(Editor::open_preferences);
    ui.advance_clock(std::time::Duration::from_millis(400));
    for selector in [
        "preferences-autosave",
        "preferences-density-compact",
        "preferences-renderer-gpu",
        "preferences-reduce-motion",
        "preferences-check-updates",
        "preferences-community-plugins",
        "dialog-apply",
    ] {
        let bounds = ui
            .cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is rendered"));
        assert!(bounds.top() >= gpui::px(0.), "{selector}: {bounds:?}");
        assert!(bounds.bottom() <= gpui::px(720.), "{selector}: {bounds:?}");
    }
    // Two-state settings are switches and segmented controls, not selects.
    let motion = ui.read(|e| e.preferences.reduce_motion);
    let switch = ui.cx.debug_bounds("preferences-reduce-motion").unwrap();
    ui.click(
        gpui::point(switch.right() - gpui::px(16.), switch.center().y),
        gpui::Modifiers::default(),
    );
    let save = ui.cx.debug_bounds("dialog-apply").unwrap();
    ui.click(save.center(), gpui::Modifiers::default());
    ui.advance_clock(std::time::Duration::from_millis(400));
    assert_ne!(
        ui.read(|e| e.preferences.reduce_motion),
        motion,
        "the switch changed the setting"
    );
    // Put the shared test config back.
    ui.update(|e, _, cx| {
        let mut restored = e.preferences.clone();
        restored.reduce_motion = motion;
        restored.save().unwrap();
        e.preferences = restored;
        cx.set_reduce_motion(motion);
    });
}

#[gpui::test]
fn numbers_that_are_not_numbers_say_what_to_type(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|editor, _, cx| {
        editor.commit_input_value(
            crate::editor::InputTarget::PluginNumber {
                id: ClipId(1),
                name: "size".into(),
            },
            "-".into(),
            cx,
        );
    });
    let error = last_error(&ui);
    assert!(error.starts_with("That is not a number"), "{error}");
    assert!(error.contains("unchanged"), "{error}");
}
