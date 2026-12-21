//! Export submission and validation.

use super::fixtures::sample;
use super::helpers::{dialog_ready, edit_dialog_field, last_error};
use super::{BTreeMap, Editor, Project, TestAppContext, Time, Ui};
use gpui_component::WindowExt;

#[gpui::test]
fn export_shortcut_then_enter_starts_export_with_current_settings(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(|editor, _, _| editor.preferences.export_folder = dir.path().to_owned());

    ui.press("secondary-m");
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds("export-now").is_some());
    ui.press("enter");
    assert!(!ui.cx.update(WindowExt::has_active_dialog));
    ui.read(|editor| {
        let [job] = editor.export_queue.jobs() else {
            panic!("expected one export");
        };
        assert_eq!(job.output, dir.path().join("video.mp4"));
        assert!(job.summary.starts_with("Project settings, "));
        assert_ne!(job.state, crate::export_queue::JobState::Queued);
    });
}

#[gpui::test]
fn enter_on_overwrite_cancel_keeps_the_existing_export(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("existing.mp4");
    let original = b"existing export";
    std::fs::write(&output, original).unwrap();
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(Editor::open_export_dialog);
    dialog_ready(&mut ui);
    edit_dialog_field(&mut ui, "export-output", output.to_str().unwrap());
    ui.press("enter");
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds("overwrite-path").is_some());
    assert!(ui.read(|editor| editor.pending_export.is_some()));

    ui.press("enter");
    dialog_ready(&mut ui);
    assert!(!ui.cx.update(WindowExt::has_active_dialog));
    ui.read(|editor| {
        assert!(editor.pending_export.is_none());
        assert!(editor.export_queue.is_empty());
    });
    assert_eq!(std::fs::read(output).unwrap(), original);
}

// Windows does not allow tabs in file names.
#[cfg(unix)]
#[gpui::test]
fn browsed_export_file_keeps_tabs_until_the_field_is_edited(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let picked = dir.path().join("takes\t2026/video.mp4");
    let webm = picked.with_extension("webm");
    let typed = dir.path().join("takes2026/video.mp4");
    for path in [&picked, &webm, &typed] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"existing export").unwrap();
    }

    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    for (switch_format, edit_path, expected) in [
        (false, false, &picked),
        (true, false, &webm),
        (false, true, &typed),
    ] {
        ui.update(|editor, window, cx| {
            let picked = picked.clone();
            editor.open_export_dialog_with_picker(window, cx, move |_| Some(picked.clone()));
        });
        dialog_ready(&mut ui);
        let browse = ui.cx.debug_bounds("export-browse").unwrap();
        ui.click(browse.center(), gpui::Modifiers::default());
        // Deleting at the end makes no change and must keep the original path.
        let output = ui.cx.debug_bounds("export-output").unwrap();
        ui.click(output.center(), gpui::Modifiers::default());
        ui.press("end delete");
        if switch_format {
            let format = ui.cx.debug_bounds("export-format-webm").unwrap();
            ui.click(format.center(), gpui::Modifiers::default());
            // Enter activates a focused format button, so submit from the path field.
            let output = ui.cx.debug_bounds("export-output").unwrap();
            ui.click(output.center(), gpui::Modifiers::default());
        }
        if edit_path {
            // This is the same text displayed by the single-line input after Browse.
            edit_dialog_field(&mut ui, "export-output", typed.to_str().unwrap());
        }
        ui.press("enter");
        dialog_ready(&mut ui);
        ui.read(|editor| {
            let (spec, _) = editor
                .pending_export
                .as_ref()
                .expect("overwrite confirmation for the selected output");
            assert_eq!(&spec.params.output, expected);
        });
        ui.press("enter"); // Confirming the focused Cancel button leaves the file alone.
        dialog_ready(&mut ui);
        assert!(!ui.cx.update(WindowExt::has_active_dialog));
    }
}

