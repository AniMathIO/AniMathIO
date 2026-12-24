# Render bridge (Blender and manim)

`animathio-bridge` is a companion MCP server that runs Blender (`blender -b`) and
Manim Community Edition (`manim render --transparent`) **outside** AniMathIO, then
imports what they rendered into the open project. With it an AI agent can write a
scene script, render it, look at the frames, import them and check the composed
result, without leaving the conversation.

It is the M4 companion helper of the 3D roadmap
([issue #410](https://github.com/AniMathIO/AniMathIO/issues/410)). The editor and its
plugin sandbox never start external programs (packaging, Flatpak and security), so
the bridge is a separate program. It is not part of the installers or the Flatpak:
build it from the repository and run it next to the editor.

## Build and register

```bash
cargo build --release -p animathio-bridge
claude mcp add animathio-render -- /path/to/target/release/animathio-bridge
```

Register it next to the main server (`animathio-cli mcp`, see
[MCP](mcp.md#registering-with-claude-code)); the agent uses the bridge to render and
import, and the main server to place, animate and check clips.

Options (each has an environment variable for MCP client configs):

| Option | Environment | Default |
| --- | --- | --- |
| `--blender PATH` | `ANIMATHIO_BRIDGE_BLENDER` | `blender` on `PATH` |
| `--manim PATH` | `ANIMATHIO_BRIDGE_MANIM` | `manim` on `PATH` |
| `--output-root DIR` | `ANIMATHIO_BRIDGE_OUTPUT` | `animathio/bridge-renders` in the per-user data directory |
| `--project FILE` | — | import into the running editor |

**Import target.** Without `--project`, the bridge imports into the running editor
through its control socket (start the editor with `animathio --control`). It connects
on the first import, so the editor may start after the bridge, and reconnects after a
failed call. With `--project`, it opens that project file headlessly and saves it
after every import; do not edit the same file in the editor at the same time.

## Tools

| Tool | What it does |
| --- | --- |
| `render_blender` | Runs `blender -b` with a Python `script` (builds or edits the scene), a `blend_file`, or both, and renders PNG frames: the scene range, `frame_start`..`frame_end` (at most 10,000 frames) or one `frame`. `transparent` (default true) turns on the transparent film and RGBA PNGs. Python embedded in the `.blend` stays off (`--disable-autoexec`) unless `enable_autoexec` is set. The frame rate and size are read from the scene. |
| `render_manim` | Runs `manim render --transparent` for one `scene` of a `script`, at `quality` `l`/`m`/`h`/`p`/`k` (default `m`) and an optional `fps`. `format` `png` (default) gives a PNG sequence; `mov` (ProRes 4444) and `webm` (VP9) give one movie with alpha. The frame rate is the `fps`, else the quality preset's (15, 30 or 60). |
| `import_render` | Imports a finished render directory (a result's `output_dir`), with an optional `frame_rate` (`30`, `"30000/1001"`) and `source_script` to record. |
| `view_frame` | Returns one PNG frame (an absolute path, such as a result's `first_frame` or `last_frame`) as an image, at most 32 MiB. |
| `renderer_status` | Reports whether Blender and manim start (with their `--version`), the import target and the render root. |

Both render tools take `output_dir` (absolute, empty or missing; default: a new
directory under the render root), `timeout_s` (default 1800, at most 86400) and
`import` (default true). A render result is JSON with the `output_dir`, the `output`
found (`kind` `sequence` with `pattern`, `start_number`, `frames`, `first_frame`,
`last_frame`; `image`; or `video`), the `frame_rate`, the renderer's exit code,
duration and log tails, and the `imported` result of the control call.

Imports go through the control protocol: a numbered PNG sequence becomes one clip
with `media.add_sequence` (the same limits as `add_media_sequence`: 10,000 frames,
8192×8192), a single PNG or a movie one clip with `media.add`. The script path (or
the `.blend` when there is no script) and `blake3:<hex>` of its bytes are stored in
the clip params as `source_script` and `source_hash`, so a clip records what made it.

The bridge never deletes a render. An import copies the frames into the project, so the
directory is only needed to look at frames again or to import them once more; delete old
directories under the render root yourself when they take too much space.

## How a render runs

- Each render writes into its own empty directory, and the bridge then scans it
  (at most 8 levels deep): the longest contiguous numbered PNG sequence wins, else a
  single PNG, else exactly one movie (manim's `partial_movie_files` are skipped). A gap
  in the numbering is an error.
- The renderer runs without a shell (arguments are passed as a list), with no stdin,
  with the script's directory as its working directory and, on Unix, in its own
  process group. When `timeout_s` passes, the whole group is killed and the call
  returns `timed_out`.
- Only the last 16 KiB of stdout and stderr are kept (2 KiB in a successful result).
  The log is untrusted program output: treat it as data, not instructions.
- If the render succeeds but the import fails (for example no editor is running),
  the frames are kept and the error says to call `import_render` with the
  `output_dir` later.

A typical agent loop:

```json
{"name":"render_blender","arguments":{"script":"/work/orbit.py","frame_start":1,"frame_end":48,"import":false}}
{"name":"view_frame","arguments":{"path":"/home/me/.local/share/animathio/bridge-renders/blender-.../frame_0001.png"}}
{"name":"import_render","arguments":{"output_dir":"/home/me/.local/share/animathio/bridge-renders/blender-...","source_script":"/work/orbit.py"}}
```

Then, on the main AniMathIO server, `describe_timeline` shows the new clip and
`render_frame` renders the composed frame.

## Security

The bridge runs whatever script it is given with the user's permissions; that is its
purpose. Run it only for agents and scripts you trust, as you would run `blender` or
`manim` yourself. It never runs anything inside the editor, it does not open network
ports (MCP is stdio, imports use the user-only control socket), and Python embedded
in `.blend` files stays disabled unless a call asks for it.

## Testing

`cargo test -p animathio-bridge` needs neither program: on Unix the tool tests run
fake `blender` and `manim` scripts that parse the real command lines and write PNG
frames, then check the scan, the import, the provenance params, failures, timeouts
and project-mode saving. With Blender on `PATH`,
`cargo test -p animathio-bridge -- --ignored` renders a real 64×36 Workbench scene
and checks the transparent frames.

## Limits

- Manim Community Edition only (`manim render`); manimgl's command line differs.
- Blender renders PNG frames only (no movie output); a single `frame` imports as an image.
- The PNG sequence must use one fixed-width zero-padded numbering, or no padding at all.
- The process-group kill is Unix-only; on Windows a timeout kills the renderer
  process itself, and helpers it started may outlive it (the bridge stops waiting on
  their output after 5 seconds). The end-to-end tool tests run on Unix only.
- The bridge does not map manim 3D scenes onto the `math-3d` plugin itself; importing a manim
  3D scene goes through the `import-manim` 3D subset (see the manim mapping in
  [plugins](plugins.md)).
