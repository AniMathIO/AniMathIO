# AniMathIO 2.10 UX Audit

Audit of the AniMathIO desktop editor (`v2.9.1`, post-2.3 redesign) based on code inspection of `apps/animathio/src/editor/` and 15 Xvfb captures at `1920x1080` and `1280x720` (CI workflow run `48174449836`).

## 1. Executive summary

The 2.3 visual redesign (`docs/design.md`) succeeded at visual calm, contrast, and 720p fit: panels never clip at `1280x720`, the `Add math object` dialog keeps its two-column snippet palette at 720p, and the launcher is clean and direct.

The remaining friction that makes the editor feel "a bit complicated" is **workflow discoverability and interaction consistency**, not visual clutter:

1. **Animation is hidden behind tiny, silent controls.** Keyframing relies on a `1.2 rem` (`~18 px`) diamond button next to each inspector row, with `<` and `>` keyframe-jump arrows hidden at zero opacity until hover or after a keyframe already exists. Meanwhile, the built-in one-click animation presets (`Spin`, `Fade In`, `Slide In`, `Typewriter In` in `plugins/animations/src/lib.rs`) are buried at the bottom of both the Inspector (below `Transform`, `Compositing`, `Speed`, `Effects`, and four `Preset options` buttons) and `Library → Effects`.
2. **No auto-key mode or keyframe feedback on the timeline.** Once a property is keyframed, edits auto-key at the playhead (`numeric_edit_command`), yet there is no visible auto-key / record indicator, no way to add/navigate keyframes by keyboard shortcut, and all animated properties collapse onto one unnamed row of `8 px` diamonds along the bottom of the selected clip.
3. **Inconsistent Library mental models.** Each of the first four Library tabs responds differently to a click (`Media`: single-click inserts; `Elements`: click opens dialog while `+` inserts defaults; `Titles`: requires double-click and has no `+`; `Effects`: errors if no clip is selected), and the header `+` button still says "Import media" on `Elements` and `Titles`.
4. **Silent errors and mismatched units.** Clicking or dropping media on a 0-track project throws an error instead of creating a track (unlike `Elements` and `Titles`); the Viewer HUD pill shows `0..1` normalized coordinates (`0.240`) while the Inspector shows `%` (`24 %`); selecting a clip in the Viewer does not scroll the Timeline to reveal it; and regular `Select`-tool trimming shows no duration/delta readout.

---

## 2. Core task walkthroughs

### Task 1: First launch to the first animated equation

![Empty project first-run state](../docs/screenshots/ux-audit-empty-first-run.png)

**Current steps (minimum 6 clicks + typing):**
1. Launch AniMathIO → **Start a project** launcher (`01-launcher.png`). Click **New project** (or press Enter / pick a canvas card).
2. Editor opens with `Library → Media` active (`03-empty-project.png`). The Viewer says *"Import media or add an element from the Library."* (no buttons), and Track `Video 1` says *"Drop media here, or add text, shapes and formulas from Elements"*.
3. Scan the 5 icon-only Library tabs (labels are hidden below `400 px` dock width) to identify the 2nd icon (`Elements`). Click it.
4. Click the `LaTeX` card in **Text & formulas** to open **Add math object**, OR click `+` on the card to insert `\frac{a}{b}` and edit in the Inspector.
5. In **Add math object**, enter LaTeX, toggle **Write on (1 second)**, and click **Add**.
6. To add any other animation (e.g., fade, slide, spin, or custom timing), scroll past `Formula`, `Transform`, `Compositing`, `Speed`, `Effects`, and `Preset options` in the Inspector to reach `Animations`, or switch Library to `Effects` and scroll past Video effects, Audio effects, and Transitions.

**Friction points:**
- **Unclear affordances / hidden features:** Library opens on `Media` with an `Import media…` primary CTA even though AniMathIO's primary pitch is math animations. At the default `240 px` dock width, all 5 Library tabs are icon-only (`LIBRARY_TABS_LABEL_WIDTH = 400.`).
- **Too many clicks:** The Viewer empty state tells the user to go to the Library instead of offering direct **Add LaTeX…**, **Add text…**, and **Import media…** actions right on the empty canvas.
- **Missing feedback:** `Write on (1 second)` is easy to miss next to the color swatch (`09-math-dialog-720p.png`) and disappears when reopening the dialog in edit mode (`self.edit.is_none()`).
- **Missing shortcuts:** No keyboard shortcut opens the `Add math object` (LaTeX) dialog or inserts a default formula.

