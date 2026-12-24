# Plugin authoring guide

Start with the [plugin template, examples and community index](https://github.com/AniMathIO/plugins).

AniMathIO 2 plugins are sandboxed **WebAssembly components** (wasmtime,
[Component Model](https://component-model.bytecodealliance.org/), WIT). Each plugin
is compiled to `wasm32-wasip2` and packaged as an `.amplugin` — a zip containing
`plugin.toml` (metadata) and `plugin.wasm` (the component).

A plugin is a pure function of `(params, time)` returning vector scenes — or, for an
*effect* plugin, a pure function of `(pixels, params, time)` returning pixels, or for an
*audio-effect* plugin, a pure function of `(PCM block, params, state)` returning PCM. An
*animation-preset* plugin turns a preset choice into keyframe curves once, when the preset
is applied, and an *importer* plugin turns source bytes into a command document the host
validates and replays. A plugin never
touches files, sockets, the GPU or a font engine directly. Everything it needs is
provided by **host imports**.

The editor's Library → Plugins tab lists every loaded plugin kind, version, id,
first-party or third-party origin, enabled status and source bundle file (full path on hover). Clip-source creation cards live in
Elements (third-party sources under Plugins); title presets live in Titles and
effects/animations in Effects. Community plugins can be installed and enabled live. The inventory also shows package load failures.
## Installing community plugins

Besides the first-party plugins that ship with AniMathIO, you can install third-party
**community plugins** (`.amplugin` files). They are sandboxed exactly like first-party
plugins (no network or file access, memory and time limits), but they are third-party code
that AniMathIO does not audit, so they are **off by default** and every plugin has to be
enabled explicitly.

### Trust model

1. **Global switch.** "Community plugins" (Library → Plugins in the editor, or
   `animathio-cli plugins community on|off`) is off by default. While it is off no community
   component is loaded or executed; Installed can still display bundle metadata.
2. **Per-plugin flag.** An installed plugin starts **disabled**. It loads only when the
   switch is on *and* the plugin is enabled (`animathio-cli plugins enable <id>`).
3. **No impersonation.** Community plugins cannot use the reserved `org.animathio.*` ids, so
   they can never replace a first-party plugin, and they cannot reuse the id of another
   installed community plugin (installing the same id again requires `--force`, an update).
4. **Verified installs.** Installing from a URL needs `https://` and the package's expected
   SHA-256; the hash is checked before anything is written. The package must then pass the
   normal package reader, manifest validation and ABI check. The file is written atomically.
   `ANIMATHIO_NO_UPDATE_CHECK=1` does not block an explicit install: it is a user action.

The trust settings are one small JSON file, `community-plugins.json` (`enabled` switch and
the enabled plugin ids), in the editor's configuration directory. The editor, the CLI and
the control handler all read the same file. `ANIMATHIO_PLUGIN_SETTINGS` overrides its path.

### Browse and install in the editor

The Library's Plugins tab holds the one global switch (Preferences only reports it and links
there). A permanent caption under the switch says "Community plugins run sandboxed and are
not reviewed."; turning the switch on adds a short note, and the Installed and Browse tabs
appear. Installed community plugins use the same card layout as built-in ones (icon, name,
one switch, a description, an origin and version caption, Source link; the plugin id, package
file and ABI sit behind Details) and a danger-styled Remove that asks for confirmation
first. A registry install shows "SHA-256 verified". Install from a local file
is the + button at the top of the Library while the Plugins tab is open. First-party plugins
remain on and cannot be removed here. Search by name, author, description or id; inspect the licence, version,
minimum ABI, incompatibility reason and source link before installing. Installs start
disabled, then Enable on the Browse card or in Installed loads them live. Updates are offered when the fetched version is
newer, never installed automatically. Delisted installed plugins retain their files and
show the registry's reason. Missing project plugins are named above the workspace, with
Install when a compatible entry is in the fetched index.

The editor fetches one [community index](https://raw.githubusercontent.com/AniMathIO/plugins/main/community-index.json)
on an explicit Browse click. It uses a bounded ureq client with connection/overall timeouts,
`AniMathIO/<version>` User-Agent and ETag conditional requests; no personal data is sent.
No registry network request runs automatically, including while the switch is off.
`ANIMATHIO_NO_UPDATE_CHECK=1` does not block an explicit Browse or Install action.
Failures show Retry without blocking editing. Download size, SHA-256, package id, version,
kinds and ABI must match the index before the store writes the package. Compatibility
uses the host's manifest validator. Install from file uses the existing native dialog and
the same store validation, without a registry hash for a local file.

`ANIMATHIO_COMMUNITY_INDEX_FILE` overrides the fetched index with a local JSON file for
offline development/screenshots. It is read only when Browse is clicked; downloads still
use the indexed HTTPS release URLs. UI tests inject both transports and use the frozen
hello package, so no network is needed.

| Installed (SHA-256 verified) | Browse (live registry) |
| --- | --- |
| ![Installed plugins](../docs/screenshots/community-installed.png) | ![Community registry](../docs/screenshots/community-browse.png) |

### Folders

| OS | Community plugin folder | Settings file |
| --- | --- | --- |
| Linux | `~/.local/share/animathio/plugins` | `~/.config/animathio/community-plugins.json` |
| macOS | `~/Library/Application Support/animathio/plugins` | `~/Library/Application Support/org.AniMathIO.AniMathIO/community-plugins.json` |
| Windows | `%APPDATA%\animathio\plugins` | `%APPDATA%\AniMathIO\AniMathIO\config\community-plugins.json` |

Community folder entries must be regular files; symlinks and special files are rejected.

`ANIMATHIO_USER_PLUGIN_DIR` overrides the plugin folder (useful for tests and portable
setups). `ANIMATHIO_PLUGIN_DIR` is unrelated: it is the developer override for *bundled*
plugins and may use reserved ids.

### From the command line

```bash
animathio-cli plugins install ./my-plugin.amplugin
animathio-cli plugins install https://example.org/my-plugin.amplugin --sha256 <64 hex characters>
animathio-cli plugins community on
animathio-cli plugins enable com.example.my-plugin
animathio-cli plugins list --json
animathio-cli plugins disable com.example.my-plugin
animathio-cli plugins remove com.example.my-plugin
```

`plugins list` shows each installed plugin and whether it is enabled; `plugins remove`
deletes the file and the enabled flag. Renders and exports from the CLI (and the control
handler) load the enabled community plugins like any other plugin.

### In the editor: no restart

Installing, updating, enabling, disabling or removing a plugin in Library → Plugins takes
effect in the running editor, as does turning "Community plugins" on or off. Saving
Preferences also picks up changes made with the CLI. `PluginHost::sync_community_plugins`
updates the inspector and control plugin lists, and the timeline preview re-renders with
the updated clip sources and effects. Math previews pick up the settings on their next
render. Playback starts a fresh mixer cache when the loaded plugins change.

Clips of an unloaded or missing plugin show a placeholder in the preview and fail an export.
Playback skips unloaded audio effects with a warning, and export fails if they are still in
use.
`plugins.list` / `list_plugins` (see `docs/mcp.md`) report what is installed and loaded;
installing and enabling are deliberately not part of the control protocol.

## The WIT world

The contract is `crates/plugin-api/wit/plugin.wit`:

```wit
package animathio:plugin@1.5.0;

interface types { /* shared vector + schema types, see below */ }

interface host {
    use types.{path, math-mode, typeset-result, diagnostic};
    shape-text: func(text: string, font-size: f32) -> result<list<path>, diagnostic>;
    typeset-math: func(source: string, mode: math-mode, font-size: f32) -> result<typeset-result, diagnostic>;
    svg-to-paths: func(svg-xml: string) -> result<list<path>, diagnostic>;
    limits: func() -> list<tuple<string, u64>>;
    log: func(message: string);
}

world source-plugin {
    import host;
    use types.{manifest, scene, param-map, size, diagnostic};

    export describe: func() -> manifest;
    export render-clip: func(params: param-map, time-ticks: s64, size: size) -> result<scene, diagnostic>;
}

// Effect plugins implement this world instead (see "Effect plugins" below).
world effect-plugin {
    import host;
    use types.{manifest};
    export describe: func() -> manifest;
    export frame-effects;
}

// Audio-effect plugins implement this world (see "Audio-effect plugins" below).
world audio-effect-plugin {
    import host;
    use types.{manifest};
    export describe: func() -> manifest;
    export audio-effects;
}

// API 1.1: animation presets (see "Animation-preset plugins" below).
world animation-preset-plugin {
    import host;
    use types.{manifest};
    export describe: func() -> manifest;
    export animation-presets;
}

// API 1.1: importers, which also import bounded sibling-file reads
// (see "Importer plugins" below).
world importer-plugin {
    import host;
    import import-files;
    use types.{manifest};
    export describe: func() -> manifest;
    export importer;
}

// API 1.4: clip sources that render RGBA8 pixels (see "Raster-source plugins" below).
world raster-source-plugin {
    import host;
    use types.{manifest};
    export describe: func() -> manifest;
    export raster-source;
}

// API 1.5: raster sources that read the project assets their parameters name
// (see "Reading project assets" below).
world asset-raster-source-plugin {
    include raster-source-plugin;
    import asset-read;
}
```

ABI 1.2 adds an opt-in source world:

```wit
world colored-source-plugin {
    include source-plugin;
    import math-colors;
}
```

ABI 1.3 adds another, for sources that animate glyphs one by one:

```wit
world text-layout-source-plugin {
    include source-plugin;
    import text-layout;
}
```

A clip-source component implements the two exports of `world source-plugin`.
Effects implement their separate worlds; no unused stubs are required in 1.0.
The legacy adapter retains the old source world's reserved vector-effect and
curve hooks, without making them part of the frozen 1.0 contract.

### API versions and compatibility policy

The current contract is `animathio:plugin@1.5.0`. ABI 1.5 adds the `asset-read` interface
and the opt-in `asset-raster-source-plugin` world (raster sources that read project assets).
ABI 1.4 added the separate
`raster-source` interface and `raster-source-plugin` world (clip sources that return pixels).
ABI 1.3 added the
`text-layout` interface and opt-in `text-layout-source-plugin` world. ABI 1.2 added the
`math-colors` interface and opt-in `colored-source-plugin` world; all 1.0/1.1/1.2
records, functions and existing worlds retain their layouts and behavior.
ABI 1.1 added two
worlds (`animation-preset-plugin`, `importer-plugin`) and one new interface that only
the importer world imports (`import-files`). 1.1 changes no existing record, enum,
variant, function or world, so every 1.0 component loads and runs unchanged (the
checked-in frozen `hello-1.0.0` fixture and the 0.2.x fixtures are tested against this
host, as are frozen 1.1 (`animations-1.0.0`), 1.2 (`latex-1.3.0`), 1.3 (`glyphs-1.0.0`) and
1.4 (`orbit-sphere-1.0.0`) components built from the revisions before ABI 1.1, 1.3, 1.4 and 1.5; see `crates/plugin-host/tests/fixtures/README.md`). ABI semver is independent of the
application's version and each plugin's own version. The Rust SDK crate keeps
its workspace version; `API_VERSION` identifies the component ABI. Its
host-side kind and error enums are non-exhaustive so SDK callers handle future
host classifications/errors with a fallback. Package `api_version` is
an exact stable semantic version naming the **minimum host ABI required**, not a
Cargo-style range. This host supports `1.0.0` through `1.5.0` and explicitly adapts legacy
`0.2.0`, `0.2.1`, `0.2.2`. It rejects malformed versions, prereleases, build
metadata, unknown majors and requirements newer than its implemented ABI before
compiling the component. Merely changing `plugin.toml` cannot upgrade a component.
A 1.x component imports and exports interfaces at the minor its WIT came from; the
host's linker satisfies `@1.0.0` through `@1.4.0` imports with its `@1.5.0` definitions (Wasmtime
semver matching) and looks up exports at every implemented 1.x minor, newest first.
The `animation-preset` and `importer` kinds require `api_version = "1.1.0"`, the
`raster-source` kind requires `"1.4.0"`, and, like `effect`/`audio-effect`, each must be a
package's only kind. The `asset-read` capability requires `"1.5.0"` and the `raster-source`
kind.
The host checks the selected world's canonical types and versioned exports;
for 1.x packages, known execution kinds, the plugin version and the parameter
schema returned by `describe` must also agree with the package and be well formed;
a mismatch fails loading before registry insertion. Legacy 0.2.x packages are not
retroactively held to these `describe` checks, since they were accepted without
them, only to the typed export checks.

- A **patch** may fix implementation bugs or clarify documentation without changing
  WIT layouts, required imports/exports, units or valid-input semantics.
- A **minor** may add a separate interface/world or an optional advisory metadata
  key. New hosts retain every old world and import namespace. New mandatory host
  imports must live in a new world; a plugin using them raises its minimum ABI.
  A minor cannot add fields (even optional fields) to an existing record, add cases
  to an existing enum/variant/flags, change function signatures, or require old
  plugins to export new functions. Optional WIT fields still change record layout.
- A **major** is required for those structural or semantic breaks. It gets a new
  WIT package version and an explicit adapter; no binary version rewriting.
  A host introducing a new major must retain the previous major for at least one
  full subsequent application minor release and announce removal one minor ahead.
- Deprecated items retain their types and behavior for the entire 1.x line.
  The 1.0 source world deliberately omits the old unused vector-effect and curve
  hooks. Their signatures are checked only for legacy components. A future curve
  execution interface must be a separate world with defined semantics.
- Legacy 0.2.x support is guaranteed through **AniMathIO 2.1 inclusive**. Removal
  can occur no earlier than 2.2, with release-note notice in 2.1 and a migration
  guide. The immutable component fixtures are tested without rebuilding them. A frozen
  1.0 hello fixture also guards this contract against future accidental breaks.

WIT `plugin-kind` is now a **string**, with execution IDs `clip-source`,
`effect`, `audio-effect`, since 1.1 `animation-preset` and `importer`, and since 1.4
`raster-source`. The old
`animation` package kind is accepted only for 0.2.x; it never had an execution world
(1.1 adds `animation-preset`, which generates ordinary keyframes instead). Adding a string value
does not change canonical types.
Unknown strings returned by `describe` are advisory classifications and grant no
execution capability. Unknown execution kinds in `plugin.toml` are rejected with
a diagnostic; the host cannot run worlds it does not implement. This avoids
repeating the closed-enum failure found in #211. The 0.2 adapter maps that old
world's `effect` report to `audio-effect` only for an audio-effect package.

The importer world's exchange format is a **versioned command document**
(`{"version": 1, "commands": [...]}`, core `Command`s in their control-protocol JSON).
Version 1 is tied to this host's command serialization; a host that changes it must
accept or reject versions explicitly. The v1 importer is still a native crate behind
the control API (its embedded media can inflate to 2 GiB, beyond a wasm32 importer
sandbox); the Manim importer runs as the `org.animathio.import-manim` plugin. The source
world returns vector scenes only; raster generators use the 1.4 `raster-source-plugin` world.

### Upgrading a 0.2 component

Existing binaries can keep their original manifests and run through the adapter.
To rebuild a legacy component against the current ABI:

1. Generate against the current WIT. Source plugins select `world: "source-plugin"`
   and remove the unused vector-effect/curve trait methods. Effect/audio world
   names stay the same.
2. Return `Result<Scene, Diagnostic>` from source rendering. Propagate fallible
   host services with `?`. Frame/audio errors now use `Diagnostic` too; choose a
   string code, a fallback message and empty metadata when no details are needed.
3. Return string kind IDs from `describe`, including the real `audio-effect` kind,
   and initialize its `metadata` field (an empty list is fine).
4. Set package `api_version` to the ABI of the newest world the component uses (`"1.2.0"` for a
   plain source plugin, `"1.3.0"`/`"1.4.0"` for the text-layout and raster-source worlds, or
   `"1.0.0"`/`"1.1.0"` for binaries built against
   those frozen WIT contracts); keep the plugin's own version consistent
   between package and `describe`. Preserve existing parameter IDs, units and
   enum values when retaining compatibility with saved projects.
5. Rebuild for `wasm32-wasip2` and package the new binary with its matching manifest.

### Host imports

| Import | Signature | Purpose |
| --- | --- | --- |
| `shape-text` | `(text, font_size) -> result<list<path>, diagnostic>` | Text shaping with the host's embedded DejaVu Sans (never a system font, so layout is identical on every machine); returns glyph outline paths. Keeps plugins small (no bundled fonts). |
| `typeset-math` | `(source, mode, font_size) -> result<typeset-result, diagnostic>` | Typeset LaTeX or Typst math via the host (Typst + MiTeX); returns outline paths plus a tight bbox. |
| `typeset-math-colored` | `(source, mode, font_size) -> result<colored-typeset-result, diagnostic>` | ABI 1.2, `math-colors` interface in `colored-source-plugin` only: ordered glyph/rule outlines with optional solid RGBA paint and a tight bbox. |
| `layout-text` | `(text, font_size, canvas, align) -> result<list<text-line>, diagnostic>` | ABI 1.3, `text-layout` interface in `text-layout-source-plugin` only: the renderer's own wrapped, block-centred text layout (the one a normalized `text-run` is drawn with) split into lines and grapheme clusters. Each `glyph-cluster` has the filled `outline` contours of all its glyphs in canvas pixels plus its horizontal `left`/`right` advance box; a ligature, a letter with its dot or combining accent and each CJK character are one cluster, whitespace has no outline. Clusters are in visual order (logical order for left-to-right text). Each `text-line` has its `top`/`bottom` line box. |
| `svg-to-paths` | `(svg_xml) -> result<list<path>, diagnostic>` | Parse an SVG XML string into vector paths. |
| `log` | `(message)` | Host logging for diagnostics. |
| `limits` | `() -> list<tuple<string, u64>>` | Configured sandbox policy and tick frequency; unique keys, unknown keys ignored. |
| `read-sibling` | `(relative-path) -> result<list<u8>, diagnostic>` | Importer world only (`import-files` interface): bounded read of a file below the directory the caller granted for this import. |
| `read-asset` | `(id) -> result<list<u8>, diagnostic>` | ABI 1.5, `asset-read` interface in `asset-raster-source-plugin` only, with `capabilities = ["asset-read"]`: bounded read of a project asset that an `asset-ref` parameter of the current call names. See [Reading project assets](#reading-project-assets). |

`typeset-result` is `{ paths: list<path>, bbox: bbox }`; each path contains a complete glyph or shape, including counter contours. Stroked math rules are returned as filled outlines. LaTeX rendering embeds the MiTeX 0.2.4 standard helpers offline, with STIX Two Math for both equations and upright text; cases insert a quad between columns. The original import retains its geometry-only result. The ABI 1.2
`colored-source-plugin` world includes the unchanged `source-plugin` world plus
`math-colors`. Its `colored-typeset-result` contains `paths: list<colored-path>`
and the same bbox; each `colored-path` has `outline: path` and `color: option<color>`.
Explicit solid text/shape fills and rule strokes retain their RGBA paint, including
black. Unstyled paths and gradients/tilings return no color and inherit the clip
color. LaTeX uses the evaluated (including keyframed) clip color for inherited paths;
its alpha multiplies explicit paint alpha, and the normal clip transform opacity
still applies to the whole result. Write on reveals complete glyphs so counters remain open; `math-mode` is `latex` or
`typst`; `bbox` is `{ min-x, min-y, max-x, max-y }` (f32).

### Vector types (`types`)

The drawing model is a small vector set:

- `point { x: f32, y: f32 }`, `size { width: u32, height: u32 }`
- `color { r, g, b, a: u8 }` (straight-alpha RGBA)
- `path-verb`: `move-to(point)`, `line-to(point)`, `quad-to(tuple<point, point>)`,
  `cubic-to(tuple<point, point, point>)`, `close`
- `path = list<path-verb>` — one contour; the host imports return `list<path>`
  (one entry per contour)
- `stroke-style { width: f32, color, cap, join }` with `stroke-cap` (`butt`,
  `round`, `square`) and `stroke-join` (`miter`, `round`, `bevel`)
- `text-element { align: text-alignment, text, font-size, x, y, color }`
  with `text-alignment` (`left`, `center`, `right`)
- `draw-command`: `fill-path(tuple<path, color>)`,
  `stroke-path(tuple<path, stroke-style>)`, `text-run(text-element)`
- `scene { coordinate-space: coordinate-space, elements: list<draw-command> }`
  with `coordinate-space` (`canvas`, `normalized`)

In generated Rust, `draw-command` variants are spelled
`DrawCommand::FillPath((path, color))`, `DrawCommand::StrokePath((path, style))`
and `DrawCommand::TextRun(element)`.

### Units, purity and errors

Time is signed integer flicks: **705,600,000 ticks per second**. Clip rendering and
frame effects receive clip-local source time, including trims/rate changes; audio
block time belongs to its chain, as specified below. `size` is the requested
render canvas in integer pixels. Coordinates are finite, x right/y down.
`canvas` scenes use pixel units; `normalized` scenes use the clip-local unit square
scaled by canvas width/height and the clip transform. Stroke outlines use local
units and follow that same possibly nonuniform transform. Coordinates outside
0…1 are allowed. Normalized text size is a fraction of canvas height and its x/y
are offsets from the centered text block. Host text/math services always use
pixel font sizes and return pixel paths/bounds; normalize them explicitly if needed.

All rendering, effects and audio processing must be pure in their arguments;
opaque audio state is explicit. WASI clocks/randomness and retained guest memory
must not influence output. Logs are diagnostics only. The error record is
`diagnostic { code: string, message: string, metadata: list<tuple<string, string>> }`.
Codes are open strings: `invalid-input`, `limit-exceeded`, `service-failed`,
`plugin-error`. Unknown codes display the fallback message; message text is not a
machine protocol. Metadata may include translation keys or extra context, and
unknown keys are ignored. Traps remain host failures and discard the instance.

ABI 1.0 clip rendering, frame/audio effects and host text/math/SVG services return
an explicit `result` with that diagnostic. An empty successful scene/path list is
valid. The 0.2 adapter preserves its old empty-result host services and direct
scene return, translating string effect errors to `plugin-error`. The SVG service
extracts double-quoted path `d` attributes (or raw SVG path data); it does not
interpret transforms, styles, other primitives or external resources. Unsupported
nonempty input fails explicitly in 1.0. Host math has a 4 KiB source limit, a
positive font size up to 1,000 px and a 2 s service timeout.

## Param schema types

`describe()` returns a `manifest` that declares the plugin's parameters. The host
uses it to build the inspector UI and interpret preserved legacy JSON values.
The core validates that each keyframe track has one consistent value type.

```wit
record manifest {
    name: string,
    version: string,
    description: string,
    kinds: list<plugin-kind>,      // open string ids
    metadata: list<tuple<string, string>>, // optional advisory entries
    params: list<param-spec>,
}

record param-spec {
    id: string,
    label: string,
    kind: param-kind,
}

variant param-kind {
    %number(number-range),         // { min, max, default, step } (f64)
    %color(color-param),           // { default: color }
    %string(string-param),         // { default: string }
    enum-choice(enum-param),       // { options: list<string>, default: string }
    %bool(bool-param),             // { default: bool }
    %point(point-param),           // { default: point }
    asset-ref(asset-ref-param),    // { media-type: string, default-asset: option<string> }
}
```

`%number`, `%color`, `%string`, `%bool` and `%point` are escaped with `%` because
those names are WIT keywords.

At evaluation the host sends a `param-map` (`list<param-entry>` of
`{ id, value: param-value }`), where `param-value` mirrors `param-kind` with a
concrete value. A plugin reads the entry for each `id`, falling back to its default:

```rust
fn get_number(params: &[ParamEntry], id: &str, default: f64) -> f64 {
    params.iter().find(|e| e.id == id)
        .and_then(|e| match &e.value { ParamValue::Number(n) => Some(*n), _ => None })
        .unwrap_or(default)
}
```

### Schema validation and optional metadata

Parameter IDs are stable, nonempty and unique within a schema. Numeric ranges
are finite and inclusive with `min <= default <= max` and `step > 0`; step/range
are UI hints, not a quantization of animation values. Enum options are unique,
nonempty stable **values**, and the default must name one. Point defaults must be
finite. Colors are straight-alpha sRGB RGBA8; asset strings identify project
assets, not filesystem paths, and `media-type` is a MIME hint. Missing parameter
entries use the plugin's declared default; input entries use unique IDs. Frame and
audio effects currently support numeric parameters only. Numeric effect values
outside the declared range are clamped; generators may choose their own validation.
Changing an existing parameter ID, type, units or enum value is a plugin data
migration concern, independent of the host ABI version.

`manifest.metadata` is an optional-by-content list: supply `[]` when unused. Its
record field is fixed in 1.0; new advisory keys can be added without positional
record growth. Unique key conventions are `label-key`, `description-key`,
`param.<id>.label-key`, `param.<id>.unit`, and
`param.<id>.option.<value>.label-key`; effect metadata uses an
`effect.<id>.` prefix before the parameter key. Units are descriptive (for example
px, normalized, Hz, dB, ms), never implicit conversion instructions. Third-party
keys should use a reverse-domain prefix. The host preserves metadata in the loaded
description; the current inspector displays fallback labels and option values.
A future localization UI can consume translation keys without an ABI change.
In metadata keys, escape ID/option segments outside ASCII letters, digits,
underscores and hyphens as uppercase percent-encoded UTF-8 bytes, including dots,
so arbitrary enum values cannot create ambiguous key paths.

The host bounds what `describe` returns after validating it: at most 8 kinds, 64
metadata entries (keys up to 128 bytes, values up to 256), 64 parameters, 64 enum
options per parameter and 256 bytes for names, labels, options and defaults;
longer text is truncated at a UTF-8 boundary and extra entries are dropped. A
plugin that needs more should split into several plugins. Hosts older than the
release that raised the parameter bound still cap a schema at 32 parameters, so a
project that uses the math-3d 1.1.0 schema opened in an older AniMathIO loses its
last parameter (`quality`) in the inspector, and the older bundled math-3d 1.0.0
plugin ignores `objects` (the clip renders the flat single object).

### Keyframes

Keyframes are **not** part of the WIT world — they live in the core model
(`Clip::animations` with `Target::Param(name)`). By the time the host calls a
plugin, it has already sampled the clip's keyframes: each animated value is passed
in the `param-map` with its WIT parameter type, overriding the clip's static base
parameter. Every parameter kind supports keyframes. Numbers and points support
linear, smoothstep ease-in/out, and hold interpolation. Colours interpolate in
linear-light RGBA and convert to sRGB bytes at the WIT boundary. Booleans, enum
choices, strings, and asset references hold until the next key. Plugins read the
evaluated parameters on every call; they do not need to sample curves themselves.

Every inspector parameter has a keyframe diamond. Editing an animated parameter
creates or updates a key at the playhead. Typed values override preserved opaque
plugin JSON when the host prepares the `param-map`.

Time arrives as `time-ticks: s64` (Rust `i64`) in the same integer tick unit as the
core: **705,600,000 ticks/second**. To convert to seconds in a plugin:

```rust
const TICKS_PER_SECOND: f64 = 705_600_000.0;
let t = time_ticks as f64 / TICKS_PER_SECOND;
```

## `plugin.toml`

The manifest stored at the archive root of an `.amplugin`:

```toml
api_version = "1.1.0"          # minimum host ABI, not a version range
id = "com.example.hello"       # reverse-domain; [a-zA-Z0-9._-]
name = "Hello"
version = "0.1.0"
description = "Minimal example plugin: a filled circle"
kinds = ["clip-source"]        # "clip-source" | "effect" | "audio-effect" | "animation-preset" | "importer"; all but clip-source must be the only kind
capabilities = []              # requested host grants; empty = sandbox only
```

`api_version`, `id`, `name`, `version` and `kinds` are required; `description` and
`capabilities` are optional. The only capability that grants anything is `"asset-read"`
(API 1.5, raster sources only; see [Reading project assets](#reading-project-assets)).
Other strings are advisory. The `id` must be unique within a host.

## Effect plugins

An effect plugin is a pixel-filter library. It declares `kinds = ["effect"]`, implements
the `effect-plugin` world and is built like any other plugin
(`wit_bindgen::generate!({ path: ..., world: "effect-plugin" })`). Its exports:

```wit
interface frame-effects {
    use types.{size, param-map, param-spec, diagnostic};
    record effect-descriptor { id: string, name: string, description: string, params: list<param-spec> }
    list-effects: func() -> list<effect-descriptor>;
    apply-frame: func(effect: string, pixels: list<u8>, size: size,
                      params: param-map, time-ticks: s64) -> result<list<u8>, diagnostic>;
}
```

- `list-effects` advertises each filter: a stable `id` (`[a-z0-9_-]`, stored in projects),
  a display name, and its parameters. Only `number` parameters are supported (effect
  parameters are keyframeable numbers); `min`/`max`/`step` are UI hints and `default`
  seeds new instances. The editor's Effects tab and context menu and the MCP
  `list_effects` tool are generated from these descriptors — nothing is hard-coded.
- `apply-frame` receives `size.width * size.height * 4` bytes of row-major,
  straight-alpha sRGB RGBA8, the evaluated numeric parameters (keyframes already
  sampled) and the clip-local source time in ticks. It must return a buffer of exactly
  the same length, or an `Err` diagnostic for invalid parameters. It must be a pure
  function of its arguments: preview and export both rely on identical output.
- Missing parameters should fall back to the declared defaults.

Projects reference an effect by plugin id and effect id (`EffectInstance { plugin,
effect, params }`), so a project saved with `org.animathio.effects-basic/grayscale`
renders anywhere that plugin is installed, and fails with a clear
`effect plugin ... is not loaded` error where it is not.

The host runs every call in a fresh store: the component is compiled once (disk-cached)
and its imports are resolved once, then each call copies the frame in, runs the filter
and copies the result out. The frame is never shared with the guest.

First-party `org.animathio.effects-basic` provides `grayscale`, `sepia`, `invert`,
`saturate`, `brightness`, `contrast` (all `amount`), `blur` (`radius`, a fraction of the
canvas height) and `opacity` (`amount`). Color filters work in linear light with an exact
`powf`-free sRGB table lookup, `invert` on encoded channels, `blur` on premultiplied
linear light with edge replication. Its output is checked bit-for-bit against the former
builtin implementation by `crates/plugin-host/tests/effects.rs` and by the render goldens.

Since 1.1.0 it also provides `slide`, a clipped slide reveal for any clip. The effect sees
the clip's rasterized layer, so it works on media, text, shapes and math alike. The clip's
*bounds* are the tight box around every pixel with nonzero alpha; the whole layer moves as
one block by up to its own width (left/right) or height (top/bottom) and, with `clip` on, is
masked to those bounds, so it emerges from (or retreats behind) its own edge. Parameters
(all numbers, so all keyframeable): `progress` (0..1, 1 is at rest and returns the input
untouched), `direction` (1 left, 2 right, 3 top, 4 bottom: the side the clip hides on)
and `clip` (1 masks to the bounds). Everything is a pure function of the pixels and
parameters, so preview, export and tests agree. Per-character slides are not done here:
pixels carry no glyph boundaries, so they are the text plugin's `char_slide*` parameters
(see the text plugin above). The clipped slide animation presets add and animate this effect
(see Animation-preset plugins below).

### Declaring an identity

A resting effect should cost nothing. A plugin lists, in its manifest `metadata`, the
parameter values at which an effect returns its input untouched, under the key
`effect.<effect-id>.identity`: rules separated by `;`, each `<param><op><number>` with
`op` one of `>=`, `<=` or `==`; the effect is an identity while any rule holds (so the
slide declares `effect.slide.identity = "progress>=1"`). Malformed rules are ignored. The
host answers `EffectProcessor::is_identity` from them (on the parameters clamped to the
declared range, as when applying), and the renderer then skips the instance and, when no other
effect of the clip runs, keeps the clip on the direct drawing path instead of rasterizing it
into a layer and copying that through the sandbox. No WIT change: metadata is advisory and
unknown keys are ignored, so hosts without this support simply run the effect (which must
still return the pixels untouched). An `is_identity` claim must therefore always be true.

## Audio-effect plugins

An audio-effect plugin is a filter library for sound. It declares
`kinds = ["audio-effect"]` with `api_version = "1.0.0"` or later, implements the
`audio-effect-plugin` world and is built like any other plugin
(`wit_bindgen::generate!({ path: ..., world: "audio-effect-plugin" })`). Its exports:

```wit
interface audio-effects {
    use types.{param-map, param-spec, diagnostic};
    record audio-effect-descriptor { id: string, name: string, description: string, params: list<param-spec> }
    record audio-block { sample-rate: u32, channels: u16, start-ticks: s64, samples: list<f32> }
    record block-output { samples: list<f32>, state: option<list<u8>> }
    list-audio-effects: func() -> list<audio-effect-descriptor>;
    process-block: func(effect: string, block: audio-block, params: param-map,
                        state: option<list<u8>>) -> result<block-output, diagnostic>;
}
```

- `list-audio-effects` advertises each filter exactly like `list-effects` does for pixels:
  stable `id` (`[a-z0-9_-]`), name, description and `number` parameters (`min`/`max`/`step`
  are UI hints, `default` seeds new instances). The editor's Effects tab and the MCP
  `list_audio_effects` tool are generated from these descriptors.
- `process-block` receives one block of interleaved `f32` PCM (finite, unclipped, `1..=32` channels, 1…768,000 Hz, up to
  `max_audio_block_frames` frames) and must return exactly as many samples. `start-ticks`
  is the time of the first frame in the chain's own timeline: clip-local ticks for a clip
  chain, project ticks for a track chain. Parameters arrive already evaluated
  (keyframes sampled at the block start); missing ones should fall back to the declared
  defaults and out-of-range ones should be clamped rather than rejected, so keyframe
  overshoot never stops playback. Return an `Err` diagnostic only for genuinely invalid
  input.
- **State.** The plugin keeps no memory between calls. Filters, envelope followers and
  gates return their memory as the opaque `state` blob, and the host hands it back with
  the next contiguous block (`none` for the first block of a signal). A well-behaved
  plugin is block-size independent: processing a signal in blocks of any size with the
  state carried over is bit-identical to one big block (first-party tests assert this).
  The host caps the blob at `max_audio_state_bytes`. State formats are private to
  the plugin and should carry their own version tag; the host never interprets
  their contents. Empty state is equivalent to no state and is sent back as `none`. Channel order must be preserved (stereo is left/right); this
  interface does not negotiate surround layouts or planar sample buffers.
- The call must be a pure function of its arguments: preview and export both rely on
  identical output.

The host compiles each component once, resolves its imports once and then **pools warm
instances**: a finished call returns its store to the plugin's pool (up to eight idle) and
the next call reuses it after refilling fuel, epoch deadline and the memory limit. A
trapped call discards its instance. Audio effects run in the mix worker or the export
thread — never in the device callback.

Projects reference an audio effect like a pixel effect (`EffectInstance { plugin, effect,
params, bypass }`) on a clip's or a track's `audio_effects` chain; see
[architecture.md](architecture.md#audio-effects) for the signal flow.

First-party `org.animathio.audio-basic` provides (arithmetic in `f64`, block-size
independent, deterministic):

| Effect id | Parameters (default) | Notes |
| --- | --- | --- |
| `gain` | `gain_db` (0, −60…24) | Gain / trim. Stateless. |
| `eq3` | `low_gain_db`/`mid_gain_db`/`high_gain_db` (0, ±18), `low_freq` (120 Hz), `mid_freq` (1 kHz), `mid_q` (1), `high_freq` (6 kHz) | RBJ low shelf, peaking EQ and high shelf (slope 1). All gains 0 is an exact identity. |
| `compressor` | `threshold_db` (−18), `ratio` (4), `attack_ms` (10), `release_ms` (100), `makeup_db` (0) | Feed-forward, channel-linked peak detector, gain reduction smoothed in dB. |
| `gate` | `threshold_db` (−50), `attack_ms` (2), `hold_ms` (50), `release_ms` (150), `range_db` (60) | Starts open; closes to `−range_db` below the threshold after the hold. |
| `highpass` | `frequency` (80 Hz, 10…2000) | 2nd-order Butterworth, 12 dB/octave. |
| `voice_cleanup` | `highpass_hz` (80), `gate_threshold_db` (−55), `deess_freq` (6.5 kHz), `deess_threshold_db` (−30), `deess_amount` (0.5) | Preset: high-pass, gentle 12 dB gate, then a split-band de-esser (Linkwitz-Riley crossover; only the band above `deess_freq` is attenuated). No spectral processing. |
| `denoise` | `strength` (0.7, 0…1), `sensitivity_db` (6, 0…18), `smoothing` (0.6, 0…1) | Streaming spectral gating: 512-point STFT (hop 128, sqrt-Hann), noise profile learned continuously from the quietest frames (per-bin minimum of the smoothed power over the last ~1 s, no noise sample needed). A bin is attenuated by up to `40 dB × strength` while its power stays within `sensitivity_db` of that profile; the gain mask is smoothed across bins and in time (`smoothing` sets how slowly it closes) to avoid musical noise, and is shared by all channels. Latency is 512 frames; the mixer compensates it (see [latency compensation](#latency-compensation)), so the audio stays aligned with the timeline and the clip's tail is not lost. Up to 8 channels (state blob stays under 64 KiB). Silence stays exactly silent; `strength` 0 only delays. Needs about 125 ms of audio before it acts. |

### Latency compensation

Some filters are inherently delayed: `denoise`'s STFT holds back the last 512 frames, so its output sample `q` is its input sample `q − 512`. The mixer compensates declared latency so that delayed effects stay aligned with the timeline (and with sped-up or reversed playback, whose source mapping happens before the chain) and a clip's last frames are not lost inside the delay line: a chain's output is read `latency` frames ahead of the timeline frame it is needed for, and the blocks past the clip window still run — fed with silence — to flush the tail. Chain latency is additive (one `delay` of 300 plus one of 212 is compensated as 512).

The ABI cannot carry a latency field: 1.x minors may not add fields to existing records (see [API versions and compatibility policy](#api-versions-and-compatibility-policy)), so effects do not declare latency in their descriptors. Instead the host tables its own first-party effects (`AudioEffectProcessor::latency` in `animathio-core`, implemented by the plugin host); third-party effects report none and pass through uncompensated until a future ABI adds a declared field. A plugin that is not loaded declares no latency, so a lenient passthrough mix is never shifted. Effect parameters are still evaluated on the block lattice, so automated parameters of a delayed effect lead the heard audio by its latency (≈11 ms for `denoise`).

## Animation-preset plugins

An animation-preset plugin (API 1.1) declares `kinds = ["animation-preset"]` with
`api_version = "1.1.0"` and implements the `animation-preset-plugin` world
(`wit_bindgen::generate!({ path: ..., world: "animation-preset-plugin" })`):

```wit
interface animation-presets {
    use types.{param-map, param-spec, diagnostic};
    enum preset-role { entrance, exit, emphasis }
    record preset-descriptor { id: string, name: string, description: string, role: preset-role,
                               applies-to: list<string>, default-duration-ticks: s64,
                               params: list<param-spec> }
    record clip-info { kind: string, duration-ticks: s64, frame-ticks: s64,
                       rest: list<tuple<string, f64>> }
    enum curve-interpolation { hold, linear, ease-in-out }
    record curve-key { time-ticks: s64, value: f64, interpolation: curve-interpolation }
    record curve { target: string, keys: list<curve-key> }
    list-presets: func() -> list<preset-descriptor>;
    generate: func(preset: string, clip: clip-info, window-ticks: s64, params: param-map)
        -> result<list<curve>, diagnostic>;
}
```

- `list-presets` advertises each preset: a stable `id` (`[a-z0-9_-]`), a role, the clip
  kinds it fits (`video`, `image`, `vector`, `plugin:<plugin-id>`; empty means every
  visual clip, never audio), a positive default window and typed options (`number`,
  `enum-choice` or `bool` only). The host validates the whole list strictly at load.
- The host places the window: `entrance` at the clip start, `exit` at its end,
  `emphasis` centred; the window is clamped to the clip, so a very long default (the
  first-party emphasis presets use one hour) means "the whole clip".
- `generate` receives the clip's kind, length, frame length and **rest values**: the
  current value of every animatable target where the animation must end up (the end of
  an entrance window, the start of an exit or emphasis window), already sampled from
  existing keyframes. Targets are `opacity`, `x`, `y`, `scale-x`, `scale-y`,
  `rotation` (radians), `param:<name>` for numeric clip parameters (for plugin clips
  also the numeric defaults of the clip plugin's schema) and
  `effect:<plugin-id>:<effect-id>:<param>` for a parameter of a clip effect. For an
  effect target the host reuses the clip's first instance of that filter or, when the
  clip has none, adds one with the plugin's default parameters as part of the same
  batch (preferring an instance that is not bypassed; if every instance is bypassed, the
  batch also re-enables the first one); an unknown effect plugin, filter or parameter is
  rejected. The `effect:` target needs application 2.3.0 or later: it is a host feature,
  not an ABI change (no WIT item changed), so an older host loads such a preset plugin but
  rejects its curves as an unknown target when the preset is applied.
- It returns curves with window-relative key times (`0..=window-ticks`, strictly
  increasing per curve), finite values and core interpolations. Easings that core
  keyframes cannot express are the plugin's job to sample into linear segments. The host
  caps the total key count (`max_preset_keys`) and the curve count (16), clamps opacity to
  `[0, 1]`, rejects unknown targets and duplicate curves, and turns the result into one
  `Command::Batch`: it removes each animated target's existing keys inside the window,
  then adds the generated ones. Nothing about the preset is stored in the project.
- `generate` runs once per application under the default per-call budget; it must be a
  pure function of its arguments.

First-party `org.animathio.animations` provides these presets (ids in parentheses,
options after the colon):

| Role | Presets |
| --- | --- |
| In / Out | clipped-slide (clipped-slide-in, clipped-slide-out: any clip, direction, easing; animates the `slide` effect, so the clip emerges from its own edge); character-slide (character-slide-in, character-slide-out: text clips only, direction, stagger, clip, fade, easing; keyframes the text plugin's `char_slide*` parameters, no effect is added); fade (fade-in, fade-out: easing); slide (slide-in, slide-out: direction, distance, fade, easing); zoom (zoom-in, zoom-out: scale, fade, easing); pop (pop-in, pop-out: intensity overshoot); spin (spin-in, spin-out: turns, rotation, easing); bounce (bounce-in, bounce-out: from); wipe (wipe-in, wipe-out: direction, easing; an edge-anchored stretch reveal, not a mask); typewriter (typewriter-in, typewriter-out: text clips only, keyframes the text plugin's `reveal`) |
| Emphasis | breathe (v1's breathe: intensity, period), shake, spin, hop and flash (intensity, period; spin: turns, rotation, easing) |

Exits mirror their entrance in time. Easing choices are linear, ease-in, ease-out,
ease-in-out, back, bounce and elastic.

## Importer plugins

An importer plugin (API 1.1) declares `kinds = ["importer"]` with `api_version = "1.1.0"`
and implements the `importer-plugin` world, which additionally imports `import-files`:

```wit
interface importer {
    use types.{param-map, param-spec, diagnostic};
    record importer-descriptor { id: string, name: string, description: string,
                                 extensions: list<string>, params: list<param-spec> }
    record import-source { file-name: string, bytes: list<u8> }
    record imported-asset { id: string, name: string, media-type: string, bytes: list<u8> }
    enum message-severity { info, warning }
    record import-message { severity: message-severity, line: u32, column: u32,
                            message: string, snippet: string }
    record import-output { commands: string, assets: list<imported-asset>,
                           messages: list<import-message> }
    list-importers: func() -> list<importer-descriptor>;
    run-import: func(importer: string, source: import-source, params: param-map)
        -> result<import-output, diagnostic>;
}
```

- `list-importers` names each format with lower-case extensions and options (`string`,
  `number`, `enum-choice` or `bool`). The host fills missing options with their
  defaults and rejects unknown or out-of-range ones before the plugin runs.
- `run-import` gets the source bytes (at most `max_import_source_bytes`) and a file-name
  hint. Files next to the source are reachable only through `read-sibling`, and only
  when the caller granted a directory (the editor, CLI and control API grant the
  script's folder); paths are relative, `/`-separated, without `..`. On Unix the host
  opens each component with `openat(O_NOFOLLOW)` from the granted directory and reads
  through that handle, so a symlink swapped in at any moment cannot escape. Every
  symlink is refused, including ones that stay inside the directory. On Windows the host
  rejects reparse points, verifies opened handles with `GetFinalPathNameByHandleW`,
  and holds parent directories without write/delete sharing during the walk.
  Other platforms fail closed. Each call has file-size, total-byte and
  file-count budgets.
- `commands` is a UTF-8 JSON document `{"version": 1, "commands": [...]}` of core
  `Command`s (`Project::rebuild_commands` produces one from a project). The host replays
  it on an empty project through the validating `Command::apply`; any failing command,
  an unknown version or field, more than `max_import_commands` commands or more than
  `max_import_output_bytes` bytes rejects the whole import. Every returned asset's `id`
  must be the lower-case hex BLAKE3 of its bytes and be registered by an `AddAsset`, and
  every registered asset needs bytes.
- `messages` are non-fatal notes shown to the user (`line:column: message (snippet)`).

First-party `org.animathio.import-manim` (format id `manim`, extension `py`, option
`scene`) runs the `import-manim` crate, the same code the native tests exercise, so
the plugin path produces the same project as the crate.

## Raster-source plugins

A raster-source plugin (API 1.4) declares `kinds = ["raster-source"]` with
`api_version = "1.4.0"` and implements the `raster-source-plugin` world. It is a clip
source like `source-plugin` (same `describe` manifest and parameter schema, so its number
parameters get inspector sliders and timeline keyframes), but it returns pixels:

```wit
interface raster-source {
    use types.{size, param-map, diagnostic};
    record raster-frame { width: u32, height: u32, pixels: list<u8> }
    render-frame: func(params: param-map, time-ticks: s64, size: size)
        -> result<raster-frame, diagnostic>;
}
```

- `pixels` is row-major, tightly packed, straight-alpha sRGB RGBA8, exactly
  `width * height * 4` bytes. The frame may be smaller than `size` (never more pixels) and is
  placed with the clip's fit like an image. Raster-source clips created through control
  or MCP default to contain, which preserves the frame's aspect ratio. Render at `size`
  to fill the default clip box.
- The call must be a pure function of its arguments. The host caches frames by component
  hash, parameters, time and size (up to 64 frames and 64 MiB of pixels per host) and runs every miss in a
  fresh store with the pixel-scaled budget under [Sandbox limits](#sandbox-limits).
- `PluginHost::resolve` turns such a clip into a transient `ClipKind::Raster` frame that
  both renderers draw like an image clip, so CPU preview, GPU preview and export show the
  same pixels. Projects never store the frame: the clip stays `ClipKind::Plugin` with its
  parameters in `Clip::params`, and project validation rejects a `Raster` clip.
- Use it for what vector scenes cannot express: shaded meshes, z-buffered triangles,
  ray-marched SDFs, textured 3D plots. Projected wireframes and flat-shaded polygons still
  work as ordinary `source-plugin` paths. Plugins get no GPU access.

`plugins/examples/orbit-sphere` is a complete example: a lit sphere with a latitude/longitude
grid and a keyframeable orbit camera (`yaw`, `pitch`, `spin` in degrees per second), rendered
per pixel in the sandbox. The plugin-host, render and export tests use it.

### Reading project assets

A raster source built with ABI 1.5 may read the project assets its parameters point at. It
declares `api_version = "1.5.0"`, `kinds = ["raster-source"]` and
`capabilities = ["asset-read"]`, and implements `asset-raster-source-plugin`, which adds one
import:

```wit
interface asset-read {
    use types.{diagnostic};
    read-asset: func(id: string) -> result<list<u8>, diagnostic>;
}
```

- **Opt-in.** The host refuses to load any component that imports `asset-read` without
  declaring the capability. The manifest check also rejects the capability on any other
  kind or below 1.5.0.
- **Scoped to the clip.** During `render-frame`, `read-asset` returns only assets that an
  `asset-ref` parameter of that same call names (`id` is the 64-digit lower-case BLAKE3
  hash in the parameter value), and only if the project holds them. Any other id fails
  with `invalid-input`. Outside `render-frame` every read fails.
- **Bounded.** One read returns at most 64 MiB (`max_asset_read_bytes`). One call may make
  16 reads (`max_asset_reads`, failed reads included) returning 128 MiB in total
  (`max_asset_read_total_bytes`). Past a cap the read fails with `limit-exceeded`; a
  disk-backed asset that cannot be read fails with `service-failed`.
- **Budgeted.** Every byte returned adds 1,024 fuel (`asset_read_fuel_per_byte`) and two
  bytes of memory headroom (up to `raster_memory_bytes`) to the running call, so parsing
  a large model is not limited by a small canvas.
- Asset ids are content hashes, so the frame cache stays keyed on the parameters. It also
  records which named assets were present, so a frame drawn while an asset was missing is
  not reused after the asset arrives. Callers pass the project's assets with
  `PluginHost::set_assets`; `animathio-cli`, the control server and the editor's preview and
  export workers do.

Two examples use it. Neither is shipped as a bundle:

- `plugins/examples/gltf-viewer` (`com.example.gltf-viewer`, ABI 1.5) draws a glTF 2.0 model
  (`.glb`, or `.gltf` with embedded `data:` buffers) from its `model` asset parameter. It uses
  a depth-buffered, flat-shaded software rasterizer with 2x2 supersampling (`antialias`), so
  its frames are deterministic. Parameters: `yaw`, `pitch`, `spin` (degrees per second) for
  the orbit camera, `zoom` (0.25 to 2.5), `color` (fallback for primitives without a material)
  and `antialias`. Each primitive is drawn in its material's `baseColorFactor` with two-sided
  Lambert lighting. Textures, vertex colours, skins, morph targets, animations, sparse
  accessors and non-triangle primitives are skipped. A model may have up to 1,000,000
  triangles. The model is parsed again on every frame that is not cached.
- `plugins/examples/import-gltf` (`com.example.import-gltf`, ABI 1.1 importer, format `gltf`,
  extensions `glb` and `gltf`, options `duration` in seconds and `spin`) packs a `.gltf`, its
  external buffers and its images (read with `read-sibling`) into one self-contained `.glb`.
  It registers that file as a `model/gltf-binary` asset and adds one `gltf-viewer` clip that
  uses it. The editor, CLI and control protocol cannot run a community importer yet (only the
  Manim one has an entry point), so this example runs through `PluginHost::import` and its
  tests. A `.glb` without external references is kept byte for byte. The import is checked
  with the viewer's own loader, so its warnings list what the viewer will skip.

## First-party 3D: `plugins/math-3d`

`org.animathio.math-3d` (1.4.0, `api_version = "1.4.0"`) is the shipped raster-source plugin for
3D math scenes: one or several solids or parametric surfaces sharing one depth buffer, 3D axes
and vectors from the origin, seen through a keyframeable orbit camera. It rasterizes z-buffered
triangles in the sandbox (Gouraud lighting with manim's default light position, two-sided
surfaces, 2x2 supersampling by default), so CPU preview, GPU preview and export get the same
pixels and frames are a pure function of the parameters and time. Coordinates are world units in
manim's conventions: z is up and the frame is 8 units tall at `zoom = 1` (like manim's
`frame_height`), so a manim scene maps onto the parameters without unit conversion.

| Parameter | Type (default) | Meaning |
| --- | --- | --- |
| `phi` | number, deg (70) | Camera polar angle from +z, as in manim's `set_camera_orientation(phi=...)`. 0 looks straight down. |
| `theta` | number, deg (-60) | Camera azimuth around z. manim's 2D-looking default is `phi = 0`, `theta = -90`. |
| `spin` | number, deg/s (0) | Adds `spin * t` to `theta`: manim's `begin_ambient_camera_rotation(rate=...)` with the rate converted from rad/s. |
| `zoom` | number (1) | Magnification; the visible frame height is `8 / zoom` units. |
| `focal_distance` | number (20) | Camera distance for the perspective projection (manim's default is 20). |
| `object` | enum (`sphere`) | `none`, `sphere`, `cube`, `torus`, `cylinder`, `cone` or `parametric`. |
| `size` | number (1) | Sphere radius, cube side length, torus major radius, cylinder/cone base radius. |
| `height` | number (2) | Cylinder and cone height, centred on `center_z`. |
| `tube_radius` | number (0.35) | Torus minor radius. |
| `center_x`, `center_y`, `center_z` | number (0) | Object centre. Axes and vectors stay at the origin. |
| `color`, `color2` | color (manim BLUE_D / BLUE_E) | Fill colours; with `checkerboard` they alternate per grid cell (per face on a cube). |
| `checkerboard` | bool (true) | Alternate `color` and `color2`, like manim's `Surface` checkerboard. |
| `opacity` | number 0..1 (1) | Fill opacity. |
| `resolution` | number 2..96 (24) | Grid cells per parameter direction (twice that around spheres, tori, cylinders and cones). |
| `mesh` | bool (true) | Faint light-grey cell borders, like manim's surface strokes. |
| `objects` | string (empty) | A JSON list of objects that renders into one shared depth buffer, replacing every parameter above this row except the camera, axes and vectors; empty keeps them. See below. |
| `x_expr`, `y_expr`, `z_expr` | string (`u`, `v`, `0.5 sin(u) cos(v)`) | Parametric surface for `object = parametric`, in `u`, `v` and `t` (seconds). |
| `u_range`, `v_range` | string (`-3, 3`) | Parameter ranges `min, max`. |
| `axes` | bool (true) | Draw 3D axes with arrow tips and unit ticks. |
| `x_range`, `y_range`, `z_range` | string (`-4, 4, 1`; z `-3, 3, 1`) | Axis extent and tick step, `min, max[, step]`, as in manim's `ThreeDAxes(x_range=[...])`. |
| `axis_color` | color (white) | Axis and tick label colour. |
| `axis_labels` | bool (false) | Draw camera-facing tick number labels along the axes (off by default so existing scenes render unchanged; requires `axes`). |
| `vectors` | string (empty) | `x, y, z [#rrggbb]` items separated by `;`, drawn as arrows from the origin; at most 16. |
| `vector_color` | color (manim YELLOW) | Colour of vectors without their own `#rrggbb`. |
| `vector_scale` | number 0..1 (1) | Scales every vector, so keyframing it 0 to 1 grows the arrows. |
| `quality` | enum (`standard`) | `draft` (no supersampling), `standard` (2x2) or `high` (3x3 up to 1 Mpx, else 2x2). |
| `rotate_x`, `rotate_y`, `rotate_z` | number, deg (0) | Per-object rotation about its own centre, applied X then Y then Z before translating to `center_x/y/z` (appended after `quality` in the schema; axes and vectors do not rotate). |
| `k1`, `k2`, `k3`, `k4` | number (0) | Free controls with no effect of their own: expressions read them by name, so keyframing one animates whatever uses it. See below. |

All number, colour and bool parameters are keyframeable. Expressions accept `+ - * / ^`,
parentheses, implicit multiplication (`2u`, `0.5 sin(u)`), the controls `k1` to `k4`, the constants `pi` and `e` and the
functions `sin cos tan asin acos atan exp ln log sqrt abs floor`; names must be separated
(`u*v` or `u v`, not `uv`). Range and vector components are expressions too, so `0, 2pi` and
`cos(t), sin(t), 1` work. A syntax error, a wrong component count or an unknown colour returns an
`invalid-input` diagnostic naming the parameter, and the clip shows as an error clip.

### Keyframing through the controls

Text parameters and the fields inside `objects` have no keyframe diamonds of their own. Write
`k1`, `k2`, `k3` or `k4` where the moving number goes, then keyframe that control like any other
number (its diamond in the inspector, or the MCP `add_keyframe` tool), with the same
interpolation choices. For example `"center_x": "k1"` slides one object of an `objects` list,
`"z_expr": "k2 sin(u)"` grows a surface, `u_range = "0, k3"` draws it on and `vectors =
"k1, 1, 0"` moves a vector's tip. One control can drive several places (`"rotate_z": "90 k4"`
on two objects turns both). A control is 0 until it is set, so dividing by one needs a value
first.

### Several objects in one clip

The flat parameters above hold one object. The `objects` parameter holds a JSON list instead; its
entries carry the same per-object parameters (`object`, `size`, `height`, `tube_radius`,
`center_x`, `center_y`, `center_z`, `color`, `color2`, `checkerboard`, `opacity`, `resolution`,
`mesh`, `rotate_x`, `rotate_y`, `rotate_z`, `x_expr`, `y_expr`, `z_expr`, `u_range`,
`v_range`) with the same defaults, and every
entry is optional per field. Colours are `[r, g, b, a]` byte arrays or `#rrggbb` strings, and
numbers may be given as expressions of `t` (seconds) and the controls, so
`"center_z": "2 sin(t)"` moves without keyframes and `"center_z": "k1"` follows keyframes on
`k1`. All listed objects rasterize into one z-buffer with the clip's one camera, its axes
and its vectors, so nearer surfaces occlude farther ones however the list orders them — a sphere
inside a torus finally shows through the hole, and axis lines stop crossing objects they pass
behind. Errors are diagnostics naming the entry: `objects[1].z_expr: ...`. At most 16 objects
and 64 KiB of JSON.

For example, axes plus a sphere inside a torus in one clip:

```json
[
  { "object": "sphere", "size": 0.8, "color": [250, 120, 80, 255] },
  { "object": "torus", "size": 1.5, "tube_radius": 0.5 }
]
```

Translucent surfaces (`opacity < 1`, or a colour with alpha) are drawn after everything opaque
and blended back to front, so every layer behind another shows through, whatever order the list
holds them in. Triangles sort whole: where translucent surfaces cut through each other the
blending near the cut can be off by one layer. Per-object fields
do not appear in the inspector keyframe column; animate them through `t` expressions or the
controls above.
The single-object parameters are ignored while `objects` is non-empty (the inspector hides
them); deleting the list brings them back.

manim mapping, for the `import-manim` 3D subset (implemented in the importer): a `ThreeDScene`
imports like any scene; 3D mobjects that are on screen together become one `math-3d` clip with
an `objects` list (see below), others one clip each, timed exactly like the 2D mobjects
(`self.add`, `self.play(Create(...))`, `self.wait`).

- `ThreeDAxes(x_range=[a, b, s], ...)` sets `axes = true` and `x_range = "a, b, s"` (likewise y, z;
  ranges the script omits keep the plugin defaults).
- `Sphere(radius=r)` sets `object = sphere`, `size = r`; `Cube(side_length=s)` sets
  `object = cube`, `size = s`; `Torus(major_radius=R, minor_radius=r)` sets `object = torus`,
  `size = R`, `tube_radius = r` (`minor_radius` defaults to `R / 4`, as in manim);
  `Dot3D(point=p, radius=r)` sets `object = sphere`, `size = r` (`radius` defaults to `0.08`)
  at `point`. `Cylinder(radius=r, height=h, direction=d)` (`1`, `2`, `OUT`) and
  `Cone(base_radius=r, height=h, direction=d)` (`1`, `1`, `OUT`) map to `object = cylinder` /
  `cone` when aligned with `+z` (any z-axis orientation for cylinders), or `object = parametric`
  with end/base caps for other directions. As in manim, a cone is placed with its apex at the
  construction origin (base at `-height * direction`, bbox centre at `-(height/2) * direction`),
  so `move_to` / `shift` move that centre. `Prism(dimensions=[dx, dy, dz])` (`[3, 2, 1]`) maps
  to `object = cube` when all three dimensions match, or a closed `object = parametric` box when
  they differ. `Line3D(start=a, end=b, thickness=t)` (`LEFT`, `RIGHT`, `0.02`) maps to a
  cylinder along z or a capped `parametric` tube between `start` and `end`, centred on their
  midpoint.
  `Arrow3D(start=a, end=b, thickness=t, height=h, base_radius=r)` (`LEFT`, `RIGHT`, `0.02`,
  `0.3`, `0.08`) emits two `objects` entries (cylinder/tube shaft plus cone tip, counting as two
  slots toward the 16-object limit; animated `center_*` keyframes do not apply and warn).
  `move_to` / `shift` go to `center_x/y/z` (including depth: `OUT` and `IN` shift z), and a
  static `scale` multiplies the mapped sizes. An animated `shift`/`move_to` keyframes
  `center_x/y/z`.
- `Surface(lambda u, v: ..., u_range=[...], v_range=[...])` sets `object = parametric` with
  the three expressions and ranges (3-element `[min, max, step]` ranges are accepted with the
  step ignored; an unparseable range warns and skips the surface). The lambda body is translated
  mechanically: `**` becomes `^`, NumPy and `math` function calls lose the module prefix
  (`sin(u)`), `pow(a, b)` becomes `(a ^ b)`, `PI` and `np.pi` become `pi`, and the lambda's
  parameters map to `u` and `v` positionally. A construct the expression language cannot express
  (unknown functions such as `maximum`, conditionals, unknown names, non-finite literals) warns
  clearly and skips that mobject.
- `set_camera_orientation(phi=p * DEGREES, theta=q * DEGREES, zoom=z)`,
  `begin_ambient_camera_rotation(rate=r)` and `stop_ambient_camera_rotation()` are recorded as
  timed camera events at the scene cursor (angles converted from radians to degrees). Every
  imported 3D clip starts from the camera state at its entry time (beginning from manim's
  `ThreeDCamera` default `phi = 0`, `theta = -90`, `zoom = 1`) with `spin = 0`; mid-clip
  orientation changes become hold keyframes on `phi`, `theta` and `zoom`, and ambient rotation
  intervals are integrated linearly into `theta` keyframes in each clip's local time so clips
  that appear at different times stay in phase.

Other 3D mobjects (`ParametricFunction`, ...) and camera options (`gamma` roll,
`focal_distance`, focus position, `move_camera`) are skipped with one clear warning naming the
mobject or option; `.rotate(...)` on 3D mobjects (`rotate_x`/`rotate_y`/`rotate_z`) is not
mapped yet.

Shapes are filled as Manim draws them:

- `Sphere`, `Torus`, `Surface`, `Cylinder` and `Line3D` keep Manim's BLUE_D / BLUE_E checkerboard.
  `checkerboard_colors=[a, b]` changes it (the first two colours are used) and
  `checkerboard_colors=False` gives a solid `fill_color`. `Cone` is solid unless it is given
  `checkerboard_colors`.
- `Cube` and `Prism` are a solid `fill_color` (BLUE) at `fill_opacity` 0.75.
- `Dot3D` and `Arrow3D` take `color` (white), as does `Line3D` when it is given one. On the
  other classes Manim's `color` does not change the fill, so it only warns.
- `fill_opacity` goes into the colours' alpha, which leaves an entry's `opacity` for fades.
- `resolution` sets the plugin's single `resolution`: the finer of Manim's two counts (halved
  around spheres, tori, cylinders and cones, which the plugin doubles).

Stroke arguments and colour method calls (`set_color`, `set_fill`, `set_opacity`) are not
mapped.
`GrowFromCenter` on a 3D mobject approximates to an opacity fade (a transform scale would zoom
the whole canvas-sized frame).

One clip holds one object by default; the `objects` list above holds several in one shared depth
buffer. The importer groups the 3D mobjects that are on screen together into one clip with an
`objects` list, so they occlude each other correctly. A group past the 16-object list limit is
split into same-camera clips with a warning, and occlusion is then only correct within each clip.
An axes mobject joins the group only when it is on screen unchanged for the whole clip: a shared
clip draws its one axes set at full opacity throughout, which no entry expression can reach, so a
fading or partial-span axes mobject (and a second axes set) keeps its own clip. A mobject whose
keyframes one entry cannot express — an eased (`rate_func=smooth`) or stacked fade, animated
`center_x`/`center_y`/`center_z` — keeps the old one-clip-per-mobject output and gets a warning
naming it, but only when another groupable 3D mobject is on screen at the same time: mobjects that
share with nobody keep their own clips silently, exactly as a scene with a single 3D mobject
imports unchanged. Linear fades and on-screen windows are exact inside an entry, because the
plugin clamps per-object numbers (including `opacity`) to their schema range on every frame;
windows that meet a fade are clamped to 1 (`min` via `abs`), since the plugin clamps the finished
expression's value, not its factors.

Known limits: translucent surfaces show only their nearest layer (no depth sorting), and
there is no `gamma` (camera roll) or lighting control. Cost scales with
the canvas and `quality`: a 1920x1080 frame of a resolution-96 surface fits the default sandbox
budget.

## Building an `.amplugin`

Each first-party plugin is its own standalone Cargo workspace (it has an empty
`[workspace]` table, so it is not part of the root workspace). The release script
builds the first-party set for `wasm32-wasip2` and zips each `plugin.toml` +
`plugin.wasm` into `target/plugins/<name>.amplugin`:

```bash
./scripts/build-plugins.sh
```

To build a plugin by hand (this is what the script does per plugin):

```bash
rustup target add wasm32-wasip2
cargo build \
    --manifest-path plugins/<name>/Cargo.toml \
    --target wasm32-wasip2 \
    --target-dir "$PWD/target" \
    --release --locked
# then zip plugins/<name>/plugin.toml and target/wasm32-wasip2/release/<name>.wasm
# as plugin.toml + plugin.wasm into an .amplugin
```

The plugin host loads `.amplugin` files via `PluginHost::load_plugin_file` or a
whole directory via `PluginHost::load_plugins_dir`.

Installed packages bundle these files under the packager's `resources` target
`plugins`, and `animathio_plugin_host::plugin_search_dirs()` finds them relative
to the running executable: `plugins/` beside the binary (Windows and the in-tree
`target/release` layout), `../lib/<binary>/plugins` (deb and AppImage, where
cargo-packager puts resources under `usr/lib/animathio/`) and
`../Resources/plugins` (the macOS app bundle). `ANIMATHIO_PLUGIN_DIR` overrides
all of them.

## Sandbox limits

Plugins run with no ambient authority. Defaults (in `plugin-host`,
`SandboxLimits::default`):

| Limit | Default |
| --- | --- |
| Memory | 64 MiB per store (`max_memory_bytes`) |
| Table elements | 50,000 (`max_table_elements`) |
| Fuel | 50,000,000 units per call (`fuel_per_call`) |
| Epoch deadline | 100 ticks at a 10 ms ticker → ~1 s backstop (`epoch_deadline_ticks`) |

Fuel metering traps runaway loops deterministically and long before the epoch
backstop fires; after a trap the host discards the store and continues. The
`trap` plugin (`plugins/trap`, an infinite-loop fixture) exercises exactly this.

Pixel-effect calls use a frame-scaled budget (`SandboxLimits`):

| Limit | Default |
| --- | --- |
| Frame size | 32 Mpx (`max_effect_pixels`); larger frames are rejected before any plugin code runs |
| Memory | 64 MiB + 48 bytes per pixel, capped at 1 GiB (`effect_memory_bytes`) |
| Fuel | `fuel_per_call` + 4,096 per pixel (`effect_fuel_per_pixel`) |
| Epoch deadline | 1,000 ticks → ~10 s backstop (`effect_epoch_deadline_ticks`) |

A trap, limit violation, wrong-sized output or `Err` result fails the frame with
`render::Error::Effect`, and the caller's pixels are left untouched.

Audio-effect calls use a block-scaled budget (`SandboxLimits`):

| Limit | Default |
| --- | --- |
| Block size | 65,536 frames (`max_audio_block_frames`, ~1.4 s at 48 kHz) and 1–32 channels; larger blocks are rejected before any plugin code runs |
| State blob | 64 KiB (`max_audio_state_bytes`), in and out |
| Memory | 16 MiB + 64 bytes per interleaved sample, capped at 256 MiB (`audio_memory_bytes`) |
| Fuel | `fuel_per_call` + 4,096 per interleaved sample (`audio_fuel_per_sample`) |
| Epoch deadline | 200 ticks → ~2 s backstop (`audio_epoch_deadline_ticks`) |

A trap, limit violation, wrong-sized or non-finite output or `Err` result fails the block;
the effect is skipped: preview passes the audio through that effect unprocessed and shows
a warning toast, while export fails with an error naming the effect
(`audio effect <plugin>/<effect>: ...`) rather than writing unprocessed audio.

Importer calls (API 1.1) use their own budget (`SandboxLimits`):

| Limit | Default |
| --- | --- |
| Source size | 64 MiB (`max_import_source_bytes`); larger sources are rejected before any plugin code runs |
| Memory | 1 GiB (`import_memory_bytes`), committed only as the guest grows |
| Fuel | 100 × `fuel_per_call` + 20,000 per source byte (`import_fuel_per_byte`) |
| Epoch deadline | 3,000 ticks → ~30 s backstop (`import_epoch_deadline_ticks`) |
| Command document | 64 MiB (`max_import_output_bytes`) and 100,000 commands (`max_import_commands`) |
| `read-sibling` | 64 MiB per file (`max_sibling_file_bytes`), 256 MiB in total (`max_sibling_total_bytes`), 256 files (`max_sibling_files`) per import |

Animation-preset `generate` calls use the default per-call budget and may return at most
1,000 keys in total (`max_preset_keys`).

Raster-source calls (API 1.4) use a canvas-scaled budget (`SandboxLimits`):

| Limit | Default |
| --- | --- |
| Canvas size | 32 Mpx (`max_raster_pixels`); larger canvases are rejected before any plugin code runs |
| Memory | 64 MiB + 48 bytes per requested pixel, capped at 1 GiB (`raster_memory_bytes`) |
| Fuel | `fuel_per_call` + 8,192 per requested pixel (`raster_fuel_per_pixel`) |
| Epoch deadline | 1,000 ticks → ~10 s backstop (`raster_epoch_deadline_ticks`) |
| `read-asset` (1.5) | 64 MiB per asset (`max_asset_read_bytes`), 128 MiB in total (`max_asset_read_total_bytes`), 16 reads (`max_asset_reads`) per call; each byte read adds 1,024 fuel (`asset_read_fuel_per_byte`) and 2 bytes of memory headroom |

A trap, limit violation, malformed frame or `Err` result resolves the clip to
`ClipKind::Error`: preview shows the error placeholder and export fails naming the clip.

Guests can call `host::limits()` to read configured policy. Keys match the
`SandboxLimits` fields below with underscores replaced by hyphens; memory values
are bytes, fuel is Wasmtime instruction fuel, and epoch deadlines are ticker
counts, with `epoch-interval-ms = 10`. These are policy ceilings and budget
formulas, not remaining resources. The query includes `ticks-per-second`,
`max-audio-channels`, `max-audio-sample-rate`, and the import caps below as
`max-shape-text-chars`, `max-shape-text-verbs`, `max-svg-input-bytes`,
`max-svg-verbs`, `max-typeset-verbs`, `max-typeset-source-bytes`,
`max-typeset-font-size-px`, `typeset-timeout-ms`, `max-log-message-bytes`,
`max-log-entries`, `max-effects-per-plugin` (64: the most frame effects, and
separately the most audio effects, one plugin may list; a longer listing is rejected at load),
and since 1.1 `max-import-source-bytes`, `import-memory-bytes`,
`import-fuel-per-byte`, `import-epoch-deadline-ticks`, `max-import-output-bytes`,
`max-import-commands`, `max-sibling-file-bytes`, `max-sibling-total-bytes`,
`max-sibling-files` and `max-preset-keys`, since 1.4 `max-raster-pixels`,
`raster-memory-bytes`, `raster-fuel-per-pixel` and `raster-epoch-deadline-ticks`, and since
1.5 `max-asset-read-bytes`, `max-asset-read-total-bytes`, `max-asset-reads` and
`asset-read-fuel-per-byte`.
`max-effects-per-plugin` was added after the 1.0.0 freeze as a minor-compatible key, so a
host older than that omits it: treat any missing key as "not reported", never as unlimited.
Limits may be lower in a custom host. Unknown keys must be ignored; a missing
optional key does not authorize unbounded work. Fuel, memory and time limits
remain enforced even if the guest never queries them.

Host imports are separately capped:

| Import | Cap |
| --- | --- |
| `shape-text` | 10,000 chars / 200,000 path verbs |
| `svg-to-paths` | 1 MiB input / 100,000 path verbs |
| `typeset-math` | 200,000 path verbs; single call timeout 2 s |
| `log` | 4 KiB per message, 1,000 retained |

Package limits (in `plugin-api`): `plugin.toml` ≤ 1 MiB, `plugin.wasm` ≤ 64 MiB,
≤ 16 archive entries. Plugin output scenes are validated after each call; an
invalid scene becomes `ClipKind::Error` instead of crashing the host. Signing is
not implemented yet — only load packages from trusted sources.

A plugin cannot sleep or wait: `std::thread::sleep` and other blocking
`wasi:io/poll` calls fail. A vector scene may draw at most 1 MiB of text, and a host keeps at most 512
rendered scenes or 128 MiB of them, whichever is less.

WASI Preview 2 is linked into every store with **no** filesystem preopens and **no**
socket permissions, and `CapabilityGrants` (filesystem directories, network, env
vars) default to none.

## Minimal example: `plugins/examples/hello`

A complete clip-source plugin — a filled circle with a keyframeable radius and a
colour, plus one host log line. This example is built and verified (compiles for
`wasm32-wasip2`, ~117 KiB `.wasm`, packages as a valid `.amplugin`). Building it needs
Rust 1.85 or newer, because wit-bindgen 0.63 uses the 2024 edition.

**`plugins/examples/hello/Cargo.toml`**

```toml
[package]
name = "hello"
version = "1.0.0"
edition = "2021"
publish = false

[lib]
crate-type = ["cdylib"]

[dependencies]
wit-bindgen = "0.64.0"

[workspace]
```

**`plugins/examples/hello/plugin.toml`**

```toml
api_version = "1.2.0"
id = "com.example.hello"
name = "Hello"
version = "1.0.0"
description = "Minimal example plugin: a filled circle"
kinds = ["clip-source"]
capabilities = []
```

**`plugins/examples/hello/src/lib.rs`**

```rust
//! Minimal `hello` example plugin: a filled circle with a keyframeable radius
//! and colour, plus a host log line. Use it as a starting point for new plugins.

wit_bindgen::generate!({
    path: "../../../crates/plugin-api/wit",
    world: "source-plugin",
});

use animathio::plugin::host;
use animathio::plugin::types::*;

struct HelloPlugin;

fn get_number(params: &[ParamEntry], id: &str, default: f64) -> f64 {
    params
        .iter()
        .find(|e| e.id == id)
        .and_then(|e| match &e.value {
            ParamValue::Number(n) => Some(*n),
            _ => None,
        })
        .unwrap_or(default)
}

fn get_color(params: &[ParamEntry], id: &str, default: Color) -> Color {
    params
        .iter()
        .find(|e| e.id == id)
        .and_then(|e| match &e.value {
            ParamValue::Color(c) => Some(*c),
            _ => None,
        })
        .unwrap_or(default)
}

/// A circle as four cubic Béziers (the standard kappa approximation).
fn circle(cx: f32, cy: f32, r: f32) -> Vec<PathVerb> {
    let k = 0.552_284_8 * r;
    vec![
        PathVerb::MoveTo(Point { x: cx + r, y: cy }),
        PathVerb::CubicTo((
            Point {
                x: cx + r,
                y: cy + k,
            },
            Point {
                x: cx + k,
                y: cy + r,
            },
            Point { x: cx, y: cy + r },
        )),
        PathVerb::CubicTo((
            Point {
                x: cx - k,
                y: cy + r,
            },
            Point {
                x: cx - r,
                y: cy + k,
            },
            Point { x: cx - r, y: cy },
        )),
        PathVerb::CubicTo((
            Point {
                x: cx - r,
                y: cy - k,
            },
            Point {
                x: cx - k,
                y: cy - r,
            },
            Point { x: cx, y: cy - r },
        )),
        PathVerb::CubicTo((
            Point {
                x: cx + k,
                y: cy - r,
            },
            Point {
                x: cx + r,
                y: cy - k,
            },
            Point { x: cx + r, y: cy },
        )),
        PathVerb::Close,
    ]
}

impl Guest for HelloPlugin {
    fn describe() -> Manifest {
        Manifest {
            name: "hello".to_string(),
            version: "1.0.0".to_string(),
            description: "Minimal example plugin: a filled circle".to_string(),
            kinds: vec!["clip-source".into(), "com.example.circle".into()],
            metadata: vec![
                ("param.radius.unit".into(), "px".into()),
                ("param.radius.label-key".into(), "hello.radius".into()),
            ],
            params: vec![
                ParamSpec {
                    id: "radius".to_string(),
                    label: "Radius".to_string(),
                    kind: ParamKind::Number(NumberRange {
                        min: 1.0,
                        max: 512.0,
                        default: 96.0,
                        step: 1.0,
                    }),
                },
                ParamSpec {
                    id: "color".to_string(),
                    label: "Color".to_string(),
                    kind: ParamKind::Color(ColorParam {
                        default: Color {
                            r: 90,
                            g: 170,
                            b: 255,
                            a: 255,
                        },
                    }),
                },
            ],
        }
    }

    fn render_clip(
        params: Vec<ParamEntry>,
        _time_ticks: i64,
        size: Size,
    ) -> Result<Scene, Diagnostic> {
        let radius = get_number(&params, "radius", 96.0) as f32;
        let color = get_color(
            &params,
            "color",
            Color {
                r: 90,
                g: 170,
                b: 255,
                a: 255,
            },
        );
        let ticks_per_second = host::limits()
            .into_iter()
            .find(|(key, _)| key == "ticks-per-second")
            .map(|(_, value)| value)
            .unwrap_or(705_600_000);
        host::log(&format!(
            "hello: circle radius={radius} at {}x{} ({ticks_per_second} ticks/s)",
            size.width, size.height
        ));

        Ok(Scene {
            coordinate_space: CoordinateSpace::Canvas,
            elements: vec![DrawCommand::FillPath((
                circle(size.width as f32 / 2.0, size.height as f32 / 2.0, radius),
                color,
            ))],
        })
    }
}

export!(HelloPlugin);
```

Build and package it:

```bash
rustup target add wasm32-wasip2
cargo build \
    --manifest-path plugins/examples/hello/Cargo.toml \
    --target wasm32-wasip2 --release
# output: plugins/examples/hello/target/wasm32-wasip2/release/hello.wasm
```

Notes for real plugins:

- `wit_bindgen::generate!` resolves the WIT path **relative to the plugin's
  `Cargo.toml`**. `plugins/examples/hello` is one level deeper than the first-party
  plugins, hence `"../../../crates/plugin-api/wit"` instead of `"../../..."`.
- The `trait Guest` and the `Manifest`/`ParamSpec`/`Scene`/`DrawCommand` types come
  from the generated `animathio::plugin` module; `export!(HelloPlugin)` emits the
  component entry points.
- The host-side `animathio-plugin-api` crate also ships a small geometry helper SDK
  (`animathio_plugin_api::guest::{Point, Color, PathVerb, Shapes}`) with `rect`,
  `ellipse`, `circle`, `polygon`, `star`, `line` and `arrow` builders. The
  standalone plugins use the generated WIT types directly and write their own
  path helpers, as above.

## First-party text and shapes

`org.animathio.text` accepts `text`, `font_size`, `font_weight`, `font`, `color`, `align` (`left`, `center`,
`right`), `units` (`pixels` or `normalized`) and `reveal` (0–1, default 1: the fraction
of characters shown, keyframed by the typewriter presets; the visible prefix is laid
out on its own, so left alignment keeps characters in place while they appear). Pixel mode retains centered outline
layout. Normalized mode produces a generic text run with embedded-font shaping,
wrapping and line alignment; font size is a fraction of canvas height. The laid-out
text block (widest line by line stack) is centred on the clip's transform position like
other clips, `align` only decides how lines sit relative to each other inside the block
(a normalized `text-run`'s `x`/`y` are an extra offset from that centre). Migrated
builtin text uses normalized units and left alignment. Optional `fit_width` and `fit_height` (0 by default) select a fitted title box,
expressed as fractions of the full canvas. In that mode the plugin emits normalized
glyph outlines sized for a clip with the matching width/height scale, centres explicit
lines in the box, and shrinks long text to fit. Title presets use this mode to keep
edited fields and transform handles inside safe areas.
Text plugin 1.3.0 adds the per-character slide (ABI 1.3, `text-layout-source-plugin`). Its
numeric, keyframeable parameters are `char_slide` (progress, 1 is at rest and renders the
ordinary text, 0 shows nothing), `char_slide_direction` (1 left, 2 right, 3 top, 4 bottom: the
side the glyphs come from), `char_slide_stagger` (the fraction of the progress spent
staggering, 0 to 1; negative starts with the last glyph, which is how the exit preset makes the
first glyph leave first), `char_slide_clip` (1 masks each glyph to its own cell on the travel
axis, its line band for top/bottom and its advance box for left/right, so it emerges without
stacking on its neighbours) and `char_slide_fade` (0 to 1, how much alpha ramps with each
glyph's own progress). The units are the shaped glyphs themselves, not pixels: a letter keeps
its dot or accent (combining marks belong to the letter before them), a ligature is one unit,
each CJK character is one unit and lines are separate; units run in the visual order of the
line, left to right, so right-to-left text staggers from its leftmost glyph (the last letter it
reads) to its rightmost. Wrapped normalized text takes its units from the
host `layout-text` import (the renderer's own layout, so glyphs sit where the plain text puts
them); fitted titles and single-line pixel text split the host's `shape-text` contours per
character. Captions ignore `char_slide*`: any `caption_style` other than `off` (Classic
included) owns the clip's motion, and the character-slide presets refuse a clip that has one. A
glyph starts after `|stagger| * u` of the progress, with `u` its index over the glyph count (the
stagger is capped at 0.95 in both the plugin and the presets, so the last glyph always keeps
5% of the progress to travel), and then takes the rest;
it travels one line height, so timing and geometry follow normalized positions and agree at
every resolution. Only the frames that are mid-animation are redrawn as filled glyph paths; at
rest the plain text is drawn, so a resting clip costs nothing extra.
Text plugin 1.2.0 fills shaped glyph contours together with their original winding,
preserving counters in canvas text, fitted titles and Classic captions. Normalized
text runs use the renderer’s shared embedded-font shaping on CPU and GPU.
Text plugin 1.4.0 adds numeric `font_weight` (100–900, default 400, clamped) and the enum
`font` (`dejavu` or `inter`, default `dejavu` when absent). With `font = dejavu`, weight
400 keeps the host's DejaVu Sans `TextRun`, so projects saved before 1.4.0 render
unchanged, and every other weight is outlined inside the plugin from the bundled Inter
variable font (SIL OFL; `LICENSE-Inter.txt` ships in the bundle), so keyframing the weight
of such a clip switches typeface at 400. With `font = inter` every weight, 400 included, is
outlined from Inter (genuine semibold, bold and extra-bold shapes at any value between 100
and 900) and the typeface never changes; the typography title presets and the v1 importer
(for elements with a `fontWeight`) set it. Characters Inter lacks (maths operators such as
`∀ ∈ ℝ`, Hebrew and so on) are drawn per character from the bundled DejaVu Sans, always at
its regular weight (no synthetic emboldening). Outlined text follows the host limits: a
non-finite, non-positive or over-large font size is an error, at most 10,000 characters and
200,000 path verbs, and the paths are split so none nears the core's per-path verb cap.
Layout matches the host's: blanks keep their width (a tab advances 0.6 em, as the host's
does), blanks that end a soft-wrapped line hang past the edge while those at the end of the
text or before a newline count towards alignment, a trailing newline adds an empty line, and
an over-long word overflows.
Weighted text keeps the regular layout contract: normalized text wraps at the canvas width, honours
`align` and explicit newlines and is centred in the clip box; fitted title boxes
(`fit_width`/`fit_height`) and animated caption styles also honour the weight. The shaper
advances glyph by glyph (no kerning or ligatures) and needs no host import. The ABI stays 1.3
(the plugin already imports `layout-text` for the glyph slide); no frozen WIT records or
host imports changed. The per-character slide follows the typeface: outlined text (weight other
than 400, or `font = inter`) builds its glyph units from the same Inter shaper and line wrapping as
its plain render (never the host's `layout-text` or `shape-text`), so the typeface never changes
while it animates; a character with a combining mark stays one unit there too.
Caption styles (introduced in text plugin 1.1.0, ABI unchanged) add optional parameters that are ignored
when `caption_style` is absent or `off`: `caption_style` (`off`, `classic`, `"word-highlight"`,
`karaoke`, `pop`, `"one-word"`, `"bold-outline"`), `words` (space-separated `start:end` pairs in
ticks, one per whitespace-separated word of `text`, relative to the clip's source time),
`accent` and `outline` colours, `outline_width` (a fraction of the font size) and `max_words`
(words per line, 0 fits the box). They only apply in the fitted-title mode (`fit_width` and
`fit_height` set). The active word is the last one whose start time has passed; the scene is a
pure function of the clip's source time, so preview and export match. `classic` renders exactly
like the plain fitted title (over its translucent bar clip; multi-line cues are centred line by
line and shrunk to the box, and Latin diacritics, Greek, Cyrillic and common symbols come from the
embedded DejaVu Sans, covered by `crates/control/tests/classic_caption_render.rs` goldens; scripts the
font lacks, such as CJK, are not drawn); when the edited text no longer has as many words as `words`, the
timings are spread over the stored span. When caption text is edited in the editor, unchanged
words retain their timings and inserted words share the gap between their neighbours
(weighted by character count); text and timings undo together. A full gap leaves inserted
words with zero duration rather than moving existing anchors. Malformed timing data is
replaced by timings spread over the clip. The editor and `subtitles.generate` write these
parameters; see `docs/mcp.md` for `subtitles.style`. The caption picker offers text and
accent swatches plus free colour pickers in the inspector and Generate subtitles dialog.
The LaTeX plugin also accepts `units`: `pixels` preserves existing projects;
`percent` reads `size` as a percentage of the shorter render-canvas edge (so a formula
looks the same on 16:9 and 9:16) and only shrinks a formula that would leave the frame
(92% of width/height); `normalized` interprets `size` as a fraction of the shorter edge
and fits formula outlines within 84% width and 22% height (title presets). Formulas added
from the editor library start as `percent`, size 14, `e^{i\pi} + 1 = 0`.

`org.animathio.shapes` accepts `shape` (`rect`, `ellipse`, `polygon`, `star`, `arrow`,
`line`, `path`), `units`, position/dimensions, `fill`, `stroke` and `stroke_width`.
Alpha-zero colors disable fill or stroke; zero width disables the outline. In
normalized mode rectangle/ellipse defaults fill the unit square and stroke widths
scale with it. Normalized shapes remain static unless their parameters are keyframed.
`path` is a JSON string of local verbs, for example
`[{"MoveTo":[0,0]},{"QuadTo":[[0.5,1],[1,0]]},"Close"]`.
`CurveTo` carries three points (two controls and endpoint).

All first-party components and the `hello` example are built against ABI 1.5.0 and declare
`api_version = "1.2.0"` except the text plugin, which declares `"1.3.0"` (it imports the glyph
layout). The `orbit-sphere` example and `math-3d` declare `"1.4.0"` (the raster-source world), and the
`gltf-viewer` example declares `"1.5.0"` with the `asset-read` capability. A package only needs the ABI of the newest world it uses: the host resolves a 1.x
component's imports on the major version, so a plain source plugin built with the 1.4 WIT
still declares the older minor and keeps loading on a 1.2 host. LaTeX selects
`colored-source-plugin` and text `text-layout-source-plugin`; other source plugins retain
`source-plugin`. Plugin versions: animations 1.2.0, audio-basic 1.2.0, effects-basic 1.1.0
(the clipped slide), graph 1.5.0, import-manim 1.2.0 (on-screen 3D mobjects grouped into one
shared-depth clip, 3D fill colours, opacity and resolution), latex 1.3.0 (per-path inline color,
normalized sizing, strict validation and preserved glyph holes), math-3d 1.4.0 (several objects
in one shared depth buffer, opt-in axis tick labels, per-object `rotate_x`/`rotate_y`/`rotate_z`,
keyframeable `k1`..`k4` controls), shapes 1.1.0, text 1.4.1
(per-character slide, weighted and Inter text, word highlight that keeps the spaces), trap 1.0.0
and the examples 1.0.0. The frozen 1.0
fixture and the explicit 0.2.x adapter retain older binaries; 0.1 packages are rejected.
`plugins/examples/hello` demonstrates a canvas-coordinate scene. Install the WASI
target and use `scripts/build-plugins.sh` to package all first-party components.


### Math library additions

Shapes 1.1.0 adds the `point` shape choice as an ellipse alias, using the same
centre and width/height fields. Existing arrow, ellipse and polygon/path support
also serves the typed Math library. Arbitrary polygons and oriented vectors are
encoded with the existing path parameter; polar grids are paths, while Cartesian grids use graph.
Graph 1.2.0 adds optional `axis_color` and `grid_color` parameters (legacy defaults
unchanged) and opt-in `strict_errors` for plot-expression validation. Its item language
and ABI are unchanged. Animations 1.1.0 allows the existing
typewriter entrance/exit presets on LaTeX as well as Text, animating `reveal`.
These are additive plugin-version changes under ABI 1.x: no WIT records or worlds
change, and old components and saved parameters continue to load.

LaTeX 1.2.0 adds optional `strict_errors` (default false). Math draft previews and
CLI/MCP validation set it for their validation call, so typesetting failures return
an inline diagnostic. Saved clips retain the tolerant error-frame rendering used
by older projects.

### Graph styling

The bundled `org.animathio.graph` plugin (1.5.0, plugin API 1.1) accepts
`stroke_width` (0.1–64, default 2) in reference pixels at a 540-pixel short edge,
scaled by the same factor as the existing axes for plots, segments, circles
and vectors. The existing `axis_color` and `grid_color` parameters accept RGBA
colors, including alpha. All three support typed parameter keyframes. Labels
share the axis color. These parameters can be set through plugin clip data or
typed parameters in a public `Command::Batch`.
`scale_mode` defaults to `uniform`: the requested ranges fit the canvas with equal
units on both axes, keeping circles round. Opt-in `stretch` maps each requested
axis range independently to the canvas; useful for function-chart viewports. Grid
lines stay inside those bounds, including when a chart is transformed into a
smaller viewport.

Tick labels sit centred below the x axis and right-aligned left of the y axis,
clear of the axis lines. When the preferred side would leave the clip — an axis
on the clip's edge (e.g. `y_min = 0` in `stretch` mode) or off-screen entirely
(zero axes outside the plotted range) — the label is placed on the other side of
its axis and finally clamped into the clip bounds; a label that cannot fit at
all is omitted.

Items can include `parametric x=cos(t) y=sin(t) from=0 to=6.283185307179586`.
Both expressions accept the existing function grammar, with `t` as the parameter
(`x` is an alias); the default domain is 0–2π. Invalid expressions, malformed,
reversed or nonfinite domains (including an overflowing span) omit the item.
The animatable `draw` parameter reveals a fraction of the domain, so its sampled
endpoint follows the same curve. Sampling
uses 256 base intervals with at most four subdivision levels; nonfinite
evaluations or unresolved discontinuities break the path.
This remains plugin data and needs no project schema change.
The [showcase builders](../examples/showcase/README.md) exercise this with a unit
circle, independent function-chart axes and a subdued grid. The
[feature gallery](../examples/feature-gallery/README.md) includes a sine plot
with tick labels and editable examples of the other first-party plugins.

Function plots are clipped to the graph viewport. Adaptive subdivision breaks
intervals that cannot resolve a discontinuity, so poles are not connected across
the viewport. Sampling is bounded; features below that resolution can be omitted. Parametric
domains with endpoints beyond ±1e12 are omitted to bound trigonometric range
reduction costs inside the sandbox.


LaTeX 1.2.1 fills revealed contours together so glyph counters retain their holes.


Audio-basic 1.2.0 adds optional denoise parameters without changing ABI 1.1 or the project
schema: `noise_profile` enables a learned profile (default 0 keeps adaptive tracking);
`noise_0` through `noise_15` hold nonnegative power densities in 500 Hz bands. The last
band extends to Nyquist. Profiles come from a noise-only selection via the shared control
analysis. They are project parameters, survive bounded mixer warm-up and save/reload,
and apply at any output sample rate. Existing projects keep adaptive behaviour.
