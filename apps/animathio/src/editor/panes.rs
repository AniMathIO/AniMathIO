//! Cached workspace panes: the viewer and the timeline as separate GPUI
//! entities embedded through [`Entity::cached`], so a frame can replay their
//! rendered subtrees instead of rebuilding them.
//!
//! Both panes observe the editor: every editor-wide notify re-renders them
//! exactly as when their trees were built inline. Scoped refreshes (content
//! edits, worker frames) skip the editor-wide notify on purpose and notify
//! only the panes that display the changed state — an inspector edit then
//! repaints the viewer and refreshes the inline UI while the timeline subtree
//! is replayed from cache.

use super::*;

/// The preview canvas, embedded as a cached child of the editor.
pub(super) struct ViewerPane {
    editor: WeakEntity<Editor>,
    _observes_editor: Subscription,
}

impl ViewerPane {
    pub(super) fn new(editor: Entity<Editor>, cx: &mut Context<Self>) -> Self {
        let observes_editor = cx.observe(&editor, |_, _, cx| cx.notify());
        Self {
            editor: editor.downgrade(),
            _observes_editor: observes_editor,
        }
    }
}

impl Render for ViewerPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.editor
            .update(cx, |editor, cx| editor.viewer(window, cx))
            .expect("viewer pane outlives its editor")
    }
}

/// The timeline, embedded as a cached child of the editor.
pub(super) struct TimelinePane {
    editor: WeakEntity<Editor>,
    _observes_editor: Subscription,
}

impl TimelinePane {
    pub(super) fn new(editor: Entity<Editor>, cx: &mut Context<Self>) -> Self {
        let observes_editor = cx.observe(&editor, |_, _, cx| cx.notify());
        Self {
            editor: editor.downgrade(),
            _observes_editor: observes_editor,
        }
    }
}

impl Render for TimelinePane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.editor
            .update(cx, |editor, cx| editor.timeline_panel(cx))
            .expect("timeline pane outlives its editor")
    }
}
