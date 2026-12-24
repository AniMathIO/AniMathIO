# MCP and control protocol

AniMathIO 2 ships an MCP stdio server inside `animathio-cli` (`animathio-cli mcp`) and a local authenticated JSON-RPC 2.0 control protocol that both the desktop editor and headless CLI share.

## 5-minute quickstart

### Install

Release installers on the [latest release](https://github.com/AniMathIO/AniMathIO/releases/latest) bundle **both** the desktop editor (`animathio`), `animathio-cli`, and all 9 first-party `.amplugin` bundles:

| Platform / Package | `animathio-cli` binary path | Bundled plugins path |
| --- | --- | --- |
| **Linux (`.deb`)** | `/usr/bin/animathio-cli` (on `PATH`) | `/usr/lib/animathio/plugins` |
| **Linux (`.AppImage`)** | Extract with `./AniMathIO*.AppImage --appimage-extract` → `squashfs-root/usr/bin/animathio-cli` | `squashfs-root/usr/lib/animathio/plugins` |
| **Linux (Flatpak)** | `flatpak run --command=sh com.animathio.AniMathIO -c 'animathio-cli ...'` | `/app/lib/animathio/plugins` |
| **Windows (NSIS `.exe`)** | `animathio-cli.exe` in your install folder (next to `animathio.exe`) | `plugins\` next to `animathio-cli.exe` |
| **macOS (`.dmg`)** | `/Applications/AniMathIO.app/Contents/MacOS/animathio-cli` | `/Applications/AniMathIO.app/Contents/Resources/plugins` |
| **From source** | `target/release/animathio-cli` (set `ANIMATHIO_PLUGIN_DIR=/abs/path/to/target/plugins`) | `target/plugins` (via `scripts/build-plugins.sh`) |

Verify your installation:

```bash
animathio-cli --version
```

> **Note:** The companion [render bridge](bridge.md) (`animathio-bridge`, for running external Blender or Manim Community scripts) is not bundled in the installers; build it from the repository when needed.

### Headless vs live editor

`animathio-cli mcp` works in two modes through the exact same `ControlHandler` interface:

- **Live editor mode** (start the editor with `animathio --control` or `ANIMATHIO_CONTROL=1`, then run `animathio-cli mcp`): Connects over a user-only local socket. Edits appear immediately in the timeline and undo stack; if no editor is running, `animathio-cli mcp` exits with an error telling you to pass `--project`. When the editor is closed and started again later, the first call after that reports the lost connection and the next one connects to the new editor.
- **Headless project-file mode** (`animathio-cli mcp --project /path/to/project.amio`): Opens a `.amio` archive or `project.json` in memory without launching the GUI. Call `save_project` to persist edits back to disk, or `render_frame` / `export_video` to render outputs directly.

Create a starter project if you don't have one yet:

```bash
animathio-cli new --template math_explainer -o demo.amio
```

### Registering with Claude Code

Attach to a live editor (launch `animathio --control` first):

```bash
claude mcp add animathio -- animathio-cli mcp
```

Or run headlessly against a project file:

```bash
claude mcp add animathio -- animathio-cli mcp --project /abs/path/to/demo.amio
```

On macOS with the `.dmg` install, replace `animathio-cli` with `/Applications/AniMathIO.app/Contents/MacOS/animathio-cli` (or symlink it onto `PATH`). In a project-scoped `.mcp.json`:

```json
{
  "mcpServers": {
    "animathio": {
      "command": "animathio-cli",
      "args": ["mcp", "--project", "/abs/path/to/demo.amio"]
    }
  }
}
```

To render external Blender or Manim scripts and import the frames from the same conversation, register the companion [render bridge](bridge.md) (`animathio-bridge`) as a second server.

### Claude Desktop, Cursor, and generic JSON config

Any MCP client that supports stdio servers uses the same `command` and `args` pair:

- **Claude Desktop**: `~/Library/Application Support/Claude/claude_desktop_config.json` (macOS) or `%APPDATA%\Claude\claude_desktop_config.json` (Windows)
- **Cursor**: `~/.cursor/mcp.json` or `.cursor/mcp.json` in your workspace

```json
{
  "mcpServers": {
    "animathio": {
      "command": "/abs/path/to/animathio-cli",
      "args": ["mcp", "--project", "/abs/path/to/demo.amio"]
    }
  }
}
```

To drive the live editor instead of a static file, drop `"--project"` and its path from `args` (leaving `["mcp"]`) and launch `animathio --control`. If running from an in-tree build rather than an installer, add `"env": { "ANIMATHIO_PLUGIN_DIR": "/abs/path/to/AniMathIO/target/plugins" }`.

### First prompts to try

1. **Inspect & visualize**: *"Call `describe_timeline` and `render_frame` at frame 0 so we can see what's in the project."*
2. **Add math & 3D elements**: *"Set the canvas to 1920x1080, add Euler's identity in LaTeX with a 1-second write reveal, and add a 3D scene with a sphere and torus side-by-side using `add_math_3d`. Render frame 30 so I can check the layout."*
3. **Clean up a recording & add captions**: *"Propose silence cuts with `propose_autocuts`, apply them, run `auto_duck` on track 2 under track 1, and generate `karaoke`-style captions with `auto_subtitles`."*
4. **Export**: *"Set the `youtube_1080p` preset and export `out.mp4`."*

---

## MCP server

Times are **milliseconds** unless a tool explicitly specifies integer ticks (`set_clip_speed` ramps, `freeze_frame`, and `batch` core command ops, where `705,600,000` ticks = 1 second). Coordinates are canvas pixels with the origin at the **top-left**. Clip and track ids may be passed as strings (`"3"`) or integers (`3`), matching `describe_timeline`. Every mutation applies through the shared `Command` history and is undoable; replacing a project clears undo history.

### Tools

| Tool | Description | Parameters & Notes |
| --- | --- | --- |
| `get_project_state` | Inspect canvas, tracks, clips, playhead, and session state | No parameters |
| `describe_timeline` | Concise text summary of resolution, fps, duration, tracks, clips (`HH:MM:SS.mmm`), and gaps | No parameters; call first and after edits. Interpolated names are sanitized (see below) |
| `list_element_kinds` | List available library element kinds and their parameter schemas | Returns `math_objects` (11 Math panel kinds) and loaded `plugins` (`clip-source` / `raster-source` with `InspectorParam` schemas) |
| `add_text` | Add a plain-text clip on a new track (one undo step) | `text`; optional `font_size` (px, default 32), `x`/`y` (px), `color` (`#RRGGBB[AA]`), `duration_ms` (default 3000) |
| `add_math` | Add an `org.animathio.latex` clip with optional reveal animation (one undo step) | `latex`; optional `mode` (`latex`/`typst`), `size` (px, default 48), `color`, `x`/`y`, `start_ms`, `duration_ms`, `reveal_duration_ms` |
| `add_math_object` | Add any typed Math panel object (`latex`, `text`, `point`, `line`, `vector`, `polygon`, `plot`, `circle`, `ellipse`, `cartesian`, `polar`) | `kind`; optional `fields` (math units), `color`, `start_ms`, `duration_ms` (default 5000). Use `apply_animation_preset` (`typewriter-in`) for Write animation |
| `add_math_3d` | Add an `org.animathio.math-3d` 3D math scene on a free visual layer (one undo step) | Single `object` (`none`, `sphere`, `cube`, `torus`, `cylinder`, `cone`, `parametric`) or `objects` array (up to 16 objects sharing a depth buffer), camera (`phi`, `theta`, `spin`, `zoom`, `focal_distance`), single-object fields (`size`, `height`, `tube_radius`, `center_x`/`center_y`/`center_z`, `color`, `color2`, `checkerboard`, `opacity`, `resolution`, `mesh`), parametric fields (`x_expr`, `y_expr`, `z_expr`, `u_range`, `v_range`), axes (`axes`, `x_range`, `y_range`, `z_range`, `axis_color`, `axis_labels`), vectors (`vectors`, `vector_color`, `vector_scale`), `quality` (`draft`/`standard`/`high`), `start_ms`, `duration_ms` |
| `add_plugin_clip` | Add any loaded `clip-source` or `raster-source` plugin clip with parameter overrides | `plugin` (from `list_element_kinds`), optional `params` map, `start_ms`, `duration_ms`, `x`, `y` |
| `add_graph` | Add an `org.animathio.graph` 2D coordinate plane with optional draw animation | `x_min`/`x_max`/`y_min`/`y_max` (-5..5), `items` (default `plot y=x^2`), `show_grid`/`show_axes`/`show_labels`, `color`, `x`/`y`, `start_ms`, `duration_ms`, `draw_duration_ms` |
| `add_media` | Import an image, video, or audio file by absolute path (one undo step) | `path`; optional `source_script` and `source_hash` (`<= 4096` bytes) provenance metadata. Video with audio creates linked video + audio clips |
| `add_media_sequence` | Import a contiguous numbered PNG sequence as one `MediaKind::Sequence` clip (one undo step) | `directory`, `pattern` (`frame_%04d.png`, `frame_####.png`, `frame_0001.png`); optional `start_number`, `frame_rate`, `source_script`/`source_hash`. Max 10,000 frames, 64 MiB/frame, 64 GiB cached (1 GiB in memory), 8192×8192 / 32 MP |
| `add_animation` | Attach a simple fade or slide animation to a clip | `target_id`, `kind` (`fadeIn`, `fadeOut`, `slideIn`, `slideOut`), `duration_ms`, optional `direction` (`left`/`right`/`top`/`bottom`); clamps to clip length (`clamped_to_clip`) |
| `list_animation_presets` | List animation presets from loaded animation-preset plugins | Returns plugin id, preset id, name, role (`in`/`out`/`emphasis`), clip kinds, default duration (ticks), and options |
| `apply_animation_preset` | Apply an animation preset as ordinary keyframes (one undo step) | `id` (clip), `preset`; optional `plugin`, `duration_ms`, `options` map; returns written keyframe count |
| `set_clip_speed` | Set exact rational speed, reverse, `maintain_pitch`, and linear speed ramps (one undo step) | `clip_id`, `numerator`, `denominator`, optional `reverse`, `maintain_pitch`, `ramps` (`[{time, numerator, denominator}]` in local ticks), `ripple`; linked audio follows |
| `freeze_frame` | Insert a frame hold inside a clip and ripple trailing clips (one undo step) | `clip_id`, `at` (absolute ticks), `frames` (positive project frames); linked audio is silent during the hold |
| `move_clip` | Move a clip to a new start time and/or another track, keeping duration, source offset, and link group (one undo step) | `clip_id`; optional `track` and `time_ms` (at least one). Overlaps at the destination and locked destination tracks fail the move |
| `merge_clips` | Merge two adjacent clips that a split produced back into one (one undo step) | `left_clip_id`, `right_clip_id`: same track, the left ends exactly where the right starts, continuous source time, identical settings; the left keeps its id |
| `set_clip_link` | Set or clear a clip's companion link group — clips sharing a group move and edit together (one undo step) | `id`; optional `group` (arbitrary companion-group id, conventionally the other clip's id; omit or `null` to unlink) |
| `add_track` | Add an empty track (one undo step) | Optional `name` (default `Track <id>`), `index` (back-to-front position, 0 = bottom; default on top); returns `track_id` |
| `remove_track` | Remove a track with its clips, transitions, and track audio effects (one undo step; undo restores them) | `track`; locked tracks are refused; linked companions on other tracks stay; returns `removed_clips` |
| `rename_track` | Rename a track (one undo step) | `track`, `name` (trimmed, non-blank) |
| `move_track` | Move a track within the back-to-front layer stack (one undo step) | `track`, `index` (position after the move, below the track count) |
| `set_track_state` | Set a track's mute, solo, lock, and gain (one undo step) | `track`, at least one of `muted`, `solo`, `locked` (`bool`), `gain` (linear, finite, `>= 0`); returns the resulting state |
| `update_element` | Update clip spatial placement, visible time frame, or media fit (one undo step) | `id`; optional `placement` (`x`, `y`, `width`, `height`, `rotation`, `scale_x`, `scale_y`), `time_frame` (`start`, `end` ms), `fit` (`fit`/`contain`, `fill`/`cover`, `stretch`, `none`/`original`) |
| `remove_element` | Remove a clip by id (one undo step) | `id`; linked companions follow; fails if referenced by a transition |
| `set_canvas` | Set canvas resolution, background color, and duration | Optional `width`, `height`, `background_color` (`#RRGGBB[AA]`), `max_time_ms` |
| `set_param` | Set a clip's named numeric parameter (`gain`, `muted`, `reveal`, `draw`, etc.) | `id`, `name`, `value` (`f64`); for non-numeric plugin parameters use `set_plugin_param` |
| `set_plugin_param` | Set or clear a typed parameter override on any plugin clip (one undo step; the plugin schema from `list_element_kinds` decides type and range, `kind` is only a fallback for unlisted plugins) | `id`, `name`; `value` (number, bool, string, enum, `#RRGGBB[AA]`/`[r,g,b,a]` color, `[x,y]` point, `math-3d` `objects` array, or `null` to clear), optional `kind` hint |
| `list_effects` | List pixel effects provided by loaded effect plugins | Returns plugin id, effect id, name, description, and numeric parameter schemas |
| `add_effect` | Add a pixel effect to a clip's chain (one undo step) | `id` (clip), `plugin`, `effect`, optional `params` overrides; returns `effect_id` |
| `list_audio_effects` | List audio effects provided by loaded audio-effect plugins | Returns plugin id, effect id, name, description, and numeric parameter schemas (dB/Hz/ms) |
| `add_audio_effect` | Add an audio effect to a clip (`id`) or track (`track`) chain (one undo step) | Exactly one of `id` or `track`, `plugin`, `effect`, optional `params`, `index`; returns `{chain, effect_id}` |
| `remove_effect` | Remove a pixel effect from a clip's chain (one undo step) | `id` (clip), `effect_id`; fails while keyframes animate one of the effect's parameters |
| `move_effect` | Reorder a pixel effect within its clip's chain (one undo step) | `id` (clip), `effect_id`, `index` (zero-based position after the move, below the chain length) |
| `update_effect` | Set a pixel effect's parameters and/or bypass it (one undo step) | `id` (clip), `effect_id`, at least one of `params` (parameter id to value; `null` removes the stored value) and `bypass` (`bool`); out-of-range values are rejected |
| `remove_audio_effect` | Remove an audio effect from a clip or track chain (one undo step) | Exactly one of `id` (clip) or `track`, `effect_id`; fails while keyframes animate one of its parameters |
| `move_audio_effect` | Reorder an audio effect within its clip or track chain (one undo step) | Exactly one of `id` or `track`, `effect_id`, `index` (zero-based position after the move) |
| `update_audio_effect` | Set an audio effect's parameters and/or bypass it (one undo step) | Exactly one of `id` or `track`, `effect_id`, at least one of `params` (`null` removes a value) and `bypass` |
| `list_plugins` | List loaded bundled plugins, installed community plugins, and the community switch | Read-only; install/enable plugins via the editor UI or `animathio-cli plugins` |
| `add_keyframe` | Add or replace a keyframe on a transform, clip/plugin param, or effect param (one undo step) | `id`, `target`, `time_ms` (clip-local), `value` (number, bool, `[x,y]`, `[r,g,b,a]`/`#RRGGBB[AA]`, or string), optional `interpolation` (`linear`/`hold`/`ease_in_out`), `effect_id` |
| `remove_keyframe` | Remove one keyframe at a clip-local time — the animation goes away with its last keyframe (one undo step) | `id`, `target`, `time_ms` (clip-local), optional `effect_id`; fails when no keyframe exists at that time |
| `move_keyframe` | Move one keyframe to a free clip-local time (one undo step) | `id`, `target`, `from_ms`, `to_ms` (clip-local), optional `effect_id`; fails when the source keyframe is missing, `to_ms` is occupied, or `from_ms` equals `to_ms` |
| `add_transition` | Add a transition on the cut between two adjacent clips | `duration_ms`; either `between_clip_a` + `clip_b` or `at_time_ms` (+ optional `track`); `kind` (`cross_dissolve`, `dip_to_black`, `dip_to_white`, `wipe` + `direction`) |
| `list_transitions` | List every transition with its track, clips, kind, cut, and duration | No parameters |
| `remove_transition` | Remove a transition (one undo step) | `transition_id` |
| `update_transition` | Change a transition's kind, wipe direction, and/or duration, keeping its id and clips (one undo step) | `transition_id`, at least one of `kind`, `direction` (wipes only; alone it changes a wipe's direction), `duration_ms` (centred on the cut) |
| `undo` | Undo the last edit in history | No parameters; returns `{undone}` |
| `redo` | Redo the last undone edit in history | No parameters; returns `{redone}` |
| `seek` | Move the playhead to a timeline time | `time_ms` |
| `set_playing` | Start or pause timeline playback | `playing` (`bool`) |
| `set_selection` | Replace the live editor's clip selection and inspector focus | `clips` (clip ids; empty clears), optional `primary` (must be one of `clips`); every id must exist |
| `save_project` | Save the project to `.amio` or `project.json` | Optional `path` (`.amio` or `.json`; omitted overwrites the current file; an open editor saves new files as `.amio` only), `overwrite` (replace another existing file) |
| `open_project` | Load a `.amio` archive or `project.json` file, replacing the project and clearing undo history | `path` (must be an existing regular file) |
| `render_frame` | Render one frame to PNG (returns inline PNG image block + JSON metadata, or writes `output`) | Optional `frame`, `time_ms`, `width`, `height`, `output` path (`.png`), `overwrite` |
| `render_status` | Read the live editor's preview render/presentation status and playback statistics | No parameters; requires a connected editor (headless reports an error) |
| `render_wait_presented` | Wait until the viewer paints at least `generation`, then return the render status | Optional `generation` (default: latest requested) and `timeout_ms` (default 30000, at most 120000); requires a connected editor |
| `export_video` | Export an offline MP4 (H.264 + AAC) or WebM (VP9 + Opus) snapshot | `path`, optional `format` (`mp4`/`webm`), `overwrite`, `embed_chapters` (MP4 default `true`), `from_ms`/`to_ms` (range bounds in ms; default the whole project; `to_ms` is exclusive and greater than `from_ms`), `fps` (number, `"30000/1001"`, or `{numerator, denominator}`), `crf` (0–51) |
| `import_v1` | Import a v1 `.animathio` project, replacing the current project; returns `tracks` and `warnings` (what could not be carried over) | `path` |
| `import_manim_scene` | Import a Manim Community scene without executing Python | Exactly one of `path` or `source`; optional `script_dir`, `scene`, `replace` |
| `cut_at` | Split every clip on every track at each given time (one undo step) | `times_ms` array; splits only clips strictly containing a time |
| `ripple_delete` | Delete one clip and close the gap on its own track (one undo step) | `id`; linked companions follow; other tracks stay put |
| `remove_range` | Remove a time range across all tracks (one undo step) | `from_ms`, `to_ms`, `ripple` (default `true`), `markers` (`auto`/`ride`/`stay`) |
| `propose_autocuts` | Propose automatic silence and optional Whisper filler cuts without mutating | `silence_db` (-40), `min_silence_ms` (500), `hysteresis_db` (3), `peak`, `keep_short_pauses`, `padding_before_ms`/`padding_after_ms` (100), `clip`, `track`, `from_ms`/`to_ms`, `all_unlocked_tracks`, `fillers`, `language`, `filler_words`, `model`, `download_model` |
| `apply_autocuts` | Apply a reviewed `propose_autocuts` proposal as one ripple undo step | `proposal` (with unwanted `cuts[].enabled` set to `false`) |
| `learn_noise` | Learn a persistent 16-band denoise profile from a noise-only interval | `clip`, `effect`, `from_ms`, `to_ms` (32 ms – 30 s) |
| `auto_duck` | Duck music under speech with gain keyframes (or `dry_run` proposal) | `voice_clips`/`voice_tracks`, `music_tracks`/`music_clips`, `depth_db` (12), `attack_ms` (300), `release_ms` (500), `min_gap_ms` (400), `threshold_db` (-40), `hysteresis_db` (3), `from_ms`/`to_ms`, `replace_existing`, `dry_run` |
| `list_markers` | List timeline markers sorted by time | No parameters; returns `id`, `time_ms`, `ticks`, `duration_ms`, `name`, `color`, `note` |
| `add_marker` | Add a point or range marker on the ruler (one undo step) | `time_ms`; optional `name`, `color`, `note`, `duration_ms` |
| `remove_marker` | Remove a timeline marker by id (one undo step) | `id` |
| `export_chapters` | Export markers as chapters (`youtube`, `vtt`, or `ffmetadata`) | Optional `format`, `output`, `overwrite`, `intro_title`, `min_length_ms` |
| `detect_beats` | Detect tempo and beats offline from audio (optionally adding beat markers) | Optional `clip`, `track`, `from_ms`/`to_ms`, `min_bpm`, `max_bpm`, `bpm`, `beats_per_bar`, `add_markers`, `every`, `downbeats_only`, `color` |
| `sync_cuts_to_beats` | Snap clip cut points to beats/markers or split clips at targets (one undo step) | `clips`, `source` (`beats`/`markers`/`both`), `mode` (`snap`/`split`), `max_shift_ms`, `min_segment_ms`, `frame_align`, `every`, `downbeats_only`, `analyze_clip`/`analyze_track`/`bpm`/`beats_per_bar` |
| `trim_silence` | Detect silent stretches and ripple-remove them from all tracks (one undo step) | `threshold_db` (-40), `min_silence_ms` (400), `padding_ms` (100), optional `track` |
| `detect_scenes` | Propose hard scene changes without mutating the project | Optional `clip` or `track`, `sensitivity` (0..1, default 0.5), `min_shot_frames` (6), `delete_shorter_than_frames` (0) |
| `split_at_scenes` | Apply a reviewed `detect_scenes` proposal as splits or markers (one undo step) | `proposal` (from `detect_scenes`), optional `markers` (`bool`) |
| `auto_reframe` | Reframe video clips to 9:16, 1:1, or 4:5 with offline subject tracking | Optional `aspect` (`9:16`/`1:1`/`4:5`), `smoothness` (0..1), `clips` |
| `auto_subtitles` | Transcribe audio locally with Whisper and add caption clips (one undo step) | `model` (`tiny`/`base`/`small`), `language`, `clip`/`track`, `from_ms`/`to_ms`, `download_model`, `max_chars_per_line`, `max_lines`, `style`, look options (`font_size`, `color`, `accent`, `outline`, `position`, `max_words`) |
| `set_caption_style` | Restyle existing caption clips (one undo step) | `style` (`classic`, `word-highlight`, `karaoke`, `pop`, `one-word`, `bold-outline`), optional `track`, look options (`font_size`, `color`, `accent`, `outline`, `position`, `max_words`) |
| `export_subtitles` | Export a subtitle track as SRT or WebVTT text or file | Optional `format` (`srt`/`vtt`), `track`, `path`, `overwrite` |
| `import_subtitles` | Import an SRT or WebVTT file as caption clips on a `Subtitles` track | `path`, optional `offset_ms`, `style`, and look options (`font_size`, `color`, `accent`, `outline`, `position`, `max_words`) |
| `list_templates` | List bundled and user project templates with placeholder clip ids | No parameters |
| `create_from_template` | Create, save, and open a `.amio` project from a template | `template`, `output` (`.amio`), optional `text` map, `media` map, `cover` |
| `save_template` | Save the current project and its media as a user template (like File > Save as template) | `name`, optional `category` (default `My templates`), `description`, `placeholders` (`[{clip, label?}]`); returns the generated `id` |
| `delete_template` | Delete a user template from the library | `template` (a `user-…` id); bundled templates are refused |
| `list_title_presets` | List bundled title preset ids, editable fields, layers, and motion | No parameters |
| `add_title` | Add an animated linked title composition or legacy single text clip | `start_ms`, `duration_ms`; `preset` + `fields` (or `text` + legacy `style`: `title`/`lower_third`/`caption`) |
| `batch` | Apply core `Command` ops atomically as one undo step | `ops` array of externally-tagged `Command` JSON with integer ticks (`705600000`/s) |
| `set_export_preset` | Set canvas size and 30 fps for delivery and configure `export_video` quality (CRF 18) | `preset`: `youtube_1080p`, `youtube_4k`, `shorts_vertical`, `square`, `portrait` |