#[gpui::test]
fn export_dialog_refuses_the_open_project_file(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    let dir = tempfile::tempdir().unwrap();
    let project_file = dir.path().join("project.amio");
    std::fs::write(&project_file, b"x").unwrap();
    ui.update(|editor, _window, _cx| editor.path = Some(project_file.clone()));
    // The dialog path and the control-bridge path must both refuse.
    let submitted = ui.update(|editor, _window, cx| {
        editor.submit_export(
            None,
            animathio_export::Format::Mp4,
            "Whole project",
            None,
            None,
            project_file.clone(),
            false,
            cx,
        )
    });
    assert!(matches!(
        submitted,
        crate::editor::dialogs::Submitted::Invalid
    ));
    // The editor turns dialog errors into a toast on the next render, which
    // keeps the message in `last_error` (the transient `error` is taken).
    assert!(ui.read(|editor| {
        editor
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("the output path is the open project file"))
    }));
    assert!(
        ui.read(|editor| !editor.export_queue.is_busy()),
        "nothing queued"
    );
    assert_eq!(
        std::fs::read(&project_file).unwrap(),
        b"x",
        "project untouched"
    );
    ui.update(|editor, _window, _cx| {
        assert!(editor.control_export_allowed(&project_file).is_err());
        // Any other destination is fine, including next to the project.
        assert!(
            editor
                .control_export_allowed(&dir.path().join("out.mp4"))
                .is_ok()
        );
    });
}

#[gpui::test]
fn export_dialog_still_queues_other_paths_while_a_project_is_open(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    let dir = tempfile::tempdir().unwrap();
    let project_file = dir.path().join("project.amio");
    std::fs::write(&project_file, b"x").unwrap();
    ui.update(|editor, _window, _cx| editor.path = Some(project_file.clone()));
    let submitted = ui.update(|editor, _window, cx| {
        editor.submit_export(
            None,
            animathio_export::Format::Mp4,
            "Whole project",
            None,
            None,
            dir.path().join("out.mp4"),
            false,
            cx,
        )
    });
    assert!(
        matches!(submitted, crate::editor::dialogs::Submitted::Queued),
        "exporting next to the project must still work"
    );
    assert_eq!(
        std::fs::read(&project_file).unwrap(),
        b"x",
        "project untouched"
    );
}

#[gpui::test]
fn export_explains_an_empty_project_and_a_bad_range(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx, Project::default(), BTreeMap::new());
    ui.update(Editor::open_export_dialog);
    assert!(last_error(&ui).starts_with("Nothing to export yet"));

    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    let out = super::config_dir().join("usability-export.mp4");
    let outcome = ui.update(|editor, _, cx| {
        editor.submit_export(
            None,
            animathio_export::Format::Mp4,
            "Custom",
            Some(Time(10)),
            Some(Time(5)),
            out.clone(),
            false,
            cx,
        )
    });
    assert!(matches!(
        outcome,
        crate::editor::dialogs::Submitted::Invalid
    ));
    let error = last_error(&ui);
    assert!(error.contains("HH:MM:SS:FF"), "custom range hint: {error}");
}

#[gpui::test]
fn export_range_segmented_toggles_custom_timecode_inputs(cx: &mut TestAppContext) {
    let (project, assets) = sample();
    let mut ui = Ui::open(cx, project, assets);
    ui.update(Editor::open_export_dialog);
    dialog_ready(&mut ui);

    assert!(ui.cx.debug_bounds("export-range-select").is_some());
    assert!(ui.cx.debug_bounds("export-custom-start").is_none());
    assert!(ui.cx.debug_bounds("export-custom-end").is_none());

    let custom = ui
        .cx
        .debug_bounds("export-range-custom")
        .expect("Custom range segment");
    ui.click(custom.center(), gpui::Modifiers::default());
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds("export-custom-start").is_some());
    assert!(ui.cx.debug_bounds("export-custom-end").is_some());

    let whole = ui
        .cx
        .debug_bounds("export-range-project")
        .expect("Whole project range segment");
    ui.click(whole.center(), gpui::Modifiers::default());
    dialog_ready(&mut ui);
    assert!(ui.cx.debug_bounds("export-custom-start").is_none());
}
