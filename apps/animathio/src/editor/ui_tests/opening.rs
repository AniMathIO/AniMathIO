//! Opening and saving projects: which result applies when reads and saves overlap, and
//! when autosave pauses for media too large to copy.

use super::helpers::dialog_ready;
use super::{BTreeMap, Command, Project, TestAppContext, Ui, config_dir};
use crate::editor::Recovery;
use crate::editor::dialogs::ReplaceProject;
use crate::editor::project_io::OpenOutcome;
use crate::editor::support::{autosave_path, read_project_with_recovery, write_project};
use animathio_core::{Asset, AssetBytes, FrameRate, Track, TrackId};
use gpui_component::WindowExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

fn fps(numerator: u32) -> FrameRate {
    FrameRate::new(numerator, 1).unwrap()
}

/// #418 review: every open goes through one coordinator, and a read applies only if it is
/// the latest open and the project did not change while it loaded.
#[gpui::test]
fn only_the_latest_open_of_an_unchanged_project_applies(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx, Project::default(), BTreeMap::new());
    let first = config_dir().join("open-order-first.amio");
    let second = config_dir().join("open-order-second.amio");
    write_project(&first, &Project::new(fps(24)), &BTreeMap::new()).unwrap();
    write_project(&second, &Project::new(fps(25)), &BTreeMap::new()).unwrap();
    ui.update(|editor, _, cx| {
        // A later open supersedes and cancels an earlier one, whichever read finishes first.
        let early = editor.begin_open(&first).unwrap();
        let late = editor.begin_open(&second).unwrap();
        assert!(early.cancel.load(Ordering::Relaxed));
        assert_eq!(
            editor.finish_open(&late, read_project_with_recovery(&second), cx),
            OpenOutcome::Opened
        );
        assert_eq!(
            editor.finish_open(&early, read_project_with_recovery(&first), cx),
            OpenOutcome::Superseded
        );
        assert_eq!(editor.path.as_deref(), Some(second.as_path()));
        assert_eq!(editor.project.frame_rate(), fps(25));

        // A new project started while a read runs discards (and cancels) that read.
        let pending = editor.begin_open(&first).unwrap();
        editor.new_project(cx);
        assert!(pending.cancel.load(Ordering::Relaxed));
        assert_eq!(
            editor.finish_open(&pending, read_project_with_recovery(&first), cx),
            OpenOutcome::Superseded
        );
        assert!(editor.path.is_none());

        // So does an edit made while it loads, and the user is told.
        let pending = editor.begin_open(&first).unwrap();
        assert!(editor.try_execute(
            &Command::AddTrack {
                track: Track::new(TrackId(77), "Edited"),
                index: 0,
            },
            cx,
        ));
        assert_eq!(
            editor.finish_open(&pending, read_project_with_recovery(&first), cx),
            OpenOutcome::Changed
        );
        assert!(editor.path.is_none());
        let error = editor.error.take().unwrap_or_default();
        assert!(error.contains("changed while it was loading"), "{error}");

        // A file a save is still writing is not opened, and a file being opened is not
        // saved over.
        editor.save_target = Some(first.clone());
        assert!(editor.begin_open(&first).is_err());
        editor.save_target = None;
        let _reading = editor.begin_open(&first).unwrap();
        editor.save_background(first.clone(), false, cx);
        assert!(!editor.save_pending);
        let error = editor.error.take().unwrap_or_default();
        assert!(error.contains("still being opened"), "{error}");
        editor.cancel_open();
    });
    for path in [first, second] {
        std::fs::remove_file(path).ok();
    }
}

/// #418 review: a save that completes after the project was replaced must not retarget the
/// new project at the saved file or mark it clean.
#[gpui::test]
fn a_save_finishing_after_a_new_project_leaves_it_alone(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx, Project::default(), BTreeMap::new());
    let path = config_dir().join("save-then-new.amio");
    ui.update(|editor, _, cx| {
        editor.save_background(path.clone(), false, cx);
        assert!(editor.save_pending);
        editor.new_project(cx);
    });
    ui.read(|editor| {
        assert!(!editor.save_pending);
        assert!(editor.save_target.is_none());
        assert!(editor.path.is_none(), "the new project kept no path");
    });
    assert!(path.exists(), "the save itself completed");
    std::fs::remove_file(path).ok();
}