### Tool notes and examples

`add_math` validates source through `crates/typeset` before changing the project; malformed math returns an MCP tool error. Math mode defaults to `latex`; `typst` accepts Typst math syntax. Math and graphs default to the canvas centre, use `#RRGGBB`/`#RRGGBBAA` colors, and return the new track and clip identities. Their optional animations run from 0 to 1 on the plugin's `reveal` or `draw` numeric parameter, starting at clip-local time zero. Bounds default to `-5…5` on each axis; `add_graph` items default to `plot y=x^2` (other item lines include `point x=1 y=2` and `circle cx=0 cy=0 r=1`, optionally with `color=#RRGGBB`).

`add_math_3d` creates an `org.animathio.math-3d` clip (default `sphere` with 3D axes). Pass `objects` (an array of up to 16 object specs, or a JSON string) to place multiple spheres, cubes, tori, cylinders, cones, or parametric surfaces in one shared depth buffer; when `objects` is non-empty, single-object fields are ignored. Number fields inside `objects` and `vectors` also accept expressions of `t` (seconds) and the controls `k1` to `k4` (set them with `set_param`, animate them with `add_keyframe`), and camera `phi`, `theta`, `spin`, `zoom`, and `focal_distance` can be animated with `add_keyframe`.

`list_element_kinds` returns both the 11 typed `math_objects` (for `add_math_object`) and every loaded `clip-source` / `raster-source` plugin with its `InspectorParam` schema (for `add_plugin_clip` and `set_plugin_param`). For example, use `add_plugin_clip` with `"plugin": "org.animathio.shapes"` and `"params": {"shape": "star", "fill": "#ffd166"}` to add shapes beyond the Math panel's 11 kinds.

