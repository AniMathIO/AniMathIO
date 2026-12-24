// The MCP surface maps v1's millisecond/pixel f64 values onto v2's integer
// ticks and normalized fractions, so the lossy-but-bounded casts below are
// intentional.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap
)]

//! MCP stdio server over the control protocol.
//!
//! When `--project` is given it runs headless against that file; otherwise it
//! connects to a running editor's control socket. The tool surface covers
//! v1's 13 tools, adapted to v2 [`animathio_core::Command`]s, plus
//! `render_frame`, `undo`/`redo`, `set_param`, `add_keyframe`, `import_v1`, and the
//! plugin-driven `list_effects`/`add_effect`, `list_audio_effects`/`add_audio_effect` and
//! `list_animation_presets`/`apply_animation_preset`.

use std::{path::PathBuf, sync::Arc};

use animathio_control::{
    Call, ControlHandler, ExportPreset, GraphAddParams, HeadlessHandler, ImportManimParams,
    MathAddParams, ProjectState, ReconnectingClient, RenderFrameParams, TitleStyle,
    TrimSilenceParams, default_socket_spec,
};
use animathio_core::{
    AudioChain, Clip, ClipId, ClipKind, Command, EffectId, EffectInstance, Interpolation, Keyframe,
    ParamValue, Project, Rounding, TICKS_PER_SECOND, Target, Time, TimeRange, Track, TrackId,
    Transform, TransformProperty, Transition, TransitionId, TransitionKind, WipeDirection,
};
use animathio_plugin_api::ControlWidget;
use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::wrapper::Parameters,
    model::{
        CallToolResult, ContentBlock, Implementation, ProtocolVersion, ServerCapabilities,
        ServerConfig,
    },
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;

#[derive(Deserialize, JsonSchema)]
struct CreateFromTemplate {
    /// Catalog identity from `list_templates`.
    template: String,
    /// New .amio destination; existing files are refused.
    output: String,
    /// Placeholder clip id to replacement text.
    #[serde(default)]
    text: std::collections::BTreeMap<String, String>,
    /// Placeholder clip id to media file path.
    #[serde(default)]
    media: std::collections::BTreeMap<String, String>,
    /// Crop to fill the box; false contains the entire source.
    #[serde(default)]
    cover: bool,
}

/// Shared control backend: a connected editor or a headless project.
pub(crate) type Backend = Box<dyn ControlHandler + Send>;

/// Build the backend: headless on `--project`, else connect to the editor.
pub(crate) fn build_backend(project: Option<PathBuf>) -> Result<Backend, String> {
    if let Some(path) = project {
        return Ok(Box::new(
            HeadlessHandler::load_cached(&path, crate::asset_cache()).map_err(|e| e.to_string())?,
        ));
    }
    match ReconnectingClient::connect(default_socket_spec().map_err(|e| e.to_string())?) {
        Ok(client) => Ok(Box::new(client)),
        Err(error) => Err(format!(
            "no running editor control socket found (pass --project for headless mode): {error}"
        )),
    }
}

/// The MCP server: all tool state is the shared control backend.
pub(crate) struct McpServer {
    backend: Arc<Mutex<Backend>>,
    /// Encoder preset chosen by `set_export_preset`, used by `export_video`.
    export_preset: std::sync::Mutex<Option<ExportPreset>>,
}