/// #418 review round 3: a control `project.save` goes through the same coordinator. One
/// that finishes after a new project leaves the new project unsaved and pathless, and one
/// whose target is being opened (spelled differently) is refused.
#[gpui::test]
fn control_saves_share_the_save_coordinator(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx, Project::default(), BTreeMap::new());
    let path = config_dir().join("control-save.amio");
    ui.update(|editor, _, cx| {
        let target = editor
            .control_save_target(Some(path.clone()), true)
            .unwrap();
        let request = editor.begin_save(target, false).unwrap();
        assert!(editor.save_pending);
        assert!(editor.begin_open(&path).is_err(), "the file being saved");
        editor.new_project(cx);
        let written = write_project(&request.path, &editor.project, &BTreeMap::new());
        editor.finish_save(&request, written).unwrap();
        assert!(!editor.save_pending);
        assert!(editor.path.is_none(), "the new project kept no path");
        assert!(editor.save_target.is_none());

        // The path as the open got it, and as the control save resolves it.
        let _reading = editor.begin_open(&path).unwrap();
        let error = editor
            .handle_control_call(
                animathio_control::Call::ProjectSave {
                    path: Some(config_dir().join(".").join("control-save.amio")),
                    overwrite: true,
                },
                cx,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("still being opened"), "{error}");
        assert!(!editor.save_pending);
        editor.cancel_open();

        // With nothing open or saving, the synchronous control save works and retargets.
        let saved = editor
            .handle_control_call(
                animathio_control::Call::ProjectSave {
                    path: Some(path.clone()),
                    overwrite: true,
                },
                cx,
            )
            .unwrap();
        assert!(saved.as_str().unwrap().ends_with("control-save.amio"));
        assert!(editor.path.is_some());
        assert!(!editor.save_pending);
    });
    std::fs::remove_file(path).ok();
}

/// #565: the editor writes `.amio` archives, so a control save refuses a new `.json` file. A
/// project that already has such a name keeps saving to it.
#[gpui::test]
fn a_control_save_refuses_a_new_json_file(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx, Project::default(), BTreeMap::new());
    let path = config_dir().join("control-save.json");
    std::fs::remove_file(&path).ok();
    ui.update(|editor, _, cx| {
        let save = |path: Option<PathBuf>| animathio_control::Call::ProjectSave {
            path,
            overwrite: true,
        };
        let error = editor
            .handle_control_call(save(Some(path.clone())), cx)
            .unwrap_err()
            .to_string();
        assert!(error.contains("saves projects as .amio"), "{error}");
        assert!(!path.exists());
        assert!(editor.path.is_none());
        assert!(!editor.save_pending);

        write_project(&path, &editor.project, &BTreeMap::new()).unwrap();
        editor.path = Some(path.clone());
        editor.handle_control_call(save(None), cx).unwrap();
        editor
            .handle_control_call(save(Some(path.clone())), cx)
            .unwrap();
    });
    std::fs::remove_file(path).ok();
}

/// #418 review round 4: a symlink to a project names the same file as its real path, so an
/// open through the link and a save to the real path (in either order) refuse each other.
#[cfg(unix)]
#[gpui::test]
fn opens_and_saves_through_a_symlink_refuse_each_other(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx, Project::default(), BTreeMap::new());
    let real = config_dir().join("linked-real.amio");
    let alias = config_dir().join("linked-alias.amio");
    write_project(&real, &Project::new(fps(24)), &BTreeMap::new()).unwrap();
    std::fs::remove_file(&alias).ok();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    ui.update(|editor, _, _| {
        // Open through the link, then save to the real path.
        let _reading = editor.begin_open(&alias).unwrap();
        let error = editor
            .begin_save(real.clone(), false)
            .err()
            .unwrap_or_default();
        assert!(error.contains("still being opened"), "{error}");
        assert!(!editor.save_pending);
        editor.cancel_open();

        // Save to the real path, then open through the link.
        let saving = editor.begin_save(real.clone(), false).unwrap();
        let error = editor.begin_open(&alias).err().unwrap_or_default();
        assert!(error.contains("still being saved"), "{error}");
        editor.finish_save(&saving, Ok(())).unwrap();
    });
    for path in [alias, real] {
        std::fs::remove_file(path).ok();
    }
}