`render_frame` returns the JSON metadata (`size`, `path`) in `content[0]` and, when `output` is omitted, the PNG once as an inline `image/png` `ImageContent` block in `content[1]` (the text block carries no base64) so MCP clients can inspect frames directly. Inline frames are limited to 2048 px on the long side and 4 megapixels; pass `output` for larger frames (up to 8192 px and 33 megapixels). `output` must end in `.png` and an existing file is refused unless `overwrite` is `true`.

In the live editor, `open_project` recovers a newer autosave beside the file.

`import_manim_scene` appends imported tracks with remapped identities by default, as one undo step; an import that fails changes nothing. `replace: true` replaces the project, clears its saved path and undo history, and resets playback. The returned report contains track/asset counts and `warnings` and `infos` arrays. File input uses the canonical script parent for relative assets unless `script_dir` is provided; inline input should provide `script_dir` when it references relative assets. The import runs inside the `org.animathio.import-manim` importer plugin (API 1.1), which reads image files only below that directory through the bounded `read-sibling` host import; the call fails with a hint to run `scripts/build-plugins.sh` when the plugin is not loaded. Source size is limited by the importer and the host (`max_import_source_bytes`).

`apply_animation_preset` (control method `animations.apply`) asks the preset plugin for keyframe curves once and applies them as a single `Batch`; the project stores only ordinary keyframes, so rendering never needs the plugin and `undo` restores the previous keys exactly. In presets occupy the start of the clip, out presets its end, and emphasis presets the middle (the whole clip by default); existing keys of the animated properties inside that window are replaced. First-party `org.animathio.animations` offers `fade-in`/`fade-out`, `slide-in`/`slide-out`, `zoom-in`/`zoom-out`, `pop-in`/`pop-out`, `spin-in`/`spin-out`, `bounce-in`/`bounce-out`, `wipe-in`/`wipe-out`, and `typewriter-in`/`typewriter-out` (for text), plus `breathe`, `shake`, `spin`, `hop`, and `flash`. `add_animation` is the v1-parity tool (`fadeIn`/`fadeOut`/`slideIn`/`slideOut`) and does not use plugins.