impl McpServer {
    pub(crate) fn new(backend: Backend) -> Self {
        Self {
            backend: Arc::new(Mutex::new(backend)),
            export_preset: std::sync::Mutex::new(None),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct SetClipSpeed {
    /// Numeric clip id.
    #[serde(deserialize_with = "lenient_id")]
    clip_id: String,
    /// Rational speed numerator, 1/16x to 16x at millionth precision.
    numerator: u32,
    /// Rational speed denominator (must be non-zero).
    denominator: u32,
    /// Play the source interval backwards (default false).
    #[serde(default)]
    reverse: bool,
    /// Preserve audio pitch; omitted keeps the clip setting (on for new clips).
    #[serde(default)]
    maintain_pitch: Option<bool>,
    /// Linear speed keys in local timeline ticks; empty means constant speed.
    #[serde(default)]
    ramps: Vec<RampPoint>,
    /// Shift trailing clips on unlocked tracks; false rejects overlaps.
    #[serde(default)]
    ripple: bool,
}
#[derive(Deserialize, JsonSchema)]
struct RampPoint {
    /// Key position in clip-local timeline ticks (705,600,000 ticks = 1 second).
    time: i64,
    /// Rational speed numerator at this key.
    numerator: u32,
    /// Rational speed denominator at this key (must be non-zero).
    denominator: u32,
}
#[derive(Deserialize, JsonSchema)]
struct FreezeFrame {
    /// Numeric clip id.
    #[serde(deserialize_with = "lenient_id")]
    clip_id: String,
    /// Absolute timeline ticks inside the clip.
    at: i64,
    /// Positive number of project frames to insert.
    frames: u32,
}

// ---- tool parameter schemas (schemars) -----------------------------------

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddText {
    /// Text content to render.
    pub(crate) text: String,
    /// Font size in canvas pixels (default 32).
    #[serde(default = "default_font_size")]
    pub(crate) font_size: f64,
    /// Horizontal center position in canvas pixels (defaults to canvas center).
    pub(crate) x: Option<f64>,
    /// Vertical center position in canvas pixels (defaults to canvas center).
    pub(crate) y: Option<f64>,
    /// Text color as `#RRGGBB` or `#RRGGBBAA` (default `#ffffff`).
    pub(crate) color: Option<String>,
    /// Clip duration in milliseconds (default 3000; 0 uses the project duration).
    #[serde(default = "default_duration_ms")]
    pub(crate) duration_ms: f64,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddMath {
    /// LaTeX or Typst math expression to typeset.
    pub(crate) latex: String,
    /// Typeset engine mode: `latex` (default) or `typst`.
    pub(crate) mode: Option<String>,
    /// Font size in canvas pixels (default 48).
    pub(crate) size: Option<f64>,
    /// Text color as `#RRGGBB` or `#RRGGBBAA` (default `#ffffff`).
    pub(crate) color: Option<String>,
    /// Horizontal center position in canvas pixels (defaults to canvas center).
    pub(crate) x: Option<f64>,
    /// Vertical center position in canvas pixels (defaults to canvas center).
    pub(crate) y: Option<f64>,
    /// Timeline start in milliseconds (default 0).
    pub(crate) start_ms: Option<f64>,
    /// Clip duration in milliseconds (defaults to project duration, or 3000 ms if unset).
    pub(crate) duration_ms: Option<f64>,
    /// Optional Write-style reveal animation length in milliseconds (animates `reveal` from 0 to 1).
    pub(crate) reveal_duration_ms: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddMathObject {
    /// `latex`, `text`, `point`, `line`, `vector`, `polygon`, `plot`, `circle`, `ellipse`, `cartesian` or `polar`.
    pub(crate) kind: String,
    /// Typed fields in math units, e.g. `{"x":"1", "y":"2", "radius":"0.2"}`.
    #[serde(default)]
    pub(crate) fields: std::collections::BTreeMap<String, String>,
    /// Stroke or text color as `#RRGGBB` or `#RRGGBBAA`.
    pub(crate) color: Option<String>,
    /// Timeline start in milliseconds (default 0).
    pub(crate) start_ms: Option<f64>,
    /// Clip duration in milliseconds (default 5000).
    pub(crate) duration_ms: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddGraph {
    /// Minimum x bound of the coordinate plane (default -5).
    pub(crate) x_min: Option<f64>,
    /// Maximum x bound of the coordinate plane (default 5).
    pub(crate) x_max: Option<f64>,
    /// Minimum y bound of the coordinate plane (default -5).
    pub(crate) y_min: Option<f64>,
    /// Maximum y bound of the coordinate plane (default 5).
    pub(crate) y_max: Option<f64>,
    /// Newline-separated graph items, e.g. `"plot y=x^2\npoint x=1 y=1 color=#ff5555"`.
    pub(crate) items: Option<String>,
    /// Show background coordinate grid (default true).
    pub(crate) show_grid: Option<bool>,
    /// Show coordinate axes (default true).
    pub(crate) show_axes: Option<bool>,
    /// Show numeric axis tick labels (default true).
    pub(crate) show_labels: Option<bool>,
    /// Primary curve/accent color as `#RRGGBB` or `#RRGGBBAA`.
    pub(crate) color: Option<String>,
    /// Horizontal center position in canvas pixels (defaults to canvas center).
    pub(crate) x: Option<f64>,
    /// Vertical center position in canvas pixels (defaults to canvas center).
    pub(crate) y: Option<f64>,
    /// Timeline start in milliseconds (default 0).
    pub(crate) start_ms: Option<f64>,
    /// Clip duration in milliseconds (defaults to project duration, or 3000 ms if unset).
    pub(crate) duration_ms: Option<f64>,
    /// Optional draw animation length in milliseconds (animates `draw` from 0 to 1).
    pub(crate) draw_duration_ms: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum Math3dObjectsInput {
    /// JSON array of object specs (at most 16), each with optional `object`, `size`, `height`, `tube_radius`, `center_x`/`center_y`/`center_z`, `color`, `color2`, `checkerboard`, `opacity`, `resolution`, `mesh`, and parametric `x_expr`/`y_expr`/`z_expr`/`u_range`/`v_range`.
    Array(Vec<serde_json::Map<String, serde_json::Value>>),
    /// Raw JSON array string of object specs.
    Text(String),
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddMath3d {
    /// Single object kind (`none`, `sphere`, `cube`, `torus`, `cylinder`, `cone`, `parametric`; default `sphere`). Ignored when `objects` is non-empty.
    pub(crate) object: Option<String>,
    /// Multi-object scene rendered in one shared depth buffer (up to 16 objects). Accepts a JSON array of object definitions or a JSON array string; overrides the single-object fields.
    pub(crate) objects: Option<Math3dObjectsInput>,
    /// Camera polar angle from +z in degrees (0..=180, default 70).
    pub(crate) phi: Option<f64>,
    /// Camera azimuth angle in degrees (-720..=720, default -60).
    pub(crate) theta: Option<f64>,
    /// Ambient camera rotation speed in deg/s (-720..=720, default 0).
    pub(crate) spin: Option<f64>,
    /// Camera zoom factor (0.05..=20, default 1).
    pub(crate) zoom: Option<f64>,
    /// Perspective focal distance (2..=1000, default 20).
    pub(crate) focal_distance: Option<f64>,
    /// Single-object radius / half-size (0.01..=100, default 1).
    pub(crate) size: Option<f64>,
    /// Single-object height for `cylinder` or `cone` (0.01..=100, default 2).
    pub(crate) height: Option<f64>,
    /// Single-object minor radius for `torus` (0.01..=50, default 0.35).
    pub(crate) tube_radius: Option<f64>,
    /// Single-object X center (-100..=100, default 0).
    pub(crate) center_x: Option<f64>,
    /// Single-object Y center (-100..=100, default 0).
    pub(crate) center_y: Option<f64>,
    /// Single-object Z center (-100..=100, default 0).
    pub(crate) center_z: Option<f64>,
    /// Single-object primary color as `#RRGGBB` or `#RRGGBBAA` (default `#29abca`).
    pub(crate) color: Option<String>,
    /// Single-object checkerboard secondary color as `#RRGGBB` or `#RRGGBBAA` (default `#236b8e`).
    pub(crate) color2: Option<String>,
    /// Alternate surface colors per grid cell (default true).
    pub(crate) checkerboard: Option<bool>,
    /// Single-object opacity in `0..=1` (default 1).
    pub(crate) opacity: Option<f64>,
    /// Mesh subdivisions per axis (2..=96, default 24).
    pub(crate) resolution: Option<f64>,
    /// Draw wireframe mesh edges over faces (default true).
    pub(crate) mesh: Option<bool>,
    /// Parametric surface X expression in `u`, `v`, `t` when `object` is `parametric` (default `"u"`).
    pub(crate) x_expr: Option<String>,
    /// Parametric surface Y expression in `u`, `v`, `t` when `object` is `parametric` (default `"v"`).
    pub(crate) y_expr: Option<String>,
    /// Parametric surface Z expression in `u`, `v`, `t` when `object` is `parametric` (default `"0.5 sin(u) cos(v)"`).
    pub(crate) z_expr: Option<String>,
    /// Parametric `u` parameter range `"min, max"` (default `"-3, 3"`).
    pub(crate) u_range: Option<String>,
    /// Parametric `v` parameter range `"min, max"` (default `"-3, 3"`).
    pub(crate) v_range: Option<String>,
    /// Draw 3D coordinate axes (default true).
    pub(crate) axes: Option<bool>,
    /// X axis range `"min, max, step"` (default `"-4, 4, 1"`).
    pub(crate) x_range: Option<String>,
    /// Y axis range `"min, max, step"` (default `"-4, 4, 1"`).
    pub(crate) y_range: Option<String>,
    /// Z axis range `"min, max, step"` (default `"-3, 3, 1"`).
    pub(crate) z_range: Option<String>,
    /// Axis line color as `#RRGGBB` or `#RRGGBBAA` (default `#ffffff`).
    pub(crate) axis_color: Option<String>,
    /// Draw numeric tick labels along axes (default false).
    pub(crate) axis_labels: Option<bool>,
    /// Semicolon-separated vectors from the origin, `"x, y, z [#rrggbb]; ..."`, components may use `t`.
    pub(crate) vectors: Option<String>,
    /// Default vector color as `#RRGGBB` or `#RRGGBBAA` (default `#ffff00`).
    pub(crate) vector_color: Option<String>,
    /// Vector growth fraction in `0..=1` (default 1).
    pub(crate) vector_scale: Option<f64>,
    /// Supersampling quality: `draft`, `standard` (default) or `high`.
    pub(crate) quality: Option<String>,
    /// Timeline start in milliseconds (default 0).
    pub(crate) start_ms: Option<f64>,
    /// Clip duration in milliseconds (defaults to project duration, or 3000 ms if unset).
    pub(crate) duration_ms: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddPluginClip {
    /// Element plugin id from `list_element_kinds`, e.g. `org.animathio.shapes` or `org.animathio.math-3d`.
    pub(crate) plugin: String,
    /// Parameter overrides keyed by parameter id from `list_element_kinds`; omitted parameters keep plugin defaults.
    #[serde(default)]
    pub(crate) params: std::collections::BTreeMap<String, serde_json::Value>,
    /// Timeline start in milliseconds (default 0).
    pub(crate) start_ms: Option<f64>,
    /// Clip duration in milliseconds (defaults to project duration, or 3000 ms when unset).
    pub(crate) duration_ms: Option<f64>,
    /// Horizontal center position in canvas pixels (defaults to canvas center).
    pub(crate) x: Option<f64>,
    /// Vertical center position in canvas pixels (defaults to canvas center).
    pub(crate) y: Option<f64>,
}

/// An id written as a JSON string (`"3"`) or number (`3`); `describe_timeline`
/// prints ids as numbers, so agents naturally pass them back that way.
#[derive(Deserialize)]
#[serde(untagged)]
enum LenientId {
    Text(String),
    Number(u64),
}

impl From<LenientId> for String {
    fn from(id: LenientId) -> Self {
        match id {
            LenientId::Text(text) => text,
            LenientId::Number(number) => number.to_string(),
        }
    }
}

fn lenient_id<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    LenientId::deserialize(deserializer).map(String::from)
}

fn lenient_opt_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<LenientId>::deserialize(deserializer).map(|id| id.map(String::from))
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct RateObject {
    /// Rational frame rate numerator.
    numerator: u32,
    /// Rational frame rate denominator.
    denominator: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum FrameRateInput {
    Rate(RateObject),
    Text(String),
    Number(u32),
}

fn parse_frame_rate_input(input: FrameRateInput) -> Result<animathio_core::FrameRate, McpError> {
    match input {
        FrameRateInput::Rate(rate) => {
            animathio_core::FrameRate::new(rate.numerator, rate.denominator)
                .map_err(|e| invalid(&e.0))
        }
        FrameRateInput::Number(n) => {
            animathio_core::FrameRate::new(n, 1).map_err(|e| invalid(&e.0))
        }
        FrameRateInput::Text(text) => {
            let trimmed = text.trim();
            let (num, den) = trimmed.split_once('/').unwrap_or((trimmed, "1"));
            let num: u32 = num
                .trim()
                .parse()
                .map_err(|_| invalid("invalid frame rate numerator"))?;
            let den: u32 = den
                .trim()
                .parse()
                .map_err(|_| invalid("invalid frame rate denominator"))?;
            animathio_core::FrameRate::new(num, den).map_err(|e| invalid(&e.0))
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddMedia {
    /// Absolute path to an image, video, or audio file.
    pub(crate) path: String,
    /// Optional source script path (e.g. `.blend` or `.py`) stored in `clip.params["source_script"]`.
    pub(crate) source_script: Option<String>,
    /// Optional source script hash stored in `clip.params["source_hash"]`.
    pub(crate) source_hash: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddMediaSequence {
    /// Directory containing the numbered PNG frames.
    pub(crate) directory: String,
    /// Filename pattern inside `directory`, e.g. `frame_%04d.png`, `frame_####.png`, or `frame_0001.png`.
    pub(crate) pattern: String,
    /// Starting frame number (defaults to the number in `pattern`, else 0 if present or 1).
    pub(crate) start_number: Option<u64>,
    /// Sequence frame rate (e.g. `30`, `"30000/1001"`, or `{"numerator":24,"denominator":1}`); defaults to the project frame rate.
    pub(crate) frame_rate: Option<FrameRateInput>,
    /// Optional source script path (e.g. `.blend` or `.py`) stored in `clip.params["source_script"]`.
    pub(crate) source_script: Option<String>,
    /// Optional source script hash stored in `clip.params["source_hash"]`.
    pub(crate) source_hash: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddAnimation {
    /// Numeric clip id to animate.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) target_id: String,
    /// Animation kind: `fadeIn`, `fadeOut`, `slideIn`, or `slideOut`.
    pub(crate) kind: String,
    /// Animation length in milliseconds (clamped to the clip length).
    pub(crate) duration_ms: f64,
    /// Slide direction for `slideIn`/`slideOut`: `left` (default), `right`, `top`, or `bottom`.
    pub(crate) direction: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct UpdateElement {
    /// Numeric clip id to update.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Spatial placement and transform overrides in canvas pixels / degrees.
    pub(crate) placement: Option<Placement>,
    /// Visible timeline interval overrides in milliseconds.
    pub(crate) time_frame: Option<TimeFrame>,
    /// Image/video fit: fit/contain, fill/cover, stretch, or none/original (1:1).
    pub(crate) fit: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct Placement {
    /// Horizontal center position in canvas pixels.
    pub(crate) x: Option<f64>,
    /// Vertical center position in canvas pixels.
    pub(crate) y: Option<f64>,
    /// Target width in canvas pixels (sets `scale_x`).
    pub(crate) width: Option<f64>,
    /// Target height in canvas pixels (sets `scale_y`).
    pub(crate) height: Option<f64>,
    /// Rotation angle in degrees.
    pub(crate) rotation: Option<f64>,
    /// Horizontal scale factor (1.0 = full width).
    pub(crate) scale_x: Option<f64>,
    /// Vertical scale factor (1.0 = full height).
    pub(crate) scale_y: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct TimeFrame {
    /// Inclusive timeline start in milliseconds.
    pub(crate) start: Option<f64>,
    /// Exclusive timeline end in milliseconds.
    pub(crate) end: Option<f64>,
}

/// Edit point: either two adjacent clip ids, or a time (plus optional track) that
/// selects the nearest cut.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddTransitionArgs {
    /// Track id; optional, narrows the `at_time_ms` search.
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) track: Option<String>,
    /// Outgoing clip id (its end is the cut).
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) between_clip_a: Option<String>,
    /// Incoming clip id (its start is the cut).
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) clip_b: Option<String>,
    /// Pick the edit point nearest to this time instead of naming clips.
    pub(crate) at_time_ms: Option<f64>,
    /// `cross_dissolve` (default), `dip_to_black`, `dip_to_white` or `wipe`.
    pub(crate) kind: Option<String>,
    /// Wipe direction: `left_to_right` (default), `right_to_left`, `top_to_bottom`, `bottom_to_top`.
    pub(crate) direction: Option<String>,
    /// Total duration, centred on the cut.
    pub(crate) duration_ms: f64,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ElementId {
    /// Numeric clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetCanvas {
    /// Output width in pixels.
    pub(crate) width: Option<f64>,
    /// Output height in pixels.
    pub(crate) height: Option<f64>,
    /// Canvas background color as `#RRGGBB` or `#RRGGBBAA`.
    pub(crate) background_color: Option<String>,
    /// Explicit project duration in milliseconds (0 derives duration from clips).
    pub(crate) max_time_ms: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetParam {
    /// Numeric clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Parameter name (e.g. `gain`, `muted`, `reveal`, `draw`, or a numeric plugin parameter).
    pub(crate) name: String,
    /// Finite numeric value.
    pub(crate) value: f64,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetPluginParamArgs {
    /// Numeric clip id of a plugin clip.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Parameter id from `list_element_kinds` (e.g. `text`, `source`, `objects`, `phi`, `color`, `axes`, `shape`).
    pub(crate) name: String,
    /// New parameter value (number, boolean, string, `#RRGGBB`/`#RRGGBBAA` or `[r,g,b,a]` color, `[x,y]` point, or JSON array for `math-3d` `objects`); omit or pass null to remove the override.
    pub(crate) value: Option<serde_json::Value>,
    /// Optional explicit type hint (`number`, `bool`, `string`, `enum`, `color`, `point`, `asset_ref`); inferred from the plugin schema or JSON value when omitted.
    pub(crate) kind: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddEffect {
    /// Clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Plugin id from `list_effects`, e.g. `org.animathio.effects-basic`.
    pub(crate) plugin: String,
    /// Effect id from `list_effects`, e.g. `grayscale`.
    pub(crate) effect: String,
    /// Parameter overrides by parameter id; other parameters keep their defaults.
    pub(crate) params: Option<std::collections::BTreeMap<String, f64>>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ApplyAnimationPreset {
    /// Clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Preset id from `list_animation_presets`, e.g. `fade-in`, `slide-out` or `breathe`.
    pub(crate) preset: String,
    /// Providing plugin; defaults to `org.animathio.animations`.
    pub(crate) plugin: Option<String>,
    /// Window length in milliseconds; defaults to the preset's (entrance/exit 500 ms,
    /// emphasis the whole clip), clamped to the clip.
    pub(crate) duration_ms: Option<f64>,
    /// Option overrides by option id (numbers, booleans or choice strings).
    pub(crate) options: Option<std::collections::BTreeMap<String, serde_json::Value>>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddAudioEffect {
    /// Clip id whose own audio chain to extend (give exactly one of `id` and `track`).
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) id: Option<String>,
    /// Track id whose audio chain to extend; the effect then processes the sum of the track's
    /// clips before the track gain.
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) track: Option<String>,
    /// Plugin id from `list_audio_effects`, e.g. `org.animathio.audio-basic`.
    pub(crate) plugin: String,
    /// Effect id from `list_audio_effects`, e.g. `compressor`.
    pub(crate) effect: String,
    /// Parameter overrides by parameter id; other parameters keep their defaults.
    pub(crate) params: Option<std::collections::BTreeMap<String, f64>>,
    /// Position in the chain; omit to append.
    pub(crate) index: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum KeyframeValue {
    /// Finite scalar value.
    Number(f64),
    /// Boolean value (holds until the next key).
    Bool(bool),
    /// 2D point `[x, y]`.
    Point([f64; 2]),
    /// Straight-alpha sRGB color bytes `[r, g, b, a]`.
    Rgba([u8; 4]),
    /// String, enum choice, or `#RRGGBB`/`#RRGGBBAA` color.
    Text(String),
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddKeyframe {
    /// Numeric clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Property name: transform (`x`, `y`, `scale_x`, `scale_y`, `rotation`, `opacity`), a clip/plugin parameter name, or an effect parameter name when `effect_id` is set.
    pub(crate) target: String,
    /// Keyframe time in clip-local milliseconds.
    pub(crate) time_ms: f64,
    /// Keyframe value (number, boolean, `[x, y]` point, `[r, g, b, a]` or `#RRGGBB[AA]` color, or string).
    pub(crate) value: KeyframeValue,
    /// Outgoing interpolation: `linear` (default), `hold`, or `ease_in_out`.
    pub(crate) interpolation: Option<String>,
    /// Optional effect id within the clip; when set, animates that effect's `target` parameter instead of a clip transform or parameter.
    pub(crate) effect_id: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct RemoveKeyframeArgs {
    /// Numeric clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Property name: transform (`x`, `y`, `scale_x`, `scale_y`, `rotation`, `opacity`), a clip/plugin parameter name, or an effect parameter name when `effect_id` is set.
    pub(crate) target: String,
    /// Keyframe time in clip-local milliseconds.
    pub(crate) time_ms: f64,
    /// Optional effect id within the clip; when set, removes a keyframe of that effect's `target` parameter instead of a clip transform or parameter.
    pub(crate) effect_id: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct MoveKeyframeArgs {
    /// Numeric clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Property name: transform (`x`, `y`, `scale_x`, `scale_y`, `rotation`, `opacity`), a clip/plugin parameter name, or an effect parameter name when `effect_id` is set.
    pub(crate) target: String,
    /// Current keyframe time in clip-local milliseconds.
    pub(crate) from_ms: f64,
    /// Destination clip-local milliseconds; must be free.
    pub(crate) to_ms: f64,
    /// Optional effect id within the clip; when set, moves a keyframe of that effect's `target` parameter instead of a clip transform or parameter.
    pub(crate) effect_id: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct MoveClipArgs {
    /// Numeric clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) clip_id: String,
    /// Destination track id; omit to stay on the current track.
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) track: Option<String>,
    /// New inclusive start in timeline milliseconds; omit to keep the current start.
    pub(crate) time_ms: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct MergeClipsArgs {
    /// Numeric id of the left clip; it ends exactly where the right clip starts and keeps its id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) left_clip_id: String,
    /// Numeric id of the right clip; it is removed by the merge.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) right_clip_id: String,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetClipLinkArgs {
    /// Numeric clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Companion-group id (conventionally the other clip's id); omit or pass null to unlink.
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) group: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct EffectRef {
    /// Clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Effect id within the clip (returned by `add_effect`, listed in `get_project_state`).
    pub(crate) effect_id: u64,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct MoveEffectArgs {
    /// Clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Effect id within the clip.
    pub(crate) effect_id: u64,
    /// New zero-based position in the chain after the move (must be below the chain length).
    pub(crate) index: usize,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct UpdateEffectArgs {
    /// Clip id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) id: String,
    /// Effect id within the clip.
    pub(crate) effect_id: u64,
    /// Parameter values by parameter id (see `list_effects`); `null` removes the stored value so the plugin default applies (refused while the parameter is animated).
    #[serde(default)]
    pub(crate) params: std::collections::BTreeMap<String, Option<f64>>,
    /// Bypass (true) or re-enable (false) the effect without removing it.
    pub(crate) bypass: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AudioEffectRef {
    /// Clip id whose own audio chain holds the effect (give exactly one of `id` and `track`).
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) id: Option<String>,
    /// Track id whose audio chain holds the effect.
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) track: Option<String>,
    /// Effect id within that chain (returned by `add_audio_effect`).
    pub(crate) effect_id: u64,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct MoveAudioEffectArgs {
    /// Clip id whose own audio chain holds the effect (give exactly one of `id` and `track`).
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) id: Option<String>,
    /// Track id whose audio chain holds the effect.
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) track: Option<String>,
    /// Effect id within that chain.
    pub(crate) effect_id: u64,
    /// New zero-based position in the chain after the move (must be below the chain length).
    pub(crate) index: usize,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct UpdateAudioEffectArgs {
    /// Clip id whose own audio chain holds the effect (give exactly one of `id` and `track`).
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) id: Option<String>,
    /// Track id whose audio chain holds the effect.
    #[serde(default, deserialize_with = "lenient_opt_id")]
    #[schemars(with = "Option<String>")]
    pub(crate) track: Option<String>,
    /// Effect id within that chain.
    pub(crate) effect_id: u64,
    /// Parameter values by parameter id (see `list_audio_effects`); `null` removes the stored value so the plugin default applies (refused while the parameter is animated).
    #[serde(default)]
    pub(crate) params: std::collections::BTreeMap<String, Option<f64>>,
    /// Bypass (true) or re-enable (false) the effect without removing it.
    pub(crate) bypass: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddTrackArgs {
    /// Track name (default `Track <id>`).
    pub(crate) name: Option<String>,
    /// Back-to-front position in the layer stack, 0 = bottom (default: on top).
    pub(crate) index: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct TrackRef {
    /// Numeric track id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) track: String,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct RenameTrackArgs {
    /// Numeric track id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) track: String,
    /// New non-blank name (trimmed).
    pub(crate) name: String,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct MoveTrackArgs {
    /// Numeric track id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) track: String,
    /// New back-to-front position after the move, 0 = bottom (must be below the track count).
    pub(crate) index: usize,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetTrackStateArgs {
    /// Numeric track id.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) track: String,
    /// Mute (silent in the mix and hidden from rendering) or unmute.
    pub(crate) muted: Option<bool>,
    /// Solo or unsolo; while any track is soloed only soloed tracks are audible and visible.
    pub(crate) solo: Option<bool>,
    /// Lock (reject clip edits) or unlock.
    pub(crate) locked: Option<bool>,
    /// Linear audio gain, finite and nonnegative (1 = unity).
    pub(crate) gain: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct TransitionRef {
    /// Transition id from `add_transition` or `list_transitions`.
    pub(crate) transition_id: u64,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct UpdateTransitionArgs {
    /// Transition id from `add_transition` or `list_transitions`.
    pub(crate) transition_id: u64,
    /// New kind: `cross_dissolve`, `dip_to_black`, `dip_to_white` or `wipe`; omit to keep it.
    pub(crate) kind: Option<String>,
    /// Wipe direction: `left_to_right`, `right_to_left`, `top_to_bottom` or `bottom_to_top`; only for wipes.
    pub(crate) direction: Option<String>,
    /// New total duration in milliseconds, centred on the cut; omit to keep it.
    pub(crate) duration_ms: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct TemplatePlaceholderArg {
    /// Clip id that becomes a fillable placeholder.
    #[serde(deserialize_with = "lenient_id")]
    #[schemars(with = "String")]
    pub(crate) clip: String,
    /// Optional prompt shown when filling the template.
    pub(crate) label: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SaveTemplateArgs {
    /// Template name shown on the card (non-blank).
    pub(crate) name: String,
    /// Library category (default `My templates`).
    pub(crate) category: Option<String>,
    /// Card description.
    pub(crate) description: Option<String>,
    /// Clips that become placeholders, each `{clip, label?}`; text and LaTeX clips accept text, image/video clips accept media.
    #[serde(default)]
    pub(crate) placeholders: Vec<TemplatePlaceholderArg>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct DeleteTemplateArgs {
    /// User template id (`user-…`) from `list_templates` or `save_template`; bundled templates cannot be deleted.
    pub(crate) template: String,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct OpenProjectArgs {
    /// Existing `.amio` archive or `project.json` file to load.
    pub(crate) path: String,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetSelectionArgs {
    /// Clip ids to select; an empty list clears the selection.
    #[serde(default)]
    pub(crate) clips: Vec<u64>,
    /// Primary selected clip for inspector focus; must be one of `clips`.
    pub(crate) primary: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct RenderWaitPresentedArgs {
    /// Minimum `request_generation` to wait for; defaults to the editor's latest request.
    pub(crate) generation: Option<u64>,
    /// Maximum wait in milliseconds (default 30000, at most 120000).
    pub(crate) timeout_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct Seek {
    /// Target playhead time in milliseconds.
    pub(crate) time_ms: f64,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetPlaying {
    /// `true` to start playback, `false` to pause.
    pub(crate) playing: bool,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SaveProject {
    /// Destination path (`.amio` or `project.json`); omit to overwrite the current file.
    pub(crate) path: Option<String>,
    /// Replace an existing file at `path` instead of failing (default false).
    #[serde(default)]
    pub(crate) overwrite: bool,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct RenderFrame {
    /// Zero-based frame index at the project's frame rate (takes priority over `time_ms`).
    pub(crate) frame: Option<i64>,
    /// Timeline position in milliseconds when `frame` is omitted (defaults to current playhead).
    pub(crate) time_ms: Option<f64>,
    /// Output width in pixels (defaults to project canvas width, or 640 if unset).
    pub(crate) width: Option<u32>,
    /// Output height in pixels (defaults to project canvas height, or 360 if unset).
    pub(crate) height: Option<u32>,
    /// Optional PNG destination path (must end in `.png`); when omitted, returns JSON metadata
    /// and an inline PNG image block (inline frames are limited to 2048 px on the long side and
    /// 4 megapixels; use `output` for larger frames, up to 8192 px and 33 megapixels).
    pub(crate) output: Option<String>,
    /// Replace an existing `output` file instead of failing (default false).
    #[serde(default)]
    pub(crate) overwrite: bool,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ExportVideo {
    /// Destination video path (`.mp4` or `.webm`).
    pub(crate) path: String,
    /// Container: `mp4` (H.264 + AAC, the default) or `webm` (VP9 + Opus). When omitted, a path
    /// ending in `.webm` selects webm.
    pub(crate) format: Option<String>,
    /// Replace an existing output file instead of failing (default false).
    #[serde(default)]
    pub(crate) overwrite: bool,
    /// Embed the markers as MP4 chapters (default true). Ignored for webm.
    pub(crate) embed_chapters: Option<bool>,
    /// Inclusive start of the exported range in milliseconds (default 0).
    pub(crate) from_ms: Option<f64>,
    /// Exclusive end of the exported range in milliseconds (default project duration; must be greater than `from_ms`).
    pub(crate) to_ms: Option<f64>,
    /// Output frame rate override: a number (`30`), a rational string (`"30000/1001"`), or `{"numerator": 30000, "denominator": 1001}`.
    pub(crate) fps: Option<FrameRateInput>,
    /// Constant quality from 0 to 51 (lower is better; default 23, or the `set_export_preset` quality).
    pub(crate) crf: Option<f32>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ImportV1 {
    /// Path to a v1 `.animathio` project file.
    pub(crate) path: String,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ManimScene {
    /// Path to a Manim Community `.py` script (mutually exclusive with `source`).
    pub(crate) path: Option<String>,
    /// Inline Manim Community Python script source (mutually exclusive with `path`).
    pub(crate) source: Option<String>,
    /// Base directory for resolving relative assets such as `ImageMobject` files.
    pub(crate) script_dir: Option<String>,
    /// Name of the `Scene` subclass to import (defaults to the first `Scene` subclass).
    pub(crate) scene: Option<String>,
    /// Replace the current project instead of appending tracks (default false).
    #[serde(default)]
    pub(crate) replace: bool,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct CutAt {
    /// Timeline times in milliseconds. Every clip on every track that strictly
    /// contains one of these times is split there.
    pub(crate) times_ms: Vec<f64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct RemoveRange {
    /// Inclusive start of the removed range, in timeline milliseconds.
    pub(crate) from_ms: f64,
    /// Exclusive end of the removed range, in timeline milliseconds.
    pub(crate) to_ms: f64,
    /// Shift everything after the range left to close the gap (default true).
    #[serde(default = "default_true")]
    pub(crate) ripple: bool,
    /// With `ripple`: whether timeline markers move left with the content. `auto` (default)
    /// and `ride` move them (markers inside the range collapse onto the cut); `stay` leaves
    /// them where they are.
    #[serde(default)]
    pub(crate) markers: Option<String>,
}

fn parse_marker_ripple(value: Option<&str>) -> Result<animathio_core::MarkerRipple, McpError> {
    match value.map(str::trim) {
        None | Some("" | "auto") => Ok(animathio_core::MarkerRipple::Auto),
        Some("ride") => Ok(animathio_core::MarkerRipple::Ride),
        Some("stay") => Ok(animathio_core::MarkerRipple::Stay),
        Some(other) => Err(invalid(&format!(
            "markers must be auto, ride or stay, got {other:?}"
        ))),
    }
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct TrimSilence {
    /// Audio quieter than this RMS level (dBFS) counts as silence. Default -40;
    /// use -35 for noisy rooms, -50 for very clean recordings.
    #[serde(default = "default_threshold_db")]
    pub(crate) threshold_db: f64,
    /// Only pauses at least this long (milliseconds) are removed. Default 400.
    #[serde(default = "default_min_silence_ms")]
    pub(crate) min_silence_ms: f64,
    /// Silence kept on each side of every cut (milliseconds). Default 100.
    #[serde(default = "default_padding_ms")]
    pub(crate) padding_ms: f64,
    /// Numeric track id whose audio is analysed; omit to analyse the mix of all tracks.
    pub(crate) track: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct ProposeAutocuts {
    /// Silence entry threshold in dBFS (default -40).
    silence_db: Option<f64>,
    /// Minimum raw pause length in milliseconds (default 500).
    min_silence_ms: Option<f64>,
    /// Exit hysteresis in dB (default 3).
    hysteresis_db: Option<f64>,
    /// Use peak amplitude instead of RMS.
    #[serde(default)]
    peak: bool,
    /// Preserve pauses shorter than `min_silence_ms` (default true).
    keep_short_pauses: Option<bool>,
    /// Silence kept before speech in milliseconds (default 100).
    padding_before_ms: Option<f64>,
    /// Silence kept after speech in milliseconds (default 100).
    padding_after_ms: Option<f64>,
    /// Analyze a clip (video resolves its linked audio).
    clip: Option<u64>,
    /// Analyze one track's audio mix.
    track: Option<u64>,
    /// Inclusive start of the analysis range in milliseconds (requires `to_ms`).
    from_ms: Option<f64>,
    /// Exclusive end of the analysis range in milliseconds (requires `from_ms`).
    to_ms: Option<f64>,
    /// Cut every unlocked track instead of the selected tracks and companions.
    #[serde(default)]
    all_unlocked_tracks: bool,
    /// Include filler/repeat cuts; requires Whisper.
    #[serde(default)]
    fillers: bool,
    /// Language code; omitted means automatic detection.
    language: Option<String>,
    /// Filler phrase override; empty uses language defaults (English and Hungarian).
    #[serde(default)]
    filler_words: Vec<String>,
    /// Local Whisper model (default base).
    model: Option<String>,
    /// Explicit consent to download a missing model.
    #[serde(default)]
    download_model: bool,
}
#[derive(serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct LearnNoise {
    /// Numeric audio clip id.
    clip: u64,
    /// Existing denoise effect instance id on that clip.
    effect: u64,
    /// Inclusive start of the noise-only timeline range in milliseconds.
    from_ms: f64,
    /// Exclusive end of the noise-only timeline range in milliseconds (at most 30,000 ms long).
    to_ms: f64,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AutoDuck {
    /// Voice clip ids (a video clip resolves its linked audio).
    #[serde(default)]
    voice_clips: Vec<u64>,
    /// Voice track ids (their mixed audio).
    #[serde(default)]
    voice_tracks: Vec<u64>,
    /// Music track ids; every audio clip on them gets gain keyframes.
    #[serde(default)]
    music_tracks: Vec<u64>,
    /// Individual music audio clip ids to duck.
    #[serde(default)]
    music_clips: Vec<u64>,
    /// How far the music drops under speech, in dB (default 12).
    depth_db: Option<f64>,
    /// Ramp down finishing when the voice starts, in milliseconds (default 300).
    attack_ms: Option<f64>,
    /// Ramp up starting when the voice ends, in milliseconds (default 500).
    release_ms: Option<f64>,
    /// Bridge voice gaps shorter than this, in milliseconds (default 400).
    min_gap_ms: Option<f64>,
    /// Voice is absent below this dBFS level (default -40).
    threshold_db: Option<f64>,
    /// Voice returns this many dB above the threshold (default 3).
    hysteresis_db: Option<f64>,
    /// Inclusive start of the voice analysis range in milliseconds (requires `to_ms`).
    from_ms: Option<f64>,
    /// Exclusive end of the voice analysis range in milliseconds (requires `from_ms`).
    to_ms: Option<f64>,
    /// Overwrite existing gain keyframes on the music clips (default false).
    #[serde(default)]
    replace_existing: bool,
    /// Only analyse and return the proposal; do not edit the project.
    #[serde(default)]
    dry_run: bool,
}
#[derive(Deserialize, JsonSchema)]
pub(crate) struct ApplyAutocuts {
    /// Exact proposal object returned by `propose_autocuts`. Toggle cuts[].enabled
    /// for review; range start/end and `total_saved` are integer timeline ticks.
    proposal: serde_json::Value,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct DetectScenes {
    /// Numeric video clip id to analyze (mutually exclusive with `track`).
    clip: Option<u64>,
    /// Numeric track id whose video clips to analyze (mutually exclusive with `clip`).
    track: Option<u64>,
    /// Cut detection sensitivity in `0..=1` (default 0.5; higher detects smaller changes).
    sensitivity: Option<f64>,
    /// Minimum shot duration in project frames (default 6).
    min_shot_frames: Option<u32>,
    /// Remove resulting shots shorter than this many frames and linked companions (default 0).
    delete_shorter_than_frames: Option<u32>,
}
#[derive(Deserialize, JsonSchema)]
pub(crate) struct SplitAtScenes {
    /// Exact snapshot-bound proposal object returned by `detect_scenes` (toggle `cuts[].enabled` to review).
    proposal: serde_json::Value,
    /// Add timeline markers at cuts instead of splitting clips (default false).
    #[serde(default)]
    markers: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct AutoReframe {
    /// Target aspect: 9:16 (default), 1:1 or 4:5.
    aspect: Option<String>,
    /// Tracking smoothness in 0..=1 (default 0.5).
    smoothness: Option<f64>,
    /// Video clip ids; omitted or empty selects all video clips.
    clips: Option<Vec<u64>>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddMarker {
    /// Marker position in timeline milliseconds.
    time_ms: f64,
    /// Display name (default empty).
    name: Option<String>,
    /// Palette color: red, orange, yellow, green, cyan, blue (default), purple or pink.
    color: Option<String>,
    /// Free-form note.
    note: Option<String>,
    /// Length in milliseconds for a range marker; omit for a point marker.
    duration_ms: Option<f64>,
}
#[derive(Deserialize, JsonSchema)]
pub(crate) struct ExportChapters {
    /// `youtube` (default; `M:SS Title` lines), `vtt` (`WebVTT` chapters) or `ffmetadata`
    /// (`FFmpeg` chapter metadata).
    format: Option<String>,
    /// Write the chapters to this file instead of returning the text. A `.vtt`, `.ffmeta` or
    /// `.txt` extension picks the format when `format` is omitted.
    output: Option<String>,
    /// Replace an existing output file.
    #[serde(default)]
    overwrite: bool,
    /// Title for the synthetic first chapter added when the first marker is after 0:00
    /// (default `Intro`; empty disables it).
    intro_title: Option<String>,
    /// Shortest chapter in milliseconds; closer markers are merged (default 10000, the
    /// `YouTube` minimum; 0 keeps every marker).
    min_length_ms: Option<f64>,
}
#[derive(Deserialize, JsonSchema)]
pub(crate) struct RemoveMarker {
    /// Numeric marker id from `list_markers`.
    id: u64,
}
#[derive(Deserialize, JsonSchema)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct DetectBeats {
    /// Analyze one clip (video resolves to its linked audio); omit for the whole mix.
    clip: Option<u64>,
    /// Analyze one track's mixed audio.
    track: Option<u64>,
    /// Inclusive start of the analysis range in milliseconds (requires `to_ms`).
    from_ms: Option<f64>,
    /// Exclusive end of the analysis range in milliseconds (requires `from_ms`).
    to_ms: Option<f64>,
    /// Slowest tempo considered (default 60).
    min_bpm: Option<f64>,
    /// Fastest tempo considered (default 200).
    max_bpm: Option<f64>,
    /// Force this tempo instead of estimating it.
    bpm: Option<f64>,
    /// Beats per bar for downbeat picking (default 4).
    beats_per_bar: Option<u32>,
    /// Also add a marker at each selected beat (one undo step).
    #[serde(default)]
    add_markers: bool,
    /// With `add_markers`: use every Nth beat (default 1).
    every: Option<u32>,
    /// With `add_markers`: only downbeats.
    #[serde(default)]
    downbeats_only: bool,
    /// With `add_markers`: marker color (default cyan).
    color: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct SyncCutsToBeats {
    /// Numeric ids of the clips whose cut points are edited. Linked companions follow.
    clips: Vec<u64>,
    /// Snap to `beats` (default), `markers` or `both`.
    source: Option<String>,
    /// `snap` (default) moves existing cut points to the nearest target as roll edits;
    /// `split` cuts the clips into segments at the targets inside them.
    mode: Option<String>,
    /// Largest distance a cut may move in milliseconds (default 250).
    max_shift_ms: Option<f64>,
    /// `split` only: smallest segment in milliseconds (default 100).
    min_segment_ms: Option<f64>,
    /// Round edits to the frame grid (default true).
    frame_align: Option<bool>,
    /// Use every Nth beat (default 1).
    every: Option<u32>,
    /// Use only downbeats.
    #[serde(default)]
    downbeats_only: bool,
    /// Analyze this clip's audio for beats (default: the whole mix).
    analyze_clip: Option<u64>,
    /// Analyze this track's audio for beats.
    analyze_track: Option<u64>,
    /// Force this tempo instead of estimating it.
    bpm: Option<f64>,
    /// Beats per bar for downbeat picking (default 4).
    beats_per_bar: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AutoSubtitles {
    /// Whisper model size: "tiny" (78 MB), "base" (148 MB, default) or "small" (488 MB).
    #[serde(default = "default_subtitle_model")]
    pub(crate) model: String,
    /// ISO 639-1 language code such as "en" or "de"; omit to detect it automatically.
    pub(crate) language: Option<String>,
    /// Numeric clip id: transcribe only this clip's audio.
    pub(crate) clip: Option<u64>,
    /// Numeric track id: transcribe only this track's audio.
    pub(crate) track: Option<u64>,
    /// Start of the range to transcribe, in timeline milliseconds (give with `to_ms`).
    pub(crate) from_ms: Option<f64>,
    /// End of the range to transcribe, in timeline milliseconds (give with `from_ms`).
    pub(crate) to_ms: Option<f64>,
    /// Download the model first if it is not installed. Downloads 78-488 MB once, verifies
    /// its SHA-256 and stores it in the user data dir; only set it with the user's consent.
    #[serde(default)]
    pub(crate) download_model: bool,
    /// Longest subtitle line in characters. Default 42.
    pub(crate) max_chars_per_line: Option<usize>,
    /// Most lines per subtitle. Default 2.
    pub(crate) max_lines: Option<usize>,
    /// Caption style: "classic" (default, white text on a translucent bar), "word-highlight"
    /// (active word on an accent pill), "karaoke" (words fill with the accent color),
    /// "pop" (active word scales up), "one-word" (one big word at a time) or "bold-outline"
    /// (big uppercase type with a thick outline, centred on 9:16). Word timings from the
    /// recogniser drive the animation.
    pub(crate) style: Option<String>,
    #[serde(flatten)]
    pub(crate) look: CaptionLook,
}

/// Optional overrides of a caption style.
#[derive(Deserialize, JsonSchema, Default)]
pub(crate) struct CaptionLook {
    /// Font size relative to the shorter canvas dimension (0.01-0.2; style default, about 0.04-0.06).
    pub(crate) font_size: Option<f64>,
    /// Text color as "#RRGGBB" or "#RRGGBBAA". Default white.
    pub(crate) color: Option<String>,
    /// Colour of the active word (pill, fill or pop), "#RRGGBB[AA]". Default yellow.
    pub(crate) accent: Option<String>,
    /// Outline color, "#RRGGBB[AA]". Default black.
    pub(crate) outline: Option<String>,
    /// "top", "middle" or "bottom" inside the safe area (style default: bottom; bold-outline
    /// on a portrait canvas: middle).
    pub(crate) position: Option<String>,
    /// Words per line, 0 to fit the box width. Style default (bold-outline: 3).
    pub(crate) max_words: Option<u32>,
}

impl CaptionLook {
    fn style_params(
        &self,
        style: Option<&str>,
    ) -> Result<animathio_control::CaptionStyleParams, McpError> {
        let color = |text: &Option<String>| {
            text.as_deref()
                .map(animathio_control::parse_caption_color)
                .transpose()
                .map_err(mcp_error)
        };
        Ok(animathio_control::CaptionStyleParams {
            style: style.unwrap_or("classic").to_owned(),
            font_size: self.font_size,
            color: color(&self.color)?,
            accent: color(&self.accent)?,
            outline: color(&self.outline)?,
            position: self
                .position
                .as_deref()
                .map(animathio_control::CaptionPosition::parse)
                .transpose()
                .map_err(mcp_error)?,
            max_words: self.max_words,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetCaptionStyle {
    /// Style id: "classic", "word-highlight", "karaoke", "pop", "one-word" or "bold-outline".
    pub(crate) style: String,
    /// Numeric id of the track holding the captions; default: every track named "Subtitles*"
    /// that has caption clips.
    pub(crate) track: Option<u64>,
    #[serde(flatten)]
    pub(crate) look: CaptionLook,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ExportSubtitles {
    /// "srt" (default) or "vtt". A `.vtt` output path also selects `WebVTT`.
    pub(crate) format: Option<String>,
    /// Numeric id of the track holding the subtitle text clips; defaults to the first
    /// track named "Subtitles".
    pub(crate) track: Option<u64>,
    /// Write the file here instead of returning the text.
    pub(crate) path: Option<String>,
    /// Replace an existing file.
    #[serde(default)]
    pub(crate) overwrite: bool,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ImportSubtitles {
    /// `.srt` or `.vtt` file to add as caption clips.
    pub(crate) path: String,
    /// Shift all cues by this many milliseconds (may be negative). Default 0.
    #[serde(default)]
    pub(crate) offset_ms: f64,
    /// Caption style (see `auto_subtitles`); words are spread evenly over each cue.
    pub(crate) style: Option<String>,
    #[serde(flatten)]
    pub(crate) look: CaptionLook,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TitleStyleParam {
    /// Large centred title.
    Title,
    /// Medium text in the lower-left third.
    LowerThird,
    /// Small subtitle near the bottom; consecutive captions share one track.
    Caption,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddTitle {
    /// Composition id from `list_title_presets`; omitted keeps the legacy style behavior.
    pub(crate) preset: Option<String>,
    /// Named text fields from `list_title_presets`, e.g. name and role.
    #[serde(default)]
    pub(crate) fields: std::collections::BTreeMap<String, String>,
    /// Text to show; use \n for line breaks.
    #[serde(default)]
    pub(crate) text: String,
    /// Timeline start in milliseconds.
    pub(crate) start_ms: f64,
    /// How long the text stays on screen, in milliseconds.
    pub(crate) duration_ms: f64,
    /// Placement and size preset (default `title`).
    pub(crate) style: Option<TitleStyleParam>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct Batch {
    /// Core commands in serde's externally tagged JSON form, applied in order as one
    /// undo step. Times are integer ticks (705600000 per second); ids are numbers.
    /// Examples: `{"RemoveClip":{"id":3}}`, `{"MoveClip":{"id":3,"track":1,"start":0}}`,
    /// `{"SplitAt":{"times":[705600000]}}`,
    /// `{"RemoveRange":{"range":{"start":0,"end":352800000},"ripple":true}}`,
    /// `{"RippleDelete":{"clip":4}}`, `{"SetTrackGain":{"id":1,"gain":0.5}}`,
    /// `{"RenameTrack":{"id":1,"name":"Titles"}}`, `{"MoveTrack":{"id":1,"index":0}}`.
    pub(crate) ops: Vec<serde_json::Value>,
}

/// A schema adapter; the actual names and deserialization come from the shared table.
#[derive(Deserialize)]
#[serde(transparent)]
pub(crate) struct ExportPresetParam(ExportPreset);
impl JsonSchema for ExportPresetParam {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ExportPreset".into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": "string", "enum": ExportPreset::ALL.map(ExportPreset::name)})
    }
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetExportPreset {
    /// Delivery preset.
    pub(crate) preset: ExportPresetParam,
}

// ---- helpers --------------------------------------------------------------

fn default_true() -> bool {
    true
}
fn default_subtitle_model() -> String {
    "base".to_owned()
}
fn default_threshold_db() -> f64 {
    -40.0
}
fn default_min_silence_ms() -> f64 {
    400.0
}
fn default_padding_ms() -> f64 {
    100.0
}

fn ticks_to_ms(time: Time) -> f64 {
    time.0 as f64 * 1000.0 / TICKS_PER_SECOND as f64
}

fn subtitle_result_json(result: &animathio_control::SubtitleResult) -> serde_json::Value {
    json!({
        "language": result.language,
        "track": result.added.map(|a| a.track_id.0),
        "background_track": result.added.and_then(|a| a.background_track_id).map(|id| id.0),
        "first_clip": result.added.map(|a| a.first_clip.0),
        "cues": result.cues.iter().map(|c| json!({
            "from_ms": ticks_to_ms(c.start),
            "to_ms": ticks_to_ms(c.end),
            "text": c.text,
        })).collect::<Vec<_>>(),
    })
}

fn range_ms(from_ms: f64, to_ms: f64) -> Result<TimeRange, McpError> {
    TimeRange::new(ms_to_ticks(from_ms)?, ms_to_ticks(to_ms)?)
        .map_err(|_| invalid("range end must be after its start"))
}

fn clip_count(project: &Project) -> usize {
    project.tracks().iter().map(|t| t.clips().len()).sum()
}

fn default_font_size() -> f64 {
    32.0
}
fn default_duration_ms() -> f64 {
    3000.0
}

#[allow(clippy::needless_pass_by_value)] // map_err adapter: to_string() only borrows
fn mcp_error(error: animathio_control::ControlError) -> McpError {
    McpError::internal_error(error.to_string(), None)
}

fn unsupported(message: &str) -> McpError {
    McpError::internal_error(format!("not yet supported: {message}"), None)
}

/// List element kinds from the backend, explaining a method-not-found reply (an editor that
/// predates `elements.list`) instead of reporting a bare protocol error.
fn elements_listing(
    backend: &mut Backend,
) -> Result<animathio_control::ElementKindsListing, McpError> {
    backend.elements_list().map_err(|error| match error {
        animathio_control::ControlError::MethodNotFound(_) => McpError::internal_error(
            "the connected editor does not support `elements.list`; it may be too old — update \
             AniMathIO",
            None,
        ),
        other => mcp_error(other),
    })
}

fn invalid(message: &str) -> McpError {
    McpError::invalid_params(message.to_owned(), None)
}

fn ms_to_ticks(ms: f64) -> Result<Time, McpError> {
    if !ms.is_finite() || ms < 0.0 {
        return Err(invalid(
            "time must be a nonnegative finite number of milliseconds",
        ));
    }
    let ticks = (ms * TICKS_PER_SECOND as f64 / 1000.0).round();
    if ticks > i64::MAX as f64 {
        return Err(invalid("time out of range"));
    }
    Ok(Time(ticks as i64))
}

fn canvas(state: &ProjectState) -> (u32, u32) {
    (
        if state.project.width() == 0 {
            640
        } else {
            state.project.width()
        },
        if state.project.height() == 0 {
            360
        } else {
            state.project.height()
        },
    )
}

fn project_duration(state: &ProjectState) -> Time {
    if state.project.duration().0 > 0 {
        state.project.duration()
    } else {
        Time(TICKS_PER_SECOND * 3)
    }
}

fn next_id(project: &Project) -> u64 {
    let mut max = 0_u64;
    for track in project.tracks() {
        max = max.max(track.id().0);
        for clip in track.clips().keys() {
            max = max.max(clip.0);
        }
    }
    max.saturating_add(1)
}

fn find_clip(project: &Project, id: ClipId) -> Option<&Clip> {
    project
        .tracks()
        .iter()
        .flat_map(|t| t.clips().values())
        .find(|c| c.id == id)
}

fn parse_clip_id(id: &str) -> Result<ClipId, McpError> {
    id.parse::<u64>()
        .map(ClipId)
        .map_err(|_| invalid("id must be a numeric clip id"))
}

fn parse_track_id(id: &str) -> Result<TrackId, McpError> {
    id.parse::<u64>()
        .map(TrackId)
        .map_err(|_| invalid("track must be a numeric track id"))
}

fn find_track(project: &Project, id: TrackId) -> Result<&Track, McpError> {
    project
        .tracks()
        .iter()
        .find(|t| t.id() == id)
        .ok_or_else(|| invalid(&format!("track {} not found", id.0)))
}

/// The audio chain named by exactly one of a clip id and a track id.
fn parse_audio_chain(id: Option<&str>, track: Option<&str>) -> Result<AudioChain, McpError> {
    match (id, track) {
        (Some(id), None) => parse_clip_id(id).map(AudioChain::Clip),
        (None, Some(track)) => parse_track_id(track).map(AudioChain::Track),
        _ => Err(invalid("give exactly one of `id` (clip) and `track`")),
    }
}

/// The effects of an existing audio chain.
fn audio_chain_effects(
    project: &Project,
    chain: AudioChain,
) -> Result<&[EffectInstance], McpError> {
    match chain {
        AudioChain::Clip(id) => find_clip(project, id)
            .map(|clip| clip.audio_effects.as_slice())
            .ok_or_else(|| invalid("clip not found")),
        AudioChain::Track(id) => find_track(project, id).map(Track::audio_effects),
    }
}

/// Position of `effect` in `chain`, or an invalid-params error naming it.
fn effect_position(chain: &[EffectInstance], effect: EffectId) -> Result<usize, McpError> {
    chain
        .iter()
        .position(|e| e.id == effect)
        .ok_or_else(|| invalid(&format!("effect {} not found", effect.0)))
}

/// Reject a chain move to an out-of-range or unchanged index.
fn check_move_index(len: usize, from: usize, to: usize) -> Result<(), McpError> {
    if to >= len {
        return Err(invalid(&format!(
            "index must be below the chain length {len}"
        )));
    }
    if to == from {
        return Err(invalid("the effect is already at that index"));
    }
    Ok(())
}

/// Require at least one change and finite parameter values for an effect update.
fn check_effect_update(
    params: &std::collections::BTreeMap<String, Option<f64>>,
    bypass: Option<bool>,
) -> Result<(), McpError> {
    if params.is_empty() && bypass.is_none() {
        return Err(invalid("give `params` and/or `bypass`"));
    }
    if params.values().flatten().any(|value| !value.is_finite()) {
        return Err(invalid("effect parameter values must be finite numbers"));
    }
    Ok(())
}

/// An audio chain as `{clip_id}` or `{track_id}`, the shape `add_audio_effect` returns.
fn chain_json(chain: AudioChain) -> serde_json::Value {
    match chain {
        AudioChain::Clip(id) => json!({"clip_id": id.0}),
        AudioChain::Track(id) => json!({"track_id": id.0}),
    }
}

/// The track owning a transition and the transition itself.
fn find_transition(project: &Project, id: TransitionId) -> Result<(TrackId, Transition), McpError> {
    project
        .tracks()
        .iter()
        .find_map(|track| {
            track
                .transitions()
                .iter()
                .find(|t| t.id == id)
                .map(|t| (track.id(), t.clone()))
        })
        .ok_or_else(|| invalid(&format!("transition {} not found", id.0)))
}

/// The kind an `update_transition` call asks for: a new kind (with its direction), a new
/// wipe direction alone, or the current kind. `kind: "wipe"` without a direction keeps an
/// existing wipe's direction.
fn updated_transition_kind(
    current: TransitionKind,
    kind: Option<&str>,
    direction: Option<&str>,
) -> Result<TransitionKind, McpError> {
    match (kind, direction) {
        (Some("wipe"), None) if matches!(current, TransitionKind::Wipe { .. }) => Ok(current),
        (Some(kind), _) => {
            if direction.is_some() && kind != "wipe" {
                return Err(invalid("direction only applies to the wipe kind"));
            }
            parse_transition_kind(Some(kind), direction)
        }
        (None, Some(direction)) => {
            if !matches!(current, TransitionKind::Wipe { .. }) {
                return Err(invalid("direction only applies to the wipe kind"));
            }
            parse_transition_kind(Some("wipe"), Some(direction))
        }
        (None, None) => Ok(current),
    }
}

/// One linear transform keyframe at a clip-local tick, for the animation tools.
fn fade_key(clip_id: ClipId, property: TransformProperty, time: i64, value: f64) -> Command {
    Command::AddKeyframe {
        id: clip_id,
        target: Target::Transform(property),
        time: Time(time),
        keyframe: Keyframe {
            value: value.into(),
            interpolation: Interpolation::Linear,
        },
    }
}

fn parse_color(value: &str) -> Option<[u8; 4]> {
    let hex = value.trim().strip_prefix('#')?;
    if !hex.is_ascii() {
        return None;
    }
    let byte = |i: usize, j: usize| u8::from_str_radix(&hex[i..j], 16).ok();
    match hex.len() {
        6 => Some([byte(0, 2)?, byte(2, 4)?, byte(4, 6)?, 255]),
        8 => Some([byte(0, 2)?, byte(2, 4)?, byte(4, 6)?, byte(6, 8)?]),
        _ => None,
    }
}

fn parse_target(target: &str) -> Target {
    match target {
        "x" => Target::Transform(TransformProperty::X),
        "y" => Target::Transform(TransformProperty::Y),
        "scale_x" => Target::Transform(TransformProperty::ScaleX),
        "scale_y" => Target::Transform(TransformProperty::ScaleY),
        "rotation" => Target::Transform(TransformProperty::Rotation),
        "opacity" => Target::Transform(TransformProperty::Opacity),
        other => Target::Param(other.to_owned()),
    }
}

fn parse_interpolation(value: Option<&str>) -> Interpolation {
    match value {
        Some("hold") => Interpolation::Hold,
        Some("ease_in_out") => Interpolation::EaseInOut,
        _ => Interpolation::Linear,
    }
}

/// Resolve a keyframe target the way `add_keyframe` does: `effect_id` selects that effect
/// instance's parameter, which must exist; anything else is a transform or clip/plugin
/// parameter name.
fn resolve_keyframe_target(
    clip: &Clip,
    target: &str,
    effect_id: Option<u64>,
) -> Result<Target, McpError> {
    let Some(effect_id) = effect_id else {
        return Ok(parse_target(target));
    };
    let instance = clip
        .effects
        .iter()
        .chain(&clip.audio_effects)
        .find(|instance| instance.id == EffectId(effect_id))
        .ok_or_else(|| {
            invalid(&format!(
                "clip {} has no effect with id {effect_id}",
                clip.id.0
            ))
        })?;
    if !instance.params.contains_key(target) {
        let known: Vec<&str> = instance.params.keys().map(String::as_str).collect();
        return Err(invalid(&format!(
            "effect {effect_id} (`{}`) has no parameter `{target}`; its parameters are: {}",
            instance.effect,
            known.join(", ")
        )));
    }
    Ok(Target::Effect {
        effect: EffectId(effect_id),
        param: target.to_owned(),
    })
}

/// Whether the animation for `target` on `clip` holds a keyframe exactly at `time`.
fn keyframe_at(clip: &Clip, target: &Target, time: Time) -> bool {
    clip.animations
        .iter()
        .find(|animation| &animation.target == target)
        .is_some_and(|animation| animation.keys.keys().contains_key(&time))
}

fn parse_transition_kind(
    kind: Option<&str>,
    direction: Option<&str>,
) -> Result<TransitionKind, McpError> {
    Ok(match kind.unwrap_or("cross_dissolve") {
        "cross_dissolve" | "dissolve" => TransitionKind::CrossDissolve,
        "dip_to_black" => TransitionKind::DipToBlack,
        "dip_to_white" => TransitionKind::DipToWhite,
        "wipe" => TransitionKind::Wipe {
            direction: match direction.unwrap_or("left_to_right") {
                "left_to_right" => WipeDirection::LeftToRight,
                "right_to_left" => WipeDirection::RightToLeft,
                "top_to_bottom" => WipeDirection::TopToBottom,
                "bottom_to_top" => WipeDirection::BottomToTop,
                _ => return Err(invalid("unknown wipe direction")),
            },
        },
        _ => {
            return Err(invalid(
                "kind must be cross_dissolve, dip_to_black, dip_to_white or wipe",
            ));
        }
    })
}

/// Resolve `(track, outgoing, incoming)` for an edit point.
fn find_edit_point(
    project: &Project,
    args: &AddTransitionArgs,
) -> Result<(TrackId, ClipId, ClipId), McpError> {
    let track_filter = args
        .track
        .as_deref()
        .map(|t| t.parse::<u64>().map(TrackId))
        .transpose()
        .map_err(|_| invalid("track must be a numeric track id"))?;
    let tracks = project
        .tracks()
        .iter()
        .filter(|t| track_filter.is_none_or(|id| t.id() == id));
    if let (Some(a), Some(b)) = (&args.between_clip_a, &args.clip_b) {
        let (a, b) = (parse_clip_id(a)?, parse_clip_id(b)?);
        return tracks
            .into_iter()
            .find(|t| t.clips().contains_key(&a) && t.clips().contains_key(&b))
            .map(|t| (t.id(), a, b))
            .ok_or_else(|| invalid("both clips must be on one track"));
    }
    let at = ms_to_ticks(
        args.at_time_ms
            .ok_or_else(|| invalid("give between_clip_a + clip_b, or at_time_ms"))?,
    )?;
    tracks
        .flat_map(|track| {
            track.clips().values().filter_map(move |a| {
                track
                    .clips()
                    .values()
                    .find(|b| b.range.start == a.range.end)
                    .map(|b| {
                        (
                            track.id(),
                            a.id,
                            b.id,
                            (a.range.end.0 - at.0).unsigned_abs(),
                        )
                    })
            })
        })
        .min_by_key(|candidate| candidate.3)
        .map(|(track, a, b, _)| (track, a, b))
        .ok_or_else(|| invalid("no edit point between adjacent clips found"))
}

fn parse_marker_color(value: Option<&str>) -> Result<animathio_core::MarkerColor, McpError> {
    value.map_or(Ok(animathio_core::MarkerColor::default()), |name| {
        animathio_core::MarkerColor::parse(name).ok_or_else(|| {
            invalid("color must be red, orange, yellow, green, cyan, blue, purple or pink")
        })
    })
}

fn marker_json(marker: &animathio_core::Marker) -> serde_json::Value {
    json!({
        "id": marker.id.0,
        "time_ms": ticks_to_ms(marker.time),
        "ticks": marker.time.0,
        "duration_ms": marker.duration.map(ticks_to_ms),
        "name": marker.name,
        "color": marker.color.name(),
        "note": marker.note,
    })
}

fn beat_range(from_ms: Option<f64>, to_ms: Option<f64>) -> Result<Option<TimeRange>, McpError> {
    match (from_ms, to_ms) {
        (None, None) => Ok(None),
        (Some(s), Some(e)) => TimeRange::new(ms_to_ticks(s)?, ms_to_ticks(e)?)
            .map(Some)
            .map_err(|e| invalid(&e.to_string())),
        _ => Err(invalid("give both from_ms and to_ms")),
    }
}

fn detect_defaults(
    clip: Option<u64>,
    track: Option<u64>,
    range: Option<TimeRange>,
    bpm: Option<f64>,
    beats_per_bar: Option<u32>,
) -> animathio_control::BeatDetectParams {
    let d = animathio_control::BeatDetectParams::default();
    animathio_control::BeatDetectParams {
        clip: clip.map(ClipId),
        track: track.map(TrackId),
        range,
        bpm,
        beats_per_bar: beats_per_bar.unwrap_or(d.beats_per_bar),
        ..d
    }
}

fn tool_text(value: impl serde::Serialize) -> Result<CallToolResult, McpError> {
    let text = serde_json::to_string(&value).map_err(|e| mcp_error(e.into()))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn bounded_number(
    name: &str,
    value: Option<f64>,
    default: f64,
    min: f64,
    max: f64,
) -> Result<f64, McpError> {
    let v = value.unwrap_or(default);
    if !v.is_finite() || !(min..=max).contains(&v) {
        return Err(invalid(&format!(
            "{name} must be finite and within {min}..={max}"
        )));
    }
    Ok(v)
}

fn color_bytes_from_json(value: &serde_json::Value) -> Result<[u8; 4], McpError> {
    if let Some(hex) = value.as_str() {
        return parse_color(hex).ok_or_else(|| invalid("color must be #RRGGBB or #RRGGBBAA"));
    }
    let Some(arr) = value.as_array() else {
        return Err(invalid("color must be #RRGGBB, #RRGGBBAA or [r, g, b, a]"));
    };
    if arr.len() != 4 {
        return Err(invalid("color array must have 4 byte channels"));
    }
    let mut out = [0_u8; 4];
    for (slot, item) in out.iter_mut().zip(arr) {
        let Some(n) = item.as_u64().filter(|n| *n <= 255) else {
            return Err(invalid("color channels must be integers in 0..=255"));
        };
        *slot = n as u8;
    }
    Ok(out)
}

fn point_from_json(value: &serde_json::Value) -> Result<[f64; 2], McpError> {
    let Some(arr) = value.as_array() else {
        return Err(invalid("point must be [x, y]"));
    };
    if arr.len() != 2 {
        return Err(invalid("point must have 2 coordinates"));
    }
    let x = arr[0]
        .as_f64()
        .filter(|v| v.is_finite())
        .ok_or_else(|| invalid("point coordinates must be finite numbers"))?;
    let y = arr[1]
        .as_f64()
        .filter(|v| v.is_finite())
        .ok_or_else(|| invalid("point coordinates must be finite numbers"))?;
    Ok([x, y])
}

fn default_plugin_params(
    params: &[animathio_plugin_api::InspectorParam],
) -> (
    std::collections::BTreeMap<String, ParamValue>,
    serde_json::Map<String, serde_json::Value>,
) {
    let mut numeric = std::collections::BTreeMap::new();
    let mut opaque = serde_json::Map::new();
    for param in params {
        match &param.widget {
            ControlWidget::Slider(slider) => {
                numeric.insert(param.id.clone(), ParamValue::Number(slider.default));
            }
            ControlWidget::ColorPicker { default } => {
                opaque.insert(
                    param.id.clone(),
                    json!([default.r, default.g, default.b, default.a]),
                );
            }
            ControlWidget::TextInput { default } | ControlWidget::Dropdown { default, .. } => {
                opaque.insert(param.id.clone(), json!(default));
            }
            ControlWidget::Toggle { default } => {
                opaque.insert(param.id.clone(), json!(default));
            }
            ControlWidget::Point2D { default } => {
                opaque.insert(param.id.clone(), json!([default.x, default.y]));
            }
            ControlWidget::AssetPicker { default_asset, .. } => {
                opaque.insert(
                    param.id.clone(),
                    default_asset
                        .as_ref()
                        .map_or(serde_json::Value::Null, |value| json!(value)),
                );
            }
        }
    }
    (numeric, opaque)
}

fn apply_widget_override(
    param: &animathio_plugin_api::InspectorParam,
    value: &serde_json::Value,
    numeric: &mut std::collections::BTreeMap<String, ParamValue>,
    opaque: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<(), McpError> {
    let parsed = param_value_from_widget(&param.widget, &param.id, value)?;
    if let ParamValue::Number(n) = parsed {
        numeric.insert(param.id.clone(), ParamValue::Number(n));
    } else {
        opaque.insert(param.id.clone(), parsed.to_plugin_json());
    }
    Ok(())
}

fn param_value_from_widget(
    widget: &ControlWidget,
    name: &str,
    value: &serde_json::Value,
) -> Result<ParamValue, McpError> {
    match widget {
        ControlWidget::Slider(slider) => {
            let n = value
                .as_f64()
                .filter(|v| v.is_finite())
                .ok_or_else(|| invalid(&format!("parameter `{name}` requires a finite number")))?;
            if !(slider.min..=slider.max).contains(&n) {
                return Err(invalid(&format!(
                    "parameter `{name}` must be within {}..={}",
                    slider.min, slider.max
                )));
            }
            Ok(ParamValue::Number(n))
        }
        ControlWidget::Toggle { .. } => value
            .as_bool()
            .map(ParamValue::Bool)
            .ok_or_else(|| invalid(&format!("parameter `{name}` requires a boolean"))),
        ControlWidget::TextInput { .. } => {
            if let Some(s) = value.as_str() {
                Ok(ParamValue::String(s.to_owned()))
            } else if name == "objects" && value.is_array() {
                Ok(ParamValue::String(
                    serde_json::to_string(value).map_err(|e| invalid(&e.to_string()))?,
                ))
            } else {
                Err(invalid(&format!("parameter `{name}` requires a string")))
            }
        }
        ControlWidget::Dropdown { options, .. } => {
            let choice = value
                .as_str()
                .ok_or_else(|| invalid(&format!("parameter `{name}` requires a string")))?;
            if !options.is_empty() && !options.iter().any(|o| o == choice) {
                return Err(invalid(&format!(
                    "parameter `{name}` must be one of: {}",
                    options.join(", ")
                )));
            }
            Ok(ParamValue::Enum(choice.to_owned()))
        }
        ControlWidget::ColorPicker { .. } => {
            Ok(ParamValue::from_srgba(color_bytes_from_json(value)?))
        }
        ControlWidget::Point2D { .. } => Ok(ParamValue::Point(point_from_json(value)?)),
        ControlWidget::AssetPicker { .. } => {
            if value.is_null() {
                Ok(ParamValue::AssetRef(None))
            } else {
                let s = value.as_str().ok_or_else(|| {
                    invalid(&format!(
                        "parameter `{name}` requires an asset hash string or null"
                    ))
                })?;
                let id = animathio_core::AssetId::try_from(s.to_owned())
                    .map_err(|e| invalid(&e.to_string()))?;
                Ok(ParamValue::AssetRef(Some(id)))
            }
        }
    }
}

fn param_value_from_kind_or_json(
    kind: Option<&str>,
    name: &str,
    value: &serde_json::Value,
    existing: Option<&ParamValue>,
) -> Result<ParamValue, McpError> {
    let resolved_kind = kind.or(match existing {
        Some(ParamValue::Number(_)) => Some("number"),
        Some(ParamValue::Bool(_)) => Some("bool"),
        Some(ParamValue::Color(_)) => Some("color"),
        Some(ParamValue::Point(_)) => Some("point"),
        Some(ParamValue::Enum(_)) => Some("enum"),
        Some(ParamValue::String(_)) => Some("string"),
        Some(ParamValue::AssetRef(_)) => Some("asset_ref"),
        None => None,
    });
    if let Some(k) = resolved_kind {
        return match k {
            "number" => value
                .as_f64()
                .filter(|v| v.is_finite())
                .map(ParamValue::Number)
                .ok_or_else(|| invalid("expected a finite number")),
            "bool" => value
                .as_bool()
                .map(ParamValue::Bool)
                .ok_or_else(|| invalid("expected a boolean")),
            "string" => {
                if let Some(s) = value.as_str() {
                    Ok(ParamValue::String(s.to_owned()))
                } else if name == "objects" && value.is_array() {
                    Ok(ParamValue::String(
                        serde_json::to_string(value).map_err(|e| invalid(&e.to_string()))?,
                    ))
                } else {
                    Err(invalid("expected a string"))
                }
            }
            "enum" => value
                .as_str()
                .map(|s| ParamValue::Enum(s.to_owned()))
                .ok_or_else(|| invalid("expected an enum choice string")),
            "color" => Ok(ParamValue::from_srgba(color_bytes_from_json(value)?)),
            "point" => Ok(ParamValue::Point(point_from_json(value)?)),
            "asset_ref" => {
                if value.is_null() {
                    Ok(ParamValue::AssetRef(None))
                } else {
                    let s = value
                        .as_str()
                        .ok_or_else(|| invalid("expected a 64-char hex asset hash or null"))?;
                    let id = animathio_core::AssetId::try_from(s.to_owned())
                        .map_err(|e| invalid(&e.to_string()))?;
                    Ok(ParamValue::AssetRef(Some(id)))
                }
            }
            other => Err(invalid(&format!(
                "kind must be number, bool, string, enum, color, point or asset_ref, got {other:?}"
            ))),
        };
    }
    match value {
        serde_json::Value::Bool(b) => Ok(ParamValue::Bool(*b)),
        serde_json::Value::Number(n) => n
            .as_f64()
            .filter(|v| v.is_finite())
            .map(ParamValue::Number)
            .ok_or_else(|| invalid("number must be finite")),
        serde_json::Value::String(s) => Ok(ParamValue::String(s.clone())),
        serde_json::Value::Array(arr) if name == "objects" => Ok(ParamValue::String(
            serde_json::to_string(arr).map_err(|e| invalid(&e.to_string()))?,
        )),
        serde_json::Value::Array(arr) if arr.len() == 4 => {
            Ok(ParamValue::from_srgba(color_bytes_from_json(value)?))
        }
        serde_json::Value::Array(arr) if arr.len() == 2 => {
            Ok(ParamValue::Point(point_from_json(value)?))
        }
        _ => Err(invalid(
            "unsupported parameter value; pass `kind` or use number, bool, string, color or point",
        )),
    }
}

// ---- tool router ----------------------------------------------------------

#[tool_router]
impl McpServer {
    #[tool(
        description = "Inspect the open project: canvas, tracks, clips, playhead and whether the editor is active."
    )]
    async fn get_project_state(&self) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        tool_text(state)
    }

    #[tool(
        description = "Add one plain-text clip. Font size is in pixels; omitted x/y centres the clip; times are milliseconds."
    )]
    async fn add_text(
        &self,
        Parameters(p): Parameters<AddText>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let (width, height) = canvas(&state);
        let duration = if p.duration_ms > 0.0 {
            ms_to_ticks(p.duration_ms)?
        } else {
            project_duration(&state)
        };
        let font_size = (p.font_size / f64::from(height)).clamp(1e-6, 16.0);
        let color = p
            .color
            .as_deref()
            .and_then(parse_color)
            .unwrap_or([255, 255, 255, 255]);
        let transform = Transform {
            x: p.x.map_or(0.5, |x| x / f64::from(width)),
            y: p.y.map_or(0.5, |y| y / f64::from(height)),
            ..Transform::default()
        };
        let base = next_id(&state.project);
        let track_id = TrackId(base);
        let clip_id = ClipId(base + 1);
        let mut clip = Clip::new(
            clip_id,
            animathio_plugin_api::sources::text(p.text, font_size, color),
            TimeRange::new(Time(0), duration).map_err(|e| mcp_error(e.into()))?,
        );
        clip.transform = transform;
        // Track and clip land as one undoable batch; two separate requests
        // would leave an empty track behind on failure and undo one at a time.
        backend
            .command_apply(Command::Batch {
                commands: vec![
                    Command::AddTrack {
                        track: Track::new(track_id, "Text"),
                        index: state.project.tracks().len(),
                    },
                    Command::AddClip {
                        track: track_id,
                        clip,
                    },
                ],
            })
            .map_err(mcp_error)?;
        tool_text(json!({"track_id": track_id.0, "clip_id": clip_id.0}))
    }

    #[tool(
        description = "Add a LaTeX fragment as an org.animathio.latex plugin clip, with an optional Write-style reveal animation. Coordinates are pixels, times are milliseconds."
    )]
    async fn add_math(
        &self,
        Parameters(p): Parameters<AddMath>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let (width, height) = canvas(&state);
        let start = p.start_ms.map(ms_to_ticks).transpose()?.unwrap_or(Time(0));
        let duration = match p.duration_ms {
            Some(ms) => ms_to_ticks(ms)?,
            None => project_duration(&state),
        };
        let reveal_duration = p.reveal_duration_ms.map(ms_to_ticks).transpose()?;
        let result = backend.math_add(MathAddParams {
            latex: p.latex,
            mode: p.mode.unwrap_or_else(|| "latex".to_owned()),
            size: p.size.unwrap_or(48.0),
            color: p
                .color
                .as_deref()
                .map(|color| {
                    parse_color(color).ok_or_else(|| invalid("color must be #RRGGBB or #RRGGBBAA"))
                })
                .transpose()?,
            x: p.x.map(|x| x / f64::from(width)),
            y: p.y.map(|y| y / f64::from(height)),
            start,
            duration: Some(duration),
            reveal_duration,
        });
        match result {
            Ok(result) => tool_text(result),
            Err(error) => Ok(CallToolResult::error(vec![ContentBlock::text(
                error.to_string(),
            )])),
        }
    }

    #[tool(
        description = "Add a typed math object using the same defaults and math units as the Math panel. Kinds: latex, text, point, line, vector, polygon, plot, circle, ellipse, cartesian, polar. Fields: source/size for latex and text (size is percent of short edge); x/y/radius for point and circle; x/y/rx/ry for ellipse; x1/y1/x2/y2 for line and vector; vertices as x,y; x,y; ... for polygon; expression/min/max for plot; extent for grids. One undoable batch on a free layer."
    )]
    async fn add_math_object(
        &self,
        Parameters(p): Parameters<AddMathObject>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let kind = serde_json::from_value(serde_json::Value::String(p.kind))
            .map_err(|e| invalid(&e.to_string()))?;
        let mut draft = animathio_control::MathObjectDraft::new(kind);
        draft.fields.extend(p.fields);
        if let Some(color) = p.color {
            draft.color = color;
        }
        let start = p.start_ms.map(ms_to_ticks).transpose()?.unwrap_or(Time(0));
        let duration = p
            .duration_ms
            .map(ms_to_ticks)
            .transpose()?
            .unwrap_or(Time(5 * TICKS_PER_SECOND));
        let end = start
            .0
            .checked_add(duration.0)
            .ok_or_else(|| invalid("time overflow"))?;
        let range = TimeRange::new(start, Time(end)).map_err(|e| invalid(&e.to_string()))?;
        let mut host = super::plugin_host().map_err(|e| invalid(&e.to_string()))?;
        let size = animathio_export::resolution(&state.project);
        let (plugin, mut params) = draft.parameters(size).map_err(mcp_error)?;
        if matches!(
            kind,
            animathio_control::MathObjectKind::Latex | animathio_control::MathObjectKind::Plot
        ) {
            params["strict_errors"] = serde_json::json!(true);
        }
        host.render_clip(
            &plugin,
            &std::collections::BTreeMap::new(),
            &params,
            0,
            size,
        )
        .map_err(|e| invalid(&e.to_string()))?;
        let (command, added) =
            animathio_control::math_object_command(&state.project, &draft, range, None)
                .map_err(mcp_error)?;
        backend.command_apply(command).map_err(mcp_error)?;
        tool_text(added)
    }

    #[tool(
        description = "List all available library element kinds with their parameter schemas: typed math_objects (for add_math_object) and loaded clip-source/raster-source plugins such as org.animathio.text, org.animathio.latex, org.animathio.shapes, org.animathio.graph and org.animathio.math-3d (for add_plugin_clip / add_math_3d / set_plugin_param)."
    )]
    async fn list_element_kinds(&self) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let listing = elements_listing(&mut backend)?;
        tool_text(listing)
    }

    #[tool(
        description = "Add a 3D math scene (org.animathio.math-3d) on a free visual layer in one undo step: spheres, cubes, tori, cylinders, cones, parametric surfaces, 3D axes, vectors, keyframeable orbit camera (phi/theta/spin/zoom; animate the camera afterwards with add_keyframe on `phi`/`theta`), and multi-object scenes via the `objects` array (up to 16 objects in a shared depth buffer)."
    )]
    #[allow(clippy::too_many_lines)]
    async fn add_math_3d(
        &self,
        Parameters(p): Parameters<AddMath3d>,
    ) -> Result<CallToolResult, McpError> {
        let object = p.object.as_deref().unwrap_or("sphere");
        if ![
            "none",
            "sphere",
            "cube",
            "torus",
            "cylinder",
            "cone",
            "parametric",
        ]
        .contains(&object)
        {
            return Err(invalid(
                "object must be none, sphere, cube, torus, cylinder, cone or parametric",
            ));
        }
        let quality = p.quality.as_deref().unwrap_or("standard");
        if !["draft", "standard", "high"].contains(&quality) {
            return Err(invalid("quality must be draft, standard or high"));
        }
        let objects_json = match p.objects {
            None => String::new(),
            Some(Math3dObjectsInput::Array(items)) => {
                if items.len() > 16 {
                    return Err(invalid("objects supports at most 16 items"));
                }
                serde_json::to_string(&items).map_err(|e| invalid(&e.to_string()))?
            }
            Some(Math3dObjectsInput::Text(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    String::new()
                } else {
                    let parsed: Vec<serde_json::Map<String, serde_json::Value>> =
                        serde_json::from_str(trimmed).map_err(|e| {
                            invalid(&format!("objects must be a JSON array of objects: {e}"))
                        })?;
                    if parsed.len() > 16 {
                        return Err(invalid("objects supports at most 16 items"));
                    }
                    text
                }
            }
        };

        let parse_opt_color = |name: &str, value: Option<&str>, default: [u8; 4]| {
            value.map_or(Ok(default), |hex| {
                parse_color(hex)
                    .ok_or_else(|| invalid(&format!("{name} must be #RRGGBB or #RRGGBBAA")))
            })
        };
        let color = parse_opt_color("color", p.color.as_deref(), [0x29, 0xab, 0xca, 255])?;
        let color2 = parse_opt_color("color2", p.color2.as_deref(), [0x23, 0x6b, 0x8e, 255])?;
        let axis_color =
            parse_opt_color("axis_color", p.axis_color.as_deref(), [255, 255, 255, 255])?;
        let vector_color = parse_opt_color(
            "vector_color",
            p.vector_color.as_deref(),
            [255, 255, 0, 255],
        )?;

        let mut numeric = std::collections::BTreeMap::new();
        for (name, val, default, min, max) in [
            ("phi", p.phi, 70.0, 0.0, 180.0),
            ("theta", p.theta, -60.0, -720.0, 720.0),
            ("spin", p.spin, 0.0, -720.0, 720.0),
            ("zoom", p.zoom, 1.0, 0.05, 20.0),
            ("focal_distance", p.focal_distance, 20.0, 2.0, 1000.0),
            ("size", p.size, 1.0, 0.01, 100.0),
            ("height", p.height, 2.0, 0.01, 100.0),
            ("tube_radius", p.tube_radius, 0.35, 0.01, 50.0),
            ("center_x", p.center_x, 0.0, -100.0, 100.0),
            ("center_y", p.center_y, 0.0, -100.0, 100.0),
            ("center_z", p.center_z, 0.0, -100.0, 100.0),
            ("opacity", p.opacity, 1.0, 0.0, 1.0),
            ("resolution", p.resolution, 24.0, 2.0, 96.0),
            ("vector_scale", p.vector_scale, 1.0, 0.0, 1.0),
        ] {
            numeric.insert(
                name.to_owned(),
                ParamValue::Number(bounded_number(name, val, default, min, max)?),
            );
        }

        let opaque = json!({
            "object": object,
            "color": color,
            "color2": color2,
            "checkerboard": p.checkerboard.unwrap_or(true),
            "mesh": p.mesh.unwrap_or(true),
            "objects": objects_json,
            "x_expr": p.x_expr.as_deref().unwrap_or("u"),
            "y_expr": p.y_expr.as_deref().unwrap_or("v"),
            "z_expr": p.z_expr.as_deref().unwrap_or("0.5 sin(u) cos(v)"),
            "u_range": p.u_range.as_deref().unwrap_or("-3, 3"),
            "v_range": p.v_range.as_deref().unwrap_or("-3, 3"),
            "axes": p.axes.unwrap_or(true),
            "x_range": p.x_range.as_deref().unwrap_or("-4, 4, 1"),
            "y_range": p.y_range.as_deref().unwrap_or("-4, 4, 1"),
            "z_range": p.z_range.as_deref().unwrap_or("-3, 3, 1"),
            "axis_color": axis_color,
            "axis_labels": p.axis_labels.unwrap_or(false),
            "vectors": p.vectors.as_deref().unwrap_or(""),
            "vector_color": vector_color,
            "quality": quality,
        });

        let mut backend = self.backend.lock().await;
        // The backend that will render the clip must actually ship the plugin.
        let listing = elements_listing(&mut backend)?;
        if !listing
            .plugins
            .iter()
            .any(|info| info.id == "org.animathio.math-3d")
        {
            return Err(invalid(
                "the connected backend has no org.animathio.math-3d plugin (call \
                 list_element_kinds); update AniMathIO",
            ));
        }
        let state = backend.project_get().map_err(mcp_error)?;
        let start = p.start_ms.map(ms_to_ticks).transpose()?.unwrap_or(Time(0));
        let duration = match p.duration_ms {
            Some(ms) => ms_to_ticks(ms)?,
            None => project_duration(&state),
        };
        let end = start
            .0
            .checked_add(duration.0)
            .ok_or_else(|| invalid("time overflow"))?;
        let range = TimeRange::new(start, Time(end)).map_err(|e| invalid(&e.to_string()))?;
        let clip_id = ClipId(next_id(&state.project));
        let mut clip = Clip::new(
            clip_id,
            ClipKind::Plugin {
                plugin_id: "org.animathio.math-3d".to_owned(),
                params: opaque,
            },
            range,
        );
        clip.params = numeric;
        let (commands, track_id) =
            animathio_control::place_visual_clip(&state.project, clip, "Math 3D", None);
        backend
            .command_apply(Command::Batch { commands })
            .map_err(mcp_error)?;
        tool_text(json!({"track_id": track_id.0, "clip_id": clip_id.0}))
    }

    #[tool(
        description = "Add any loaded clip-source or raster-source element plugin clip (such as org.animathio.shapes rect/star/arrow, org.animathio.text, org.animathio.latex, org.animathio.graph, org.animathio.math-3d, or community element plugins) with parameter overrides from list_element_kinds, on a free visual layer in one undo step."
    )]
    async fn add_plugin_clip(
        &self,
        Parameters(p): Parameters<AddPluginClip>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let listing = elements_listing(&mut backend)?;
        let plugin_info = listing
            .plugins
            .into_iter()
            .find(|info| info.id == p.plugin)
            .ok_or_else(|| {
                invalid(&format!(
                    "unknown element plugin `{}` (call list_element_kinds)",
                    p.plugin
                ))
            })?;
        let (mut numeric, mut opaque) = default_plugin_params(&plugin_info.params);
        for (key, value) in &p.params {
            let Some(spec) = plugin_info.params.iter().find(|param| &param.id == key) else {
                return Err(invalid(&format!(
                    "plugin `{}` has no parameter `{key}`",
                    p.plugin
                )));
            };
            apply_widget_override(spec, value, &mut numeric, &mut opaque)?;
        }
        let state = backend.project_get().map_err(mcp_error)?;
        let (width, height) = canvas(&state);
        let start = p.start_ms.map(ms_to_ticks).transpose()?.unwrap_or(Time(0));
        let duration = match p.duration_ms {
            Some(ms) => ms_to_ticks(ms)?,
            None => project_duration(&state),
        };
        let end = start
            .0
            .checked_add(duration.0)
            .ok_or_else(|| invalid("time overflow"))?;
        let range = TimeRange::new(start, Time(end)).map_err(|e| invalid(&e.to_string()))?;
        let clip_id = ClipId(next_id(&state.project));
        let mut clip = Clip::new(
            clip_id,
            ClipKind::Plugin {
                plugin_id: p.plugin,
                params: serde_json::Value::Object(opaque),
            },
            range,
        );
        clip.params = numeric;
        if p.x.is_some() || p.y.is_some() {
            clip.transform.x = p.x.map_or(0.5, |x| x / f64::from(width));
            clip.transform.y = p.y.map_or(0.5, |y| y / f64::from(height));
        }
        let (commands, track_id) =
            animathio_control::place_visual_clip(&state.project, clip, &plugin_info.name, None);
        backend
            .command_apply(Command::Batch { commands })
            .map_err(mcp_error)?;
        tool_text(json!({"track_id": track_id.0, "clip_id": clip_id.0}))
    }

    #[tool(
        description = "Add an org.animathio.graph coordinate plane (bounds, items) with an optional draw animation. Coordinates are pixels, times are milliseconds."
    )]
    async fn add_graph(
        &self,
        Parameters(p): Parameters<AddGraph>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let (width, height) = canvas(&state);
        let start = p.start_ms.map(ms_to_ticks).transpose()?.unwrap_or(Time(0));
        let duration = match p.duration_ms {
            Some(ms) => ms_to_ticks(ms)?,
            None => project_duration(&state),
        };
        let draw_duration = p.draw_duration_ms.map(ms_to_ticks).transpose()?;
        let result = backend.graph_add(GraphAddParams {
            x_min: p.x_min,
            x_max: p.x_max,
            y_min: p.y_min,
            y_max: p.y_max,
            items: p.items.unwrap_or_else(|| "plot y=x^2".to_owned()),
            show_grid: p.show_grid,
            show_axes: p.show_axes,
            show_labels: p.show_labels,
            color: p
                .color
                .as_deref()
                .map(|color| {
                    parse_color(color).ok_or_else(|| invalid("color must be #RRGGBB or #RRGGBBAA"))
                })
                .transpose()?,
            x: p.x.map(|x| x / f64::from(width)),
            y: p.y.map(|y| y / f64::from(height)),
            start,
            duration: Some(duration),
            draw_duration,
        });
        match result {
            Ok(result) => tool_text(result),
            Err(error) => Ok(CallToolResult::error(vec![ContentBlock::text(
                error.to_string(),
            )])),
        }
    }

    #[tool(
        description = "Import an image, video, or audio file by absolute path, optionally recording source_script and source_hash metadata in clip params. Video with audio gets linked video and audio clips; the complete import is one undo step."
    )]
    async fn add_media(
        &self,
        Parameters(p): Parameters<AddMedia>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        tool_text(
            backend
                .handle(Call::MediaAdd {
                    path: PathBuf::from(p.path),
                    source_script: p.source_script,
                    source_hash: p.source_hash,
                })
                .map_err(mcp_error)?,
        )
    }

    #[tool(
        description = "Import a numbered PNG image sequence (e.g. frame_%04d.png or frame_0001.png) from a directory as one video clip (`MediaKind::Sequence`), with frame_rate, start_number, and optional source_script/source_hash metadata. Bounded and restricted to the chosen directory; one undo step."
    )]
    async fn add_media_sequence(
        &self,
        Parameters(p): Parameters<AddMediaSequence>,
    ) -> Result<CallToolResult, McpError> {
        let frame_rate = p.frame_rate.map(parse_frame_rate_input).transpose()?;
        let mut backend = self.backend.lock().await;
        tool_text(
            backend
                .handle(Call::MediaAddSequence {
                    params: animathio_control::MediaAddSequenceParams {
                        directory: PathBuf::from(p.directory),
                        pattern: p.pattern,
                        start_number: p.start_number,
                        frame_rate,
                        source_script: p.source_script,
                        source_hash: p.source_hash,
                    },
                })
                .map_err(mcp_error)?,
        )
    }

    #[tool(
        description = "Attach an animation to a clip. Supported kinds: fadeIn, fadeOut, slideIn, slideOut. fadeIn/slideIn run from the clip start; fadeOut/slideOut end at the clip end, so the element animates out over the last `duration_ms`. Durations longer than the clip are clamped to the clip."
    )]
    async fn add_animation(
        &self,
        Parameters(p): Parameters<AddAnimation>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let clip_id = parse_clip_id(&p.target_id)?;
        let clip =
            find_clip(&state.project, clip_id).ok_or_else(|| invalid("target clip not found"))?;
        // Keyframe times are clip-local ticks. Out-animations must end at the
        // clip end (mirroring the v1 importer's `late_start`), not at local
        // zero, or the element would fade/leave at the start and stay gone.
        let clip_len = clip.range.end.0 - clip.range.start.0;
        let requested = ms_to_ticks(p.duration_ms)?.0;
        let duration = requested.min(clip_len);
        let start = clip_len - duration;
        let opacity = clip.transform.opacity;
        match p.kind.as_str() {
            "fadeIn" => {
                for (time, value) in [(0, 0.0), (duration, opacity)] {
                    backend
                        .command_apply(fade_key(clip_id, TransformProperty::Opacity, time, value))
                        .map_err(mcp_error)?;
                }
            }
            "fadeOut" => {
                for (time, value) in [(start, opacity), (clip_len, 0.0)] {
                    backend
                        .command_apply(fade_key(clip_id, TransformProperty::Opacity, time, value))
                        .map_err(mcp_error)?;
                }
            }
            "slideIn" | "slideOut" => {
                let (x, y) = (clip.transform.x, clip.transform.y);
                let direction = p.direction.as_deref().unwrap_or("left");
                let offset = match direction {
                    "left" => (-1.0, 0.0),
                    "right" => (1.0, 0.0),
                    "top" => (0.0, -1.0),
                    "bottom" => (0.0, 1.0),
                    _ => return Err(invalid("direction must be left, right, top or bottom")),
                };
                let (from, to) = if p.kind == "slideIn" {
                    ((x + offset.0, y + offset.1), (x, y))
                } else {
                    ((x, y), (x + offset.0, y + offset.1))
                };
                let (from_time, to_time) = if p.kind == "slideIn" {
                    (0, duration)
                } else {
                    (start, clip_len)
                };
                for (property, position) in [
                    (TransformProperty::X, from.0),
                    (TransformProperty::Y, from.1),
                ] {
                    backend
                        .command_apply(fade_key(clip_id, property, from_time, position))
                        .map_err(mcp_error)?;
                }
                for (property, position) in
                    [(TransformProperty::X, to.0), (TransformProperty::Y, to.1)]
                {
                    backend
                        .command_apply(fade_key(clip_id, property, to_time, position))
                        .map_err(mcp_error)?;
                }
            }
            other => {
                return Err(unsupported(&format!(
                    "animation kind '{other}'; only fadeIn/fadeOut/slideIn/slideOut are available"
                )));
            }
        }
        tool_text(json!({"clip_id": clip_id.0, "clamped_to_clip": requested > clip_len}))
    }

    #[tool(
        description = "Set clip speed, reverse and linear speed ramps, preserving the source range. Linked audio follows; maintain_pitch selects pitch preservation (on for new clips). Optional ripple shifts trailing clips on unlocked tracks. One undo step."
    )]
    async fn set_clip_speed(
        &self,
        Parameters(p): Parameters<SetClipSpeed>,
    ) -> Result<CallToolResult, McpError> {
        let speed = animathio_core::ClipSpeed::new(p.numerator, p.denominator)
            .map_err(|e| invalid(&e.0))?;
        let ramps = p
            .ramps
            .into_iter()
            .map(|r| {
                Ok(animathio_core::SpeedPoint {
                    time: Time(r.time),
                    speed: animathio_core::ClipSpeed::new(r.numerator, r.denominator)
                        .map_err(|e| invalid(&e.0))?,
                })
            })
            .collect::<Result<Vec<_>, McpError>>()?;
        let mut commands = vec![Command::SetClipSpeed {
            id: parse_clip_id(&p.clip_id)?,
            speed,
            reverse: p.reverse,
            ramps,
            ripple: p.ripple,
        }];
        if let Some(maintain_pitch) = p.maintain_pitch {
            commands.push(Command::SetClipMaintainPitch {
                id: parse_clip_id(&p.clip_id)?,
                maintain_pitch,
            });
        }
        self.backend
            .lock()
            .await
            .command_apply(Command::Batch { commands })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id":p.clip_id}))
    }
    #[tool(
        description = "Insert a frame hold at an absolute timeline tick inside a clip. Splits and ripples the tail and linked companions as one undo step; companion audio is silent during the hold."
    )]
    async fn freeze_frame(
        &self,
        Parameters(p): Parameters<FreezeFrame>,
    ) -> Result<CallToolResult, McpError> {
        self.backend
            .lock()
            .await
            .command_apply(Command::InsertFrameHold {
                id: parse_clip_id(&p.clip_id)?,
                at: Time(p.at),
                frames: p.frames,
            })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id":p.clip_id}))
    }

    #[tool(
        description = "Move a clip to a new inclusive start time and/or another track as one undo step; duration, source offset, and link group are kept and linked companions follow. Give `track` and/or `time_ms`. Overlapping another clip at the destination or a locked destination track fails the move and leaves the project unchanged."
    )]
    async fn move_clip(
        &self,
        Parameters(p): Parameters<MoveClipArgs>,
    ) -> Result<CallToolResult, McpError> {
        let clip_id = parse_clip_id(&p.clip_id)?;
        if p.track.is_none() && p.time_ms.is_none() {
            return Err(invalid("give `track` and/or `time_ms`"));
        }
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let clip = find_clip(&state.project, clip_id).ok_or_else(|| invalid("clip not found"))?;
        let track_id = if let Some(track) = p.track.as_deref() {
            let id = track
                .parse::<u64>()
                .map(TrackId)
                .map_err(|_| invalid("track must be a numeric track id"))?;
            let destination = state
                .project
                .tracks()
                .iter()
                .find(|t| t.id() == id)
                .ok_or_else(|| invalid(&format!("track {} not found", id.0)))?;
            if destination.is_locked() {
                return Err(invalid(&format!("track {} is locked", id.0)));
            }
            id
        } else {
            let Some(track) = state
                .project
                .tracks()
                .iter()
                .find(|t| t.clips().contains_key(&clip_id))
            else {
                return Err(invalid("clip not found"));
            };
            track.id()
        };
        let start = p
            .time_ms
            .map(ms_to_ticks)
            .transpose()?
            .unwrap_or(clip.range.start);
        backend
            .command_apply(Command::MoveClip {
                id: clip_id,
                track: track_id,
                start,
            })
            .map_err(mcp_error)?;
        tool_text(json!({
            "clip_id": clip_id.0,
            "track": track_id.0,
            "start_ms": ticks_to_ms(start),
        }))
    }

    #[tool(
        description = "Merge two adjacent clips back into one (one undo step). They must share a track, the left clip must end exactly where the right clip starts, and the pair must be continuous in source time with identical settings — a merge only undoes a split. The left clip keeps its id; the right clip is removed."
    )]
    async fn merge_clips(
        &self,
        Parameters(p): Parameters<MergeClipsArgs>,
    ) -> Result<CallToolResult, McpError> {
        let left = parse_clip_id(&p.left_clip_id)?;
        let right = parse_clip_id(&p.right_clip_id)?;
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let left_clip = find_clip(&state.project, left)
            .ok_or_else(|| invalid(&format!("left clip {} not found", left.0)))?;
        let right_clip = find_clip(&state.project, right)
            .ok_or_else(|| invalid(&format!("right clip {} not found", right.0)))?;
        if left_clip.range.end != right_clip.range.start {
            return Err(invalid(
                "the left clip must end exactly where the right clip starts",
            ));
        }
        let track_of = |id| {
            state
                .project
                .tracks()
                .iter()
                .find(|t| t.clips().contains_key(id))
                .map(animathio_core::Track::id)
        };
        if track_of(&left) != track_of(&right) {
            return Err(invalid("merge clips must share a track"));
        }
        backend
            .command_apply(Command::MergeClip { left, right })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id": left.0, "removed_clip_id": right.0}))
    }

    #[tool(
        description = "Set or clear a clip's companion link group in one undo step: clips sharing a group id move and edit together (set_clip_speed ripples and ripple_delete close gaps across the whole group). The group id is arbitrary — conventionally the other clip's id; omit `group` or pass null to unlink."
    )]
    async fn set_clip_link(
        &self,
        Parameters(p): Parameters<SetClipLinkArgs>,
    ) -> Result<CallToolResult, McpError> {
        let id = parse_clip_id(&p.id)?;
        let group = p.group.as_deref().map(parse_clip_id).transpose()?;
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        if find_clip(&state.project, id).is_none() {
            return Err(invalid("clip not found"));
        }
        backend
            .command_apply(Command::SetClipLink { id, group })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id": id.0, "group": group.map(|g| g.0)}))
    }

    #[tool(
        description = "Add an empty track (layer) as one undo step. `index` is its back-to-front position in the stack (0 = bottom, drawn first); omitted puts it on top. Returns the track id."
    )]
    async fn add_track(
        &self,
        Parameters(p): Parameters<AddTrackArgs>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let count = state.project.tracks().len();
        let index = p.index.unwrap_or(count);
        if index > count {
            return Err(invalid(&format!(
                "index must be at most the track count {count}"
            )));
        }
        let id = TrackId(
            state
                .project
                .tracks()
                .iter()
                .map(|t| t.id().0.saturating_add(1))
                .max()
                .unwrap_or(1),
        );
        let name = match p.name.as_deref().map(str::trim) {
            Some("") => return Err(invalid("name must not be blank")),
            Some(name) => name.to_owned(),
            None => format!("Track {}", id.0),
        };
        backend
            .command_apply(Command::AddTrack {
                track: Track::new(id, name.clone()),
                index,
            })
            .map_err(mcp_error)?;
        tool_text(json!({"track_id": id.0, "name": name, "index": index}))
    }

    #[tool(
        description = "Remove a track together with its clips, transitions and track audio effects, as one undo step (undo restores everything). Linked companions on other tracks stay. Locked tracks are refused; unlock them first with set_track_state."
    )]
    async fn remove_track(
        &self,
        Parameters(p): Parameters<TrackRef>,
    ) -> Result<CallToolResult, McpError> {
        let id = parse_track_id(&p.track)?;
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let track = find_track(&state.project, id)?;
        if track.is_locked() {
            return Err(invalid(&format!(
                "track {} is locked; unlock it before removing it",
                id.0
            )));
        }
        let removed_clips: Vec<u64> = track.clips().keys().map(|clip| clip.0).collect();
        backend
            .command_apply(Command::RemoveTrack { id })
            .map_err(mcp_error)?;
        tool_text(json!({"track_id": id.0, "removed_clips": removed_clips}))
    }

    #[tool(
        description = "Rename a track (one undo step). The name is trimmed and must not be blank."
    )]
    async fn rename_track(
        &self,
        Parameters(p): Parameters<RenameTrackArgs>,
    ) -> Result<CallToolResult, McpError> {
        let id = parse_track_id(&p.track)?;
        let name = p.name.trim();
        if name.is_empty() {
            return Err(invalid("name must not be blank"));
        }
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        find_track(&state.project, id)?;
        backend
            .command_apply(Command::RenameTrack {
                id,
                name: name.to_owned(),
            })
            .map_err(mcp_error)?;
        tool_text(json!({"track_id": id.0, "name": name}))
    }

    #[tool(
        description = "Move a track to another position in the back-to-front layer stack (one undo step). `index` is the track's position after the move (0 = bottom, drawn first)."
    )]
    async fn move_track(
        &self,
        Parameters(p): Parameters<MoveTrackArgs>,
    ) -> Result<CallToolResult, McpError> {
        let id = parse_track_id(&p.track)?;
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        find_track(&state.project, id)?;
        let tracks = state.project.tracks();
        if p.index >= tracks.len() {
            return Err(invalid(&format!(
                "index must be below the track count {}",
                tracks.len()
            )));
        }
        if tracks.iter().position(|t| t.id() == id) == Some(p.index) {
            return Err(invalid("the track is already at that index"));
        }
        backend
            .command_apply(Command::MoveTrack { id, index: p.index })
            .map_err(mcp_error)?;
        tool_text(json!({"track_id": id.0, "index": p.index}))
    }

    #[tool(
        description = "Set a track's mute, solo, lock and/or gain as one undo step; omitted fields keep their value. Muted tracks are silent and hidden; while any track is soloed only soloed tracks play and show; locked tracks reject clip edits. Returns the track's resulting state."
    )]
    async fn set_track_state(
        &self,
        Parameters(p): Parameters<SetTrackStateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let id = parse_track_id(&p.track)?;
        if p.muted.is_none() && p.solo.is_none() && p.locked.is_none() && p.gain.is_none() {
            return Err(invalid(
                "give at least one of `muted`, `solo`, `locked` and `gain`",
            ));
        }
        if p.gain.is_some_and(|gain| !gain.is_finite() || gain < 0.0) {
            return Err(invalid("gain must be finite and nonnegative"));
        }
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let track = find_track(&state.project, id)?;
        let mut commands = Vec::new();
        if let Some(muted) = p.muted {
            commands.push(Command::SetTrackMuted { id, muted });
        }
        if let Some(solo) = p.solo {
            commands.push(Command::SetTrackSolo { id, solo });
        }
        if let Some(locked) = p.locked {
            commands.push(Command::SetTrackLocked { id, locked });
        }
        if let Some(gain) = p.gain {
            commands.push(Command::SetTrackGain { id, gain });
        }
        let result = json!({
            "track_id": id.0,
            "muted": p.muted.unwrap_or(track.is_muted()),
            "solo": p.solo.unwrap_or(track.is_solo()),
            "locked": p.locked.unwrap_or(track.is_locked()),
            "gain": p.gain.unwrap_or(track.gain()),
        });
        backend
            .command_apply(Command::Batch { commands })
            .map_err(mcp_error)?;
        tool_text(result)
    }

    #[tool(
        description = "Update placement (pixels, origin top-left), time frame (milliseconds), or image/video fit (fit, fill, stretch, none). One undo step."
    )]
    async fn update_element(
        &self,
        Parameters(p): Parameters<UpdateElement>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let clip_id = parse_clip_id(&p.id)?;
        let clip = find_clip(&state.project, clip_id).ok_or_else(|| invalid("clip not found"))?;
        let (width, height) = canvas(&state);
        let mut commands = Vec::new();
        if let Some(mode) = p.fit {
            let fit = animathio_core::Fit::parse(&mode)
                .ok_or_else(|| invalid("fit must be fit, fill, stretch or none"))?;
            commands.push(Command::SetClipFit { id: clip_id, fit });
        }
        if let Some(placement) = p.placement {
            let mut transform = clip.transform;
            if let Some(x) = placement.x {
                transform.x = x / f64::from(width);
            }
            if let Some(y) = placement.y {
                transform.y = y / f64::from(height);
            }
            if let Some(w) = placement.width {
                transform.scale_x = w / f64::from(width);
            }
            if let Some(h) = placement.height {
                transform.scale_y = h / f64::from(height);
            }
            if let Some(rotation) = placement.rotation {
                transform.rotation = rotation.to_radians();
            }
            if let Some(scale_x) = placement.scale_x {
                transform.scale_x = scale_x;
            }
            if let Some(scale_y) = placement.scale_y {
                transform.scale_y = scale_y;
            }
            commands.push(Command::SetTransform {
                id: clip_id,
                transform,
            });
        }
        if let Some(time_frame) = p.time_frame {
            let start = time_frame
                .start
                .map(ms_to_ticks)
                .transpose()?
                .unwrap_or(clip.range.start);
            let end = time_frame
                .end
                .map(ms_to_ticks)
                .transpose()?
                .unwrap_or(clip.range.end);
            commands.push(Command::TrimClip {
                id: clip_id,
                range: TimeRange::new(start, end).map_err(|e| mcp_error(e.into()))?,
                source_offset: clip.source_offset,
            });
        }
        if !commands.is_empty() {
            backend
                .command_apply(Command::Batch { commands })
                .map_err(mcp_error)?;
        }
        tool_text(json!({"clip_id": clip_id.0}))
    }

    #[tool(
        description = "Remove a clip by id (one undo step; linked companions follow, and transitions referencing the clip are rejected unless removed first)."
    )]
    async fn remove_element(
        &self,
        Parameters(p): Parameters<ElementId>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let clip_id = parse_clip_id(&p.id)?;
        backend
            .command_apply(Command::RemoveClip { id: clip_id })
            .map_err(mcp_error)?;
        tool_text(json!({"removed": true, "clip_id": clip_id.0}))
    }

    #[tool(
        description = "Set canvas width/height (pixels), background color (#RRGGBB or #RRGGBBAA) and duration (milliseconds)."
    )]
    async fn set_canvas(
        &self,
        Parameters(p): Parameters<SetCanvas>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let width = p.width.map_or(state.project.width(), |w| w as u32);
        let height = p.height.map_or(state.project.height(), |h| h as u32);
        let background = p
            .background_color
            .as_deref()
            .and_then(parse_color)
            .unwrap_or(state.project.background());
        let duration = p
            .max_time_ms
            .map(ms_to_ticks)
            .transpose()?
            .unwrap_or(state.project.duration());
        backend
            .command_apply(Command::SetSettings {
                width,
                height,
                frame_rate: state.project.frame_rate(),
                background,
                duration,
            })
            .map_err(mcp_error)?;
        tool_text(json!({"width": width, "height": height, "duration_ms": p.max_time_ms}))
    }

    #[tool(
        description = "Set or change a clip's named numeric parameter (e.g. gain, muted, reveal, draw, or numeric plugin parameters). For non-numeric plugin parameters (strings, booleans, enums, colors, points, math-3d objects), use set_plugin_param."
    )]
    async fn set_param(
        &self,
        Parameters(p): Parameters<SetParam>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let clip_id = parse_clip_id(&p.id)?;
        backend
            .command_apply(Command::SetParam {
                id: clip_id,
                name: p.name,
                value: Some(p.value),
            })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id": clip_id.0}))
    }

    #[tool(
        description = "Set or clear a typed parameter override on any plugin clip (one undo step; see list_element_kinds for each plugin's params): strings (text, source, items, objects, x_expr), booleans (axes, checkerboard, mesh), enum choices (object, quality, shape, mode), colors (#RRGGBB/#RRGGBBAA or [r,g,b,a]), 2D points ([x,y]), numbers, or null/omitted to clear the override."
    )]
    async fn set_plugin_param(
        &self,
        Parameters(p): Parameters<SetPluginParamArgs>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let clip_id = parse_clip_id(&p.id)?;
        let clip = find_clip(&state.project, clip_id).ok_or_else(|| invalid("clip not found"))?;
        let ClipKind::Plugin { plugin_id, .. } = &clip.kind else {
            return Err(invalid(
                "clip is not a plugin clip; use set_param for built-in numeric params",
            ));
        };
        let value = match p.value.filter(|v| !v.is_null()) {
            None => None,
            Some(raw) => {
                // The plugin schema decides the type and range; `kind` is only a fallback for a
                // plugin the backend does not list.
                let known = backend.elements_list().ok().and_then(|listing| {
                    listing
                        .plugins
                        .into_iter()
                        .find(|info| info.id == *plugin_id)
                });
                let param_value = if let Some(plugin_info) = known {
                    let Some(spec) = plugin_info.params.iter().find(|param| param.id == p.name)
                    else {
                        return Err(invalid(&format!(
                            "plugin `{plugin_id}` has no parameter `{}` (see list_element_kinds)",
                            p.name
                        )));
                    };
                    param_value_from_widget(&spec.widget, &p.name, &raw)?
                } else {
                    param_value_from_kind_or_json(
                        p.kind.as_deref(),
                        &p.name,
                        &raw,
                        clip.params.get(&p.name),
                    )?
                };
                Some(param_value)
            }
        };
        backend
            .command_apply(Command::SetPluginParam {
                id: clip_id,
                name: p.name,
                value,
            })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id": clip_id.0}))
    }

    #[tool(
        description = "List the clip effects provided by loaded effect plugins: plugin id, effect id, name, description and numeric parameters (id, min, max, default). Pass the plugin and effect ids to add_effect."
    )]
    async fn list_effects(&self) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let effects = backend.effects_list().map_err(mcp_error)?;
        tool_text(json!({"effects": effects}))
    }

    #[tool(
        description = "Add a pixel effect to a clip as one undo step. Effects come from plugins; call list_effects for the available plugin/effect ids and their parameters. Unspecified parameters keep the plugin default. Effects apply in chain order after the clip is drawn. Returns the effect id."
    )]
    async fn add_effect(
        &self,
        Parameters(p): Parameters<AddEffect>,
    ) -> Result<CallToolResult, McpError> {
        let clip = parse_clip_id(&p.id)?;
        let mut backend = self.backend.lock().await;
        let added = backend
            .effects_add(animathio_control::EffectAddParams {
                clip,
                plugin: p.plugin,
                effect: p.effect,
                params: p.params.unwrap_or_default(),
                index: None,
            })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id": added.clip.0, "effect_id": added.effect_id.0}))
    }

    #[tool(
        description = "List the animation presets provided by loaded animation-preset plugins: plugin id, preset id, name, role (in, out or emphasis), the clip kinds it applies to, default duration in ticks and its options. Pass the preset id to apply_animation_preset."
    )]
    async fn list_animation_presets(&self) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let presets = backend.animations_list().map_err(mcp_error)?;
        tool_text(json!({"presets": presets}))
    }

    #[tool(
        description = "Apply an animation preset (e.g. fade-in, slide-in, zoom-out, pop-in, spin-in, bounce-in, wipe-in, typewriter-in for text, breathe, shake, hop, flash) to a clip as ordinary keyframes in one undo step. In presets sit at the clip start, out presets at its end, emphasis presets centred (whole clip by default). Keys of the animated properties inside the window are replaced. Returns the number of keyframes written."
    )]
    async fn apply_animation_preset(
        &self,
        Parameters(p): Parameters<ApplyAnimationPreset>,
    ) -> Result<CallToolResult, McpError> {
        let clip = parse_clip_id(&p.id)?;
        let duration = p.duration_ms.map(ms_to_ticks).transpose()?;
        let mut backend = self.backend.lock().await;
        let applied = backend
            .animations_apply(animathio_control::AnimationApplyParams {
                clip,
                preset: p.preset,
                plugin: p.plugin,
                duration,
                options: p.options.unwrap_or_default(),
            })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id": applied.clip.0, "keyframes": applied.keyframes}))
    }

    #[tool(
        description = "List the loaded bundled plugins and the installed community plugins: id, name, version, description, kinds, source (bundled or community), enabled, loaded; plus community_enabled, the global community plugins switch. Read-only: installing and enabling plugins is done by the user in the editor or with animathio-cli plugins."
    )]
    async fn list_plugins(&self) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let listing = backend.plugins_list().map_err(mcp_error)?;
        tool_text(json!(listing))
    }

    #[tool(
        description = "List the audio effects provided by loaded audio-effect plugins: plugin id, effect id, name, description and numeric parameters (id, min, max, default). Pass the plugin and effect ids to add_audio_effect."
    )]
    async fn list_audio_effects(&self) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let effects = backend.audio_effects_list().map_err(mcp_error)?;
        tool_text(json!({"effects": effects}))
    }

    #[tool(
        description = "Add an audio effect to a clip's own chain (id) or to a track's chain (track) as one undo step. Effects come from plugins; call list_audio_effects for the available plugin/effect ids and their parameters in dB, Hz and ms. Unspecified parameters keep the plugin default. Effects apply in chain order: clip chains right after the clip's gain, track chains to the summed track before its gain. Returns the effect id."
    )]
    async fn add_audio_effect(
        &self,
        Parameters(p): Parameters<AddAudioEffect>,
    ) -> Result<CallToolResult, McpError> {
        let clip = p.id.as_deref().map(parse_clip_id).transpose()?;
        let track = p
            .track
            .as_deref()
            .map(|id| {
                id.parse::<u64>()
                    .map(TrackId)
                    .map_err(|_| invalid("track must be a numeric track id"))
            })
            .transpose()?;
        let mut backend = self.backend.lock().await;
        let added = backend
            .audio_effects_add(animathio_control::AudioEffectAddParams {
                clip,
                track,
                plugin: p.plugin,
                effect: p.effect,
                params: p.params.unwrap_or_default(),
                index: p.index,
            })
            .map_err(mcp_error)?;
        tool_text(json!({"chain": chain_json(added.chain), "effect_id": added.effect_id.0}))
    }

    #[tool(
        description = "Remove a pixel effect from a clip's chain (one undo step). Fails while a keyframe animation targets one of the effect's parameters; remove those keyframes first."
    )]
    async fn remove_effect(
        &self,
        Parameters(p): Parameters<EffectRef>,
    ) -> Result<CallToolResult, McpError> {
        let id = parse_clip_id(&p.id)?;
        let effect = EffectId(p.effect_id);
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let clip = find_clip(&state.project, id).ok_or_else(|| invalid("clip not found"))?;
        effect_position(&clip.effects, effect)?;
        backend
            .command_apply(Command::RemoveEffect { id, effect })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id": id.0, "effect_id": effect.0}))
    }

    #[tool(
        description = "Move a pixel effect to another position in its clip's chain (one undo step); effects apply in chain order. `index` is the effect's zero-based position after the move."
    )]
    async fn move_effect(
        &self,
        Parameters(p): Parameters<MoveEffectArgs>,
    ) -> Result<CallToolResult, McpError> {
        let id = parse_clip_id(&p.id)?;
        let effect = EffectId(p.effect_id);
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let clip = find_clip(&state.project, id).ok_or_else(|| invalid("clip not found"))?;
        let from = effect_position(&clip.effects, effect)?;
        check_move_index(clip.effects.len(), from, p.index)?;
        backend
            .command_apply(Command::MoveEffect {
                id,
                effect,
                index: p.index,
            })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id": id.0, "effect_id": effect.0, "index": p.index}))
    }

    #[tool(
        description = "Set a clip pixel effect's parameters and/or bypass it, as one undo step. `params` maps parameter ids (from list_effects) to values; values outside the plugin's range are rejected, and null removes the stored value so the plugin default applies. Animated parameters are changed with add_keyframe instead."
    )]
    async fn update_effect(
        &self,
        Parameters(p): Parameters<UpdateEffectArgs>,
    ) -> Result<CallToolResult, McpError> {
        let id = parse_clip_id(&p.id)?;
        let effect = EffectId(p.effect_id);
        check_effect_update(&p.params, p.bypass)?;
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let clip = find_clip(&state.project, id).ok_or_else(|| invalid("clip not found"))?;
        effect_position(&clip.effects, effect)?;
        let mut commands: Vec<Command> = p
            .params
            .into_iter()
            .map(|(name, value)| Command::SetEffectParam {
                id,
                effect,
                name,
                value,
            })
            .collect();
        if let Some(bypass) = p.bypass {
            commands.push(Command::SetEffectBypass { id, effect, bypass });
        }
        backend
            .command_apply(Command::Batch { commands })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id": id.0, "effect_id": effect.0}))
    }

    #[tool(
        description = "Remove an audio effect from a clip's own chain (id) or a track's chain (track), as one undo step. Fails while a keyframe animation targets one of the effect's parameters."
    )]
    async fn remove_audio_effect(
        &self,
        Parameters(p): Parameters<AudioEffectRef>,
    ) -> Result<CallToolResult, McpError> {
        let chain = parse_audio_chain(p.id.as_deref(), p.track.as_deref())?;
        let effect = EffectId(p.effect_id);
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        effect_position(audio_chain_effects(&state.project, chain)?, effect)?;
        backend
            .command_apply(Command::RemoveAudioEffect { chain, effect })
            .map_err(mcp_error)?;
        tool_text(json!({"chain": chain_json(chain), "effect_id": effect.0}))
    }

    #[tool(
        description = "Move an audio effect to another position in its clip (id) or track (track) chain, as one undo step; effects apply in chain order. `index` is the effect's zero-based position after the move."
    )]
    async fn move_audio_effect(
        &self,
        Parameters(p): Parameters<MoveAudioEffectArgs>,
    ) -> Result<CallToolResult, McpError> {
        let chain = parse_audio_chain(p.id.as_deref(), p.track.as_deref())?;
        let effect = EffectId(p.effect_id);
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let effects = audio_chain_effects(&state.project, chain)?;
        let from = effect_position(effects, effect)?;
        check_move_index(effects.len(), from, p.index)?;
        backend
            .command_apply(Command::MoveAudioEffect {
                chain,
                effect,
                index: p.index,
            })
            .map_err(mcp_error)?;
        tool_text(json!({"chain": chain_json(chain), "effect_id": effect.0, "index": p.index}))
    }

    #[tool(
        description = "Set an audio effect's parameters and/or bypass it, on a clip (id) or track (track) chain, as one undo step. `params` maps parameter ids (from list_audio_effects, in dB, Hz and ms) to values; unknown parameter ids and values outside the plugin's range are rejected, and null removes the stored value so the plugin default applies."
    )]
    async fn update_audio_effect(
        &self,
        Parameters(p): Parameters<UpdateAudioEffectArgs>,
    ) -> Result<CallToolResult, McpError> {
        let chain = parse_audio_chain(p.id.as_deref(), p.track.as_deref())?;
        let effect = EffectId(p.effect_id);
        check_effect_update(&p.params, p.bypass)?;
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        effect_position(audio_chain_effects(&state.project, chain)?, effect)?;
        let mut commands: Vec<Command> = p
            .params
            .into_iter()
            .map(|(name, value)| Command::SetAudioEffectParam {
                chain,
                effect,
                name,
                value,
            })
            .collect();
        if let Some(bypass) = p.bypass {
            commands.push(Command::SetAudioEffectBypass {
                chain,
                effect,
                bypass,
            });
        }
        backend
            .command_apply(Command::Batch { commands })
            .map_err(mcp_error)?;
        tool_text(json!({"chain": chain_json(chain), "effect_id": effect.0}))
    }

    #[tool(
        description = "Add or replace a keyframe on a clip at clip-local `time_ms` (one undo step). Targets a transform property (x, y, scale_x, scale_y, rotation, opacity), a clip/plugin parameter name (numeric, bool, [x,y] point, #RRGGBB[AA]/[r,g,b,a] color, or string), or an effect parameter when `effect_id` is supplied."
    )]
    #[allow(clippy::too_many_lines)]
    async fn add_keyframe(
        &self,
        Parameters(p): Parameters<AddKeyframe>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let clip_id = parse_clip_id(&p.id)?;
        let clip = find_clip(&state.project, clip_id).ok_or_else(|| invalid("clip not found"))?;
        let target = resolve_keyframe_target(clip, &p.target, p.effect_id)?;
        let value = match p.value {
            KeyframeValue::Number(n) => {
                if !n.is_finite() {
                    return Err(invalid("keyframe value must be finite"));
                }
                ParamValue::Number(n)
            }
            KeyframeValue::Bool(b) => {
                if !matches!(target, Target::Param(_)) {
                    return Err(invalid(
                        "transform and effect keyframes require a finite numeric value",
                    ));
                }
                ParamValue::Bool(b)
            }
            KeyframeValue::Point(pt) => {
                if !matches!(target, Target::Param(_)) {
                    return Err(invalid(
                        "transform and effect keyframes require a finite numeric value",
                    ));
                }
                if !pt.iter().all(|v| v.is_finite()) {
                    return Err(invalid("point coordinates must be finite numbers"));
                }
                ParamValue::Point(pt)
            }
            KeyframeValue::Rgba(rgba) => {
                if !matches!(target, Target::Param(_)) {
                    return Err(invalid(
                        "transform and effect keyframes require a finite numeric value",
                    ));
                }
                ParamValue::from_srgba(rgba)
            }
            KeyframeValue::Text(s) => {
                let Target::Param(ref param_name) = target else {
                    return Err(invalid(
                        "transform and effect keyframes require a finite numeric value",
                    ));
                };
                // The plugin schema decides whether the parameter is a color; an existing color
                // override is the fallback when the backend does not list the plugin.
                let schema_widget = if let ClipKind::Plugin { plugin_id, .. } = &clip.kind {
                    backend.elements_list().ok().and_then(|listing| {
                        listing
                            .plugins
                            .into_iter()
                            .find(|info| info.id == *plugin_id)
                            .and_then(|info| {
                                info.params
                                    .into_iter()
                                    .find(|spec| spec.id == *param_name)
                                    .map(|spec| spec.widget)
                            })
                    })
                } else {
                    None
                };
                let is_color = match schema_widget {
                    Some(widget) => matches!(widget, ControlWidget::ColorPicker { .. }),
                    None => matches!(clip.params.get(param_name), Some(ParamValue::Color(_))),
                };
                match parse_color(&s) {
                    Some(rgba) if is_color => ParamValue::from_srgba(rgba),
                    _ => ParamValue::String(s),
                }
            }
        };
        let interpolation = parse_interpolation(p.interpolation.as_deref());
        backend
            .command_apply(Command::AddKeyframe {
                id: clip_id,
                target,
                time: ms_to_ticks(p.time_ms)?,
                keyframe: Keyframe {
                    value,
                    interpolation,
                },
            })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id": clip_id.0}))
    }

    #[tool(
        description = "Remove one keyframe of a clip at clip-local `time_ms` (one undo step; the animation goes away with its last keyframe). Targets a transform property (x, y, scale_x, scale_y, rotation, opacity), a clip/plugin parameter name, or an effect parameter when `effect_id` is supplied. Fails when no keyframe exists at that time."
    )]
    async fn remove_keyframe(
        &self,
        Parameters(p): Parameters<RemoveKeyframeArgs>,
    ) -> Result<CallToolResult, McpError> {
        let clip_id = parse_clip_id(&p.id)?;
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let clip = find_clip(&state.project, clip_id).ok_or_else(|| invalid("clip not found"))?;
        let target = resolve_keyframe_target(clip, &p.target, p.effect_id)?;
        let time = ms_to_ticks(p.time_ms)?;
        if !keyframe_at(clip, &target, time) {
            return Err(invalid(&format!(
                "clip {} has no keyframe for `{}` at {} ms",
                clip_id.0, p.target, p.time_ms
            )));
        }
        backend
            .command_apply(Command::RemoveKeyframe {
                id: clip_id,
                target,
                time,
            })
            .map_err(mcp_error)?;
        tool_text(json!({"clip_id": clip_id.0}))
    }

    #[tool(
        description = "Move one keyframe of a clip to a new free clip-local time (one undo step). Targets a transform property (x, y, scale_x, scale_y, rotation, opacity), a clip/plugin parameter name, or an effect parameter when `effect_id` is supplied. Fails when the source keyframe is missing, the destination time is occupied, or from_ms equals to_ms."
    )]
    async fn move_keyframe(
        &self,
        Parameters(p): Parameters<MoveKeyframeArgs>,
    ) -> Result<CallToolResult, McpError> {
        let clip_id = parse_clip_id(&p.id)?;
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let clip = find_clip(&state.project, clip_id).ok_or_else(|| invalid("clip not found"))?;
        let target = resolve_keyframe_target(clip, &p.target, p.effect_id)?;
        let from = ms_to_ticks(p.from_ms)?;
        let to = ms_to_ticks(p.to_ms)?;
        if from == to {
            return Err(invalid("from_ms and to_ms must differ"));
        }
        if !keyframe_at(clip, &target, from) {
            return Err(invalid(&format!(
                "clip {} has no keyframe for `{}` at {} ms",
                clip_id.0, p.target, p.from_ms
            )));
        }
        if keyframe_at(clip, &target, to) {
            return Err(invalid(&format!(
                "clip {} already has a keyframe for `{}` at {} ms",
                clip_id.0, p.target, p.to_ms
            )));
        }
        backend
            .command_apply(Command::MoveKeyframe {
                id: clip_id,
                target,
                from,
                to,
            })
            .map_err(mcp_error)?;
        tool_text(json!({
            "clip_id": clip_id.0,
            "from_ms": ticks_to_ms(from),
            "to_ms": ticks_to_ms(to),
        }))
    }

    #[tool(
        description = "Add a transition (cross_dissolve, dip_to_black, dip_to_white or wipe) on the cut between two adjacent clips, named by clip ids or by the nearest cut to at_time_ms. The duration is centred on the cut."
    )]
    async fn add_transition(
        &self,
        Parameters(p): Parameters<AddTransitionArgs>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let kind = parse_transition_kind(p.kind.as_deref(), p.direction.as_deref())?;
        let duration = ms_to_ticks(p.duration_ms)?;
        let (track, from, to) = find_edit_point(&state.project, &p)?;
        let id = TransitionId(
            state
                .project
                .tracks()
                .iter()
                .flat_map(Track::transitions)
                .map(|t| t.id.0.saturating_add(1))
                .max()
                .unwrap_or(0),
        );
        backend
            .command_apply(Command::AddTransition {
                track,
                transition: Transition {
                    id,
                    kind,
                    duration,
                    from,
                    to,
                },
            })
            .map_err(mcp_error)?;
        tool_text(json!({"transition_id": id.0, "track_id": track.0, "from": from.0, "to": to.0}))
    }

    #[tool(
        description = "List every transition with its track, clips, kind, cut and duration (milliseconds)."
    )]
    async fn list_transitions(&self) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let ms = |t: Time| t.0 as f64 * 1000.0 / TICKS_PER_SECOND as f64;
        let list: Vec<_> = state
            .project
            .tracks()
            .iter()
            .flat_map(|track| {
                track.transitions().iter().map(move |t| {
                    let cut = track.clips().get(&t.from).map(|c| c.range.end);
                    json!({
                        "id": t.id.0,
                        "track_id": track.id().0,
                        "from": t.from.0,
                        "to": t.to.0,
                        "kind": t.kind,
                        "duration_ms": ms(t.duration),
                        "cut_ms": cut.map(ms),
                    })
                })
            })
            .collect();
        tool_text(json!({"transitions": list}))
    }

    #[tool(
        description = "Remove a transition by id (one undo step); the clips keep their hard cut."
    )]
    async fn remove_transition(
        &self,
        Parameters(p): Parameters<TransitionRef>,
    ) -> Result<CallToolResult, McpError> {
        let id = TransitionId(p.transition_id);
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let (track, _) = find_transition(&state.project, id)?;
        backend
            .command_apply(Command::RemoveTransition { id })
            .map_err(mcp_error)?;
        tool_text(json!({"transition_id": id.0, "track_id": track.0}))
    }

    #[tool(
        description = "Change a transition's kind, wipe direction and/or duration in one undo step, keeping its id and clips. Omitted fields keep their value; giving only `direction` changes a wipe's direction. The duration stays centred on the cut and must fit inside both clips."
    )]
    async fn update_transition(
        &self,
        Parameters(p): Parameters<UpdateTransitionArgs>,
    ) -> Result<CallToolResult, McpError> {
        let id = TransitionId(p.transition_id);
        if p.kind.is_none() && p.direction.is_none() && p.duration_ms.is_none() {
            return Err(invalid(
                "give at least one of `kind`, `direction` and `duration_ms`",
            ));
        }
        let duration = p.duration_ms.map(ms_to_ticks).transpose()?;
        if duration.is_some_and(|d| d.0 <= 0) {
            return Err(invalid("duration_ms must be positive"));
        }
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let (track, current) = find_transition(&state.project, id)?;
        let kind =
            updated_transition_kind(current.kind, p.kind.as_deref(), p.direction.as_deref())?;
        let duration = duration.unwrap_or(current.duration);
        if kind == current.kind && duration == current.duration {
            return Err(invalid("the transition already has that kind and duration"));
        }
        let command = if kind == current.kind {
            Command::SetTransitionDuration { id, duration }
        } else {
            // The core has no kind setter: swap the transition in place (same id, clips
            // and track) inside one batch, so it stays one undo step.
            Command::Batch {
                commands: vec![
                    Command::RemoveTransition { id },
                    Command::AddTransition {
                        track,
                        transition: Transition {
                            kind,
                            duration,
                            ..current
                        },
                    },
                ],
            }
        };
        backend.command_apply(command).map_err(mcp_error)?;
        tool_text(json!({
            "transition_id": id.0,
            "track_id": track.0,
            "kind": kind,
            "duration_ms": ticks_to_ms(duration),
        }))
    }

    #[tool(description = "Undo the last edit in history and return {undone}.")]
    async fn undo(&self) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let undone = backend.history_undo().map_err(mcp_error)?;
        tool_text(json!({"undone": undone}))
    }

    #[tool(description = "Redo the last undone edit in history and return {redone}.")]
    async fn redo(&self) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let redone = backend.history_redo().map_err(mcp_error)?;
        tool_text(json!({"redone": redone}))
    }

    #[tool(description = "Move the playhead to a timeline time in milliseconds.")]
    async fn seek(&self, Parameters(p): Parameters<Seek>) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        backend
            .playback_seek(ms_to_ticks(p.time_ms)?)
            .map_err(mcp_error)?;
        tool_text(json!({"time_ms": p.time_ms}))
    }

    #[tool(description = "Start or pause timeline playback.")]
    async fn set_playing(
        &self,
        Parameters(p): Parameters<SetPlaying>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        if p.playing {
            backend.playback_play().map_err(mcp_error)?;
        } else {
            backend.playback_pause().map_err(mcp_error)?;
        }
        tool_text(json!({"playing": p.playing}))
    }

    #[tool(
        description = "Replace the live editor's clip selection: `clips` lists clip ids (an empty list clears the selection) and `primary`, when given, must be one of them and receives the inspector focus. Every id must exist in the project."
    )]
    async fn set_selection(
        &self,
        Parameters(p): Parameters<SetSelectionArgs>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let mut clips = Vec::with_capacity(p.clips.len());
        for id in p.clips {
            let clip_id = ClipId(id);
            if find_clip(&state.project, clip_id).is_none() {
                return Err(invalid(&format!("clip {id} not found")));
            }
            clips.push(clip_id);
        }
        let primary = p.primary.map(ClipId);
        if primary.is_some_and(|clip| !clips.contains(&clip)) {
            return Err(invalid("primary must be one of clips"));
        }
        let selected = clips.len();
        backend.selection_set(clips, primary).map_err(mcp_error)?;
        tool_text(json!({"selected": selected, "primary": p.primary}))
    }

    #[tool(
        description = "Save the project to a .amio or project.json path, or to its current file when path is omitted. Another existing file is only replaced when overwrite is true."
    )]
    async fn save_project(
        &self,
        Parameters(p): Parameters<SaveProject>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let path = backend
            .project_save(p.path.map(PathBuf::from), p.overwrite)
            .map_err(mcp_error)?;
        tool_text(json!({"path": path}))
    }

    #[tool(
        description = "Load a `.amio` archive or `project.json` file, replacing the current project and clearing its undo history. The path must be an existing regular file."
    )]
    async fn open_project(
        &self,
        Parameters(p): Parameters<OpenProjectArgs>,
    ) -> Result<CallToolResult, McpError> {
        let path = animathio_control::validate_existing_file(std::path::Path::new(&p.path))
            .map_err(mcp_error)?;
        let mut backend = self.backend.lock().await;
        backend.project_open(path).map_err(mcp_error)?;
        let state = backend.project_get().map_err(mcp_error)?;
        tool_text(json!({
            "path": state.path,
            "tracks": state.project.tracks().len(),
        }))
    }

    #[tool(
        description = "Render one frame to a PNG for visual inspection (when `output` is omitted, returns JSON size metadata and an inline PNG image block, limited to 2048 px on the long side and 4 megapixels; when `output` is given, writes the PNG to disk, which must end in `.png`, refuses an existing file unless `overwrite` is true, and allows up to 8192 px and 33 megapixels)."
    )]
    async fn render_frame(
        &self,
        Parameters(p): Parameters<RenderFrame>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let (width, height) = canvas(&state);
        let time = if let Some(frame) = p.frame {
            state
                .project
                .frame_rate()
                .frame_to_time(frame, Rounding::Nearest)
                .map_err(|e| mcp_error(e.into()))?
        } else if let Some(time_ms) = p.time_ms {
            ms_to_ticks(time_ms)?
        } else {
            state.playhead
        };
        let result = backend
            .render_frame(RenderFrameParams {
                time,
                width: p.width.unwrap_or(width),
                height: p.height.unwrap_or(height),
                output: p.output.map(PathBuf::from),
                overwrite: p.overwrite,
            })
            .map_err(mcp_error)?;
        // The PNG travels once, in the image block; the text block carries only metadata.
        let text = serde_json::to_string(&json!({
            "size": result.size,
            "path": result.path,
        }))
        .map_err(|e| mcp_error(e.into()))?;
        let mut blocks = vec![ContentBlock::text(text)];
        if let Some(base64) = result.base64 {
            blocks.push(ContentBlock::image(base64, "image/png"));
        }
        Ok(CallToolResult::success(blocks))
    }

    #[tool(
        description = "Read the connected editor's preview render and presentation status (backend, request/delivered/presented generations, frame counters, timings) and the latest playback statistics. Not available headless."
    )]
    async fn render_status(&self) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let status = backend.render_status().map_err(mcp_error)?;
        tool_text(status)
    }

    #[tool(
        description = "Wait until the connected editor's viewer has painted at least `generation` (default: the latest requested generation), at most `timeout_ms` (default 30000, at most 120000), then return the resulting render status. Not available headless."
    )]
    async fn render_wait_presented(
        &self,
        Parameters(p): Parameters<RenderWaitPresentedArgs>,
    ) -> Result<CallToolResult, McpError> {
        const MAX_RENDER_WAIT_MS: u64 = 120_000;
        if p.timeout_ms
            .is_some_and(|timeout| timeout == 0 || timeout > MAX_RENDER_WAIT_MS)
        {
            return Err(invalid(&format!(
                "timeout_ms must be between 1 and {MAX_RENDER_WAIT_MS}"
            )));
        }
        let mut backend = self.backend.lock().await;
        let status = backend
            .render_wait_presented(p.generation, p.timeout_ms)
            .map_err(mcp_error)?;
        tool_text(status)
    }

    #[tool(
        description = "Describe the timeline as concise text: resolution, frame rate, duration, then every track with its clips (id, start - end in HH:MM:SS.mmm, kind, name, source offset) and the gaps between them. Call this first, and again after edits, to reason about the timeline. Most editing tools take milliseconds: 00:01:02.500 is 62500 ms. Speed ramp keys and freeze_frame use integer ticks."
    )]
    async fn describe_timeline(&self) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            animathio_control::describe_timeline(&state.project),
        )]))
    }

    #[tool(
        description = "Split (razor) every clip on every track at each given time, as one undo step. Clips are only split where a time falls strictly inside them. Use with remove_element, or prefer remove_range to cut a section out directly."
    )]
    async fn cut_at(&self, Parameters(p): Parameters<CutAt>) -> Result<CallToolResult, McpError> {
        let times = p
            .times_ms
            .iter()
            .map(|ms| ms_to_ticks(*ms))
            .collect::<Result<Vec<_>, _>>()?;
        let mut backend = self.backend.lock().await;
        let before = clip_count(&backend.project_get().map_err(mcp_error)?.project);
        backend
            .command_apply(Command::SplitAt { times })
            .map_err(mcp_error)?;
        let after = clip_count(&backend.project_get().map_err(mcp_error)?.project);
        tool_text(json!({"new_clips": after - before}))
    }

    #[tool(
        description = "Remove everything between from_ms and to_ms on all tracks, as one undo step: clips inside are deleted and clips crossing the edges are trimmed or split. With ripple=true (default) later content moves left so no gap is left; with ripple=false a gap remains."
    )]
    async fn remove_range(
        &self,
        Parameters(p): Parameters<RemoveRange>,
    ) -> Result<CallToolResult, McpError> {
        let range = range_ms(p.from_ms, p.to_ms)?;
        let mut backend = self.backend.lock().await;
        backend
            .command_apply(Command::RemoveRange {
                range,
                ripple: p.ripple,
                markers: parse_marker_ripple(p.markers.as_deref())?,
            })
            .map_err(mcp_error)?;
        tool_text(
            json!({"removed_ms": ticks_to_ms(Time(range.end.0 - range.start.0)), "ripple": p.ripple}),
        )
    }

    #[tool(
        description = "Delete one clip and close the gap it leaves on its own track (later clips on that track move left). Other tracks are not shifted; use remove_range to keep tracks in sync."
    )]
    async fn ripple_delete(
        &self,
        Parameters(p): Parameters<ElementId>,
    ) -> Result<CallToolResult, McpError> {
        let clip = parse_clip_id(&p.id)?;
        let mut backend = self.backend.lock().await;
        backend
            .command_apply(Command::RippleDelete {
                clip,
                markers: animathio_core::MarkerRipple::default(),
            })
            .map_err(mcp_error)?;
        tool_text(json!({"deleted": clip.0}))
    }

    #[tool(
        description = "Detect hard scene changes without editing. Select one video clip or track. Review cuts[].enabled in the returned snapshot-bound proposal, then call split_at_scenes."
    )]
    async fn detect_scenes(
        &self,
        Parameters(p): Parameters<DetectScenes>,
    ) -> Result<CallToolResult, McpError> {
        let draft = self
            .backend
            .lock()
            .await
            .detect_scenes(animathio_control::SceneParams {
                clip: p.clip.map(ClipId),
                track: p.track.map(TrackId),
                sensitivity: p.sensitivity.unwrap_or(0.5),
                min_shot_frames: p.min_shot_frames.unwrap_or(6),
                delete_shorter_than_frames: p.delete_shorter_than_frames.unwrap_or(0),
            })
            .map_err(mcp_error)?;
        tool_text(serde_json::to_value(draft).map_err(|e| invalid(&e.to_string()))?)
    }
    #[tool(
        description = "Apply a reviewed detect_scenes proposal as one undo step, splitting linked audio too. Set markers=true to add markers instead. Rejects stale project snapshots."
    )]
    async fn split_at_scenes(
        &self,
        Parameters(p): Parameters<SplitAtScenes>,
    ) -> Result<CallToolResult, McpError> {
        let draft = serde_json::from_value(p.proposal).map_err(|e| invalid(&e.to_string()))?;
        let result = self
            .backend
            .lock()
            .await
            .split_at_scenes(draft, p.markers)
            .map_err(mcp_error)?;
        tool_text(result)
    }

    #[tool(
        description = "Auto reframe video clips to 9:16, 1:1 or 4:5 using deterministic offline motion/contrast tracking. Changes the canvas and replaces selected videos' position/scale animation as one undo step; preserves opacity and effects. Unrotated unlocked videos only. No downloads. Returns the number of clips. Other layers keep their normalized transforms. Can take seconds to minutes."
    )]
    async fn auto_reframe(
        &self,
        Parameters(p): Parameters<AutoReframe>,
    ) -> Result<CallToolResult, McpError> {
        let params = animathio_control::ReframeParams {
            aspect: p.aspect.unwrap_or_else(|| "9:16".into()),
            smoothness: p.smoothness.unwrap_or(0.5),
            clips: p
                .clips
                .unwrap_or_default()
                .into_iter()
                .map(ClipId)
                .collect(),
        };
        let mut backend = self.backend.lock().await;
        let count = backend.auto_reframe(params).map_err(mcp_error)?;
        tool_text(json!({"clips":count}))
    }

    #[tool(
        description = "Propose automatic silence cuts and optional Whisper filler/repeat cuts without changing the project. Returns a revision-bound proposal with integer-tick ranges, heuristic confidence and enabled toggles. Review and pass the proposal to apply_autocuts. Selected tracks and every linked companion ripple together; locked companions cause an error."
    )]
    async fn propose_autocuts(
        &self,
        Parameters(p): Parameters<ProposeAutocuts>,
    ) -> Result<CallToolResult, McpError> {
        let range = match (p.from_ms, p.to_ms) {
            (None, None) => None,
            (Some(s), Some(e)) => Some(
                TimeRange::new(ms_to_ticks(s)?, ms_to_ticks(e)?)
                    .map_err(|e| invalid(&e.to_string()))?,
            ),
            _ => return Err(invalid("give both from_ms and to_ms")),
        };
        let params = animathio_control::AutocutParams {
            silence_db: p.silence_db.unwrap_or(-40.0),
            min_silence: ms_to_ticks(p.min_silence_ms.unwrap_or(500.0))?,
            hysteresis_db: p.hysteresis_db.unwrap_or(3.0),
            metric: if p.peak {
                animathio_control::SilenceMetric::Peak
            } else {
                animathio_control::SilenceMetric::Rms
            },
            keep_short_pauses: p.keep_short_pauses.unwrap_or(true),
            padding_before: ms_to_ticks(p.padding_before_ms.unwrap_or(100.0))?,
            padding_after: ms_to_ticks(p.padding_after_ms.unwrap_or(100.0))?,
            clip: p.clip.map(ClipId),
            track: p.track.map(TrackId),
            range,
            all_unlocked_tracks: p.all_unlocked_tracks,
            fillers: p.fillers,
            language: p.language,
            filler_words: p.filler_words,
            model: p.model.unwrap_or_else(|| "base".into()),
            download_model: p.download_model,
        };
        let result = self
            .backend
            .lock()
            .await
            .propose_autocuts(params)
            .map_err(mcp_error)?;
        tool_text(serde_json::to_value(result).map_err(|e| invalid(&e.to_string()))?)
    }

    #[tool(
        description = "Learn a persistent denoise profile from a noise-only timeline range of an audio clip, at most 30 seconds. Supply an existing denoise effect id. One undo step."
    )]
    async fn learn_noise(
        &self,
        Parameters(p): Parameters<LearnNoise>,
    ) -> Result<CallToolResult, McpError> {
        let range = TimeRange::new(ms_to_ticks(p.from_ms)?, ms_to_ticks(p.to_ms)?)
            .map_err(|e| invalid(&e.to_string()))?;
        let mut backend = self.backend.lock().await;
        backend
            .handle(animathio_control::Call::LearnNoise {
                clip: ClipId(p.clip),
                effect: animathio_core::EffectId(p.effect),
                range,
            })
            .map_err(mcp_error)?;
        tool_text(serde_json::json!({"learned":true}))
    }

    #[tool(
        description = "Auto-duck music under speech. Detects voice activity in the voice clips/tracks (silence detector with hysteresis on the dry mix), bridges short gaps, and writes linear gain keyframes on the chosen music_clips and every audio clip of the music_tracks: the music ramps down over attack_ms finishing as the voice starts, holds depth_db below its own gain, and ramps up over release_ms after the voice ends. One undo step. With dry_run=true only the proposal is returned (voice and ducked ranges in ticks, per-clip keyframes). Clips that already have gain keyframes are an error unless replace_existing is true."
    )]
    async fn auto_duck(
        &self,
        Parameters(p): Parameters<AutoDuck>,
    ) -> Result<CallToolResult, McpError> {
        let range = match (p.from_ms, p.to_ms) {
            (None, None) => None,
            (Some(s), Some(e)) => Some(
                TimeRange::new(ms_to_ticks(s)?, ms_to_ticks(e)?)
                    .map_err(|e| invalid(&e.to_string()))?,
            ),
            _ => return Err(invalid("give both from_ms and to_ms")),
        };
        let defaults = animathio_control::DuckParams::default();
        let params = animathio_control::DuckParams {
            voice_clips: p.voice_clips.into_iter().map(ClipId).collect(),
            voice_tracks: p.voice_tracks.into_iter().map(TrackId).collect(),
            music_tracks: p.music_tracks.into_iter().map(TrackId).collect(),
            music_clips: p.music_clips.into_iter().map(ClipId).collect(),
            depth_db: p.depth_db.unwrap_or(defaults.depth_db),
            attack: p.attack_ms.map_or(Ok(defaults.attack), ms_to_ticks)?,
            release: p.release_ms.map_or(Ok(defaults.release), ms_to_ticks)?,
            min_gap: p.min_gap_ms.map_or(Ok(defaults.min_gap), ms_to_ticks)?,
            threshold_db: p.threshold_db.unwrap_or(defaults.threshold_db),
            hysteresis_db: p.hysteresis_db.unwrap_or(defaults.hysteresis_db),
            range,
            replace_existing: p.replace_existing,
        };
        let mut backend = self.backend.lock().await;
        let proposal = backend.propose_duck(params).map_err(mcp_error)?;
        if p.dry_run {
            return tool_text(serde_json::to_value(proposal).map_err(|e| invalid(&e.to_string()))?);
        }
        let result = backend.apply_duck(proposal).map_err(mcp_error)?;
        tool_text(serde_json::to_value(result).map_err(|e| invalid(&e.to_string()))?)
    }

    #[tool(
        description = "Apply a reviewed proposal from propose_autocuts as one undoable ripple batch. Set cuts[].enabled=false to keep a proposed range. Rejects stale project revisions, overlapping ranges and locked tracks; linked video/audio stays aligned. Coordinates remain those of the original project."
    )]
    async fn apply_autocuts(
        &self,
        Parameters(p): Parameters<ApplyAutocuts>,
    ) -> Result<CallToolResult, McpError> {
        let proposal = serde_json::from_value(p.proposal).map_err(|e| invalid(&e.to_string()))?;
        let result = self
            .backend
            .lock()
            .await
            .apply_autocuts(proposal)
            .map_err(mcp_error)?;
        tool_text(serde_json::to_value(result).map_err(|e| invalid(&e.to_string()))?)
    }

    #[tool(
        description = "List the timeline markers (named, coloured points or ranges on the ruler), sorted by time. Each has an id, time in ms and ticks, optional duration, name, colour and note."
    )]
    async fn list_markers(&self) -> Result<CallToolResult, McpError> {
        let markers = self
            .backend
            .lock()
            .await
            .markers_list()
            .map_err(mcp_error)?;
        tool_text(json!({"markers": markers.iter().map(marker_json).collect::<Vec<_>>()}))
    }

    #[tool(
        description = "Export the timeline markers as chapters: a YouTube-style `M:SS Title` list (default), `WebVTT` chapters or FFmpeg chapter metadata (`ffmpeg -i v.mp4 -i c.ffmeta -map_metadata 1 -codec copy out.mp4` embeds it). Each marker starts a chapter; markers closer than min_length_ms are merged. Returns the text, or writes `output`."
    )]
    async fn export_chapters(
        &self,
        Parameters(p): Parameters<ExportChapters>,
    ) -> Result<CallToolResult, McpError> {
        let defaults = animathio_control::ChaptersExportParams::default();
        let params = animathio_control::ChaptersExportParams {
            format: p
                .format
                .as_deref()
                .map(animathio_control::ChapterFormat::parse)
                .transpose()
                .map_err(mcp_error)?
                .unwrap_or_default(),
            output: p.output.map(std::path::PathBuf::from),
            overwrite: p.overwrite,
            intro_title: p.intro_title.unwrap_or(defaults.intro_title),
            min_length: p
                .min_length_ms
                .map(ms_to_ticks)
                .transpose()?
                .unwrap_or(defaults.min_length),
            start: Time(0),
            end: None,
        };
        let result = self
            .backend
            .lock()
            .await
            .chapters_export(params)
            .map_err(mcp_error)?;
        tool_text(json!({
            "format": result.format.name(),
            "chapters": result.chapters,
            "text": result.text,
            "path": result.path,
        }))
    }

    #[tool(
        description = "Add a timeline marker at a time (one undo step). Markers never affect rendering; they are snap targets in the editor and targets for sync_cuts_to_beats. Returns the new marker id."
    )]
    async fn add_marker(
        &self,
        Parameters(p): Parameters<AddMarker>,
    ) -> Result<CallToolResult, McpError> {
        let params = animathio_control::MarkerAddParams {
            time: ms_to_ticks(p.time_ms)?,
            duration: p.duration_ms.map(ms_to_ticks).transpose()?,
            name: p.name.unwrap_or_default(),
            color: parse_marker_color(p.color.as_deref())?,
            note: p.note.unwrap_or_default(),
        };
        let added = self
            .backend
            .lock()
            .await
            .markers_add(params)
            .map_err(mcp_error)?;
        tool_text(json!({"id": added.id.0}))
    }

    #[tool(description = "Remove a timeline marker by id (one undo step).")]
    async fn remove_marker(
        &self,
        Parameters(p): Parameters<RemoveMarker>,
    ) -> Result<CallToolResult, McpError> {
        self.backend
            .lock()
            .await
            .markers_remove(animathio_core::MarkerId(p.id))
            .map_err(mcp_error)?;
        tool_text(json!({"removed": p.id}))
    }

    #[tool(
        description = "Detect tempo and beats offline from the decoded audio (the whole mix, or one clip/track/range), deterministically and without editing. Returns bpm, a 0..1 confidence, beat times in ms and ticks, and downbeat indices. With add_markers=true it also adds a marker at each selected beat (every Nth, or downbeats only) as one undo step. Needs audio clips with a clear pulse; silence or very short audio is an error."
    )]
    async fn detect_beats(
        &self,
        Parameters(p): Parameters<DetectBeats>,
    ) -> Result<CallToolResult, McpError> {
        let mut detect = detect_defaults(
            p.clip,
            p.track,
            beat_range(p.from_ms, p.to_ms)?,
            p.bpm,
            p.beats_per_bar,
        );
        if let Some(v) = p.min_bpm {
            detect.min_bpm = v;
        }
        if let Some(v) = p.max_bpm {
            detect.max_bpm = v;
        }
        let mut backend = self.backend.lock().await;
        let detection = backend.beats_detect(detect.clone()).map_err(mcp_error)?;
        let mut out = json!({
            "bpm": detection.bpm,
            "confidence": detection.confidence,
            "beats_ms": detection.beats.iter().map(|b| ticks_to_ms(b.time)).collect::<Vec<_>>(),
            "beat_ticks": detection.beats.iter().map(|b| b.time.0).collect::<Vec<_>>(),
            "downbeats": detection.downbeats,
        });
        if p.add_markers {
            let options = animathio_control::BeatMarkerOptions {
                selection: animathio_control::BeatSelection {
                    every: p.every.unwrap_or(1),
                    downbeats_only: p.downbeats_only,
                },
                color: p
                    .color
                    .as_deref()
                    .map_or(Ok(animathio_core::MarkerColor::Cyan), |c| {
                        parse_marker_color(Some(c))
                    })?,
                name_prefix: None,
            };
            let added = backend
                .beats_add_markers(animathio_control::BeatMarkersParams { detect, options })
                .map_err(mcp_error)?;
            out["markers_added"] = json!(added.added);
        }
        tool_text(out)
    }

    #[tool(
        description = "Sync edits to the beat or to markers, as one undo step. mode=snap moves the selected clips' cut points (clip edges) to the nearest beat/marker within max_shift_ms as roll edits (the neighbouring clip's edge moves too, source content stays in place, linked audio/video follows); mode=split cuts each clip into segments at the targets inside it. source is beats (analysed from the audio), markers or both. Cuts that would overlap, collapse a clip or touch a locked track are skipped and reported. Moving an edge later than a clip's source media extends it past its footage; keep max_shift_ms small for video."
    )]
    async fn sync_cuts_to_beats(
        &self,
        Parameters(p): Parameters<SyncCutsToBeats>,
    ) -> Result<CallToolResult, McpError> {
        let source = match p.source.as_deref().unwrap_or("beats") {
            "beats" => animathio_control::SyncSource::Beats,
            "markers" => animathio_control::SyncSource::Markers,
            "both" => animathio_control::SyncSource::Both,
            _ => return Err(invalid("source must be beats, markers or both")),
        };
        let mode = match p.mode.as_deref().unwrap_or("snap") {
            "snap" => animathio_control::SyncMode::Snap,
            "split" => animathio_control::SyncMode::Split,
            _ => return Err(invalid("mode must be snap or split")),
        };
        let defaults = animathio_control::SyncCutsParams::default();
        let params = animathio_control::SyncCutsParams {
            clips: p.clips.into_iter().map(ClipId).collect(),
            source,
            mode,
            max_shift: p.max_shift_ms.map_or(Ok(defaults.max_shift), ms_to_ticks)?,
            min_segment: p
                .min_segment_ms
                .map_or(Ok(defaults.min_segment), ms_to_ticks)?,
            frame_align: p.frame_align.unwrap_or(true),
            selection: animathio_control::BeatSelection {
                every: p.every.unwrap_or(1),
                downbeats_only: p.downbeats_only,
            },
            detect: detect_defaults(
                p.analyze_clip,
                p.analyze_track,
                None,
                p.bpm,
                p.beats_per_bar,
            ),
        };
        let result = self
            .backend
            .lock()
            .await
            .sync_cuts_to_beats(params)
            .map_err(mcp_error)?;
        tool_text(json!({
            "bpm": result.bpm,
            "shifted": result.shifted.iter().map(|s| json!({
                "track": s.track.0,
                "left_clip": s.left.map(|c| c.0),
                "right_clip": s.right.map(|c| c.0),
                "from_ms": ticks_to_ms(s.from),
                "to_ms": ticks_to_ms(s.to),
            })).collect::<Vec<_>>(),
            "splits_ms": result.splits.iter().map(|t| ticks_to_ms(*t)).collect::<Vec<_>>(),
            "unchanged": result.unchanged,
            "skipped": result.skipped,
        }))
    }

    #[tool(
        description = "Cut pauses out of a recording: detect silent stretches in the decoded audio (RMS in 10 ms windows below threshold_db for at least min_silence_ms), keep padding_ms of silence on each side, and ripple-remove them from ALL tracks so video and audio stay in sync. One undo step. Returns the removed ranges in pre-edit timeline milliseconds. Only audio clips are analysed; import the recording's audio as an audio clip."
    )]
    async fn trim_silence(
        &self,
        Parameters(p): Parameters<TrimSilence>,
    ) -> Result<CallToolResult, McpError> {
        if !p.threshold_db.is_finite() {
            return Err(invalid("threshold_db must be finite"));
        }
        let params = TrimSilenceParams {
            threshold_db: p.threshold_db,
            min_silence: ms_to_ticks(p.min_silence_ms)?,
            padding: ms_to_ticks(p.padding_ms)?,
            track: p.track.map(TrackId),
        };
        let mut backend = self.backend.lock().await;
        let result = backend.trim_silence(params).map_err(mcp_error)?;
        let removed: Vec<_> = result
            .removed
            .iter()
            .map(|r| {
                json!({
                    "from_ms": ticks_to_ms(r.start),
                    "to_ms": ticks_to_ms(r.end),
                    "from": animathio_control::timecode(r.start),
                    "to": animathio_control::timecode(r.end),
                })
            })
            .collect();
        tool_text(json!({
            "removed": removed,
            "total_removed_ms": ticks_to_ms(result.total_removed),
        }))
    }

    #[tool(
        description = "Generate subtitles (captions) for the project's audio with a fully local Whisper speech recogniser (no cloud). Mixes the audio of the project, or of one clip/track/range, transcribes it, splits the text into readable cues (max 2 lines, max_chars_per_line chars per line, 0.8-6 s each, no overlaps) and adds them as caption text clips on a new \"Subtitles\" track (with a background bar track for the default \"classic\" style) as one undo step. Pass `style` for an animated CapCut-style caption (word-highlight, karaoke, pop, one-word, bold-outline); the recogniser's per-word timings drive the animation. The model must be installed: if it is not, the call fails with instructions unless download_model is true (one-time 78-488 MB download, SHA-256 verified; ask the user first). Can take from seconds to minutes. Returns the language, the new track ids and the cues (with start/end in ms). Requires an app build with the whisper feature."
    )]
    async fn auto_subtitles(
        &self,
        Parameters(p): Parameters<AutoSubtitles>,
    ) -> Result<CallToolResult, McpError> {
        let range = match (p.from_ms, p.to_ms) {
            (None, None) => None,
            (Some(from), Some(to)) => Some(range_ms(from, to)?),
            _ => return Err(invalid("from_ms and to_ms must be given together")),
        };
        let params = animathio_control::SubtitleGenerateParams {
            model: p.model,
            language: p.language,
            clip: p.clip.map(ClipId),
            track: p.track.map(TrackId),
            range,
            download_model: p.download_model,
            split: animathio_control::SubtitleSplit {
                max_chars_per_line: p.max_chars_per_line,
                max_lines: p.max_lines,
                ..animathio_control::SubtitleSplit::default()
            },
            style: p.look.style_params(p.style.as_deref())?,
        };
        let mut backend = self.backend.lock().await;
        let result = backend.subtitles_generate(params).map_err(mcp_error)?;
        tool_text(subtitle_result_json(&result))
    }

    #[tool(
        description = "Restyle existing caption clips (from auto_subtitles or import_subtitles) as one undo step: style (classic, word-highlight, karaoke, pop, one-word, bold-outline), font_size, colours, position (top, middle, bottom, safe-area aware) and max_words per line. Applies to every caption on the track (default: all \"Subtitles*\" tracks); adds or removes the background bars as the style needs. Returns the style and the number of captions changed."
    )]
    async fn set_caption_style(
        &self,
        Parameters(p): Parameters<SetCaptionStyle>,
    ) -> Result<CallToolResult, McpError> {
        let params = animathio_control::SubtitleStyleParams {
            track: p.track.map(TrackId),
            style: p.look.style_params(Some(&p.style))?,
        };
        let mut backend = self.backend.lock().await;
        let result = backend.subtitles_style(params).map_err(mcp_error)?;
        tool_text(json!({ "style": result.style, "captions": result.captions }))
    }

    #[tool(
        description = "Export a subtitle track as SRT or WebVTT. Returns the subtitle text, or writes it to `path`. Reads the text clips of the given track (default: the first track named \"Subtitles\", as created by auto_subtitles or import_subtitles)."
    )]
    async fn export_subtitles(
        &self,
        Parameters(p): Parameters<ExportSubtitles>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let result = backend
            .subtitles_export(animathio_control::SubtitleExportParams {
                format: p.format.unwrap_or_else(|| "srt".to_owned()),
                output: p.path.map(PathBuf::from),
                track: p.track.map(TrackId),
                overwrite: p.overwrite,
            })
            .map_err(mcp_error)?;
        tool_text(json!({
            "format": result.format,
            "track": result.track.0,
            "cues": result.cues,
            "text": result.text,
            "path": result.path,
        }))
    }

    #[tool(
        description = "Import an SRT or WebVTT file as caption clips on a new \"Subtitles\" track (same look and `style` choices as auto_subtitles), as one undo step."
    )]
    async fn import_subtitles(
        &self,
        Parameters(p): Parameters<ImportSubtitles>,
    ) -> Result<CallToolResult, McpError> {
        if !p.offset_ms.is_finite() {
            return Err(invalid("offset_ms must be finite"));
        }
        #[allow(clippy::cast_possible_truncation)]
        let offset = Time((p.offset_ms * TICKS_PER_SECOND as f64 / 1000.0).round() as i64);
        let mut backend = self.backend.lock().await;
        let result = backend
            .subtitles_import(animathio_control::SubtitleImportParams {
                path: PathBuf::from(p.path),
                offset,
                style: p.look.style_params(p.style.as_deref())?,
            })
            .map_err(mcp_error)?;
        tool_text(subtitle_result_json(&result))
    }

    #[tool(
        description = "List bundled and user project templates with labelled placeholder clip identities."
    )]
    async fn list_templates(&self) -> Result<CallToolResult, McpError> {
        let catalog = animathio_control::template_catalog().map_err(mcp_error)?;
        tool_text(json!(
            catalog
                .into_iter()
                .map(|t| {
                    let placeholders: Vec<_> = t
                        .manifest
                        .placeholders
                        .iter()
                        .map(|p| {
                            json!({
                                "clip": p.clip,
                                "label": p.label,
                                "accepts_text": t.accepts_text(p.clip),
                            })
                        })
                        .collect();
                    let mut manifest = json!(t.manifest);
                    manifest["placeholders"] = json!(placeholders);
                    manifest
                })
                .collect::<Vec<_>>()
        ))
    }

    #[tool(
        description = "Create a new portable .amio project from a catalog template and text/media placeholder maps. Refuses existing destinations; opens the created project in the current backend."
    )]
    async fn create_from_template(
        &self,
        Parameters(p): Parameters<CreateFromTemplate>,
    ) -> Result<CallToolResult, McpError> {
        let template = animathio_control::template_catalog()
            .map_err(mcp_error)?
            .into_iter()
            .find(|t| t.manifest.id == p.template)
            .ok_or_else(|| invalid("unknown template"))?;
        let parse = |id: String| {
            id.parse::<u64>()
                .map(ClipId)
                .map_err(|_| invalid("placeholder id must be an integer"))
        };
        let text = p
            .text
            .into_iter()
            .map(|(id, text)| parse(id).map(|id| (id, text)))
            .collect::<Result<std::collections::BTreeMap<_, _>, _>>()?;
        let media = p
            .media
            .into_iter()
            .map(|(id, path)| {
                let id = parse(id)?;
                // Same rule as add_media: an existing regular file, canonicalized.
                let path = animathio_control::validate_existing_file(std::path::Path::new(&path))
                    .map_err(mcp_error)?;
                Ok((
                    id,
                    animathio_control::MediaFill {
                        path,
                        cover: p.cover,
                    },
                ))
            })
            .collect::<Result<std::collections::BTreeMap<_, _>, _>>()?;
        let fill = template.fill(&text, &media).map_err(mcp_error)?;
        let mut project = template.project.clone();
        fill.command
            .apply(&mut project)
            .map_err(|e| invalid(&e.to_string()))?;
        let mut assets = template.assets.clone();
        animathio_core::extend_assets(&mut assets, fill.assets);
        let requested = PathBuf::from(p.output);
        if !requested
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("amio"))
        {
            return Err(invalid("output must be a .amio file"));
        }
        // Same rule as the other writers: the nearest existing ancestor must be a
        // directory and an existing target must be a regular file (refused below).
        animathio_control::validate_output_file(&requested).map_err(mcp_error)?;
        let path = requested;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| invalid(&e.to_string()))?;
        if let Err(error) = animathio_format::write_amio(file, &project, &assets) {
            let _ = std::fs::remove_file(&path);
            return Err(invalid(&error.to_string()));
        }
        self.backend
            .lock()
            .await
            .handle(Call::ProjectOpen { path: path.clone() })
            .map_err(mcp_error)?;
        tool_text(json!({"path": path}))
    }

    #[tool(
        description = "Save the current project (with its media) as a user template in the template library, like File > Save as template. Listed clips become placeholders that create_from_template can fill. Returns the generated template id."
    )]
    async fn save_template(
        &self,
        Parameters(p): Parameters<SaveTemplateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let placeholders = p
            .placeholders
            .into_iter()
            .map(|placeholder| {
                Ok(animathio_control::Placeholder {
                    clip: parse_clip_id(&placeholder.clip)?,
                    label: placeholder.label,
                })
            })
            .collect::<Result<Vec<_>, McpError>>()?;
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        if let Some(missing) = placeholders
            .iter()
            .find(|placeholder| find_clip(&state.project, placeholder.clip).is_none())
        {
            return Err(invalid(&format!(
                "placeholder clip {} not found",
                missing.clip.0
            )));
        }
        let saved = backend
            .handle(Call::TemplatesSave {
                params: animathio_control::TemplateSaveParams {
                    name: p.name,
                    category: p.category.unwrap_or_default(),
                    description: p.description.unwrap_or_default(),
                    placeholders,
                },
            })
            .map_err(mcp_error)?;
        tool_text(saved)
    }

    #[tool(
        description = "Delete a user template from the template library by its `user-…` id. Bundled templates cannot be deleted."
    )]
    async fn delete_template(
        &self,
        Parameters(p): Parameters<DeleteTemplateArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.backend
            .lock()
            .await
            .handle(Call::TemplatesDelete {
                id: p.template.clone(),
            })
            .map_err(mcp_error)?;
        tool_text(json!({"deleted": p.template}))
    }

    #[tool(
        description = "List the bundled title preset ids, editable field names/defaults, layers and entry/exit animations. Use these ids with add_title preset and fields."
    )]
    async fn list_title_presets(&self) -> Result<CallToolResult, McpError> {
        tool_text(
            self.backend
                .lock()
                .await
                .handle(Call::TitlesList)
                .map_err(mcp_error)?,
        )
    }

    #[tool(
        description = "Add on-screen text from start_ms for duration_ms as one undo step. For linked animated compositions, pass preset from list_title_presets and fields (e.g. name and role for lower_third); text fills the first field unless fields already supplies it. Without preset, use legacy style. style: `title` (large, centred), `lower_third` (medium, lower left, e.g. a speaker name) or `caption` (small subtitle at the bottom; consecutive captions share one track). Returns the clip id for update_element/add_animation."
    )]
    async fn add_title(
        &self,
        Parameters(p): Parameters<AddTitle>,
    ) -> Result<CallToolResult, McpError> {
        let start = ms_to_ticks(p.start_ms)?;
        let end = ms_to_ticks(p.start_ms + p.duration_ms)?;
        let range =
            TimeRange::new(start, end).map_err(|_| invalid("duration_ms must be positive"))?;
        if let Some(preset) = p.preset {
            let definition = animathio_control::title_presets()
                .iter()
                .find(|entry| entry.id == preset)
                .ok_or_else(|| invalid("unknown title preset; call list_title_presets"))?;
            let mut fields = p.fields;
            if !p.text.is_empty() {
                let primary = definition
                    .layers
                    .iter()
                    .find(|layer| !layer.field.is_empty())
                    .expect("preset field");
                fields.entry(primary.field.clone()).or_insert(p.text);
            }
            let result = self
                .backend
                .lock()
                .await
                .handle(Call::TitlesAdd {
                    params: animathio_control::TitleAddParams {
                        preset,
                        fields,
                        range,
                    },
                })
                .map_err(mcp_error)?;
            return tool_text(result);
        }
        let style = match p.style.unwrap_or(TitleStyleParam::Title) {
            TitleStyleParam::Title => TitleStyle::Title,
            TitleStyleParam::LowerThird => TitleStyle::LowerThird,
            TitleStyleParam::Caption => TitleStyle::Caption,
        };
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        let (command, track_id, clip_id) =
            animathio_control::title_command(&state.project, &p.text, range, style)
                .map_err(mcp_error)?;
        backend.command_apply(command).map_err(mcp_error)?;
        tool_text(json!({"track_id": track_id.0, "clip_id": clip_id.0}))
    }

    #[tool(
        description = "Apply several low-level core commands atomically as ONE undo step; if any fails, nothing changes. Each op is a core Command in externally tagged JSON, e.g. {\"RemoveClip\":{\"id\":3}} or {\"MoveClip\":{\"id\":3,\"track\":1,\"start\":0}}. Times inside ops are integer ticks (705600000 per second), not milliseconds."
    )]
    async fn batch(&self, Parameters(p): Parameters<Batch>) -> Result<CallToolResult, McpError> {
        let commands = p
            .ops
            .into_iter()
            .enumerate()
            .map(|(index, op)| {
                serde_json::from_value::<Command>(op)
                    .map_err(|error| invalid(&format!("op {index}: {error}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let count = commands.len();
        let mut backend = self.backend.lock().await;
        backend
            .command_apply(Command::Batch { commands })
            .map_err(mcp_error)?;
        tool_text(json!({"applied": count}))
    }

    #[tool(
        description = "Choose a delivery format: sets the project resolution and 30 fps (one undo step) and makes export_video use high quality (CRF 18). Presets: youtube_1080p (1920x1080), youtube_4k (3840x2160), shorts_vertical (1080x1920), square (1080x1080), portrait (1080x1350). Positions are canvas fractions, so existing clips keep their relative layout."
    )]
    async fn set_export_preset(
        &self,
        Parameters(p): Parameters<SetExportPreset>,
    ) -> Result<CallToolResult, McpError> {
        let preset = p.preset.0;
        let mut backend = self.backend.lock().await;
        let state = backend.project_get().map_err(mcp_error)?;
        backend
            .command_apply(preset.command(&state.project).map_err(mcp_error)?)
            .map_err(mcp_error)?;
        *self
            .export_preset
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(preset);
        let (width, height) = preset.resolution();
        tool_text(
            json!({"width": width, "height": height, "fps": 30, "crf": preset.export_settings().crf}),
        )
    }

    #[tool(
        description = "Export an offline snapshot of the project as MP4 (H.264 + AAC, default) or WebM (VP9 + Opus, format \"webm\"). Missing parent directories are created; an existing file is only replaced when overwrite is true. MP4 embeds timeline markers as chapters (Nero chpl) unless embed_chapters is false; WebM carries no chapters. The format must agree with a .mp4/.webm file name. Optional from_ms/to_ms bound the exported range (milliseconds; to_ms is exclusive and must be greater than from_ms), fps overrides the output frame rate, and crf (0-51, lower is better) overrides the constant quality."
    )]
    async fn export_video(
        &self,
        Parameters(p): Parameters<ExportVideo>,
    ) -> Result<CallToolResult, McpError> {
        let format = p
            .format
            .as_deref()
            .map(str::parse::<animathio_export::Format>)
            .transpose()
            .map_err(|error| invalid(&error.to_string()))?;
        let format = animathio_export::Format::resolve(format, std::path::Path::new(&p.path))
            .map_err(|error| invalid(&error.to_string()))?;
        let from = p.from_ms.map(ms_to_ticks).transpose()?;
        let to = p.to_ms.map(ms_to_ticks).transpose()?;
        if let Some(to) = to
            && to.0 <= from.unwrap_or(Time(0)).0
        {
            return Err(invalid("to_ms must be greater than from_ms"));
        }
        let frame_rate = p.fps.map(parse_frame_rate_input).transpose()?;
        if let Some(crf) = p.crf
            && (!crf.is_finite() || !(0.0..=51.0).contains(&crf))
        {
            return Err(invalid("crf must be a finite number between 0 and 51"));
        }
        let mut backend = self.backend.lock().await;
        let mut settings = self
            .export_preset
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map(ExportPreset::export_settings)
            .unwrap_or_default();
        settings.format = format;
        if let Some(embed) = p.embed_chapters {
            settings.embed_chapters = embed;
        }
        if let Some(frame_rate) = frame_rate {
            settings.frame_rate = Some(frame_rate);
        }
        if let Some(crf) = p.crf {
            settings.crf = crf;
        }
        let path = backend
            .export_video(animathio_control::ExportParams {
                output: PathBuf::from(p.path),
                from: from.unwrap_or(Time(0)),
                to,
                settings,
                overwrite: p.overwrite,
            })
            .map_err(mcp_error)?;
        tool_text(json!({ "path": path }))
    }

    #[tool(
        description = "Import a v1 `.animathio` project, replacing the current project. Returns warnings about anything that could not be carried over."
    )]
    async fn import_v1(
        &self,
        Parameters(p): Parameters<ImportV1>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let imported = backend
            .project_import_v1(PathBuf::from(&p.path))
            .map_err(mcp_error)?;
        let state = backend.project_get().map_err(mcp_error)?;
        tool_text(json!({
            "tracks": state.project.tracks().len(),
            "warnings": imported.warnings,
        }))
    }

    #[tool(
        description = "Import a Manim Community scene from a script path or inline source, appending to (or replacing) the current project. Returns warnings and embedded-file info."
    )]
    async fn import_manim_scene(
        &self,
        Parameters(p): Parameters<ManimScene>,
    ) -> Result<CallToolResult, McpError> {
        let mut backend = self.backend.lock().await;
        let result = backend
            .import_manim(ImportManimParams {
                path: p.path.map(PathBuf::from),
                source: p.source,
                script_dir: p.script_dir.map(PathBuf::from),
                scene: p.scene,
                replace: p.replace,
            })
            .map_err(mcp_error)?;
        tool_text(json!({
            "tracks": result.tracks,
            "assets": result.assets,
            "warnings": result.warnings,
            "infos": result.infos,
        }))
    }
}