/// Autosave pauses (once telling the user) while the project holds a disk-backed sequence,
/// and runs again once it does not.
#[gpui::test]
fn autosave_pauses_for_disk_backed_media_and_resumes_without_it(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx, Project::default(), BTreeMap::new());
    let path = config_dir().join("autosave-pause.amio");
    let cache = animathio_format::AssetCache::open(config_dir().join("autosave-cache")).unwrap();
    let payload = b"AMSEQ001 stands in for a sequence".to_vec();
    let on_disk = cache.store(&payload[..], 1024, None).unwrap();
    assert!(on_disk.in_memory().is_none());
    let id = on_disk.id();
    ui.update(|editor, _, cx| {
        Command::AddAsset {
            id: id.clone(),
            asset: Asset {
                name: "frames".into(),
                media_type: "video/x-animathio-sequence".into(),
            },
        }
        .apply(&mut editor.project)
        .unwrap();
        Arc::make_mut(&mut editor.assets).insert(id.clone(), on_disk.clone());
        editor.path = Some(path.clone());
        editor.dirty = true;
        editor.preferences.autosave_seconds = 1;
        let notices = editor.notices.len();
        let due = || Instant::now().checked_sub(Duration::from_secs(5)).unwrap();

        editor.last_autosave = due();
        editor.autosave_tick(cx);
        assert!(editor.autosave_too_large());
        assert!(!editor.save_pending, "paused");
        assert_eq!(editor.notices.len(), notices + 1, "the user is told once");
        editor.last_autosave = due();
        editor.autosave_tick(cx);
        assert!(!editor.save_pending);
        assert_eq!(editor.notices.len(), notices + 1);

        // The same bytes held in memory: small enough to autosave again.
        Arc::make_mut(&mut editor.assets).insert(id.clone(), AssetBytes::from(payload.clone()));
        assert!(!editor.autosave_too_large());
        editor.last_autosave = due();
        editor.autosave_tick(cx);
        assert!(editor.save_pending, "resumed");
    });
    ui.read(|editor| assert!(!editor.save_pending));
    let autosave = autosave_path(&path);
    assert!(autosave.exists());
    std::fs::remove_file(autosave).ok();
    std::fs::remove_dir_all(config_dir().join("autosave-cache")).ok();
}

/// A saved project at 24 fps with an autosave at 25 fps that is a minute newer.
fn saved_with_autosave(name: &str) -> (PathBuf, PathBuf) {
    let path = config_dir().join(name);
    let autosave = autosave_path(&path);
    write_project(&path, &Project::new(fps(24)), &BTreeMap::new()).unwrap();
    write_project(&autosave, &Project::new(fps(25)), &BTreeMap::new()).unwrap();
    make_older(&path);
    (path, autosave)
}

fn make_older(path: &Path) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
}

fn remove(paths: [PathBuf; 2]) {
    for path in paths {
        std::fs::remove_file(path).ok();
    }
}

fn click(ui: &mut Ui, selector: &'static str) {
    let bounds = ui
        .cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    ui.click(bounds.center(), gpui::Modifiers::default());
    dialog_ready(ui);
}

/// A newer autosave is a question, not a decision: nothing opens until the user chooses, and
/// each answer opens its version. The autosave stays until the changes are saved.
#[gpui::test]
fn a_newer_autosave_asks_which_version_to_open(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx, Project::default(), BTreeMap::new());
    let (path, autosave) = saved_with_autosave("autosave-asks.amio");

    ui.update(|editor, window, cx| editor.open_path(&path, window, cx));
    dialog_ready(&mut ui);
    assert!(ui.cx.update(WindowExt::has_active_dialog));
    assert!(ui.read(|editor| editor.path.is_none()));
    click(&mut ui, "dialog-open-saved");
    ui.read(|editor| {
        assert_eq!(editor.path.as_deref(), Some(path.as_path()));
        assert_eq!(editor.project.frame_rate(), fps(24));
        assert!(!editor.dirty);
    });
    assert!(autosave.exists(), "nothing was saved or discarded yet");

    ui.update(|editor, window, cx| editor.open_path(&path, window, cx));
    dialog_ready(&mut ui);
    click(&mut ui, "dialog-apply");
    ui.read(|editor| {
        assert_eq!(editor.project.frame_rate(), fps(25));
        assert!(editor.dirty, "recovered changes are unsaved");
    });
    assert!(autosave.exists());

    // Saving them makes the autosave obsolete, and the next open asks nothing.
    ui.update(|editor, _, cx| editor.save_background(path.clone(), false, cx));
    assert!(!autosave.exists());
    ui.update(|editor, window, cx| editor.open_path(&path, window, cx));
    ui.read(|editor| {
        assert_eq!(editor.project.frame_rate(), fps(25));
        assert!(!editor.dirty);
    });
    remove([path, autosave]);
}