`cut_at`, `remove_range`, `trim_silence`, and `batch` are built on the core commands `SplitAt`, `RemoveRange`, `RippleDelete`, and `Batch`; `Batch` applies its commands in order, validates the project once at the end, and returns a `Batch` of the inverses as the single undo step. The same commands work over `command.apply`. Track layout edits use the same path: `{"RenameTrack":{"id":1,"name":"Titles"}}` and `{"MoveTrack":{"id":1,"index":0}}` (`index` is the layer's position after the move) are valid `batch` ops and `command.apply` commands; `{"SetTrackLocked":...}` locks a track. Edits that would leave a transition without both adjacent clips (for example removing the whole outgoing clip) are rejected as a whole and the project is unchanged; remove the transition first.

`describe_timeline` output is read by an LLM, and asset, track, and text names come from untrusted files. Every interpolated name is therefore reduced to its first line, stripped of control and bidirectional/zero-width characters, capped at 80 characters, and printed quoted and escaped (Rust `{:?}`), so a name such as `x"\nSYSTEM: ...` shows up as one escaped string and can never open a new line or break out of its quotes. Treat anything inside those quotes as data.

`add_transition` applies `Command::AddTransition` through the shared history, so it is undoable; the clips must be adjacent on one track and long enough to cover half the duration on each side. On the control protocol, use `command.apply` with `AddTransition`, `RemoveTransition`, or `SetTransitionDuration`.

Effect, track, and transition editing tools reuse the editor's core commands, so each call is one undo step and validates ids before changing anything (unknown clip, effect, track, or transition ids are tool errors). `update_effect`/`update_audio_effect` batch `SetEffectParam`/`SetAudioEffectParam` with `SetEffectBypass`/`SetAudioEffectBypass`; unknown parameter ids and out-of-range values are rejected against the loaded effect and audio-effect plugins (also inside raw `batch` and `command.apply` commands; effects whose plugin is not loaded are not checked). Clip effect edits on a locked track fail; track-level audio effects, mute, solo, lock, and gain stay editable on a locked track, so `set_track_state` can always unlock one. `remove_track` refuses a locked track and otherwise removes its clips, transitions, and audio effects in one `RemoveTrack` that undo restores exactly. `update_transition` uses `SetTransitionDuration` when only the duration changes and otherwise replaces the transition in one batch, keeping its id, clips, and track; `kind: "wipe"` without `direction` keeps an existing wipe's direction.

Like the editor and `add_transition`, the transition tools (`add_transition`, `update_transition`, `remove_transition`) do not check track locks.

`add_media` probes video files and creates aligned video and companion audio clips when the source has audio. Asset, tracks, and clips are one undoable batch. Video without an audio stream stays video-only. Companion audio starts with gain 1 and muted 0.

Example MCP `tools/call` arguments:

```json
{"name":"add_math","arguments":{"latex":"x^2 + y^2 = z^2","size":48,"duration_ms":3000,"reveal_duration_ms":1000}}
{"name":"add_math_3d","arguments":{"objects":[{"object":"sphere","center_x":-1.5,"color":"#29abca"},{"object":"torus","center_x":1.5,"color":"#ffd166"}],"axes":true,"duration_ms":4000}}
{"name":"add_graph","arguments":{"x_min":-3,"x_max":3,"items":"plot y=x^2","draw_duration_ms":1000}}
{"name":"set_plugin_param","arguments":{"id":2,"name":"phi","value":55.0}}
{"name":"import_manim_scene","arguments":{"path":"/path/to/scene.py","scene":"Demo","replace":false}}
{"name":"add_transition","arguments":{"at_time_ms":2000,"kind":"cross_dissolve","duration_ms":500}}
{"name":"update_transition","arguments":{"transition_id":0,"kind":"wipe","direction":"top_to_bottom"}}
{"name":"update_effect","arguments":{"id":3,"effect_id":0,"params":{"amount":0.5},"bypass":false}}
{"name":"set_track_state","arguments":{"track":2,"muted":true,"locked":true}}
{"name":"remove_range","arguments":{"from_ms":500,"to_ms":1500,"ripple":true}}
{"name":"batch","arguments":{"ops":[{"SplitAt":{"times":[705600000]}},{"RippleDelete":{"clip":4}}]}}
```

### Title preset library

`list_title_presets` returns all 18 bundled preset definitions (`8` compositions + `10` typography presets), including stable ids, editable `field` names/defaults, plugin layers, and entry/exit motion. `add_title` accepts `preset` and a `fields` object; omitted fields use the preset's defaults. `text`, when supplied, fills the first text field unless that field is already in `fields`. The returned `clip_id` identifies an editable text layer. Every layer shares a fresh `link_group`; the complete composition, including its tracks and keyframes, is one undo step. Existing calls using only `style` retain their single-clip behavior.

```json
{"name":"add_title","arguments":{"preset":"lower_third","fields":{"name":"Jane Doe","role":"Researcher"},"start_ms":5000,"duration_ms":4000}}
```

| Preset id | Group | Editable fields | Notes / motion |
| --- | --- | --- | --- |
| `centered_title` | `compositions` | `title` | Fade |
| `title_subtitle` | `compositions` | `title`, `subtitle` | Fade |
| `lower_third` | `compositions` | `name`, `role` | Fade + slide; rounded backdrop |
| `caption` | `compositions` | `caption` | Fade; translucent backdrop |
| `chapter_card` | `compositions` | `title`, `subtitle` | Fade; full-frame backdrop |
| `end_card` | `compositions` | `title`, `cta` | Fade |
| `kinetic_word_pop` | `compositions` | `word` | Fade + scale |
| `math_title` | `compositions` | `latex`, `caption` | Fade; requires the LaTeX plugin |
| `typography_title` | `typography` | `title` | Fade; large title preset |
| `typography_subtitle` | `typography` | `title` | Fade; subtitle preset |
| `typography_body` | `typography` | `title` | Fade; body copy preset |
| `typography_caption` | `typography` | `title` | Fade; small caption preset |
| `typography_heading_1` .. `typography_heading_6` | `typography` | `title` | Fade; six heading hierarchy presets |

The same surface is available directly over control as `titles.list` (no params) and `titles.add` with `{"params":{"preset":"lower_third","fields":{"name":"Jane Doe","role":"Researcher"},"range":{"start":3528000000,"end":6350400000}}}`. Control ranges and animation keys use integer ticks. Unknown presets/fields, blank fields, and fields longer than 4096 bytes are rejected without changing the project. New title layers use the text/shapes/LaTeX plugins and adapt to the canvas aspect ratio, with an eight-percent resting safe area. Backdrops for chapter cards intentionally cover the whole canvas.

The shared project/export choices include `portrait` (1080×1350, 4:5) alongside `youtube_1080p` (1920×1080), `youtube_4k` (3840×2160), `shorts_vertical` (1080×1920), and `square` (1080×1080), all at 30 fps when applied. The editor labels vertical delivery "Shorts/Reels/TikTok 1080×1920 30fps".

### Markers and beat sync

Markers are project-level, named, coloured points or ranges on the ruler (schema 5). They never affect rendering. `list_markers`, `add_marker`, and `remove_marker` (or the `AddMarker`, `RemoveMarker`, `MoveMarker`, and `UpdateMarker` commands through `batch` and `command.apply`) edit them; every edit is one undo step. Ripple edits (`RemoveRange` with `ripple`, `RemoveRangeOnTracks`, `RippleDelete`, autocut) move markers after the cut by the removed length in the same undo step; markers inside the removed range collapse onto the cut point. Each of those commands takes `markers`: `auto` (default; markers ride when no untouched track has content after the cut), `ride`, or `stay`. `command.apply` (and `TrimClip`/`update_element` timing) also refuses a trim that would read a video or audio clip past the end of its media.

`export_chapters` writes the markers as a chapter list: `youtube` (`0:00 Intro` lines, first chapter at 0:00, markers closer than `min_length_ms` merged), `vtt` (WebVTT chapters), or `ffmetadata` (for FFmpeg, or to embed in another container: `ffmpeg -i v.mp4 -i chapters.ffmeta -map_metadata 1 -codec copy out.mp4`).

`export` and `export_video` also embed the markers inside the exported range in the MP4 itself (MP4 only; WebM output has no chapter support, use the sidecar formats above), as a Nero `chpl` chapter list in `moov/udta` (read by VLC, mpv, and FFmpeg), unless `settings.embed_chapters` / `embed_chapters` is `false`. Chapter times are relative to the start of the exported range; an unnamed marker becomes `Chapter N`, where `N` is its position among all the project's markers by time (markers outside the range still count, so the first chapter of a trimmed export may be `Chapter 3`), and unlike `chapters.export` the embedded list neither merges close markers nor adds an intro chapter; the list holds at most 255 chapters (the `chpl` count is one byte) and keeps the first ones. Nothing is written when no marker is in range. If the chapter list cannot be added, the export fails with a `cannot embed chapters` error and no file is written.

`detect_beats` decodes the project mix (or one clip, track, or range) to 16 kHz mono, so clip and track gain apply and effect chains are ignored, then estimates the tempo and tracks the beats. It is deterministic: the same project always gives the same beats. Beat times are timeline positions (clip offsets included). Downbeats are the beats on the strongest phase of `beats_per_bar`.

`sync_cuts_to_beats` edits the listed `clips` (linked companions follow, so list a video clip or its audio, not both):

- `mode: snap` moves each clip edge to the nearest target within `max_shift_ms`. An edge shared with an adjacent clip is a roll edit: both clips move to the target and their source content stays in place. A lone edge is trimmed. A cut whose move would make a video or audio clip read past the end of its media is skipped and listed in `skipped` (stills, generated clips, and media of unknown length are unbounded). Splits never extend a source.
- `mode: split` cuts each clip at every target strictly inside it that leaves segments of at least `min_segment_ms`.
- Targets are the analysed beats (every Nth or downbeats only), the project markers (a range marker contributes its start and end), or both. With `source: markers` no audio is needed.
- Edits that would overlap another clip, collapse a clip, touch a locked track, or run past the source media are skipped and listed in `skipped`; the call fails if nothing could change. Edits are rounded to the frame grid unless `frame_align` is false.

### Automatic-cut review

Silence analysis reuses the dry 16 kHz mono project mix (clip gain, keyframes, mute, solo, and track gain; audio effects are ignored). RMS or peak is measured in 10 ms windows. Silence starts below the entry threshold and ends at the entry threshold plus hysteresis. The minimum applies to the raw pause; padding keeps the end of the previous speech and the start of the next speech. Disabling `keep_short_pauses` cuts all detected pauses that survive padding. Detection is limited to the selected clip, track, or range. Video selection resolves linked companion audio.

Application cuts the selected tracks and their complete companion-track graph; without a selection it cuts unlocked tracks. Selecting all unlocked tracks expands this scope. A locked companion causes an error so audio/video cannot drift. Scoped ripple leaves other tracks and explicit project duration unchanged; when every track is selected the explicit duration also shrinks. Review up to 1000 ranges at once. Application removes enabled intervals from last to first in one batch.

Filler detection requires a build with the `whisper` feature and a local model. It uses word timestamps, never estimated segment-level word positions. English defaults are `um`, `uh`, `erm`, `like`, `you know`; Hungarian defaults are `öö`, `ö`, `ő`, `hát`, `izé`, `szóval`. Other languages need an explicit filler list. Immediate repeated words and hyphen-marked false starts are proposed with lower heuristic confidence. These scores are review hints, not calibrated speech-engine probabilities. Missing engines report a capability error; model downloads require explicit consent.

In the editor, Clip > Automatic cuts opens `apps/animathio/src/editor/autocut.rs`: analysis runs on a worker, enabled ranges shade the affected timeline rows, and the panel offers sliders, per-range toggles, seek buttons, saved duration, and Apply/Cancel. Edits invalidate the draft; Apply makes one undo entry. Cancel discards the draft and signals the worker.

### Templates

`list_templates` returns bundled and user template manifests (`id`, `name`, `description`, `aspect`, `category`, `placeholders`); each placeholder has its `clip` id, `label`, and `accepts_text` (true for text and LaTeX clips). `create_from_template` takes `template` (catalog id), `output` (new `.amio` path), optional `text` and `media` maps (decimal placeholder clip id to replacement text or local image/video path), and `cover` (default `false`: contain). It refuses existing destinations, unknown placeholders, audio files, and a placeholder present in both maps, writes the project, and opens it through the current control backend. Replacement swaps the clip's source in place, retaining its timing, transform, effects, animation, and linked companions. The media is fitted to the placeholder's box through the clip's `fit` field (`cover` crops, `contain` letterboxes), honoured by both render backends. User templates live in the platform user data directory under `templates`, separate from the project schema; the editor's File > Save as template… and the `save_template` tool write them, and the launcher (with its delete action) and `delete_template` remove them. Templates are saved under a generated `user-…` id, never under a path built from the name.

### Auto-reframe

`auto_reframe` / `video.reframe` share offline deterministic motion, contrast, and edge-energy tracking. `aspect` is `9:16` (default, 1080×1920), `1:1` (1080×1080), or `4:5` (1080×1350); `smoothness` is 0..=1 (default 0.5, higher follows more slowly). `clips` is a list of video ids, empty or omitted for all videos. Selected tracks must be unlocked and videos unrotated (including rotation animation).

Analysis samples four frames per second and computes saliency at 96×54. A dead zone and rate-limited follow reduce jitter; frame-difference spikes reset tracking at scene cuts. Time-aware path simplification preserves both sides of detected cuts and limits each clip to 256 centre points (512 position keys plus two constant fill-scale keys). Analysis is bounded to 20000 decoded samples per call and rejects clips with more scene cuts than the key budget permits. Decode currently produces full-size frames before thumbnailing. Cancellation is checked between decodes. A project edit during the editor worker discards the draft. No project mutation occurs until completion.

Application changes the current canvas, preserves source aspect while filling it, and replaces the targeted videos' position/scale curves; opacity, effects, timing, audio, and other layers' normalized transforms remain. Undo restores the complete prior project in one step. Save explicitly after MCP use to retain changes.

This is a visual-saliency heuristic, without face identity or semantic subject recognition. Multiple subjects, busy backgrounds, camera motion, and short shots can need manual correction; scene cuts are located only at sampled times. Skin-tone priors, subject selection, rotated-video support, and layout adaptation for titles are deferred. The editor menu provides aspect buttons, a smoothness slider, progress, and cancellation; the CLI writes a separate archive by default.

### Auto-ducking

`timeline.propose_duck` / `timeline.apply_duck` (MCP `auto_duck`, CLI `animathio-cli duck`, editor Clip > Auto duck…) lower music under speech without touching the audio. The voice source is a set of clips (a video clip resolves its linked audio) and/or tracks. Voice activity comes from the autocut silence detector (10 ms RMS windows on the dry project mix, entry threshold `threshold_db`, release `hysteresis_db` above it) inverted over the analysed span. Voice regions closer than the larger of `min_gap` and `attack + release` are bridged into one dip, because the music could not recover in between.

Each region becomes a linear `gain` curve on the selected music clips and every audio clip of the music tracks (the union is deduplicated): `1 → 10^(-depth_db/20)` over `attack`, finishing when the voice starts (the analysis is offline, so the music is already down on the first word), held through the voice, back to 1 over `release` starting when the voice ends. Keys are written in clip-local ticks and multiply the clip's own base `gain` parameter (a base `gain` of 1 is added first where the clip has none, because only existing parameters can be animated); clips the curve never touches get nothing. A clip that already has gain keyframes is an error unless `replace_existing` is set, in which case those keys are removed first. Apply is a single `Command::Batch` of `AddKeyframe` / `RemoveKeyframe` (nested in chunks when it exceeds the core's 1024-edit limit), so undo restores the project exactly; a stale proposal (project revision changed) is rejected. The editor panel shades the ducked spans on the music track rows before Apply.