#[allow(clippy::unused_async_trait_impl)]
#[tool_handler]
impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::from_build_env())
            .with_protocol_version(ProtocolVersion::V_2024_11_05)
            .with_instructions(
                "AniMathIO v2 control surface over MCP. Mutations are applied as commands with \
                 undo/redo; times are milliseconds unless a tool explicitly specifies ticks, and coordinates are canvas pixels (origin \
                 top-left)."
                    .to_owned(),
            )
    }
}

#[cfg(test)]
mod preset_tests {
    use super::*;

    #[test]
    fn schema_and_deserialization_use_the_shared_preset_table() {
        let schema = serde_json::to_value(schemars::schema_for!(ExportPresetParam)).unwrap();
        assert_eq!(
            schema["enum"],
            json!(ExportPreset::ALL.map(ExportPreset::name))
        );
        for preset in ExportPreset::ALL {
            let parsed: ExportPresetParam = serde_json::from_value(json!(preset.name())).unwrap();
            assert_eq!(parsed.0, preset);
        }
    }
}

#[cfg(test)]
mod id_tests {
    use super::*;

    #[test]
    fn ids_accept_strings_and_numbers_and_stay_strings_in_the_schema() {
        let numeric: AddTransitionArgs = serde_json::from_value(
            json!({"between_clip_a": 3, "clip_b": "10", "duration_ms": 400.0}),
        )
        .unwrap();
        assert_eq!(numeric.between_clip_a.as_deref(), Some("3"));
        assert_eq!(numeric.clip_b.as_deref(), Some("10"));
        assert_eq!(numeric.track, None);
        let keyframe: AddKeyframe = serde_json::from_value(
            json!({"id": 13, "target": "opacity", "time_ms": 0.0, "value": 1.0}),
        )
        .unwrap();
        assert_eq!(keyframe.id, "13");
        assert!(serde_json::from_value::<ElementId>(json!({"id": -1})).is_err());
        let schema = serde_json::to_value(schemars::schema_for!(ElementId)).unwrap();
        assert_eq!(schema["properties"]["id"]["type"], "string");
    }
}