---

### Task 2: Adding and animating an object (position, rotation, opacity)

![Keyframing in the Inspector and Viewer HUD](../docs/screenshots/ux-audit-keyframe-inspector.png)

**Current steps (e.g., rotating an object 360° over its clip):**
1. Add a shape, text, or image clip, and select it.
2. Move playhead to clip start (`00:00`), locate the `1.2 rem` (`~18 px`) outline diamond (`◇`) at the far left of the `Rotation` row (or `Position`, `Scale`, `Opacity`).
3. Click the diamond to place keyframe 1 (turns filled white `◆`; hover-only `<` / `>` arrows stay visible once keyed).
4. Move playhead to the desired end time (notice the `fix/rotation-keyframes` branch separately fixes edits when the playhead sits on `clip.range.end`).
5. Click the diamond again or type the new value (e.g., `360`) and press Enter. Note: once a property is animated, `numeric_edit_command` auto-keys edits at other playhead times; before the first keyframe, edits only change the static base value with no warning.

![Timeline keyframe tracks and edge overlap](../docs/screenshots/ux-audit-timeline-keyframes.png)

**Friction points:**
- **Tiny hit targets:** `KF_DIAMOND_W = 1.2 rem` (`~18 px` button around a `12 px` icon) and `KF_ARROW_W = 0.933 rem` (`~14 px` chevron buttons) sit packed inside a `3.5 rem` column (`apps/animathio/src/editor/fields.rs`). On the timeline (`apps/animathio/src/editor/support.rs`), diamonds are `8 px` (`px(4.0)` half-diagonal) with a `±6 px` hit radius (`hit_keyframe`), and at Small (`S`) track height (`07-clip-selected-720p.png`) a keyframe at the clip end visually collides with the right trim handle.
- **Unclear affordances & hidden features:**
  - `<` and `>` keyframe-navigation arrows are invisible (`opacity(0)`) until you hover the row or already have keyframes, so users don't know keyframe stepping exists.
  - There is no **Auto-key** toggle or status indicator explaining *"Editing updates keyframes at playhead"* vs *"Editing sets static value"*.
  - One-click **Spin** / **Fade In** / **Slide In** presets exist in `plugins/animations/src/lib.rs`, but in `05-clip-selected-keyframed.png` the `Animations` section is at the bottom of the Inspector and its top is taken up by 4 cycling `Preset options` buttons (`Direction: Default`, `Easing: Default`, `Distance: Default`, `Fade: Default`), pushing every preset button below the fold.
- **Missing feedback:**
  - Selecting a clip in the Viewer (or via `--screenshot-panel`) does **not** scroll the Timeline vertically to bring that clip's track into view (`05-clip-selected-keyframed.png` selects `gradient.png` on `Demo 2` while the Timeline shows `Demo 6..3`).
  - All keyframed properties on a clip merge into a single unnamed row of `8 px` white diamonds on the timeline (`06-clip-selected-latex.png`): users cannot see which property a diamond belongs to (`Rotation` vs `Reveal` vs `Position`) or inspect its value on hover, nor is there a dedicated timeline keyframe bar/lane or add-keyframe button.
- **Inconsistent controls:** The Viewer overlay HUD pill (`viewer.rs`) formats Position and Scale as normalized `0..1` fractions (`X 0.240  Y 0.580  S 0.23 / 0.40`), and prints the *fitted* scale rather than the clip's scale, whereas the Inspector right beside it shows percentages (`X 24 %  Y 58 %`, `S X 26 %  Y 40 %`).
- **Missing keyboard shortcuts:** There are shortcuts for markers (`m`, `shift-m`, `Ctrl+shift+m`) and frame stepping, but **no shortcuts** for Toggle keyframe, Next keyframe, or Previous keyframe.

---

### Task 3: Adding LaTeX

![Add math object dialog at 720p](../docs/screenshots/ux-audit-math-dialog.png)

**Current steps:**
1. Open `Library → Elements` (2nd icon).
2. Click the `LaTeX` card (opens **Add math object** dialog) or click `+` on the card (inserts `\frac{a}{b}` immediately).
3. Edit LaTeX source (or pick Snippets / Templates on the right, or expand `Describe in words…` AI assist), adjust Font size / Color / `Write on (1 second)`, wait for Live preview, click **Add**.
4. To edit later: click fields in the Inspector's `Formula` section, or double-click the clip on the timeline/viewer to reopen the dialog.