/// Discarded changes do not come back: the confirmation deletes the autosave this session
/// wrote, one still being written included, but not one another window has written since.
#[gpui::test]
fn discarding_changes_deletes_their_autosave(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx, Project::default(), BTreeMap::new());
    let path = config_dir().join("autosave-discard.amio");
    let autosave = autosave_path(&path);
    write_project(&path, &Project::new(fps(24)), &BTreeMap::new()).unwrap();
    let edit_and_autosave = |ui: &mut Ui| {
        ui.update(|editor, _, cx| {
            assert!(editor.try_open_path(&path, cx));
            editor.dirty = true;
            editor.save_background(autosave.clone(), true, cx);
        });
        assert!(autosave.exists());
    };

    edit_and_autosave(&mut ui);
    ui.update(|editor, window, cx| editor.replace_project(ReplaceProject::New, window, cx));
    dialog_ready(&mut ui);
    assert!(autosave.exists(), "not discarded before the user says so");
    click(&mut ui, "dialog-apply");
    assert!(ui.read(|editor| editor.path.is_none()));
    assert!(!autosave.exists());

    ui.update(|editor, _, cx| {
        assert!(editor.try_open_path(&path, cx));
        editor.dirty = true;
        editor.save_background(autosave.clone(), true, cx);
        editor.discard_autosave();
    });
    assert!(!autosave.exists(), "an autosave finishing later");

    edit_and_autosave(&mut ui);
    write_project(&autosave, &two_tracks(), &BTreeMap::new()).unwrap();
    ui.update(|editor, _, _| editor.discard_autosave());
    assert!(autosave.exists(), "written by another window");
    remove([path, autosave]);
}

fn two_tracks() -> Project {
    let mut project = Project::new(fps(25));
    for index in 0..2 {
        Command::AddTrack {
            track: Track::new(TrackId(index as u64 + 1), "Track"),
            index,
        }
        .apply(&mut project)
        .unwrap();
    }
    project
}

/// A damaged autosave never blocks the saved project, and the next autosave does not replace
/// it: it may hold the only copy of unsaved work.
#[gpui::test]
fn an_unreadable_autosave_opens_the_saved_version(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx, Project::default(), BTreeMap::new());
    let (path, autosave) = saved_with_autosave("autosave-damaged.amio");
    std::fs::write(&autosave, b"not a project").unwrap();
    let (project, _, recovery) = read_project_with_recovery(&path).unwrap();
    assert_eq!(project.frame_rate(), fps(24));
    assert!(matches!(recovery, Recovery::Unreadable(_)));

    ui.update(|editor, _, cx| {
        // The first open may add a notice of its own about the asset cache.
        editor.cache_notice_shown = true;
        editor.notices.clear();
        assert!(editor.try_open_path(&path, cx));
        assert_eq!(editor.notices.len(), 1, "the user is told");
        assert_eq!(editor.path.as_deref(), Some(path.as_path()));
        assert_eq!(editor.project.frame_rate(), fps(24));
        assert!(!editor.dirty);
    });
    // Neither an autosave nor a save touches the unreadable file.
    let kept = config_dir().join("autosave-damaged.amio.autosave.1");
    ui.update(|editor, _, cx| {
        editor.dirty = true;
        editor.save_background(autosave.clone(), true, cx);
    });
    assert!(autosave.exists());
    ui.update(|editor, _, cx| editor.save_background(path.clone(), false, cx));
    assert!(!autosave.exists());
    assert_eq!(std::fs::read(&kept).unwrap(), b"not a project");
    std::fs::remove_file(kept).unwrap();

    // With no saved file there is nothing to fall back to.
    std::fs::remove_file(&path).unwrap();
    assert!(read_project_with_recovery(&path).is_err());
    remove([path, autosave]);
}

/// The autosave of a project only its owner can read is as private.
#[cfg(unix)]
#[gpui::test]
fn an_autosave_has_the_permissions_of_its_project(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let mut ui = Ui::open(cx, Project::default(), BTreeMap::new());
    let path = config_dir().join("autosave-private.amio");
    let autosave = autosave_path(&path);
    write_project(&path, &Project::new(fps(24)), &BTreeMap::new()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    ui.update(|editor, _, cx| {
        assert!(editor.try_open_path(&path, cx));
        editor.dirty = true;
        editor.save_background(autosave.clone(), true, cx);
    });
    let mode = std::fs::metadata(&autosave).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    remove([path, autosave]);
}