#[cfg(test)]
mod fit_tests {
    use super::*;
    use animathio_core::{Asset, AssetId, Fit};

    #[tokio::test]
    async fn fit_placement_and_timing_are_one_atomic_undo_step() {
        let mut backend = HeadlessHandler::new();
        let asset = AssetId::of(b"image");
        backend
            .command_apply(Command::Batch {
                commands: vec![
                    Command::AddAsset {
                        id: asset.clone(),
                        asset: Asset {
                            name: "image.png".into(),
                            media_type: "image/png".into(),
                        },
                    },
                    Command::AddTrack {
                        track: Track::new(TrackId(1), "media"),
                        index: 0,
                    },
                    Command::AddClip {
                        track: TrackId(1),
                        clip: Clip::new(
                            ClipId(1),
                            animathio_core::ClipKind::Image(asset),
                            TimeRange::new(Time(0), Time(TICKS_PER_SECOND)).unwrap(),
                        ),
                    },
                ],
            })
            .unwrap();
        let before = backend.project().clone();
        let server = McpServer::new(Box::new(backend));
        let args = serde_json::from_value(
            json!({"id":1,"fit":"fill","placement":{"x":100},"time_frame":{"end":2000}}),
        )
        .unwrap();
        server.update_element(Parameters(args)).await.unwrap();
        let mut backend = server.backend.lock().await;
        let after = backend.project_get().unwrap().project;
        assert_eq!(find_clip(&after, ClipId(1)).unwrap().fit, Fit::Cover);
        assert_ne!(after, before);
        assert!(backend.history_undo().unwrap());
        assert_eq!(backend.project_get().unwrap().project, before);
        drop(backend);
        for invalid in [
            json!({"id":1,"fit":"unknown","placement":{"x":500}}),
            json!({"id":1,"fit":"fill","placement":{"x":500},"time_frame":{"end":-1}}),
        ] {
            assert!(
                server
                    .update_element(Parameters(serde_json::from_value(invalid).unwrap()))
                    .await
                    .is_err()
            );
            assert_eq!(
                server.backend.lock().await.project_get().unwrap().project,
                before
            );
        }
    }
}