**Friction points:**
- **Inconsistent controls:**
  - The **Add math object** dialog uses `NumberInput` with `-` / `+` stepper buttons on `Font size (% of short edge)`, even though `docs/design.md` states inputs have no `-`/`+` stepper buttons and the Inspector's `Font size` row uses label-drag scrubbing + `%` suffix instead.
  - `Mode` (`LaTeX | Typst`) exists in the Inspector (`06-clip-selected-latex.png`) but is missing in the **Add math object** dialog (`09-math-dialog-720p.png`).
  - In the Inspector (`06-clip-selected-latex.png`), `Reveal` shows a bare number (`0`) without a `%` unit suffix, unlike `Font size` (`10.2 %`) and `Opacity` (`100 %`).
- **Unclear affordances:**
  - Double-clicking a LaTeX clip to reopen the full dialog (with Templates, Snippets side-by-side, and AI `Describe in words…`) is undocumented in the Inspector (`Formula` has no `Edit in dialog…` button; it only has collapsed `More > Show` and `Snippets > Show` disclosures).
  - Switching `Write on (1 second)` is only exposed during creation, not in the edit dialog (`self.edit.is_none()`).
- **Missing feedback:** When a freshly added LaTeX clip has `Reveal = 0` at `t = 0` (e.g. after `Write on`), its ink query returns empty so the Viewer selection gizmo falls back to the full canvas rectangle (`06-clip-selected-latex.png`).

---

### Task 4: Importing media

![Library tab interaction inconsistencies](../docs/screenshots/ux-audit-library-inconsistency.png)

**Current steps:**
1. Press `Ctrl+I`, choose **File → Import media…**, click **Import media…** in the empty `Media` tab, click `+` in the Library header, or drag files from the OS file manager onto the Launcher, Library, or Timeline.
2. In `Library → Media`, click a media card to place it at the playhead, or drag it onto a timeline track.

**Friction points:**
- **Inconsistent controls:**
  - Library header `+` (`workspace.rs`) runs **Import media** on **all** non-Plugins tabs (`Media`, `Elements`, `Titles`, `Effects`) — on `Elements` (`12-library-elements.png`) it reads `Elements  +` right above cards that each have their own `+`, misleading users into thinking header `+` adds an element.
  - Card click behavior differs across every tab: `Media` = single-click inserts at playhead (no `+` button); `Elements` = single-click opens dialog, `+` inserts defaults; `Titles` = **double-click** required (no `+` button, `13-library-titles.png`); `Effects` = single-click applies to selection or errors (`14-library-effects.png`).
- **Silent error / premature guard:** In `media_pool.rs` (`add_asset_at_playhead` and `drop_on_timeline`), clicking or dropping a media asset when the project has 0 tracks fails with `"There is no track to place the clip on. Use Add track in the timeline."`, even though `place_media_clip` already contains logic to auto-create `"Video"` / `"Image"` / `"Audio"` tracks!
- **Missing feedback:**
  - `Ctrl+I` / `+` imports into the Library without inserting on the timeline and without switching to `Media` if you were on another tab, nor highlighting the new asset.
  - Clicking a media card to place a clip on the timeline does **not** select the new clip (`add_math_default` and `add_title_preset` both select the clip they create), leaving the Inspector empty.

---

### Task 5: Trimming

**Current steps:**
1. Hover or select a clip on the timeline to reveal its `3 px` edge trim handles.
2. Drag the left or right edge with the `Select` (`V`) tool, or switch to `Ripple trim` (`B`), `Rate stretch` (`R`), `Slip` (`Y`), `Slide` (`U`), or `Rolling edit` (`N`).
3. Alternatively, position the playhead and press `Ctrl+K` (split), `Q` (ripple-trim previous edit to playhead), or `W` (ripple-trim next edit to playhead).

**Friction points:**
- **Missing feedback:** `edit_tool_feedback()` in `timeline_view.rs` only displays the floating readout for `RateStretch`, `Slip`, `Slide`, `Rolling`, and speed `Ramp` drags. Dragging a clip edge with the default `Select` (`V`) or `Ripple` (`B`) tool, or dragging a clip body, shows **no timecode/duration/delta readout** at all.
- **Crowded edge hit zones:** On a selected clip (`07-clip-selected-720p.png`), the `±6 px` keyframe hit area (`hit_keyframe`), `±7 px` fade handle (`hit_fade_handle`), and trim edge all share the clip boundary. At `S` track height, a keyframe near a clip's start or end sits right beside the trim bar and fade circle.
- **Too many opaque tools in the toolbar:** Five of the eight timeline toolbar icons (`B`, `R`, `Y`, `U`, `N`) are single-icon Premiere NLE modes with no visible labels until hovered.

