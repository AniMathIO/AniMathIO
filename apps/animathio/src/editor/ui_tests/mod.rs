//! Window-level UI tests: the real [`Editor`] view in a headless gpui window.
//!
//! `gpui::test` runs on gpui's test platform (no display, no GPU, no audio device), so these run
//! in plain `cargo test` on Linux and Windows. [`Ui::open`] builds the editor on a headless
//! [`EditorEnv`] (null audio sink, CPU preview, built plugins or none, private config
//! directory), mounts it in a `Root` like `main` does, and returns a handle that dispatches
//! actions, drives the editor and reads its state. Assert on the project model and on view state
//! (`marker_panel`, `autocut_review`, `selected`, ...), not on pixels.
//!
//! ```ignore
//! #[gpui::test]
//! fn markers(cx: &mut TestAppContext) {
//!     let mut ui = Ui::open(cx, project, assets);
//!     ui.dispatch(actions::AddMarker);
//!     assert_eq!(ui.read(|e| e.project.markers().len()), 1);
//! }
//! ```
//!
//! Plugin-backed scenarios call [`require_plugins`] and skip when `scripts/build-plugins.sh`
//! has not produced `target/plugins` (CI always builds it first).

use animathio_core::AssetMap;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::OnceLock;

use gpui::{Action, TestAppContext, VisualTestContext};

use super::*;

/// Serializes the scenarios that save `preferences.json`. Preferences resolve their file through
/// the process-wide config directory, so two such scenarios running in parallel would read each
/// other's writes.
pub(super) fn preferences_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
use crate::editor_env::{PluginSource, built_plugins_dir};

mod analysis;
mod assist;
mod audio;
mod captions;
mod dialogs;
mod effects;
mod export;
mod fixtures;
mod helpers;
mod keyframe_rows;
mod keymap;
mod launcher;
mod library;
mod markers;
mod math;
mod opening;
mod polish_audio;
mod polish_inspector;
mod polish_p1;
mod polish_plugins;
mod polish_retime;
mod polish_timeline;
mod polish_tool_panels;
mod quick_edit;
mod recording;
mod timeline;
mod workspace;

/// A private config directory (settings, recent files, plugin cache), wiped once per process, so
/// tests never read or write the user's real settings.
fn config_dir() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/ui-test-config")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create ui-test config dir");
        dir
    })
    .clone()
}

/// The headless environment: the built first-party plugins when present, else no plugins.
pub(super) fn test_env() -> EditorEnv {
    let plugins = built_plugins_dir().map_or(PluginSource::None, PluginSource::Dir);
    EditorEnv::headless(plugins, config_dir())
}

/// An editor with its own on-disk settings for workflows that persist view state.
fn private_env(name: &str) -> EditorEnv {
    let mut env = test_env();
    let dir = config_dir().join(name);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => panic!("clear private config dir: {err}"),
    }
    std::fs::create_dir_all(&dir).expect("private config dir");
    env.config_dir = Some(dir);
    env
}

/// Whether plugin-backed scenarios can run; logs why not.
pub(super) fn require_plugins(test: &str) -> bool {
    let ok = built_plugins_dir().is_some();
    if !ok {
        eprintln!("skipping {test}: run scripts/build-plugins.sh to build target/plugins");
    }
    ok
}

/// A running editor window plus the context that drives it.
pub(super) struct Ui {
    pub(super) editor: Entity<Editor>,
    pub(super) cx: &'static mut VisualTestContext,
}

impl Ui {
    /// Open the editor on `project` in a fresh headless window.
    pub(super) fn open(cx: &mut TestAppContext, project: Project, assets: AssetMap) -> Self {
        Self::open_with_env(cx, project, assets, test_env())
    }

    /// [`Ui::open`] on an explicit environment (for example with a mocked AI assist client).
    pub(super) fn open_with_env(
        cx: &mut TestAppContext,
        project: Project,
        assets: AssetMap,
        env: EditorEnv,
    ) -> Self {
        Self::open_sized(cx, project, assets, env, None)
    }