#[cfg(test)]
mod retime_tests {
    use super::*;
    #[tokio::test]
    async fn retime_and_freeze_tools_are_atomic_and_undo_exactly() {
        let mut backend = HeadlessHandler::new();
        backend
            .command_apply(Command::Batch {
                commands: vec![
                    Command::AddTrack {
                        track: Track::new(TrackId(1), "video"),
                        index: 0,
                    },
                    Command::AddClip {
                        track: TrackId(1),
                        clip: Clip::new(
                            ClipId(1),
                            animathio_core::ClipKind::Error("fixture".into()),
                            TimeRange::new(Time(0), Time(TICKS_PER_SECOND)).unwrap(),
                        ),
                    },
                ],
            })
            .unwrap();
        let server = McpServer::new(Box::new(backend));
        let before = server.backend.lock().await.project_get().unwrap().project;
        server
            .set_clip_speed(Parameters(
                serde_json::from_value(
                    json!({"clip_id":1,"numerator":2,"denominator":1,"reverse":true,"maintain_pitch":false}),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
        let retimed = server.backend.lock().await.project_get().unwrap().project;
        assert!(!retimed.tracks()[0].clips()[&ClipId(1)].maintain_pitch);
        assert_eq!(
            retimed.tracks()[0].clips()[&ClipId(1)].range.end,
            Time(TICKS_PER_SECOND / 2)
        );
        server
            .freeze_frame(Parameters(
                serde_json::from_value(json!({"clip_id":"1","at":TICKS_PER_SECOND/4,"frames":30}))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(
            server
                .backend
                .lock()
                .await
                .project_get()
                .unwrap()
                .project
                .tracks()[0]
                .clips()
                .len(),
            3
        );
        server.backend.lock().await.history_undo().unwrap();
        assert_eq!(
            server.backend.lock().await.project_get().unwrap().project,
            retimed
        );
        server.backend.lock().await.history_undo().unwrap();
        assert_eq!(
            server.backend.lock().await.project_get().unwrap().project,
            before
        );
        assert!(
            server
                .set_clip_speed(Parameters(
                    serde_json::from_value(json!({"clip_id":"1","numerator":1,"denominator":0}))
                        .unwrap()
                ))
                .await
                .is_err()
        );
        assert_eq!(
            server.backend.lock().await.project_get().unwrap().project,
            before
        );
    }
}

#[cfg(test)]
mod animation_tests {
    use super::*;
    use animathio_core::evaluate;

    fn clip_with_server() -> (McpServer, i64) {
        let mut backend = HeadlessHandler::new();
        backend
            .command_apply(Command::Batch {
                commands: vec![
                    Command::AddTrack {
                        track: Track::new(TrackId(1), "media"),
                        index: 0,
                    },
                    Command::AddClip {
                        track: TrackId(1),
                        clip: Clip::new(
                            ClipId(1),
                            animathio_core::ClipKind::Error("fixture".into()),
                            TimeRange::new(Time(0), Time(5 * TICKS_PER_SECOND)).unwrap(),
                        ),
                    },
                ],
            })
            .unwrap();
        (McpServer::new(Box::new(backend)), 5 * TICKS_PER_SECOND)
    }

    async fn opacity_at(server: &McpServer, tick: i64) -> f64 {
        let project = server.backend.lock().await.project_get().unwrap().project;
        let scene = evaluate(&project, Time(tick));
        assert_eq!(scene.clips.len(), 1);
        scene.clips[0].transform.opacity
    }

    async fn x_at(server: &McpServer, tick: i64) -> f64 {
        let project = server.backend.lock().await.project_get().unwrap().project;
        let scene = evaluate(&project, Time(tick));
        assert_eq!(scene.clips.len(), 1);
        scene.clips[0].transform.x
    }

    #[tokio::test]
    async fn fade_out_ends_at_the_clip_end_not_at_its_start() {
        let (server, clip_len) = clip_with_server();
        server
            .add_animation(Parameters(
                serde_json::from_value(
                    json!({"target_id":"1","kind":"fadeOut","duration_ms":500.0}),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
        let tenth = clip_len / 10;
        assert_eq!(opacity_at(&server, tenth).await, 1.0);
        // Half a second window ending at the clip end: 95% of the clip sits in
        // the middle of the fade (the old behaviour was already invisible here).
        let fade = opacity_at(&server, clip_len * 95 / 100).await;
        assert!(
            (fade - 0.5).abs() < 0.05,
            "opacity at 95%: {fade}, expected the middle of the fade"
        );
        // The clip never fully disappears before its end.
        assert!(opacity_at(&server, clip_len * 9 / 10).await > 0.5);
    }

    #[tokio::test]
    async fn slide_out_moves_only_over_the_last_window() {
        let (server, clip_len) = clip_with_server();
        server
            .add_animation(Parameters(
                serde_json::from_value(
                    json!({"target_id":"1","kind":"slideOut","duration_ms":500.0,"direction":"right"}),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
        let tenth = clip_len / 10;
        assert!((x_at(&server, tenth).await - 0.5).abs() < 1e-9);
        let moved = x_at(&server, clip_len * 95 / 100).await;
        assert!(
            (moved - 1.0).abs() < 0.05,
            "x at 95%: {moved}, expected half of the rightward slide"
        );
    }

    #[tokio::test]
    async fn in_animations_clamp_keys_to_a_nonzero_start_clip() {
        for kind in ["fadeIn", "slideIn"] {
            let (server, clip_len) = clip_with_server();
            server
                .backend
                .lock()
                .await
                .command_apply(Command::MoveClip {
                    id: ClipId(1),
                    track: TrackId(1),
                    start: Time(2 * TICKS_PER_SECOND),
                })
                .unwrap();
            let result = server
                .add_animation(Parameters(
                    serde_json::from_value(
                        json!({"target_id":"1", "kind":kind, "duration_ms":10000.0}),
                    )
                    .unwrap(),
                ))
                .await
                .unwrap();
            assert!(
                result.content[0]
                    .as_text()
                    .unwrap()
                    .text
                    .contains("\"clamped_to_clip\":true")
            );
            let project = server.backend.lock().await.project_get().unwrap().project;
            let clip = find_clip(&project, ClipId(1)).unwrap();
            for animation in &clip.animations {
                assert_eq!(
                    animation.keys.keys().keys().copied().collect::<Vec<_>>(),
                    vec![Time(0), Time(clip_len)]
                );
            }
        }
    }

    #[tokio::test]
    async fn durations_longer_than_the_clip_are_clamped() {
        let (server, clip_len) = clip_with_server();
        let result = server
            .add_animation(Parameters(
                serde_json::from_value(
                    json!({"target_id":"1","kind":"fadeOut","duration_ms":10000.0}),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
        let text = result.content[0].as_text().unwrap().text.clone();
        assert!(text.contains("\"clamped_to_clip\":true"), "{text}");
        // A whole-clip fade: linear opacity everywhere in (0, 1).
        let tenth = opacity_at(&server, clip_len / 10).await;
        assert!((tenth - 0.9).abs() < 0.05, "opacity at 10%: {tenth}");
        let fade = opacity_at(&server, clip_len * 95 / 100).await;
        assert!((fade - 0.05).abs() < 0.05, "opacity at 95%: {fade}");
    }
}

#[cfg(test)]
mod text_tests {
    use super::*;

    #[tokio::test]
    async fn add_text_places_track_and_clip_in_one_undo_step() {
        let server = McpServer::new(Box::new(HeadlessHandler::new()));
        let before = server.backend.lock().await.project_get().unwrap().project;
        let result = server
            .add_text(Parameters(
                serde_json::from_value(
                    json!({"text":"hello","font_size":24.0,"duration_ms":2000.0}),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
        let text = result.content[0].as_text().unwrap().text.clone();
        assert!(
            text.contains("\"track_id\":1") && text.contains("\"clip_id\":2"),
            "{text}"
        );
        let state = server.backend.lock().await.project_get().unwrap();
        assert_eq!(state.project.tracks().len(), 1);
        assert_eq!(state.project.tracks()[0].clips().len(), 1);
        // One undo removes both the clip and its track.
        assert!(server.backend.lock().await.history_undo().unwrap());
        let undone = server.backend.lock().await.project_get().unwrap();
        assert_eq!(undone.project, before);
    }
}

#[cfg(test)]
mod doc_sync_tests {
    use super::*;

    /// Every backticked span in `text`, in order.
    fn backticked_spans(text: &str) -> Vec<String> {
        let mut spans = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find('`') {
            rest = &rest[start + 1..];
            let Some(end) = rest.find('`') else {
                break;
            };
            spans.push(rest[..end].to_owned());
            rest = &rest[end + 1..];
        }
        spans
    }

    /// The `### Tools` (or `### Methods`) table rows as `(first column, params column)`
    /// pairs; the first column may name several slash-separated tools.
    fn parse_mcp_table_rows(markdown: &str, heading: &str) -> Vec<(String, String)> {
        let mut in_section = false;
        let mut rows = Vec::new();
        for line in markdown.lines() {
            if line.trim() == heading {
                in_section = true;
                continue;
            }
            if in_section && line.starts_with('#') {
                break;
            }
            if in_section && line.starts_with("| `") {
                let columns: Vec<&str> = line.split('|').collect();
                let (Some(name_column), Some(params_column)) = (columns.get(1), columns.get(3))
                else {
                    continue;
                };
                for name in backticked_spans(name_column) {
                    rows.push((name, (*params_column).to_owned()));
                }
            }
        }
        rows
    }

    fn parse_mcp_table(markdown: &str, heading: &str) -> Vec<String> {
        let mut in_section = false;
        let mut names = Vec::new();
        for line in markdown.lines() {
            if line.trim() == heading {
                in_section = true;
                continue;
            }
            if in_section && line.starts_with('#') {
                break;
            }
            if in_section && line.starts_with("| `") {
                let Some(first_col) = line.split('|').nth(1) else {
                    continue;
                };
                // Extract every backticked identifier in column 1 (handles single or slash-separated rows).
                names.extend(backticked_spans(first_col));
            }
        }
        names
    }

    fn assert_object_properties_have_descriptions(tool: &str, schema: &serde_json::Value) {
        if let Some(props) = schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
        {
            for (name, prop) in props {
                let desc = prop
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                assert!(
                    !desc.trim().is_empty(),
                    "tool `{tool}` parameter `{name}` is missing a JSON schema description: {prop}"
                );
            }
        }
    }

    #[test]
    fn mcp_tool_registry_matches_docs_and_has_param_descriptions() {
        let docs = include_str!("../../../docs/mcp.md");
        let doc_tools = parse_mcp_table(docs, "### Tools");
        assert!(!doc_tools.is_empty(), "failed to parse ### Tools table");

        let unique_doc_tools: std::collections::BTreeSet<_> = doc_tools.iter().cloned().collect();
        assert_eq!(
            doc_tools.len(),
            unique_doc_tools.len(),
            "duplicate entries in docs/mcp.md ### Tools table"
        );

        let router_tools = McpServer::tool_router().list_all();
        let code_tools: std::collections::BTreeSet<String> = router_tools
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();

        assert_eq!(
            unique_doc_tools, code_tools,
            "docs/mcp.md ### Tools table is out of sync with McpServer tool registry"
        );

        // Every JSON-schema parameter of every tool must be named in its table row's
        // params column (extra notes such as return fields are allowed).
        for (name, params_column) in parse_mcp_table_rows(docs, "### Tools") {
            let Some(tool) = router_tools.iter().find(|tool| tool.name == name.as_str()) else {
                panic!("docs/mcp.md ### Tools row `{name}` is not in the tool registry");
            };
            let schema = serde_json::Value::Object((*tool.input_schema).clone());
            let Some(properties) = schema
                .get("properties")
                .and_then(serde_json::Value::as_object)
            else {
                continue;
            };
            let documented: std::collections::BTreeSet<_> =
                backticked_spans(&params_column).into_iter().collect();
            for parameter in properties.keys() {
                assert!(
                    documented.contains(parameter),
                    "tool `{name}` parameter `{parameter}` is missing from its docs/mcp.md \
                     params column: {params_column}"
                );
            }
        }

        for tool in &router_tools {
            let desc = tool.description.as_deref().unwrap_or("");
            assert!(
                desc.trim().len() >= 10,
                "tool `{}` has missing or weak description: {desc:?}",
                tool.name
            );
            let schema = serde_json::Value::Object((*tool.input_schema).clone());
            assert_object_properties_have_descriptions(&tool.name, &schema);
            if let Some(defs) = schema.get("$defs").and_then(serde_json::Value::as_object) {
                for (def_name, def_schema) in defs {
                    assert_object_properties_have_descriptions(
                        &format!("{}.$defs.{def_name}", tool.name),
                        def_schema,
                    );
                }
            }
        }
    }

    #[test]
    fn control_methods_table_matches_call_enum() {
        let docs = include_str!("../../../docs/mcp.md");
        let doc_methods: std::collections::BTreeSet<_> =
            parse_mcp_table(docs, "### Methods").into_iter().collect();
        let method_rs = include_str!("../../../crates/control/src/method.rs");
        let mut code_methods = std::collections::BTreeSet::new();
        let mut in_enum = false;
        for line in method_rs.lines() {
            if line.starts_with("pub enum Call {") {
                in_enum = true;
                continue;
            }
            if in_enum && line.starts_with('}') {
                break;
            }
            if in_enum
                && let Some(rest) = line.trim().strip_prefix("#[serde(rename = \"")
                && let Some(end) = rest.find('"')
            {
                code_methods.insert(rest[..end].to_owned());
            }
        }
        assert!(!code_methods.is_empty());
        assert_eq!(
            doc_methods, code_methods,
            "docs/mcp.md ### Methods table is out of sync with Call enum"
        );
    }
}

#[cfg(test)]
mod new_tools_tests {
    use super::*;

    #[tokio::test]
    async fn list_element_kinds_returns_math_objects() {
        let server = McpServer::new(Box::new(HeadlessHandler::new()));
        let res = server.list_element_kinds().await.unwrap();
        let text = &res.content[0].as_text().unwrap().text;
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
        let math_objects = parsed["math_objects"].as_array().unwrap();
        assert_eq!(
            math_objects.len(),
            animathio_control::MathObjectKind::ALL.len()
        );
        assert!(parsed["plugins"].is_array());
    }

    #[tokio::test]
    async fn add_math_3d_validates_adds_and_undoes_in_one_step() {
        let server = McpServer::new(Box::new(HeadlessHandler::new()));
        let before = server.backend.lock().await.project_get().unwrap().project;

        // Invalid object / quality / >16 objects fail without mutating.
        for bad in [
            json!({"object": "pyramid"}),
            json!({"quality": "ultra"}),
            json!({"color": "red"}),
            json!({"objects": vec![json!({"object": "sphere"}); 17]}),
        ] {
            assert!(
                server
                    .add_math_3d(Parameters(serde_json::from_value(bad).unwrap()))
                    .await
                    .is_err()
            );
            assert_eq!(
                server.backend.lock().await.project_get().unwrap().project,
                before
            );
        }

        // Without the plugin in the backend the tool refuses instead of skipping validation.
        let listing = server.backend.lock().await.elements_list().unwrap();
        if !listing
            .plugins
            .iter()
            .any(|info| info.id == "org.animathio.math-3d")
        {
            let error = server
                .add_math_3d(Parameters(serde_json::from_value(json!({})).unwrap()))
                .await
                .unwrap_err();
            assert!(
                error.message.contains("org.animathio.math-3d"),
                "{}",
                error.message
            );
            assert_eq!(
                server.backend.lock().await.project_get().unwrap().project,
                before
            );
            return;
        }

        // Valid multi-object math-3d scene lands in one undo step.
        let res = server
            .add_math_3d(Parameters(
                serde_json::from_value(json!({
                    "phi": 65.0,
                    "theta": -45.0,
                    "objects": [
                        {"object": "sphere", "center_x": -1.5, "color": "#29abca"},
                        {"object": "torus", "center_x": 1.5, "color": "#ff6b6b"}
                    ],
                    "axes": true,
                    "duration_ms": 2000.0
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
        let added: serde_json::Value =
            serde_json::from_str(&res.content[0].as_text().unwrap().text).unwrap();
        let clip_id = ClipId(added["clip_id"].as_u64().unwrap());
        let project = server.backend.lock().await.project_get().unwrap().project;
        let clip = find_clip(&project, clip_id).unwrap();
        let ClipKind::Plugin { plugin_id, params } = &clip.kind else {
            panic!("expected plugin clip");
        };
        assert_eq!(plugin_id, "org.animathio.math-3d");
        assert!(params["objects"].as_str().unwrap().contains("torus"));
        assert_eq!(clip.params["phi"], ParamValue::Number(65.0));

        assert!(server.backend.lock().await.history_undo().unwrap());
        assert_eq!(
            server.backend.lock().await.project_get().unwrap().project,
            before
        );
    }

    fn text_clip_with_effect_server() -> McpServer {
        let mut backend = HeadlessHandler::new();
        backend
            .command_apply(Command::Batch {
                commands: vec![
                    Command::AddTrack {
                        track: Track::new(TrackId(1), "Text"),
                        index: 0,
                    },
                    Command::AddClip {
                        track: TrackId(1),
                        clip: Clip::new(
                            ClipId(1),
                            animathio_plugin_api::sources::text(
                                "initial".into(),
                                0.05,
                                [255, 255, 255, 255],
                            ),
                            TimeRange::new(Time(0), Time(2 * TICKS_PER_SECOND)).unwrap(),
                        ),
                    },
                    Command::AddEffect {
                        id: ClipId(1),
                        index: 0,
                        effect: animathio_core::EffectInstance::new(
                            EffectId(7),
                            "org.animathio.effects-basic",
                            "blur",
                            std::collections::BTreeMap::from([(String::from("radius"), 2.0)]),
                        ),
                    },
                ],
            })
            .unwrap();
        McpServer::new(Box::new(backend))
    }

    #[tokio::test]
    async fn set_plugin_param_updates_clears_and_undoes() {
        let server = text_clip_with_effect_server();
        server
            .set_plugin_param(Parameters(
                serde_json::from_value(json!({"id": 1, "name": "text", "value": "updated"}))
                    .unwrap(),
            ))
            .await
            .unwrap();
        server
            .set_plugin_param(Parameters(
                serde_json::from_value(
                    json!({"id": 1, "name": "color", "value": "#ff0000", "kind": "color"}),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
        let project = server.backend.lock().await.project_get().unwrap().project;
        let clip = find_clip(&project, ClipId(1)).unwrap();
        assert_eq!(
            clip.params.get("text"),
            Some(&ParamValue::String("updated".into()))
        );
        assert!(matches!(
            clip.params.get("color"),
            Some(ParamValue::Color(_))
        ));

        server
            .set_plugin_param(Parameters(
                serde_json::from_value(json!({"id": 1, "name": "text", "value": null})).unwrap(),
            ))
            .await
            .unwrap();
        let project = server.backend.lock().await.project_get().unwrap().project;
        assert!(
            !find_clip(&project, ClipId(1))
                .unwrap()
                .params
                .contains_key("text")
        );
        assert!(server.backend.lock().await.history_undo().unwrap());
        let project = server.backend.lock().await.project_get().unwrap().project;
        assert_eq!(
            find_clip(&project, ClipId(1)).unwrap().params.get("text"),
            Some(&ParamValue::String("updated".into()))
        );
    }

    #[tokio::test]
    async fn add_keyframe_supports_typed_values_and_effect_targets() {
        let server = text_clip_with_effect_server();
        server
            .add_keyframe(Parameters(
                serde_json::from_value(
                    json!({"id": 1, "target": "color", "time_ms": 500.0, "value": "#00ff00"}),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
        server
            .add_keyframe(Parameters(
                serde_json::from_value(json!({
                    "id": 1,
                    "target": "radius",
                    "effect_id": 7,
                    "time_ms": 500.0,
                    "value": 4.0
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
        let project = server.backend.lock().await.project_get().unwrap().project;
        let clip = find_clip(&project, ClipId(1)).unwrap();
        assert!(clip.animations.iter().any(|a| {
            a.target
                == Target::Effect {
                    effect: EffectId(7),
                    param: "radius".into(),
                }
        }));
        assert!(
            clip.animations
                .iter()
                .any(|a| a.target == Target::Param("color".into()))
        );
    }

    #[tokio::test]
    async fn add_keyframe_rejects_unknown_effect_id_and_param() {
        let server = text_clip_with_effect_server();
        for (effect_id, target) in [(99, "radius"), (7, "no_such_param")] {
            let error = server
                .add_keyframe(Parameters(
                    serde_json::from_value(json!({
                        "id": 1,
                        "target": target,
                        "effect_id": effect_id,
                        "time_ms": 500.0,
                        "value": 4.0
                    }))
                    .unwrap(),
                ))
                .await
                .unwrap_err();
            assert!(
                error.message.contains("effect") && error.message.contains(target)
                    || error.message.contains("no effect with id"),
                "{}",
                error.message
            );
        }
        let project = server.backend.lock().await.project_get().unwrap().project;
        assert_eq!(find_clip(&project, ClipId(1)).unwrap().animations.len(), 0);
    }

    #[tokio::test]
    async fn remove_keyframe_deletes_and_rejects_missing_or_unknown_clip() {
        let server = text_clip_with_effect_server();
        server
            .add_keyframe(Parameters(
                serde_json::from_value(
                    json!({"id": 1, "target": "opacity", "time_ms": 500.0, "value": 0.5}),
                )
                .unwrap(),
            ))
            .await
            .unwrap();

        let error = server
            .remove_keyframe(Parameters(
                serde_json::from_value(json!({"id": 1, "target": "opacity", "time_ms": 750.0}))
                    .unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(error.message.contains("no keyframe"), "{}", error.message);
        let error = server
            .remove_keyframe(Parameters(
                serde_json::from_value(json!({"id": 9, "target": "opacity", "time_ms": 500.0}))
                    .unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(
            error.message.contains("clip not found"),
            "{}",
            error.message
        );
        // The failing calls must not have touched the project.
        assert_eq!(
            find_clip(
                &server.backend.lock().await.project_get().unwrap().project,
                ClipId(1)
            )
            .unwrap()
            .animations
            .len(),
            1
        );

        server
            .remove_keyframe(Parameters(
                serde_json::from_value(json!({"id": 1, "target": "opacity", "time_ms": 500.0}))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(
            find_clip(
                &server.backend.lock().await.project_get().unwrap().project,
                ClipId(1)
            )
            .unwrap()
            .animations
            .len(),
            0
        );
        assert!(server.backend.lock().await.history_undo().unwrap());
        assert_eq!(
            find_clip(
                &server.backend.lock().await.project_get().unwrap().project,
                ClipId(1)
            )
            .unwrap()
            .animations
            .len(),
            1
        );
    }

    #[tokio::test]
    async fn move_keyframe_moves_and_rejects_missing_occupied_and_equal_times() {
        async fn x_key_times(server: &McpServer) -> Vec<Time> {
            let project = server.backend.lock().await.project_get().unwrap().project;
            let clip = find_clip(&project, ClipId(1)).unwrap();
            let animation = clip
                .animations
                .iter()
                .find(|a| a.target == Target::Transform(TransformProperty::X))
                .unwrap();
            animation.keys.keys().keys().copied().collect()
        }

        let server = text_clip_with_effect_server();
        for time_ms in [0.0, 1000.0] {
            server
                .add_keyframe(Parameters(
                    serde_json::from_value(
                        json!({"id": 1, "target": "x", "time_ms": time_ms, "value": 10.0}),
                    )
                    .unwrap(),
                ))
                .await
                .unwrap();
        }
        assert_eq!(
            x_key_times(&server).await,
            vec![Time(0), Time(TICKS_PER_SECOND)]
        );

        for (arguments, expected) in [
            (
                json!({"id": 1, "target": "x", "from_ms": 0.0, "to_ms": 1000.0}),
                "already has a keyframe",
            ),
            (
                json!({"id": 1, "target": "x", "from_ms": 500.0, "to_ms": 2000.0}),
                "no keyframe",
            ),
            (
                json!({"id": 1, "target": "x", "from_ms": 0.0, "to_ms": 0.0}),
                "must differ",
            ),
        ] {
            let error = server
                .move_keyframe(Parameters(serde_json::from_value(arguments).unwrap()))
                .await
                .unwrap_err();
            assert!(error.message.contains(expected), "{}", error.message);
            assert_eq!(
                x_key_times(&server).await,
                vec![Time(0), Time(TICKS_PER_SECOND)],
                "a rejected move must not change the keyframes"
            );
        }

        server
            .move_keyframe(Parameters(
                serde_json::from_value(
                    json!({"id": 1, "target": "x", "from_ms": 1000.0, "to_ms": 500.0}),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(
            x_key_times(&server).await,
            vec![Time(0), Time(TICKS_PER_SECOND / 2)],
            "the keyframe landed at 500 ms"
        );
    }

    #[tokio::test]
    async fn move_clip_moves_time_and_track_and_rejects_bad_input() {
        let server = text_clip_with_effect_server();
        server
            .backend
            .lock()
            .await
            .command_apply(Command::AddTrack {
                track: Track::new(TrackId(2), "Extras"),
                index: 1,
            })
            .unwrap();

        for (arguments, expected) in [
            (json!({"clip_id": 1}), "time_ms"),
            (json!({"clip_id": 42, "time_ms": 1000.0}), "clip not found"),
            (
                json!({"clip_id": 1, "track": 7, "time_ms": 1000.0}),
                "track 7 not found",
            ),
            (
                json!({"clip_id": 1, "track": "text", "time_ms": 1000.0}),
                "numeric track id",
            ),
        ] {
            let error = server
                .move_clip(Parameters(serde_json::from_value(arguments).unwrap()))
                .await
                .unwrap_err();
            assert!(error.message.contains(expected), "{}", error.message);
        }

        server
            .move_clip(Parameters(
                serde_json::from_value(json!({"clip_id": 1, "track": 2, "time_ms": 1000.0}))
                    .unwrap(),
            ))
            .await
            .unwrap();
        let project = server.backend.lock().await.project_get().unwrap().project;
        let clip = find_clip(&project, ClipId(1)).unwrap();
        assert_eq!(clip.range.start, Time(TICKS_PER_SECOND));
        assert_eq!(clip.range.end, Time(3 * TICKS_PER_SECOND));
        let track_clips = |project: &Project, id: u64| {
            project
                .tracks()
                .iter()
                .find(|t| t.id() == TrackId(id))
                .unwrap()
                .clips()
                .contains_key(&ClipId(1))
        };
        assert!(track_clips(&project, 2));
        assert!(!track_clips(&project, 1));
    }

    #[tokio::test]
    async fn merge_clips_joins_a_split_pair_and_rejects_non_adjacent() {
        let server = text_clip_with_effect_server();
        server
            .backend
            .lock()
            .await
            .command_apply(Command::SplitAt {
                times: vec![Time(TICKS_PER_SECOND)],
            })
            .unwrap();
        assert_eq!(
            clip_count(&server.backend.lock().await.project_get().unwrap().project),
            2
        );

        // The reversed order is not adjacent: clip 2 ends after clip 1 starts.
        let error = server
            .merge_clips(Parameters(
                serde_json::from_value(json!({"left_clip_id": 2, "right_clip_id": 1})).unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(error.message.contains("exactly where"), "{}", error.message);
        let error = server
            .merge_clips(Parameters(
                serde_json::from_value(json!({"left_clip_id": 1, "right_clip_id": 99})).unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(
            error.message.contains("right clip 99 not found"),
            "{}",
            error.message
        );
        assert_eq!(
            clip_count(&server.backend.lock().await.project_get().unwrap().project),
            2
        );

        server
            .merge_clips(Parameters(
                serde_json::from_value(json!({"left_clip_id": 1, "right_clip_id": 2})).unwrap(),
            ))
            .await
            .unwrap();
        let project = server.backend.lock().await.project_get().unwrap().project;
        assert_eq!(clip_count(&project), 1);
        let clip = find_clip(&project, ClipId(1)).unwrap();
        assert_eq!(clip.range.start, Time(0));
        assert_eq!(clip.range.end, Time(2 * TICKS_PER_SECOND));
        assert!(find_clip(&project, ClipId(2)).is_none());
    }

    #[tokio::test]
    async fn set_clip_link_sets_unlinks_and_rejects_unknown_clip() {
        let server = text_clip_with_effect_server();
        let error = server
            .set_clip_link(Parameters(
                serde_json::from_value(json!({"id": 7, "group": 2})).unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(
            error.message.contains("clip not found"),
            "{}",
            error.message
        );

        server
            .set_clip_link(Parameters(
                serde_json::from_value(json!({"id": 1, "group": 2})).unwrap(),
            ))
            .await
            .unwrap();
        let project = server.backend.lock().await.project_get().unwrap().project;
        assert_eq!(
            find_clip(&project, ClipId(1)).unwrap().link_group,
            Some(ClipId(2))
        );

        server
            .set_clip_link(Parameters(
                serde_json::from_value(json!({"id": 1, "group": null})).unwrap(),
            ))
            .await
            .unwrap();
        let project = server.backend.lock().await.project_get().unwrap().project;
        assert_eq!(find_clip(&project, ClipId(1)).unwrap().link_group, None);
    }

    #[tokio::test]
    async fn open_project_loads_an_existing_file_and_rejects_missing_paths() {
        let server = McpServer::new(Box::new(HeadlessHandler::new()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project.json");
        animathio_format::write_json(
            std::fs::File::create(&path).unwrap(),
            &animathio_core::Project::default(),
        )
        .unwrap();

        let error = server
            .open_project(Parameters(
                serde_json::from_value(json!({"path": dir.path().join("missing.amio")})).unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(error.message.contains("missing.amio"), "{}", error.message);

        let opened = server
            .open_project(Parameters(
                serde_json::from_value(json!({"path": path})).unwrap(),
            ))
            .await
            .unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&opened.content[0].as_text().unwrap().text).unwrap();
        assert!(
            parsed["path"]
                .as_str()
                .is_some_and(|path| path.ends_with("project.json")),
            "{parsed}"
        );
        assert_eq!(parsed["tracks"], 0);
    }

    #[tokio::test]
    async fn set_selection_validates_clips_and_primary() {
        async fn select_clip_1(server: &McpServer) -> serde_json::Value {
            let res = server
                .set_selection(Parameters(
                    serde_json::from_value(json!({"clips": [1], "primary": 1})).unwrap(),
                ))
                .await
                .unwrap();
            serde_json::from_str(&res.content[0].as_text().unwrap().text).unwrap()
        }

        let server = text_clip_with_effect_server();
        let error = server
            .set_selection(Parameters(
                serde_json::from_value(json!({"clips": [1, 9]})).unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(
            error.message.contains("clip 9 not found"),
            "{}",
            error.message
        );
        let error = server
            .set_selection(Parameters(
                serde_json::from_value(json!({"clips": [1], "primary": 2})).unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(error.message.contains("primary"), "{}", error.message);

        let selected = select_clip_1(&server).await;
        assert_eq!(selected["selected"], 1);
        assert_eq!(selected["primary"], 1);
    }

    #[tokio::test]
    async fn render_status_needs_an_editor_and_wait_validates_the_timeout() {
        let server = McpServer::new(Box::new(HeadlessHandler::new()));
        let error = server.render_status().await.unwrap_err();
        assert!(error.message.contains("GUI editor"), "{}", error.message);
        let error = server
            .render_wait_presented(Parameters(
                serde_json::from_value(json!({"timeout_ms": 0})).unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(error.message.contains("timeout_ms"), "{}", error.message);
        let error = server
            .render_wait_presented(Parameters(
                serde_json::from_value(json!({"timeout_ms": 121_000})).unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(error.message.contains("timeout_ms"), "{}", error.message);
        // Valid arguments still reach the backend, which reports the same limitation.
        let error = server
            .render_wait_presented(Parameters(serde_json::from_value(json!({})).unwrap()))
            .await
            .unwrap_err();
        assert!(error.message.contains("GUI editor"), "{}", error.message);
    }

    #[tokio::test]
    async fn export_video_validates_range_fps_and_crf_without_writing() {
        let server = McpServer::new(Box::new(HeadlessHandler::new()));
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.mp4");
        for (arguments, expected) in [
            (
                json!({"path": &output, "from_ms": 500.0, "to_ms": 500.0}),
                "to_ms must be greater than from_ms",
            ),
            (json!({"path": &output, "from_ms": -5.0}), "nonnegative"),
            (json!({"path": &output, "to_ms": -1.0}), "nonnegative"),
            (json!({"path": &output, "crf": 99.0}), "crf"),
            (json!({"path": &output, "fps": 0}), "frame rate"),
        ] {
            let error = server
                .export_video(Parameters(serde_json::from_value(arguments).unwrap()))
                .await
                .unwrap_err();
            assert!(error.message.contains(expected), "{}", error.message);
        }
        assert!(
            !output.exists(),
            "invalid export arguments must not create the output"
        );
    }

    #[tokio::test]
    async fn render_frame_rejects_non_png_existing_and_oversized_output() {
        let server = McpServer::new(Box::new(HeadlessHandler::new()));
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("profile");
        std::fs::write(&victim, b"keep").unwrap();
        let render = |args: serde_json::Value| {
            server.render_frame(Parameters(serde_json::from_value(args).unwrap()))
        };
        assert!(
            render(
                json!({"frame": 0, "width": 8, "height": 8, "output": victim, "overwrite": true})
            )
            .await
            .is_err()
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");

        let png = dir.path().join("frame.png");
        std::fs::write(&png, b"old").unwrap();
        assert!(
            render(json!({"frame": 0, "width": 8, "height": 8, "output": png}))
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&png).unwrap(), b"old");
        render(json!({"frame": 0, "width": 8, "height": 8, "output": png, "overwrite": true}))
            .await
            .unwrap();
        assert_eq!(&std::fs::read(&png).unwrap()[..4], b"\x89PNG");

        let error = render(json!({"frame": 0, "width": 4096, "height": 4096}))
            .await
            .unwrap_err();
        assert!(error.message.contains("output"), "{}", error.message);
    }

    #[tokio::test]
    async fn render_frame_returns_json_and_inline_png_image() {
        let server = McpServer::new(Box::new(HeadlessHandler::new()));
        let res = server
            .render_frame(Parameters(
                serde_json::from_value(json!({"frame": 0, "width": 32, "height": 18})).unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(res.content.len(), 2);
        let text = res.content[0].as_text().unwrap().text.as_str();
        let json: serde_json::Value = serde_json::from_str(text).unwrap();
        let image = res.content[1]
            .as_image()
            .expect("expected inline PNG image");
        assert_eq!(image.mime_type, "image/png");
        assert!(json.get("base64").is_none(), "{json}");
        assert_eq!(json["size"], json!([32, 18]));
        assert_ne!(image.data, "");
    }
}

#[cfg(test)]
mod effect_track_transition_tests {
    use super::*;

    fn args<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> Parameters<T> {
        Parameters(serde_json::from_value(value).unwrap())
    }

    async fn project(server: &McpServer) -> Project {
        server.backend.lock().await.project_get().unwrap().project
    }

    async fn undo(server: &McpServer) {
        assert!(server.backend.lock().await.history_undo().unwrap());
    }

    fn text_clip(id: u64, start: i64, end: i64) -> Clip {
        Clip::new(
            ClipId(id),
            animathio_plugin_api::sources::text("hi".into(), 0.05, [255, 255, 255, 255]),
            TimeRange::new(Time(start), Time(end)).unwrap(),
        )
    }

    /// Track 1 holds adjacent clips 1 `[0s, 1s)` and 2 `[1s, 2s)` with a 200 ms dissolve
    /// (transition 0) between them, pixel effects 7 (grayscale) and 8 (blur) on clip 1, and
    /// track audio effects 1 and 2; track 2 is empty.
    fn server() -> McpServer {
        let second = TICKS_PER_SECOND;
        let mut backend = HeadlessHandler::new();
        let audio = |id: u64, effect: &str| Command::AddAudioEffect {
            chain: AudioChain::Track(TrackId(1)),
            index: usize::try_from(id - 1).unwrap(),
            effect: EffectInstance::new(
                EffectId(id),
                "org.animathio.audio-basic",
                effect,
                std::collections::BTreeMap::new(),
            ),
        };
        backend
            .command_apply(Command::Batch {
                commands: vec![
                    Command::AddTrack {
                        track: Track::new(TrackId(1), "Video"),
                        index: 0,
                    },
                    Command::AddTrack {
                        track: Track::new(TrackId(2), "Empty"),
                        index: 1,
                    },
                    Command::AddClip {
                        track: TrackId(1),
                        clip: text_clip(1, 0, second),
                    },
                    Command::AddClip {
                        track: TrackId(1),
                        clip: text_clip(2, second, 2 * second),
                    },
                    Command::AddEffect {
                        id: ClipId(1),
                        index: 0,
                        effect: EffectInstance::new(
                            EffectId(7),
                            "org.animathio.effects-basic",
                            "grayscale",
                            std::collections::BTreeMap::from([("amount".to_owned(), 0.5)]),
                        ),
                    },
                    Command::AddEffect {
                        id: ClipId(1),
                        index: 1,
                        effect: EffectInstance::new(
                            EffectId(8),
                            "org.animathio.effects-basic",
                            "blur",
                            std::collections::BTreeMap::from([("radius".to_owned(), 0.1)]),
                        ),
                    },
                    audio(1, "gain"),
                    audio(2, "compressor"),
                    Command::AddTransition {
                        track: TrackId(1),
                        transition: Transition {
                            id: TransitionId(0),
                            kind: TransitionKind::CrossDissolve,
                            duration: Time(second / 5),
                            from: ClipId(1),
                            to: ClipId(2),
                        },
                    },
                ],
            })
            .unwrap();
        McpServer::new(Box::new(backend))
    }

    fn effect_ids(project: &Project) -> Vec<u64> {
        find_clip(project, ClipId(1))
            .unwrap()
            .effects
            .iter()
            .map(|e| e.id.0)
            .collect()
    }

    fn audio_ids(project: &Project) -> Vec<u64> {
        project.tracks()[0]
            .audio_effects()
            .iter()
            .map(|e| e.id.0)
            .collect()
    }

    #[tokio::test]
    async fn pixel_effects_remove_move_and_update_with_undo() {
        let server = server();
        let before = project(&server).await;

        server
            .move_effect(args(json!({"id": 1, "effect_id": 8, "index": 0})))
            .await
            .unwrap();
        assert_eq!(effect_ids(&project(&server).await), [8, 7]);
        undo(&server).await;
        assert_eq!(project(&server).await, before);

        server
            .update_effect(args(json!({
                "id": "1", "effect_id": 7, "params": {"amount": 0.25}, "bypass": true
            })))
            .await
            .unwrap();
        let after = project(&server).await;
        let effect = &find_clip(&after, ClipId(1)).unwrap().effects[0];
        assert_eq!(effect.params.get("amount").copied(), Some(0.25));
        assert!(effect.bypass);
        // Parameters and bypass are one undo step.
        undo(&server).await;
        assert_eq!(project(&server).await, before);

        server
            .update_effect(args(
                json!({"id": 1, "effect_id": 7, "params": {"amount": null}}),
            ))
            .await
            .unwrap();
        let after = project(&server).await;
        assert!(
            !find_clip(&after, ClipId(1)).unwrap().effects[0]
                .params
                .contains_key("amount")
        );
        undo(&server).await;

        server
            .remove_effect(args(json!({"id": 1, "effect_id": 7})))
            .await
            .unwrap();
        assert_eq!(effect_ids(&project(&server).await), [8]);
        undo(&server).await;
        assert_eq!(project(&server).await, before);
    }

    #[tokio::test]
    async fn pixel_effect_tools_reject_bad_ids_and_indices() {
        let server = server();
        let before = project(&server).await;
        for (tool, value) in [
            ("remove", json!({"id": 99, "effect_id": 7})),
            ("remove", json!({"id": 1, "effect_id": 99})),
            ("remove", json!({"id": "x", "effect_id": 7})),
            ("move", json!({"id": 1, "effect_id": 7, "index": 2})),
            ("move", json!({"id": 1, "effect_id": 7, "index": 0})),
            ("move", json!({"id": 1, "effect_id": 99, "index": 1})),
            ("update", json!({"id": 1, "effect_id": 7})),
            ("update", json!({"id": 1, "effect_id": 99, "bypass": true})),
            ("update", json!({"id": 99, "effect_id": 7, "bypass": true})),
        ] {
            let result = match tool {
                "remove" => server.remove_effect(args(value.clone())).await,
                "move" => server.move_effect(args(value.clone())).await,
                _ => server.update_effect(args(value.clone())).await,
            };
            assert!(result.is_err(), "{tool} {value} should fail");
        }
        assert_eq!(project(&server).await, before);
    }

    #[tokio::test]
    async fn audio_effects_remove_move_and_update_on_a_track_chain() {
        let server = server();
        let before = project(&server).await;

        server
            .move_audio_effect(args(json!({"track": 1, "effect_id": 2, "index": 0})))
            .await
            .unwrap();
        assert_eq!(audio_ids(&project(&server).await), [2, 1]);
        undo(&server).await;

        server
            .update_audio_effect(args(json!({
                "track": "1", "effect_id": 1, "params": {"gain_db": -6.0}, "bypass": true
            })))
            .await
            .unwrap();
        let after = project(&server).await;
        let effect = &after.tracks()[0].audio_effects()[0];
        assert_eq!(effect.params.get("gain_db").copied(), Some(-6.0));
        assert!(effect.bypass);
        undo(&server).await;
        assert_eq!(project(&server).await, before);

        let removed = server
            .remove_audio_effect(args(json!({"track": 1, "effect_id": 1})))
            .await
            .unwrap();
        let result: serde_json::Value =
            serde_json::from_str(&removed.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(result["chain"], json!({"track_id": 1}));
        assert_eq!(audio_ids(&project(&server).await), [2]);
        undo(&server).await;
        assert_eq!(project(&server).await, before);

        for value in [
            json!({"effect_id": 1}),
            json!({"id": 1, "track": 1, "effect_id": 1}),
            json!({"track": 9, "effect_id": 1}),
            json!({"track": 1, "effect_id": 9}),
            json!({"id": 1, "effect_id": 1}),
        ] {
            assert!(
                server
                    .remove_audio_effect(args(value.clone()))
                    .await
                    .is_err(),
                "{value}"
            );
        }
        assert!(
            server
                .move_audio_effect(args(json!({"track": 1, "effect_id": 1, "index": 5})))
                .await
                .is_err()
        );
        assert!(
            server
                .update_audio_effect(args(json!({"track": 1, "effect_id": 1})))
                .await
                .is_err()
        );
        assert_eq!(project(&server).await, before);
    }

    #[tokio::test]
    async fn tracks_add_rename_move_and_set_state_with_undo() {
        let server = server();
        let before = project(&server).await;

        server
            .add_track(args(json!({"name": "  Titles ", "index": 0})))
            .await
            .unwrap();
        let after = project(&server).await;
        assert_eq!(after.tracks().len(), 3);
        assert_eq!(after.tracks()[0].id(), TrackId(3));
        assert_eq!(after.tracks()[0].name(), "Titles");
        undo(&server).await;

        server.add_track(args(json!({}))).await.unwrap();
        let after = project(&server).await;
        assert_eq!(after.tracks()[2].name(), "Track 3");
        undo(&server).await;

        server
            .rename_track(args(json!({"track": 2, "name": "Music"})))
            .await
            .unwrap();
        assert_eq!(project(&server).await.tracks()[1].name(), "Music");
        undo(&server).await;

        server
            .move_track(args(json!({"track": "2", "index": 0})))
            .await
            .unwrap();
        assert_eq!(project(&server).await.tracks()[0].id(), TrackId(2));
        undo(&server).await;

        server
            .set_track_state(args(json!({
                "track": 1, "muted": true, "solo": true, "locked": true, "gain": 0.5
            })))
            .await
            .unwrap();
        let after = project(&server).await;
        let track = &after.tracks()[0];
        assert!(track.is_muted() && track.is_solo() && track.is_locked());
        assert!((track.gain() - 0.5).abs() < f64::EPSILON);
        // All four flags are one undo step.
        undo(&server).await;
        assert_eq!(project(&server).await, before);

        for (tool, value) in [
            ("add", json!({"index": 3})),
            ("add", json!({"name": " "})),
            ("rename", json!({"track": 1, "name": "  "})),
            ("rename", json!({"track": 9, "name": "x"})),
            ("move", json!({"track": 1, "index": 2})),
            ("move", json!({"track": 1, "index": 0})),
            ("move", json!({"track": 9, "index": 0})),
            ("state", json!({"track": 1})),
            ("state", json!({"track": 1, "gain": -1.0})),
            ("state", json!({"track": 9, "muted": true})),
            ("state", json!({"track": "x", "muted": true})),
        ] {
            let result = match tool {
                "add" => server.add_track(args(value.clone())).await,
                "rename" => server.rename_track(args(value.clone())).await,
                "move" => server.move_track(args(value.clone())).await,
                _ => server.set_track_state(args(value.clone())).await,
            };
            assert!(result.is_err(), "{tool} {value} should fail");
        }
        assert_eq!(project(&server).await, before);
    }

    #[tokio::test]
    async fn remove_track_takes_its_clips_and_undo_restores_them() {
        let server = server();
        let before = project(&server).await;

        server
            .remove_track(args(json!({"track": 1})))
            .await
            .unwrap();
        let after = project(&server).await;
        assert_eq!(after.tracks().len(), 1);
        assert!(find_clip(&after, ClipId(1)).is_none());
        undo(&server).await;
        // Clips, effects, the transition and track audio effects all come back.
        assert_eq!(project(&server).await, before);

        server
            .set_track_state(args(json!({"track": 1, "locked": true})))
            .await
            .unwrap();
        let locked = project(&server).await;
        assert!(
            server
                .remove_track(args(json!({"track": 1})))
                .await
                .is_err()
        );
        assert!(
            server
                .remove_track(args(json!({"track": 9})))
                .await
                .is_err()
        );
        assert_eq!(project(&server).await, locked);
    }

    #[tokio::test]
    async fn transitions_update_and_remove_with_undo() {
        let server = server();
        let before = project(&server).await;
        let transition = |project: &Project| project.tracks()[0].transitions().first().cloned();

        server
            .update_transition(args(json!({"transition_id": 0, "duration_ms": 400})))
            .await
            .unwrap();
        let after = transition(&project(&server).await).unwrap();
        assert_eq!(after.duration, Time(TICKS_PER_SECOND * 2 / 5));
        assert_eq!(after.kind, TransitionKind::CrossDissolve);
        undo(&server).await;

        server
            .update_transition(args(json!({
                "transition_id": 0, "kind": "wipe", "direction": "top_to_bottom", "duration_ms": 100
            })))
            .await
            .unwrap();
        let after = transition(&project(&server).await).unwrap();
        assert_eq!(after.id, TransitionId(0));
        assert_eq!((after.from, after.to), (ClipId(1), ClipId(2)));
        assert_eq!(
            after.kind,
            TransitionKind::Wipe {
                direction: WipeDirection::TopToBottom
            }
        );
        assert_eq!(after.duration, Time(TICKS_PER_SECOND / 10));

        // `kind: "wipe"` without a direction keeps the current wipe direction.
        server
            .update_transition(args(
                json!({"transition_id": 0, "kind": "wipe", "duration_ms": 200}),
            ))
            .await
            .unwrap();
        let after = transition(&project(&server).await).unwrap();
        assert_eq!(
            after.kind,
            TransitionKind::Wipe {
                direction: WipeDirection::TopToBottom
            }
        );
        assert_eq!(after.duration, Time(TICKS_PER_SECOND / 5));
        assert!(
            server
                .update_transition(args(json!({"transition_id": 0, "kind": "wipe"})))
                .await
                .is_err()
        );

        // A direction alone changes a wipe's direction.
        server
            .update_transition(args(
                json!({"transition_id": 0, "direction": "left_to_right"}),
            ))
            .await
            .unwrap();
        assert_eq!(
            transition(&project(&server).await).unwrap().kind,
            TransitionKind::Wipe {
                direction: WipeDirection::LeftToRight
            }
        );
        // Each update undoes in one step.
        undo(&server).await;
        undo(&server).await;
        undo(&server).await;
        assert_eq!(project(&server).await, before);

        server
            .remove_transition(args(json!({"transition_id": 0})))
            .await
            .unwrap();
        assert!(transition(&project(&server).await).is_none());
        undo(&server).await;
        assert_eq!(project(&server).await, before);

        for value in [
            json!({"transition_id": 0}),
            json!({"transition_id": 9, "duration_ms": 100}),
            json!({"transition_id": 0, "duration_ms": 0}),
            json!({"transition_id": 0, "duration_ms": 200}),
            json!({"transition_id": 0, "kind": "spin"}),
            json!({"transition_id": 0, "direction": "left_to_right"}),
            json!({"transition_id": 0, "kind": "dip_to_black", "direction": "left_to_right"}),
            // Longer than both clips: the core rejects it and nothing changes.
            json!({"transition_id": 0, "duration_ms": 5000}),
        ] {
            assert!(
                server.update_transition(args(value.clone())).await.is_err(),
                "{value}"
            );
        }
        assert!(
            server
                .remove_transition(args(json!({"transition_id": 9})))
                .await
                .is_err()
        );
        assert_eq!(project(&server).await, before);
    }

    #[tokio::test]
    async fn template_tools_reject_bad_input_before_touching_the_library() {
        let server = server();
        for value in [
            json!({"name": "  "}),
            json!({"name": "x", "placeholders": [{"clip": 99}]}),
            json!({"name": "x", "placeholders": [{"clip": "x"}]}),
            json!({"name": "x", "placeholders": [{"clip": 1}, {"clip": 1}]}),
        ] {
            assert!(
                server.save_template(args(value.clone())).await.is_err(),
                "{value}"
            );
        }
        for template in ["math_explainer", "user-xyz", "../etc"] {
            assert!(
                server
                    .delete_template(args(json!({"template": template})))
                    .await
                    .is_err(),
                "{template}"
            );
        }
    }
}