---

### Task 6: Exporting

![Export video dialog](../docs/screenshots/ux-audit-export-dialog.png)

**Current steps:**
1. Click **Export** in the top-right title bar (or press `Ctrl+M`, or **File → Export…**).
2. Choose **Preset**, **Format** (`MP4` / `WebM`), **File** path (`Browse…`), and **Range** (`Whole project` / `In/out` / `Custom`).
3. Click **Export** (or **Add to queue**). Both close the dialog and open the bottom-right **Export queue** panel.

**Friction points:**
- **Inconsistent controls:** `Range` has 3 short options (`Whole project`, `In/out`, `Custom`) inside a `Select` dropdown (`10-export-dialog.png`), whereas `docs/design.md` specifies segmented controls for 2–4 short options (as `Format` uses right above it).
- **Misleading feedback:** Clicking the primary **Export** button calls the exact same queue submission path (`enqueue_export`) as **Add to queue** and shows the toast `"Added to export queue"` (`dialogs.rs`) rather than `"Exporting <filename>…"` (violating `docs/design.md`'s rule: *"the button 'Export' ends in 'Exported title.mp4'"*).
- **Unclear defaults:** When exporting an unsaved or newly opened project, `next_export_path()` writes into `self.preferences.export_dir(self.path.as_deref())`, which is shown only as a raw path string without indicating the project vs default folder, and opening Export on an empty project opens the full form before failing on submit (`"The project has nothing to export."`) instead of explaining upfront or disabling `Export`.

---

## 3. Ranked fixes (by user impact and effort)

| Rank | Issue | Impact | Effort | Category | Recommendation & Target |
|---:|---|---|---|---|---|
| **1** | **Keyframe diamonds are tiny, `<` / `>` arrows are hidden, and there are no keyframe shortcuts or auto-key feedback** | **High** | **Low** | Hit targets, Affordances, Shortcuts | Enlarge keyframe column/buttons (`KF_COL` / `KF_DIAMOND_W`), keep `<` / `>` faintly visible on all animatable rows (disabled when empty), show clear tooltips + `"Auto-keying"` indicator when a property is animated (and/or an explicit Auto-key toggle), and add keyboard shortcuts for toggle / prev / next keyframe. |
| **2** | **Animation presets (`Spin`, `Fade In`, `Slide In`, `Typewriter`) are buried below the fold behind `Preset options`** | **High** | **Low** | Discoverability, Too many clicks | Put `In` / `Out` / `Emphasis` preset chips (including quick `Spin 360°` / `Fade In`) above `Preset options`, move `Animations` higher in the Inspector (or expose a quick `Animate` action), and group `Animations` near the top of `Library → Effects`. |
| **3** | **Timeline shows one unnamed row of `8 px` keyframe diamonds with no property info, tooltips, or track** | **High** | **Medium** | Feedback, Hit targets | Give keyframed clips a clearer bottom keyframe lane/bar (inset from trim edges so end keyframes don't overlap trim handles), color/label or tooltip each keyframe with its property name & value, and scroll the Timeline to reveal a clip when selected in the Viewer. |
| **4** | **Empty project opens on `Media` with passive Viewer/Timeline hints** | **High** | **Low** | First-run, Affordances | Add quick-action buttons (`Add LaTeX…`, `Add text…`, `Import media…`) directly in the Viewer empty state (`viewer.rs`), and consider opening fresh blank projects on `Elements` (or offering a 1-click equation template). |
| **5** | **Library tabs have inconsistent click/double-click/`+` rules and misleading header `+`** | **Medium** | **Low** | Consistency | Add `+` quick-add buttons to `Titles` cards and allow single-click (or consistent click-to-configure vs `+` to add) across `Media` / `Elements` / `Titles`; scope or label the Library header `+` (`Import media…` only on `Media` or labelled clearly). |
| **6** | **Clicking or dropping media on a 0-track project errors instead of auto-creating a track, and doesn't select the new clip** | **Medium** | **Low** | Consistency, Feedback | Remove the premature 0-track error in `add_asset_at_playhead` and `drop_on_timeline` (let `place_media_clip` create the track), and select the newly placed clip (`select_only`) like `Elements` and `Titles` do. |
| **7** | **Viewer HUD pill shows `0.240` normalized fractions while Inspector shows `24 %`** | **Medium** | **Low** | Consistency | Format the Viewer HUD pill Position and Scale in `%` matching the Inspector (and show clip transform values, not fitted box fractions). |
| **8** | **Trimming with `Select` / `Ripple` and dragging clips show no duration/delta readout** | **Medium** | **Low** | Feedback | Extend `edit_tool_feedback()` in `timeline_view.rs` to show live start, duration, and delta while trimming or moving clips with any tool. |
| **9** | **Math dialog vs Inspector control & parameter mismatches (`-/+` steppers, `Write on` edit-only, `LaTeX\|Typst` mode, `Reveal` missing `%`)** | **Medium** | **Medium** | Consistency | Add `%` suffix to `Reveal` in the Inspector, add an `Edit in dialog…` button in `Formula`, align `LaTeX \| Typst` mode and `Write on` availability, and align numeric field style with `docs/design.md`. |
| **10** | **Export dialog `Range` uses a dropdown and `Export` shows `"Added to export queue"`** | **Low** | **Low** | Consistency, Feedback | Switch Export `Range` (`Whole project \| In/out \| Custom`) to a segmented control, and emit `"Exporting <file>…"` when **Export** is clicked immediately vs `"Added to export queue"` for **Add to queue**. |

---

## 4. Candidate low-risk improvements vs owner decisions

### Clearly beneficial, low-risk simplifications (for Part 2 PRs)
- **PR A — Keyframe ergonomics & Auto-key indicator:** Larger keyframe diamond and `<` / `>` hit targets (`KF_COL`), keep `<` / `>` arrows visible (dimmed when no keys) instead of hover-only, clearer tooltips mentioning auto-keying + an explicit **Auto-key** (`Record`) mode toggle or badge in the Inspector/Timeline, and keyboard shortcuts for Toggle / Previous / Next keyframe.
- **PR B — Quick animations & discoverability:** Move `In` / `Out` / `Emphasis` preset buttons above `Preset options` in `Animations` (so `Fade In`, `Spin`, `Slide In`, `Typewriter In` are immediately visible without scrolling), surface `Animations` above `Speed` / `Effects`, and place `Animations` at the top of `Library → Effects`.
- **PR C — Timeline keyframe lane, scroll-to-selected & trim readout:** Give keyframes a clear inset bottom lane on selected clips (preventing end-keyframe overlap with trim handles), add live trim/move duration & delta feedback in `edit_tool_feedback()`, and auto-scroll the Timeline when selecting an off-screen clip.
- **PR D — First-run & Library consistency:** Add quick-action buttons (`Add LaTeX…`, `Add text…`, `Import media…`) to the Viewer empty state, fix 0-track media click/drop + auto-select placed media clips, unify Library `+` / card actions, and match Viewer HUD units (`%`) to the Inspector.

### Items needing the owner's decision

Decided 2026-12-09 (see the comments on #476): 1 keeps **Media**; 2 standardizes on
"click selects the card, `+` inserts at the playhead, double-click also inserts" (landed
with the Library card selection work); 3 keeps today's per-property model, documented
instead; 4 prefers expandable per-property keyframe rows; 5 drops the steppers and makes
Write on switchable on existing clips (shipped in the math dialog rework).

1. **Default Library tab on a fresh project:** Should `New project` open on `Elements` (so math authors see `LaTeX`, `Text`, `Shapes`, `Graphs` immediately) or keep `Media`?
2. **Library card interaction convention:** Should `Titles` use single-click to insert (matching `Media`) plus a `+` or preview action, or should `Media` / `Elements` / `Titles` standardize on "click card = select/configure, `+` = insert at playhead, double-click = insert"?
3. **Auto-key default behavior:** Currently, a property auto-keys only *after* its first keyframe exists. Should an explicit **Auto-key (Record)** toggle button in the Inspector/Timeline toolbar allow auto-creating the *initial* keyframe when scrubbing and editing Transform properties, or should Auto-key stay strictly opt-in per property via the diamond (with a clearer "Record / Auto-key" toggle)?
4. **Timeline keyframe expansion:** Is a cleaner single keyframe lane at the bottom of the selected clip (with property-name/value hover tooltip) preferred, or an expandable multi-property keyframe sub-track per animated property under the clip?
5. **Math dialog numeric fields & `Write on`:** Should `Add math object` drop the `NumberInput` `-`/`+` steppers to match `docs/design.md` (which forbids steppers in the Inspector), and should `Write on` also be toggleable when editing an existing LaTeX clip?