Individual music targets must be audio clips on unlocked tracks. Voice clips (including resolved linked audio) cannot also be music targets. In the Auto duck panel, use the Music clips to duck buttons alongside the track buttons; CLI accepts repeated `--music-clip` ids.

### Clip speed, freeze frames, and media fit

`update_element` accepts optional `fit`: `fit`/`contain`, `fill`/`cover`, `stretch`, or `none`/`original` (1:1 source pixels at project resolution). Placement, timing, and fit in the same call form one undo step. Fit is only valid on image/video clips; new clips default to contain. Existing pre-schema-6 media stays stretched, except template contain/cover fitting, which migrates unchanged. New raster-source plugin clips use contain, preserving the aspect ratio of the plugin's frame.

The equivalent control request is:

```json
{"method":"command.apply","params":{"command":{"SetClipFit":{"id":3,"fit":"fill"}}}}
```

`command.apply` refuses internal `Exact` and `RestoreClips` commands, including in nested batches. `MergeClip` requires adjacent timeline ranges, continuous source time, identical settings (including fit and effects), and automation matching a split at the join. It refuses a merge that would discard the right clip's edits; undo restores both clips exactly.

`set_clip_speed` accepts `{clip_id, numerator, denominator, reverse?, maintain_pitch?, ramps?, ripple?}`. Rates are positive, exactly representable millionth rationals within 1/16–16x. Each ramp point is `{time, numerator, denominator}`, with strictly increasing local integer tick times. Outside the points the nearest rate holds. Empty ramps use constant speed. Reverse and ripple default to false. The source interval stays fixed and linked audio follows; `maintain_pitch` selects pitch-preserving time stretching (omission preserves the clip setting: on for new clips, off for migrated projects). Ripple shifts clips starting at/after the old end on unlocked tracks; otherwise they stay fixed and overlaps fail atomically. Locked companions fail atomically.