    /// Like [`Self::open_with_env`], but the window is resized to `window_size` before the
    /// editor draws its first frame.
    pub(super) fn open_sized(
        cx: &mut TestAppContext,
        project: Project,
        assets: AssetMap,
        env: EditorEnv,
        window_size: Option<gpui::Size<gpui::Pixels>>,
    ) -> Self {
        cx.update(|cx| {
            crate::style::init_components(cx);
            crate::style::install_theme(cx, true, true);
            actions::init(cx);
        });
        let slot: Rc<RefCell<Option<Entity<Editor>>>> = Rc::default();
        let capture = slot.clone();
        // Opened at `window_size` (the test display's size by default), so the very first frame
        // already sees it.
        let build = move |window: &mut gpui::Window,
                          cx: &mut gpui::Context<gpui_component::Root>| {
            let editor = cx.new(|cx| {
                Editor::with_env(cx, window, project, assets, None, false, None, false, env)
            });
            *capture.borrow_mut() = Some(editor.clone());
            gpui_component::Root::new(editor, window, cx)
        };
        let window = if let Some(window_size) = window_size {
            cx.open_window(window_size, build)
        } else {
            cx.add_window(build)
        };
        let cx = VisualTestContext::from_window(*window, cx).into_mut();
        cx.run_until_parked();
        let editor = slot.borrow_mut().take().expect("editor was built");
        Self { editor, cx }
    }

    /// Read editor state.
    pub(super) fn read<R>(&self, f: impl FnOnce(&Editor) -> R) -> R {
        self.editor.read_with(self.cx, |editor, _| f(editor))
    }

    /// Call an editor method (with window and context), then let pending work and redraws run.
    pub(super) fn update<R>(
        &mut self,
        f: impl FnOnce(&mut Editor, &mut Window, &mut Context<Editor>) -> R,
    ) -> R {
        let result = self.editor.update_in(self.cx, f);
        self.cx.run_until_parked();
        result
    }

    /// Dispatch an action to the focused element, like a menu item or shortcut would.
    pub(super) fn dispatch(&mut self, action: impl Action) {
        self.cx.dispatch_action(action);
        self.cx.run_until_parked();
    }

    /// Press keys through the real keymap (`"m"`, `"secondary-z"`).
    pub(super) fn press(&mut self, keys: &str) {
        let os = self.cx.update(|_, cx| cx.platform_info().os);
        for key in keys.split_whitespace() {
            self.cx.simulate_keystrokes(key);
            // A focused control activates when the key is released.
            let keystroke = gpui::Keystroke::parse_with_os(key, os).unwrap();
            self.cx.simulate_event(gpui::KeyUpEvent { keystroke });
        }
        self.cx.run_until_parked();
    }

    /// Click at a window position: hit-tested and dispatched like a real mouse.
    pub(super) fn click(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        modifiers: gpui::Modifiers,
    ) {
        self.cx.simulate_click(position, modifiers);
        self.cx.run_until_parked();
    }

    /// A double click at a window position: one press-and-release pair with a
    /// click count of two, as the second click of a real double click arrives.
    pub(super) fn double_click(&mut self, position: gpui::Point<gpui::Pixels>) {
        self.cx.simulate_event(gpui::MouseDownEvent {
            position,
            modifiers: gpui::Modifiers::default(),
            button: gpui::MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        self.cx.simulate_event(gpui::MouseUpEvent {
            position,
            modifiers: gpui::Modifiers::default(),
            button: gpui::MouseButton::Left,
            click_count: 2,
        });
        self.cx.run_until_parked();
    }

    /// Advance the test clock, firing timers (debounced previews, animations).
    pub(super) fn advance_clock(&mut self, duration: std::time::Duration) {
        self.cx.executor().advance_clock(duration);
        self.cx.run_until_parked();
    }

    /// Let background work (analysis, audio preparation) and redraws finish.
    pub(super) fn settle(&mut self) {
        self.cx.run_until_parked();
    }
}