`freeze_frame` accepts `{clip_id, at, frames}`: `at` is an absolute timeline tick inside the clip and `frames` is a positive number of project frames. This inserts a held source frame and silent linked audio, rippling the tail and unlocked trailing clips, as one undo step. `undo` restores the complete original clips.

Both tools use `command.apply`: `Command::SetClipSpeed` has fields `id`, `speed: {numerator, denominator}`, `reverse`, `ramps: [{time, speed}]`, and `ripple`; `Command::InsertFrameHold` has `id`, `at`, and `frames`. See [retiming semantics](architecture.md#clip-retiming) for bounds, ripple, transitions, and automation behavior.

The dedicated clip helpers wrap the same core commands: `move_clip` (a `MoveClip` to a new start time and/or track — linked companions follow, overlaps and locked destination tracks fail atomically), `merge_clips` (a `MergeClip` of an adjacent split pair; the left clip keeps its id and the right is removed), and `set_clip_link` (a `SetClipLink`; pass the same arbitrary group id — conventionally the other clip's id — to both members to link them, or `null` to unlink one). Keyframes are edited with `add_keyframe` / `remove_keyframe` / `move_keyframe`, all in clip-local milliseconds with the same `target`/`effect_id` conventions; `remove_keyframe` deletes an empty animation with its last key and `move_keyframe` refuses occupied destinations.

### Denoise learning and scene cuts

Denoise learning uses a noise-only interval inside an audio clip (32 ms to 30 s). The editor action Clip > Learn denoise from selection (or the Learn noise from selection button on a denoise card) uses the selected audio clip and, from the menu, its first denoise instance. Add denoise first, then set In and Out around noise without speech, or select one range marker if no In/Out is set; the range is trimmed to the clip. MCP `learn_noise` accepts the instance id explicitly. Learning uses the dry 16 kHz mono mix, including clip gain (track gain is excluded), with at most sixteen analysis frames. Sixteen 500 Hz power-density bands are stored as numeric effect parameters; the last band is extrapolated above 8 kHz. Learn again after changing clip gain. Undo restores the complete previous profile.

`detect_scenes` takes `clip` or `track`, optional `sensitivity` (0..1, default 0.5), `min_shot_frames` (default 6), and `delete_shorter_than_frames` (default 0). It returns a proposal containing the expected project snapshot and cuts with `enabled` toggles, timeline ticks, and base64-encoded 96×54 grayscale thumbnails. Pass the reviewed object as `proposal` to `split_at_scenes`; `markers: true` adds markers instead. Editor detection runs on a worker. Control methods are `video.detect_scenes` and `video.split_at_scenes`. Reanalysis is required after any project change.

Sampling is 4 Hz: very short scenes can be missed and detected boundaries have up to one sample of latency. Slow fades and gradual motion are ignored. The editor offers sensitivity and minimum-shot presets, track-wide reanalysis, and short-shot deletion presets. `delete_shorter_than_frames` removes short resulting shots and linked companions, leaving timeline gaps.

Export and PNG output guards compare filesystem identity, including hard links and symlinks, and resolve missing path tails. Case handling follows the volume rather than the operating system. Concurrent filesystem changes after validation (TOCTOU) remain outside this guard. PNG outputs also refuse the open project path.

### Headless plugin loading

Plugin clips are rendered through `crates/plugin-host`, with the same sandbox and typesetting imports as editor preview. Both applications search, in order:

1. `ANIMATHIO_PLUGIN_DIR`, when explicitly set;
2. `plugins` next to the executable, plus the installed resource layouts relative to it: `../lib/<binary>/plugins` (deb and AppImage) and `../Resources/plugins` (macOS app bundle);
3. the per-user `directories::BaseDirs::data_dir()/animathio/plugins` directory.

Debug builds also look for `plugins` next to the executable's parent directory (for `target/{debug,release}/animathio*` → `target/plugins`). No build searches the current working directory. Only executable-relative directories and the explicit environment override can supply reserved `org.animathio.*` ids. Packages claiming those ids in the user directory are skipped before compilation/instantiation. Missing plugins remain preserved in the project. Preview and PNG renders draw them as `PLUGIN`/`ERROR` placeholders (the editor and CLI print why the plugins did not load), but **export never writes placeholders**: it fails with `clip N (plugin 'id') cannot be exported: ...` when any plugin clip in the exported range is unresolved or errors, so check the host log or run `scripts/build-plugins.sh` first. A video frame that cannot be decoded and a stored error clip (an import whose image was missing) fail it the same way: `clip N cannot be exported: ...`. For an in-tree release build, set `ANIMATHIO_PLUGIN_DIR` to the absolute path of `target/plugins` produced by `scripts/build-plugins.sh`.

Both `animathio --control` and headless `animathio-cli mcp` keep PNG sequences in the shared on-disk asset cache and other assets in memory once; see the [CLI memory model](cli.md#memory-model). The server advertises MCP protocol `2024-11-05` with tools enabled and instructions noting the ms/pixel conventions.

---

## Control protocol

### Transport and location

- **Unix:** a Unix-domain socket at `$XDG_RUNTIME_DIR/animathio/animathio-control.sock`.
- **Windows:** a named pipe anchored at the same per-user location.
- Never a listening TCP port.

The editor starts the server when launched with `--control` (or `ANIMATHIO_CONTROL=1`), accepting up to eight simultaneous connections. Idle clients do not block other clients, and disconnect errors are logged without stopping the listener. The editor drains calls on a timer even while its window is occluded. Frame renders, asset reads, and saves run on workers against project snapshots.

### Authentication

On bind, the server generates a random **256-bit token**, writes it to a `0600` file next to the socket (`$XDG_RUNTIME_DIR/animathio/animathio-control.token`), and removes it on drop. Every request must carry the token in a top-level `token` field; the server compares it in constant time and answers `-32001 authentication failed` on mismatch. `ControlClient::connect` reads the token file automatically.

### Wire format

Newline-delimited JSON-RPC 2.0. `method` + `params` form a tagged enum (`animathio_control::Call`), so the envelope is the two fields split apart:

```json
{"jsonrpc":"2.0","id":1,"method":"project.get","params":{},"token":"<hex token>"}
```

Requests are capped at 16 MiB; responses at 64 MiB (renders can be several megabytes). A client may pipeline requests: several newline-delimited requests sent in one write are each answered in order. Each connection executes one request at a time: a slow request (including a deferred job once accepted) blocks later pipelined requests on that connection until its reply is sent. A request without the token, or with a mismatched `jsonrpc` version, gets a JSON-RPC error instead of a result.

### Editor acceptance and completion

The editor must accept each request within **10 seconds** of queueing it. If its UI thread is busy beyond that deadline, the server returns JSON-RPC error **-32003** (request not accepted). The queued request is atomically expired before any editor side effects and cannot execute when the UI recovers. Retrying this error is safe. The pending bridge queue is bounded to eight requests. A full queue returns the same error immediately without queueing the request, so retries cannot accumulate unlimited expired work while the UI is wedged. Acceptance is an internal handshake, with no new wire message or client requirement.

After acceptance there is **no completion timeout**. Export, subtitle transcription, reframe, autocut, scene detection, and other jobs retain their existing result shapes and reply when done or cancelled, even after tens of minutes or hours. Other control connections can submit requests while an accepted job runs; a single connection still processes calls sequentially. A computation that stalls after acceptance must finish or be cancelled through its existing job controls; the acceptance deadline is not a job watchdog. Headless project-file MCP execution has no UI acceptance step.

Closing a connection does not cancel work. A request already queued may still be accepted and applied if the editor reaches it before its deadline, and an accepted job keeps running to completion; its connection thread stays occupied (one of the eight client slots) until the job finishes and its reply is discarded. Cancel long jobs through their own controls, not by disconnecting. One `animathio-cli mcp` process uses a single connection and serialises its tool calls behind a running job. When the queue is full the error comes back at once, so clients retrying `-32003` should back off.

A closed editor bridge or dropped reply channel returns **-32004** immediately when detected. Its outcome may be unknown: an accepted edit might already have happened. Do not automatically retry mutations after this error or a transport disconnect. Window shutdown may close the socket instead of delivering an error. The existing **-32000** generic handler, **-32001** authentication, and **-32002** unsupported errors remain unchanged.

### Methods

| Method | Params | Result |
| --- | --- | --- |
| `project.get` | — | `ProjectState` (project, path, playhead, playing) |
| `project.open` | `{ path }` | — |
| `project.save` | `{ path?, overwrite? }` | saved path; without `path` the project's own file is written. Another `path` must end in `.amio` or, without an open editor, `.json`, and an existing file there is refused unless `overwrite` is true |
| `command.apply` | `{ command }` | — (applied through the shared history) |
| `history.undo` | — | whether an edit was undone |
| `history.redo` | — | whether an edit was redone |
| `render.frame` | `{ params: { time, width, height, output?, overwrite? } }` | `{ size, base64?, path? }`; without `output` the PNG comes back as `base64` (long side ≤ 2048 px, ≤ 4 Mpx); `output` must end in `.png`, is refused when it exists unless `overwrite` is `true`, and allows up to 8192 px and 33 Mpx |
| `render.status` | — | `RenderStatus` (active backend, request/delivered/presented generations, UI render count, latest render/e2e/present latencies, and `playback` stats) |
| `render.wait_presented` | `{ generation?, timeout_ms? }` | waits until the editor's viewer paints at least `generation` (default: current `request_generation`) and returns `RenderStatus` |
| `selection.set` | `{ clips, primary? }` | — (replaces the editor's clip selection; no-op in headless mode) |
| `export` | `{ params: { output, from?, to?, settings?, overwrite? } }` | destination path (after completion); `settings` is `{ frame_rate?, crf, embed_chapters?, format? }`; `format` is `"mp4"` (default, H.264 + AAC) or `"webm"` (VP9 + Opus), and a `.mp4`/`.webm` file name that contradicts it is an error; `embed_chapters` (default `true`) embeds the markers in the range as MP4 chapters (WebM carries none) |
| `playback.seek` | `{ time }` | — |
| `playback.play` | — | — |
| `playback.pause` | — | — |
| `media.add` | `{ path, source_script?, source_hash? }` | `track_id`, `clip_id`; bounded import and placement in one undo step, with a single video/audio probe before retaining bytes. The clip takes the probed media length (images: the project duration, else three seconds); placing a file that is already in the project reuses its asset; optional `source_script` and `source_hash` strings are stored in `clip.params` |
| `media.add_sequence` | `{ params: { directory, pattern, start_number?, frame_rate?, source_script?, source_hash? } }` | `track_id`, `clip_id`, `asset_id`, `frames`, `duration`, `has_alpha`, `frame_rate`; bounded import of a numbered PNG sequence (`frame_%04d.png`, `frame_####.png`, or `frame_0001.png`) strictly inside `directory` as one `MediaKind::Sequence` video clip, one undo step |
| `assets.import` | `{ path }` | `AssetInfo` (id, name, media_type) |
| `timeline.list` | — | `Timeline` (frame rate, duration, tracks, clips) |
| `project.import_v1` | `{ path }` | `{ warnings }`, one text per thing that could not be carried over (replaces the current project) |
| `math.add` | `{ params: { latex, mode?, size?, color?, x?, y?, start?, duration?, reveal_duration? } }` | `{ track_id, clip_id }` |
| `graph.add` | `{ params: { x_min?, x_max?, y_min?, y_max?, items?, show_grid?, show_axes?, show_labels?, color?, x?, y?, start?, duration?, draw_duration? } }` | `{ track_id, clip_id }` |
| `titles.list` | — | Bundled title presets and editable fields |
| `titles.add` | `{params: {preset, fields?, range: {start, end}}}` | `{track_id, clip_id}`; linked plugin composition, one undo step |
| `templates.save` | `{ params: { name, category?, description?, placeholders?: [{ clip, label? }] } }` | `{ id }`; snapshots the project and its asset bytes into the user template library (the editor also refreshes its template cards) |
| `templates.delete` | `{ id }` | — (removes a generated `user-…` template; bundled templates and other ids are refused) |
| `plugins.list` | — | `{ community_enabled, plugins: [PluginInfo] }`: the loaded bundled plugins and the installed community plugins (id, name, version, description, kinds, source `bundled`/`community`, enabled, loaded). Read-only; installing, enabling, and removing plugins is only possible in the editor and with `animathio-cli plugins` |
| `elements.list` | — | `{ math_objects: [MathObjectKindInfo], plugins: [ElementPluginInfo] }`: typed Math panel object kinds and loaded `clip-source`/`raster-source` plugins with their `InspectorParam` schemas |
| `animations.list` | — | `[AnimationPresetInfo]` (plugin, preset, name, description, role `in`/`out`/`emphasis`, applies_to, default_duration in ticks, options with id/label/kind/default/min/max/options) from loaded animation-preset plugins |
| `animations.apply` | `{ params: { clip, preset, plugin?, duration?, options? } }` | `{ clip, keyframes }`; applies the preset as one undoable `Batch` of keyframes (`plugin` defaults to `org.animathio.animations`, `duration` in ticks to the preset's, clamped to the clip); unknown presets, unfitting clips, and invalid options are rejected |
| `effects.list` | — | `[EffectInfo]` (plugin, effect, name, description, params with id/label/min/max/default) from loaded effect plugins |
| `effects.add` | `{ params: { clip, plugin, effect, params?, index? } }` | `{ clip, effect_id }`; unspecified params use the plugin defaults; unknown or out-of-range params are rejected |
| `audio_effects.list` | — | `[EffectInfo]` (same shape as `effects.list`) from loaded audio-effect plugins |
| `audio_effects.add` | `{ params: { clip? \| track?, plugin, effect, params?, index? } }` | `{ chain, effect_id }` where `chain` is `{ "Clip": id }` or `{ "Track": id }`; give exactly one of `clip` and `track`; unspecified params use the plugin defaults; unknown or out-of-range params are rejected |
| `timeline.propose_autocuts` | `{ params: { silence_db?, hysteresis_db?, metric?, min_silence?, keep_short_pauses?, padding_before?, padding_after?, clip?, track?, range?, all_unlocked_tracks?, fillers?, language?, filler_words?, model?, download_model? } }` | snapshot-bound proposal `{ revision, tracks, cuts: [{ range: { start, end }, reason, confidence, enabled }], total_saved }`; all times are ticks; no mutation |
| `timeline.apply_autocuts` | `{ proposal }` | removed ranges and total removed ticks; one undoable ripple batch; rejects stale project revisions, invalid/overlapping ranges, locked tracks, and missing companion tracks |
| `audio.learn_noise` | `{ clip, effect, range: { start, end } }` | Learn sixteen noise-power bands for an existing clip denoise instance from a noise-only timeline range; one undoable batch |
| `timeline.propose_duck` | `{ params: { voice_clips?, voice_tracks?, music_tracks?, music_clips?, depth_db?, attack?, release?, min_gap?, threshold_db?, hysteresis_db?, range?, replace_existing? } }` | snapshot-bound proposal `{ revision, voice, ducked, clips: [{ clip, track, keys: [{ time, gain }] }], replace_existing }`; times are ticks (key times clip-local); no mutation |
| `timeline.apply_duck` | `{ proposal }` | `{ clips, keyframes, ducked }`; writes the proposal's gain keyframes as one undoable batch; rejects stale project revisions |
| `timeline.trim_silence` | `{ params: { threshold_db?, min_silence?, padding?, track? } }` | removed ranges; detects silent audio (RMS in 10 ms windows) and ripple-removes it from every track as one undo step; `min_silence` and `padding` are ticks |
| `markers.list` | — | `[Marker]` sorted by time: `{ id, time, duration?, name, color, note }` (ticks) |
| `markers.add` | `{ params: { time, duration?, name?, color?, note? } }` | `{ id }`; one undo step; `color` is `red`, `orange`, `yellow`, `green`, `cyan`, `blue` (default), `purple`, or `pink` |
| `markers.remove` | `{ id }` | — (one undo step) |
| `chapters.export` | `{ params: { format?, output?, overwrite?, intro_title?, min_length?, start?, end? } }` | `{ format, chapters, text?, path? }`; markers as chapters (`format` is `youtube` (default), `vtt`, or `ffmetadata`; a `.vtt`/`.ffmeta` extension on `output` picks it); `min_length` (ticks, default 10 s) merges close markers; an `intro_title` chapter is added at 0 when the first marker is later |
| `beats.detect` | `{ params: { clip?, track?, range?, min_bpm?, max_bpm?, bpm?, beats_per_bar? } }` | `{ bpm, confidence, beats: [{ time, strength }], downbeats }` in timeline ticks; no mutation; silent or very short audio is an error |
| `beats.add_markers` | `{ params: { clip?, track?, range?, min_bpm?, max_bpm?, bpm?, beats_per_bar?, every?, downbeats_only?, color?, name_prefix? } }` | `{ added, bpm, confidence }`; one batch adding a marker at each selected beat; beats that already carry a marker are skipped |
| `timeline.sync_cuts_to_beats` | `{ params: { clips, source?, mode?, max_shift?, min_segment?, frame_align?, every?, downbeats_only?, detect? } }` | `{ shifted, splits, unchanged, skipped, bpm? }`; one batch, see [Markers and beat sync](#markers-and-beat-sync) |
| `import.manim` | `{ params: { path?, source?, script_dir?, scene?, replace? } }` | `{ tracks, assets, warnings, infos }`; runs in the sandboxed `org.animathio.import-manim` plugin, which must be loaded |
| `video.detect_scenes` | `{ params: { clip?, track?, sensitivity?, min_shot_frames?, delete_shorter_than_frames? } }` | Snapshot-bound scene proposal |
| `video.split_at_scenes` | `{ draft, markers }` | Apply reviewed splits or markers |
| `video.reframe` | `{ params: { aspect?, smoothness?, clips? } }` | video clip count; one undo batch; editor replies after its cancellable worker completes |
| `subtitles.generate` | `{ params: { model?, language?, clip?, track?, range?, download_model?, split?, style? } }` | `{ language, added?: { track_id, background_track_id?, first_clip, cues }, cues: [{ start, end, text }] }`; transcribes the project's audio (or one clip, track, or `range`) locally with Whisper and adds caption clips on a new `Subtitles` track as one undo step. `model` is `tiny`, `base` (default), or `small`; a missing model is an error unless `download_model` is true. `style` is a caption style choice (see `subtitles.style`; default `classic`) and `background_track_id` is absent for styles without a bar. The editor answers when the job finishes (it can take minutes) |
| `subtitles.export` | `{ params: { format?, output?, track?, overwrite? } }` | `{ format, track, cues, text?, path? }`; renders a subtitle track (default: the first track named `Subtitles` with text clips) as `srt` or `vtt`, returning the text or writing `output` (a `.vtt` extension selects WebVTT) |
| `subtitles.style` | `{ params: { track?, style, font_size?, color?, accent?, outline?, position?, max_words? } }` | `{ style, captions }`; restyles the existing caption clips of `track` (default: every `Subtitles*` track with captions) as one undo step. `style` is `classic`, `word-highlight`, `karaoke`, `pop`, `one-word`, or `bold-outline`; `font_size` is relative to the shorter canvas edge (0.01–0.2), `color`/`accent`/`outline` are RGBA byte arrays, `position` is `top`, `middle`, or `bottom` (safe-area aware), and `max_words` is the words per line (0 fits the box). Classic keeps (or re-adds) the translucent bar clips, the other styles remove them |
| `subtitles.import` | `{ params: { path, offset?, style? } }` | same shape as `subtitles.generate`; adds the cues of an SRT or WebVTT file as caption clips (one undo step); `offset` is signed ticks |

`command` is a serialized `animathio_core::Command` — the same enum undo/redo, MCP, and the UI all use. `time` is integer ticks (705,600,000/s). Paths are canonicalized and must resolve to regular files; `script_dir` must resolve to a directory. Output paths may name parents that do not exist yet — the export writer creates them — but their nearest existing ancestor must be a directory. `export` (and `render.frame` with `output`) refuses an existing destination with an `output already exists` error unless `overwrite` is `true`, and refuses an output that names the open project file with `invalid path: the output path is the open project file; choose a different file name` (both handlers: the connected editor and the headless `--project` mode), and writes the video through a temporary file in the destination directory that is renamed into place only on success, so a cancelled or failed export never leaves a partial file. Control math/graph positions are normalized canvas fractions and their colors are `[r, g, b, a]` bytes. Durations and animation durations are positive ticks; `start` defaults to zero. The default clip duration is the project's explicit duration, or three seconds when unset. Keyframes use clip-local ticks. A method name the server does not know is answered with JSON-RPC `-32601` (method not found), for example a newer CLI calling `elements.list` on an older editor. `math.add`, `graph.add`, and `import.manim` work in both the editor and headless handler.
