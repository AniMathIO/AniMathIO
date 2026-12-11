use animathio_core::AssetMap;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use animathio_audio::{AudioPool, Pcm, Speed, SymphoniaSource, Waveform};
use animathio_control::{
    AssetInfo, Call, ControlError, ProjectState, media_type_of, read_bounded,
    read_bounded_canonical, timeline_of, validate_existing_file, validate_output_file,
};
use animathio_core::{
    Asset, AssetId, AudioChain, Clip, ClipId, ClipKind, Command, EffectId, Fit, FrameRate, History,
    Interpolation, MarkerId, Project, Rounding, Scene, TICKS_PER_SECOND, Target, Time, TimeRange,
    Track, TrackId, Transform, TransformProperty, evaluate,
};
use animathio_plugin_api::PluginKind;
use animathio_plugin_host::{PluginDirectory, PluginHost};
use gpui::{prelude::*, *};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{ActiveTheme, Selectable, Sizable};
use serde_json::{Value, json};

use crate::clipboard::Clipboard;
use crate::control::ControlRuntime;
use crate::editing::{self, InOut, Shuttle, Tool};
use crate::editor_env::{EditorEnv, PluginSource};
use crate::fades::{self, FadeEdge};
use crate::icons::{self, IconName};
use crate::inspector::{self, ParamModel, PluginDescriptor};
use crate::layout::DockLayout;
use crate::playback::{Clock, PlaybackEffects, due_frame};
use crate::render_worker::{RenderRequest, RenderWorker};
use crate::ripple::{self, RippleScope};
use crate::selection;
use crate::timecode;
use crate::timeline::{self, TimelineLayout, TrimEdge};

pub(crate) mod actions;
mod animations;
mod assist;
mod audio_effects;
mod autocut;
mod caption_styles;
mod clip_ops;
mod color_edit;
mod commands;
mod community_plugins;
mod control_bridge;
mod dialogs;
mod ducking;
mod export_panel;
mod fields;
mod inspector_units;
mod inspector_view;
mod markers;
mod math;
mod media_pool;
mod menus;
mod panes;
mod playback_glue;
mod plugin_retry;
mod preview_cache;
mod project_io;
mod quick_edit;
mod recording;
mod reframe;
mod retime;
mod scenes;
mod start_screen;
mod subtitles;
mod support;
mod templates;
mod timeline_thumbnails;
mod timeline_view;
mod titles;
mod tool_panel;
mod transport;
mod typeset_checks;
#[cfg(test)]
mod ui_tests;
mod update_check;
mod video_effects;
mod viewer;
mod workspace;

use dialogs::ReplaceProject;
use support::*;
pub(crate) use support::{
    color_from_json, load_plugins, point_from_json, read_project_with_recovery,
};

/// A marker-name line and a tick-number line, with room between them at either density.
fn ruler_height() -> f32 {
    34. * crate::style::ui_scale()
}
fn track_header_width() -> f32 {
    240. * crate::style::ui_scale()
}
const MAX_RECENT: usize = 10;
const DEFAULT_MEDIA_TICKS: i64 = TICKS_PER_SECOND * 2;
/// Peaks kept per decoded audio asset for timeline waveforms.
const WAVEFORM_BUCKETS: usize = 4096;
/// Distance of a fade handle's centre from its clip edge and top, in pixels.
const FADE_HANDLE_INSET: f32 = 7.0;

/// Viewport benchmark: warm up for two seconds, then scrub to a deterministic
/// random tick at a 60 Hz request cadence for ten seconds and report the p50/p95
/// cadence of delivered frames before quitting.
const BENCH_WARMUP: Duration = Duration::from_secs(2);
const BENCH_DURATION: Duration = Duration::from_secs(10);
const BENCH_SIZE: (u32, u32) = (1920, 1080);

/// State for the `--bench-viewport` flag. It drives the render worker with a
/// deterministic xorshift sequence and measures the cadence of frames that make
/// it through the full presentation path (worker render → BGRA → `RenderImage`
/// upload → draw).
struct ViewportBench {
    rng: u64,
    warmup_started: Instant,
    active_start: Option<Instant>,
    last_delivery: Option<Instant>,
    next_request: Option<Instant>,
    cadence_ms: Vec<f64>,
    done: bool,
}

impl ViewportBench {
    fn new() -> Self {
        Self {
            rng: 0x9e37_79b9_7f4a_7c15,
            warmup_started: Instant::now(),
            active_start: None,
            last_delivery: None,
            next_request: None,
            cadence_ms: Vec::new(),
            done: false,
        }
    }

    /// Deterministic xorshift64* tick in `[0, duration_ticks)`.
    fn next_tick(&mut self, duration_ticks: i64) -> i64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        let span = duration_ticks.max(1) as u64;
        i64::try_from(x % span).expect("tick modulus fits in i64")
    }
}

/// Return the value at the nearest-rank percentile `p` (in `[0, 1]`).
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

/// A project loaded from disk together with its asset bytes and the autosave
/// recovery flag.
type LoadedProject = (Project, AssetMap, bool);

/// A context-menu action on one clip.
type ClipAction = fn(&mut Editor, ClipId, &mut Context<Editor>);

/// Tabs in the left media-pool panel.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeftTab {
    Media,
    Elements,
    Titles,
    Effects,
    Plugins,
}
impl LeftTab {
    const ALL: [Self; 5] = [
        Self::Media,
        Self::Elements,
        Self::Titles,
        Self::Effects,
        Self::Plugins,
    ];
    const fn label(self) -> &'static str {
        match self {
            Self::Media => "Media",
            Self::Elements => "Elements",
            Self::Titles => "Titles",
            Self::Effects => "Effects",
            Self::Plugins => "Plugins",
        }
    }
}

/// Viewer zoom modes for the preview image.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewerFit {
    Contain,
    Fill,
    Actual,
}

/// Dockable panel sides, mirroring [`DockLayout`] flags.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PanelSide {
    Left,
    Right,
    Bottom,
}

/// An editable value on the selected clip: a transform component or a named
/// numeric parameter.
#[derive(Clone, PartialEq)]
enum Field {
    Transform(TransformProperty),
    Param(String),
}

/// Where a typed edit commits once the user presses Enter.
#[derive(Clone, PartialEq)]
enum InputTarget {
    /// Builtin transform/param numeric field.
    Field {
        id: ClipId,
        field: Field,
    },
    /// Numeric parameter of one of a clip's video effects.
    VideoEffectParam {
        id: ClipId,
        effect: EffectId,
        name: String,
    },
    /// Numeric parameter of one of a clip's audio effects.
    AudioEffectParam {
        chain: AudioChain,
        effect: EffectId,
        name: String,
    },
    /// Plugin numeric parameter.
    PluginNumber {
        id: ClipId,
        name: String,
    },
    /// Plugin string parameter.
    PluginText {
        id: ClipId,
        name: String,
    },
    /// One axis of a plugin point parameter.
    PluginPoint {
        id: ClipId,
        name: String,
        axis: usize,
    },
    Timecode,
    /// A transform/parameter field applied to every clip of the selection it
    /// was created for (not whatever is selected when it commits on blur).
    SelectionField {
        field: Field,
        ids: BTreeSet<ClipId>,
    },
}

impl InputTarget {
    fn is_numeric(&self) -> bool {
        matches!(
            self,
            Self::Field { .. }
                | Self::SelectionField { .. }
                | Self::PluginNumber { .. }
                | Self::PluginPoint { .. }
                | Self::AudioEffectParam { .. }
                | Self::VideoEffectParam { .. }
        )
    }
}

struct ClipDrag {
    /// Every dragged clip (the whole selection, or just `clip_id`).
    members: BTreeSet<ClipId>,
    origin_track: TrackId,
    target_track: TrackId,
    origin_start: Time,
    /// Start of the earliest member, so the group stops at time zero together.
    group_start: i64,
    /// First and last track row occupied by members.
    rows: (usize, usize),
    /// Track rows the group has moved, already clamped to the stack.
    row_delta: isize,
    grab_offset: i64,
    current_start: Time,
    /// A plain click on a member of a multi-selection keeps the selection for the
    /// drag; releasing without moving collapses it onto this clip.
    collapse_to: Option<ClipId>,
}

/// Rubber-band selection on empty track space.
struct MarqueeDrag {
    /// Press point: x in content pixels (scroll-independent), y canvas-relative.
    origin: (f32, f32),
    /// Pointer, canvas-relative.
    current: (f32, f32),
    /// Selection the band extends (empty unless Shift/Ctrl was held).
    base: BTreeSet<ClipId>,
    /// The pointer left the click tolerance, so this is a band, not a click.
    moved: bool,
}

/// An inline track-name edit in the header.
struct TrackRename {
    id: TrackId,
    input: Entity<gpui_component::input::InputState>,
    _subscription: Subscription,
}

/// A track header being dragged to reorder tracks.
#[derive(Clone)]
struct TrackDrag {
    id: TrackId,
    name: SharedString,
}

impl Render for TrackDrag {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .rounded_sm()
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().ring)
            .text_color(cx.theme().foreground)
            .child(self.name.clone())
    }
}

struct KeyframeDrag {
    clip_id: ClipId,
    target: Target,
    clip_start: Time,
    origin: Time,
    current: Time,
}

#[derive(Clone, Debug, PartialEq)]
struct KeyframeSelection {
    clip_id: ClipId,
    target: Target,
    time: Time,
}

struct TrimDrag {
    tool: Tool,
    pointer_origin: Time,
    clip_id: ClipId,
    edge: TrimEdge,
    origin_start: Time,
    origin_end: Time,
    origin_source_offset: Time,
    current: Time,
    ripple: bool,
}

/// Dragging a ruler marker; `current` is the (snapped) time under the pointer.
struct MarkerDrag {
    id: MarkerId,
    origin: Time,
    current: Time,
    /// Every marker that moves with the dragged one (the whole marker selection).
    members: BTreeSet<MarkerId>,
}

/// A marker as painted on the ruler (with any drag already applied).
struct MarkerPaint {
    time: Time,
    end: Option<Time>,
    color: Hsla,
    name: String,
    selected: bool,
}

/// Dragging a fade handle: `current` is the fade length in ticks.
struct FadeDrag {
    clip_id: ClipId,
    edge: FadeEdge,
    current: i64,
}

/// Dragging a speed-ramp key of the selected clip: `time` is clip-local ticks and
/// `speed` the value under the pointer; the release applies one `SetClipSpeed`.
struct RampDrag {
    clip_id: ClipId,
    index: usize,
    time: Time,
    speed: animathio_core::ClipSpeed,
    lane: crate::speed_ramp::Lane,
}

enum TimelineGesture {
    Pan { x: f32, scroll: f32 },
    Overview,
    Scrub,
    Drag(ClipDrag),
    Trim(TrimDrag),
    Fade(FadeDrag),
    Ramp(RampDrag),
    Marquee(MarqueeDrag),
    Marker(MarkerDrag),
}

/// A right-click context menu target on the timeline.
#[derive(Clone, PartialEq)]
enum ContextMenu {
    Clip { id: ClipId },
    Track { id: TrackId },
    Keyframe(KeyframeSelection),
}

/// An item being dragged from the media pool onto the timeline.
#[derive(Clone, PartialEq)]
enum PoolDrag {
    Math(animathio_control::MathObjectKind),
    Title(String),
    Asset(AssetId),
    Plugin(String),
    /// A plugin effect, by plugin id and effect id.
    Effect {
        plugin: String,
        effect: String,
    },
}

struct KeyframePaint {
    time: Time,
    selected: bool,
}

/// One per-property keyframe row of an expanded clip: the property's name and its keys.
struct KeyframeRowPaint {
    label: SharedString,
    keys: Vec<KeyframePaint>,
}

/// A speed-ramp key as painted: timeline position (any drag applied) and speed.
struct RampKeyPaint {
    time: Time,
    speed: animathio_core::ClipSpeed,
    /// The key being dragged.
    active: bool,
    /// A real key with a handle; `false` for a curve vertex interpolated at a clip edge.
    handle: bool,
}

struct ClipPaint {
    id: ClipId,
    time_map: animathio_core::ClipTimeMap,
    effect_warning: bool,
    thumbnail_first: usize,
    row: usize,
    start: Time,
    end: Time,
    selected: bool,
    hovered: bool,
    label: SharedString,
    kind: animathio_core::ClipKind,
    icon: IconName,
    keyframes: Vec<KeyframePaint>,
    /// Per-property keyframe rows, only for the selected clip while expanded.
    keyframe_rows: Vec<KeyframeRowPaint>,
    /// Speed-ramp handles, for the selected clip when it has speed keys.
    ramp_keys: Vec<RampKeyPaint>,
    /// The clip is the one selected clip, so the speed lane (100% guide) is drawn.
    ramp_lane: bool,
    /// Downsampled peaks for audio clips, once the asset is decoded.
    waveform: Option<Arc<Waveform>>,
    thumbnails: Vec<Option<timeline_thumbnails::Thumbnail>>,
    fit: Fit,
    transform: Transform,
    canvas: (u32, u32),
    preview: SharedString,
    source_offset: i64,
    fade_levels: [Vec<f32>; 2],
    fade_in: i64,
    fade_out: i64,
    /// The clip's track is locked.
    locked: bool,
    /// The clip's track is muted or silenced by another track's solo.
    silenced: bool,
}

struct TransitionPaint {
    row: usize,
    range: TimeRange,
}

struct ZoomMotion {
    started: Instant,
    from: (f32, f32),
    to: (f32, f32),
}

struct GainDrag {
    id: TrackId,
    x: f32,
    original: f64,
    current: f64,
}

struct TimelineSnapshot {
    duration: i64,
    rows: usize,
    /// Canvas-relative bottom edge of the expanded per-property panel, when one is painted:
    /// the track content grows to it so a panel below the last track stays visible.
    keyframe_panel_bottom: Option<f32>,
    clips: Vec<ClipPaint>,
    overview: Vec<(usize, TimeRange, Hsla)>,
    transitions: Vec<TransitionPaint>,
    scrubbing: bool,
    waveform_paths: WavePathCache,
    position: Time,
    frame_rate: FrameRate,
    row_height: f32,
    marks: InOut,
    autocuts: Vec<(TimeRange, usize)>,
    markers: Vec<MarkerPaint>,
    snap_line: Option<Time>,
    /// Rubber band in canvas coordinates: `(left, top, right, bottom)`.
    marquee: Option<(f32, f32, f32, f32)>,
    theme: gpui_component::Theme,
}

/// A small on-disk list of recently opened projects, kept in the XDG config dir.
struct RecentFiles {
    paths: Vec<PathBuf>,
    modified: BTreeMap<PathBuf, SystemTime>,
}
impl RecentFiles {
    fn config_path() -> Option<PathBuf> {
        crate::editor_env::config_file("recent.json")
    }
    fn load() -> Self {
        let paths: Vec<PathBuf> = Self::config_path()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let modified = paths
            .iter()
            .filter_map(|path| {
                std::fs::metadata(path)
                    .ok()?
                    .modified()
                    .ok()
                    .map(|time| (path.clone(), time))
            })
            .collect();
        Self { paths, modified }
    }
    fn add(&mut self, path: &Path) {
        self.paths.retain(|existing| existing != path);
        self.paths.insert(0, path.to_path_buf());
        if let Ok(time) = std::fs::metadata(path).and_then(|meta| meta.modified()) {
            self.modified.insert(path.to_path_buf(), time);
        }
        self.paths.truncate(MAX_RECENT);
        self.save();
    }
    fn save(&self) {
        let Some(path) = Self::config_path() else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let Ok(bytes) = serde_json::to_vec_pretty(&self.paths) else {
            return;
        };
        let _ = std::fs::write(path, bytes);
    }
}

pub(crate) struct Editor {
    project: Project,
    history: History,
    assets: Arc<AssetMap>,
    audio_generation: u64,
    /// When a live parameter drag last handed the playback mixer a fresh project snapshot.
    last_live_audio_sync: Option<Instant>,
    save_pending: bool,
    /// Bumped by each project open; a background read applies only if it is still the latest.
    open_generation: u64,
    /// The file, cancellation flag and progress for the latest open.
    opening: Option<project_io::Opening>,
    /// The file a background save is writing.
    save_target: Option<PathBuf>,
    /// The user was told the asset cache is unavailable (once per run).
    cache_notice_shown: bool,
    /// The user was told this project's media is too large to autosave (once per project).
    autosave_skip_noticed: bool,
    pool: AudioPool,
    audio_ids: BTreeSet<AssetId>,
    path: Option<PathBuf>,
    /// An opened/imported canvas stays open even when its last track is removed.
    canvas_chosen: bool,
    /// Bumped whenever the project is replaced (new, open, v1/Manim replace), so
    /// background results started on an older project are discarded.
    project_session: u64,
    clock: Box<dyn Clock>,
    playing: bool,
    position: Time,
    /// The primary selected clip: what the inspector, keyframes and fades act on.
    /// Always a member of [`Editor::selected_ids`] when set.
    selected: Option<ClipId>,
    audio_inspector_track: Option<TrackId>,
    /// Every selected clip; see [`Editor::selected_ids`] for the reconciled view.
    selection: BTreeSet<ClipId>,
    clipboard: Option<Clipboard>,
    ripple_scope: RippleScope,
    /// Whether ripple edits carry timeline markers along (`Stay` turns it off).
    marker_ripple: animathio_core::MarkerRipple,
    /// Markers selected on the ruler (mutually exclusive with the clip selection).
    marker_selection: BTreeSet<MarkerId>,
    /// Probed media durations, so trims and beat sync never read past a source's end.
    source_limits: animathio_control::SourceLimits,
    /// Copied markers, pasted at the playhead.
    marker_clipboard: Option<crate::marker_edit::MarkerBoard>,
    track_rename: Option<TrackRename>,
    selected_field: Option<Field>,
    worker: RenderWorker,
    image: Option<Arc<RenderImage>>,
    preview_cache: preview_cache::PreviewCache,
    pending_cached_frame: Option<(u64, preview_cache::CachedFrame)>,
    request_generation: u64,
    /// Lowest render generation still valid for presentation; bumped on seek/edit/open/backend
    /// changes, while playback advances keep accepting newer completed frames without waiting for
    /// the latest due frame.
    min_valid_generation: u64,
    /// Generation of the image currently stored in `self.image`.
    image_generation: u64,
    wake: crate::wake::WakeSignal,
    /// The preview canvas as a cached child pane; see `editor/panes.rs`.
    viewer_pane: Entity<panes::ViewerPane>,
    /// The timeline as a cached child pane; see `editor/panes.rs`.
    timeline_pane: Entity<panes::TimelinePane>,
    /// Highest request generation whose UI refresh already went through a scoped
    /// pane notify instead of an editor-wide one, so the control wake does not
    /// repeat it editor-wide. Content-only edits set this to the generation they
    /// requested; any other generation change (a seek, a scrub) still notifies.
    ui_refreshed_generation: u64,
    delivered_generation: u64,
    image_requested_at: Option<Instant>,
    presented_generation: u64,
    presented_frames: u64,
    ui_renders: u64,
    last_render_ms: Option<f64>,
    last_e2e_ms: Option<f64>,
    last_present_ms: Option<f64>,
    presented_waiters: Vec<playback_glue::PresentedWaiter>,
    playback_stats: Option<playback_glue::PlaybackCollector>,
    last_requested: Option<Time>,
    /// Ruler origin and width, with the height of the ruler plus the visible track viewport.
    timeline_bounds: Bounds<Pixels>,
    /// Window y of the (scrolled) track canvas's top edge.
    timeline_tracks_top: f32,
    timeline_zoom: f32,
    zoom_motion: Option<ZoomMotion>,
    gain_drag: Option<GainDrag>,
    thumbnails: std::cell::RefCell<timeline_thumbnails::Thumbnails>,
    timeline_scroll: f32,
    gesture: Option<TimelineGesture>,
    plugin_host: Option<PluginHost>,
    playback_effects: PlaybackEffects,
    community: community_plugins::Browser,
    plugins: Vec<PluginDescriptor>,
    tool: Tool,
    marks: InOut,
    shuttle: Shuttle,
    /// Whether K is currently held, so J/L jog at half speed.
    k_held: bool,
    snap_line: Option<Time>,
    preferences: crate::preferences::Preferences,
    /// Persisted "GPU preview" toggle.
    preview: crate::preview_settings::PreviewSettings,
    export_queue: crate::export_queue::ExportQueue,
    export_queue_open: bool,
    /// Scroll position of the export queue panel's job list.
    export_queue_scroll: ScrollHandle,
    /// The automatic-subtitle job, running or finished (see `editor/subtitles.rs`).
    subtitle_job: Option<crate::subtitle_job::SubtitleJob>,
    /// Remembered caption look: used for new subtitles and by the caption inspector.
    caption_look: animathio_control::CaptionStyleParams,
    /// Named user caption presets from the user data directory (lazily loaded).
    caption_presets: Vec<animathio_control::CaptionPreset>,
    caption_presets_loaded: bool,
    subtitle_panel_open: bool,
    autocut_review: Option<autocut::Review>,
    /// The "Record audio" card in the Media library, while open.
    record_panel: Option<recording::RecordPanel>,
    duck_review: Option<ducking::DuckReview>,
    /// The markers and beat-sync panel (see `editor/markers.rs`).
    marker_panel: Option<markers::Panel>,
    scene_panel: Option<scenes::ScenePanel>,
    /// Retired `RenderImage`s (such as closed scene-review cut thumbnails) queued
    /// for `window.drop_image` on the next `pump_results` pass.
    retired_images: Vec<Arc<RenderImage>>,
    reframe_panel: Option<reframe::ReframePanel>,
    /// A queued-export spec waiting for the user to confirm replacing its file.
    pending_export: Option<(crate::export_queue::JobSpec, bool)>,
    last_export_tick: Instant,
    keyframe_drag: Option<KeyframeDrag>,
    selected_keyframe: Option<KeyframeSelection>,
    /// Clips whose per-property keyframe rows are expanded on the timeline. View state
    /// only: never saved with the project.
    expanded_keyframes: BTreeSet<ClipId>,
    error: Option<String>,
    error_sequence: u64,
    last_error: Option<String>,
    focus_handle: FocusHandle,
    control: Option<ControlRuntime>,
    bench: Option<ViewportBench>,
    dirty: bool,
    last_autosave: Instant,
    next_id: u64,
    recent: RecentFiles,
    dock: DockLayout,
    /// The window is shorter than [`COMPACT_WINDOW_HEIGHT`]: the timeline drops its overview strip
    /// and the transport is slimmer.
    compact_height: bool,
    /// The first-run density default was decided (see `apply_density_default`).
    density_decided: bool,
    /// The window height seen on the previous frame while the density is undecided: the default
    /// is only chosen once two consecutive frames agree, so a transient size at window creation
    /// does not lock a track height in.
    density_probe: Option<f32>,
    /// A dock layout file existed at startup, so the user's track height is not overridden.
    dock_persisted: bool,
    left_tab: LeftTab,
    previous_left_tab: LeftTab,
    tab_changed: Instant,
    hovered_preset: Option<usize>,
    previous_hovered_preset: Option<usize>,
    preset_hover_changed: Instant,
    app_menu: Entity<gpui_component::menu::AppMenuBar>,
    menu_signature: String,
    /// The title last handed to the window, so it is only set when it changes.
    window_title: String,
    panel_focus: [FocusHandle; 4],
    /// One focus handle per option of the S/M/L track height control.
    track_height_focus: [FocusHandle; 3],
    timeline_scroll_handle: ScrollHandle,
    /// One scroll handle per Library tab and one for the Inspector, for their scrollbars.
    library_scroll: [ScrollHandle; 5],
    inspector_scroll: ScrollHandle,
    launcher_scroll: ScrollHandle,
    duck_scroll: ScrollHandle,
    pointer_down: bool,
    color_edit: Option<color_edit::ColorEdit>,
    notices: Vec<gpui_component::notification::Notification>,
    loop_playback: bool,
    /// End of the current playback run when it started past the content end (else zero).
    play_limit: Time,
    snapping: bool,
    hovered_clip: Option<ClipId>,
    viewer_fit: ViewerFit,
    viewer_state: viewer::ViewerState,
    effect_warning: Option<String>,
    failed_effect_clips: BTreeSet<ClipId>,
    media_view: media_pool::MediaView,
    title_library: titles::TitleLibrary,
    math_library: math::MathLibrary,
    safe_areas: bool,
    viewer_menu_open: bool,
    closed_sections: BTreeSet<String>,
    /// When the current selection became primary: the Inspector's Quick edit
    /// section flashes for about a second (see `quick_edit::QUICK_EDIT_FLASH_MS`).
    quick_edit_flash: Option<Instant>,
    audio_advanced: BTreeSet<(AudioChain, EffectId)>,
    /// Inspector window lengths for applying In / Out / Emphasis presets.
    preset_durations: animations::PresetDurations,
    /// Preset option choices shared by every preset that declares them (`direction`, ...).
    preset_options: BTreeMap<String, serde_json::Value>,
    context_menu: Option<ContextMenu>,
    context_menu_pos: Option<Point<Pixels>>,
    pool_drag: Option<PoolDrag>,
    /// Window geometry observed so far (see `window_state::BoundsTracker`): the maximized
    /// flag and the last non-maximized bounds, captured continuously so a maximized window
    /// still remembers its normal size at save time.
    window_tracker: crate::window_state::BoundsTracker,
    /// Pending debounced window-state save (see `schedule_window_state_save`).
    window_save_task: Option<Task<()>>,
    pool_drag_pos: Point<Pixels>,
    fields: fields::FieldPool,
    waveforms: std::cell::RefCell<BTreeMap<AssetId, Arc<Waveform>>>,
    waveform_paths: WavePathCache,
    /// Audio output, preview backend, plugins and config directory this editor runs on.
    env: EditorEnv,
}

/// Whether a plugin clip is the kind a `--screenshot-panel=select-<kind>` hook asks for.
/// Ids are matched by their last segment: `org.animathio.shapes` contains "math".
fn plugin_matches_capture_kind(plugin_id: &str, kind: &str) -> bool {
    plugin_id.rsplit('.').next() == Some(kind)
}

impl Editor {
    /// Developer capture hook: use the same handlers as the editor menus.
    pub(crate) fn open_screenshot_panel(
        &mut self,
        panel: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match panel {
            // Select the first clip of a kind (image, audio, video, or the last
            // segment of a plugin id: text, shapes, latex, graph) so inspector captures
            // show a real selection. Audio sits below the visual tracks.
            panel if let Some(kind) = panel.strip_prefix("select-") => {
                let matches_kind = |clip: &animathio_core::Clip| match &clip.kind {
                    animathio_core::ClipKind::Image(_) => kind == "image",
                    animathio_core::ClipKind::Video(_) => kind == "video",
                    animathio_core::ClipKind::Audio(_) => kind == "audio",
                    animathio_core::ClipKind::Plugin { plugin_id, .. } => {
                        plugin_matches_capture_kind(plugin_id, kind)
                    }
                    _ => false,
                };
                let found = self
                    .project
                    .tracks()
                    .iter()
                    .flat_map(|track| track.clips().values())
                    .find(|clip| matches_kind(clip))
                    .map(|clip| clip.id);
                if let Some(id) = found {
                    self.select_only(id, cx);
                    if kind == "audio" {
                        self.timeline_scroll_handle.scroll_to_bottom();
                    }
                } else {
                    self.clear_selection(cx);
                }
            }
            "markers" => self.open_marker_panel(cx),
            "autocut" => {
                let audio = self
                    .project
                    .tracks()
                    .iter()
                    .flat_map(|track| track.clips().values())
                    .find(|clip| matches!(clip.kind, animathio_core::ClipKind::Audio(_)))
                    .map(|clip| clip.id);
                if let Some(id) = audio {
                    self.select_only(id, cx);
                } else {
                    self.clear_selection(cx);
                }
                self.open_autocut(cx);
            }
            // Auto duck with the first audio clip as the voice; the panel suggests the other
            // audio tracks as music and runs its normal analysis.
            "duck" => {
                let audio = self
                    .project
                    .tracks()
                    .iter()
                    .flat_map(|track| track.clips().values())
                    .find(|clip| matches!(clip.kind, animathio_core::ClipKind::Audio(_)))
                    .map(|clip| clip.id);
                if let Some(id) = audio {
                    self.select_only(id, cx);
                } else {
                    self.clear_selection(cx);
                }
                self.open_duck(cx);
                // Audio rows sit below the visual tracks: show them so the shaded spans are seen.
                self.timeline_scroll_handle.scroll_to_bottom();
            }
            // The Library's Plugins tab (Installed), optionally with Browse opened. Browse
            // fetches the index only when the Community plugins switch is already on.
            "plugins" | "plugins-browse" => {
                self.dock.left_open = true;
                self.select_left_tab(LeftTab::Plugins, cx);
                if panel == "plugins-browse" {
                    self.browse_community(cx);
                }
            }
            // The Library's other tabs, for the documentation screenshots.
            "media" | "titles" | "effects" => {
                self.dock.left_open = true;
                self.select_left_tab(
                    match panel {
                        "media" => LeftTab::Media,
                        "titles" => LeftTab::Titles,
                        _ => LeftTab::Effects,
                    },
                    cx,
                );
            }
            // The Library's Elements tab, and the Add math object dialog (Elements > LaTeX).
            // The dialog opens on the next turn, once the window's `Root` hosts the layers.
            "elements" => {
                self.dock.left_open = true;
                self.select_left_tab(LeftTab::Elements, cx);
            }
            // The Media tab's recorder mid-take. It records a scripted tone, never a real input.
            "record" => {
                use animathio_audio::{SyntheticCapture, SyntheticDevice};
                self.env.capture = Arc::new(SyntheticCapture::new(vec![
                    SyntheticDevice::tone("Built-in microphone", 48_000, 1, 600.0, 0.35, 1200),
                    SyntheticDevice::tone("USB microphone", 44_100, 2, 600.0, 0.35, 1100),
                ]));
                self.open_recorder(window, cx);
                self.start_recording(cx);
            }
            "math" => {
                self.dock.left_open = true;
                self.select_left_tab(LeftTab::Elements, cx);
                let editor = cx.entity();
                window.defer(cx, move |window, cx| {
                    editor.update(cx, |editor, cx| {
                        editor.open_math(
                            animathio_control::MathObjectKind::Latex,
                            None,
                            window,
                            cx,
                        );
                    });
                });
            }
            // A Select-tool trim in progress on the top timeline row's clip, so
            // documentation captures show the live trim readout pill in the timeline
            // header with the trimmed clip still in frame.
            "trim-readout" => {
                let visual: Vec<_> = self
                    .project
                    .tracks()
                    .iter()
                    .flat_map(|track| track.clips().values())
                    .filter(|clip| !matches!(clip.kind, ClipKind::Audio(_)))
                    .cloned()
                    .collect();
                if let Some(clip) = visual.last() {
                    self.select_only(clip.id, cx);
                    self.gesture = Some(TimelineGesture::Trim(TrimDrag {
                        tool: Tool::Select,
                        pointer_origin: clip.range.end,
                        clip_id: clip.id,
                        edge: TrimEdge::Right,
                        origin_start: clip.range.start,
                        origin_end: clip.range.end,
                        origin_source_offset: clip.source_offset,
                        current: Time(clip.range.end.0 + TICKS_PER_SECOND / 2),
                        ripple: false,
                    }));
                }
            }
            // A keyframe diamond mid-drag on the top timeline row's clip, so
            // documentation captures show the keyframe-drag readout and the keyframe
            // lane line with the dragged diamond in frame.
            "keyframe-drag" => {
                let animated: Vec<_> = self
                    .project
                    .tracks()
                    .iter()
                    .flat_map(|track| track.clips().values())
                    .filter(|clip| !clip.animations.is_empty())
                    .cloned()
                    .collect();
                if let Some(clip) = animated.last()
                    && let Some((target, first)) = clip.animations.iter().find_map(|animation| {
                        animation
                            .keys
                            .keys()
                            .keys()
                            .next()
                            .map(|time| (animation.target.clone(), *time))
                    })
                {
                    self.select_only(clip.id, cx);
                    self.keyframe_drag = Some(KeyframeDrag {
                        clip_id: clip.id,
                        target,
                        clip_start: clip.range.start,
                        origin: first,
                        current: Time(first.0 + TICKS_PER_SECOND),
                    });
                }
            }
            // The Export, Preferences and Project settings dialogs (opened on the
            // next turn, once the window's `Root` hosts the layers).
            "export" | "preferences" | "settings" => {
                let editor = cx.entity();
                let panel = panel.to_string();
                window.defer(cx, move |window, cx| {
                    editor.update(cx, |editor, cx| match panel.as_str() {
                        "export" => editor.open_export_dialog(window, cx),
                        "preferences" => editor.open_preferences(window, cx),
                        _ => editor.open_settings(window, cx),
                    });
                });
            }
            _ => eprintln!(
                "unknown screenshot panel {panel:?}; expected markers, autocut, duck, plugins, plugins-browse, media, record, titles, effects, elements, math, select-image, select-video, select-audio, select-text, select-shapes, select-latex, select-graph, trim-readout, keyframe-drag, export, preferences or settings"
            ),
        }
    }

    pub(crate) fn new(
        cx: &mut Context<Self>,
        window: &mut Window,
        project: Project,
        assets: AssetMap,
        path: Option<PathBuf>,
        recovered: bool,
        control: Option<ControlRuntime>,
        bench: bool,
    ) -> Self {
        Self::with_env(
            cx,
            window,
            project,
            assets,
            path,
            recovered,
            control,
            bench,
            EditorEnv::production(),
        )
    }

    /// [`Editor::new`] on an explicit [`EditorEnv`] (audio output, preview backend, plugin
    /// source, config directory); tests use a headless one.
    pub(crate) fn with_env(
        cx: &mut Context<Self>,
        window: &mut Window,
        project: Project,
        assets: AssetMap,
        path: Option<PathBuf>,
        recovered: bool,
        control: Option<ControlRuntime>,
        bench: bool,
        env: EditorEnv,
    ) -> Self {
        env.install();
        cx.set_global(assist::AssistBackend(env.assist.clone()));
        let mut pool = AudioPool::default();
        let mut error = None;
        if let Err(message) = load_audio(&mut pool, &project, &assets) {
            error = Some(message);
        }
        let (plugin_host, plugins, plugin_error) = load_plugins();
        if error.is_none() {
            error = plugin_error;
        }
        let playback_effects = PlaybackEffects::new(
            plugin_host
                .as_ref()
                .map(|host| Arc::new(host.audio_effect_processor()) as _),
        );
        let audio_ids = audio_asset_ids(&project);
        let initial_next_id = next_id(&project);
        let clock = env.make_clock(&project, &pool, &playback_effects);
        let wake = control.as_ref().map_or_default(|c| c.wake.clone());
        let worker = match RenderWorker::spawn_with_wake(
            plugin_host.as_ref().map(PluginHost::clone_shared),
            wake.clone(),
        ) {
            Ok(worker) => worker,
            Err(spawn_error) => {
                let message = format!("preview renderer could not start: {spawn_error}");
                error = Some(match error {
                    Some(previous) => format!("{previous}\n{message}"),
                    None => message,
                });
                RenderWorker::disabled()
            }
        };
        let mut preview = crate::preview_settings::PreviewSettings::load();
        if let Some(kind) = env.backend {
            preview.gpu = kind == animathio_render::BackendKind::Gpu;
        }
        worker.set_backend(preview.backend());
        worker.load(Arc::new(assets.clone()));
        let math_library =
            math::MathLibrary::with_host(plugin_host.as_ref().map(PluginHost::clone_shared));
        let canvas_chosen =
            path.is_some() || !project.tracks().is_empty() || !project.assets().is_empty();
        let editor_entity = cx.entity();
        let viewer_pane = cx.new(|cx| panes::ViewerPane::new(editor_entity.clone(), cx));
        let timeline_pane = cx.new(|cx| panes::TimelinePane::new(editor_entity, cx));
        let mut this = Self {
            canvas_chosen,
            project,
            history: History::default(),
            assets: Arc::new(assets),
            audio_generation: 0,
            last_live_audio_sync: None,
            save_pending: false,
            open_generation: 0,
            opening: None,
            save_target: None,
            cache_notice_shown: false,
            autosave_skip_noticed: false,
            pool,
            audio_ids,
            path,
            project_session: 0,
            clock,
            playing: false,
            position: Time(0),
            selected: None,
            audio_inspector_track: None,
            selection: BTreeSet::new(),
            clipboard: None,
            ripple_scope: RippleScope::default(),
            marker_ripple: animathio_core::MarkerRipple::default(),
            marker_selection: BTreeSet::new(),
            source_limits: animathio_control::SourceLimits::new(),
            marker_clipboard: None,
            track_rename: None,
            selected_field: None,
            worker,
            image: None,
            preview_cache: preview_cache::PreviewCache::default(),
            pending_cached_frame: None,
            request_generation: 0,
            min_valid_generation: 0,
            image_generation: 0,
            wake: wake.clone(),
            viewer_pane,
            timeline_pane,
            ui_refreshed_generation: 0,
            delivered_generation: 0,
            image_requested_at: None,
            presented_generation: 0,
            presented_frames: 0,
            ui_renders: 0,
            last_render_ms: None,
            last_e2e_ms: None,
            last_present_ms: None,
            presented_waiters: Vec::new(),
            playback_stats: None,
            last_requested: None,
            timeline_bounds: Bounds::default(),
            timeline_tracks_top: 0.0,
            timeline_zoom: 1.0,
            zoom_motion: None,
            gain_drag: None,
            thumbnails: std::cell::RefCell::default(),
            timeline_scroll: 0.0,
            gesture: None,
            plugin_host,
            playback_effects,
            community: community_plugins::Browser::default(),
            plugins,
            tool: Tool::default(),
            marks: InOut::default(),
            shuttle: Shuttle::default(),
            k_held: false,
            snap_line: None,
            preferences: crate::preferences::Preferences::load(),
            preview,
            export_queue: crate::export_queue::ExportQueue::default(),
            export_queue_open: false,
            export_queue_scroll: ScrollHandle::new(),
            subtitle_job: None,
            caption_look: animathio_control::CaptionStyleParams::default(),
            caption_presets: Vec::new(),
            caption_presets_loaded: false,
            subtitle_panel_open: false,
            autocut_review: None,
            record_panel: None,
            duck_review: None,
            marker_panel: None,
            scene_panel: None,
            retired_images: Vec::new(),
            reframe_panel: None,
            pending_export: None,
            last_export_tick: Instant::now(),
            keyframe_drag: None,
            selected_keyframe: None,
            expanded_keyframes: BTreeSet::new(),
            error,
            error_sequence: 0,
            last_error: None,
            focus_handle: cx.focus_handle(),
            control,
            bench: bench.then(ViewportBench::new),
            dirty: recovered,
            last_autosave: Instant::now(),
            next_id: initial_next_id,
            recent: RecentFiles::load(),
            dock: DockLayout::load(&env),
            compact_height: false,
            density_decided: false,
            density_probe: None,
            dock_persisted: DockLayout::config_path(&env).is_some_and(|path| path.exists()),
            left_tab: LeftTab::Media,
            previous_left_tab: LeftTab::Media,
            tab_changed: Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
            hovered_preset: None,
            previous_hovered_preset: None,
            preset_hover_changed: Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
            app_menu: gpui_component::menu::AppMenuBar::new(cx),
            menu_signature: String::new(),
            window_title: String::new(),
            panel_focus: std::array::from_fn(|_| cx.focus_handle()),
            track_height_focus: std::array::from_fn(|_| cx.focus_handle()),
            timeline_scroll_handle: ScrollHandle::new(),
            library_scroll: std::array::from_fn(|_| ScrollHandle::new()),
            inspector_scroll: ScrollHandle::new(),
            launcher_scroll: ScrollHandle::new(),
            duck_scroll: ScrollHandle::new(),
            pointer_down: false,
            color_edit: None,
            notices: Vec::new(),
            loop_playback: false,
            play_limit: Time(0),
            snapping: true,
            hovered_clip: None,
            viewer_fit: ViewerFit::Contain,
            viewer_state: viewer::ViewerState::default(),
            effect_warning: None,
            failed_effect_clips: BTreeSet::new(),
            media_view: media_pool::MediaView::default(),
            title_library: titles::TitleLibrary::default(),
            math_library,
            safe_areas: false,
            viewer_menu_open: false,
            closed_sections: BTreeSet::new(),
            quick_edit_flash: None,
            audio_advanced: BTreeSet::new(),
            preset_durations: animations::PresetDurations::default(),
            preset_options: BTreeMap::new(),
            context_menu: None,
            context_menu_pos: None,
            pool_drag: None,
            window_tracker: crate::window_state::BoundsTracker::default(),
            window_save_task: None,
            pool_drag_pos: Point::default(),
            fields: fields::FieldPool::default(),
            waveforms: std::cell::RefCell::default(),
            waveform_paths: std::rc::Rc::default(),
            env,
        };
        this.refresh_community_inventory(cx);
        if recovered {
            this.notices
                .push(crate::style::Toast::info("Recovered from autosave"));
        }
        // A project opened at startup already tried the asset cache; say why it is missing.
        if this.path.is_some()
            && let Some(reason) = crate::editor_env::asset_cache_error()
        {
            this.cache_notice_shown = true;
            this.notices.push(crate::style::Toast::info(format!(
                "Image sequences stay in memory (up to 1 GiB each): {reason}"
            )));
        }
        cx.on_focus_out(&this.focus_handle, window, |this, _, _, _| {
            // Root-hosted dialogs/popovers can sit outside the editor's key path.
            this.k_held = false;
        })
        .detach();
        if !bench {
            // Never in viewport benches: deterministic and offline.
            update_check::schedule(this.env.updates, this.preferences.check_updates, cx);
        }
        cx.observe_window_activation(window, |this, window, _| {
            if !window.is_window_active() {
                this.k_held = false;
            }
        })
        .detach();
        this.window_tracker.save_path = this
            .env
            .config_dir
            .as_ref()
            .map(|dir| dir.join(crate::window_state::FILE_NAME));
        this.request_render(Time(0));
        // Remember the window geometry continuously (see `window_state::BoundsTracker`)
        // and save it when the geometry settles: platform quit paths (Cmd+Q, WM session
        // end, `--bench-viewport`) never run the window should-close handler.
        this.window_tracker.observe_window(window, cx);
        cx.observe_window_bounds(window, |this, window, cx| {
            this.window_tracker.observe_window(window, cx);
            this.schedule_window_state_save(cx);
        })
        .detach();
        cx.on_app_quit(|this, _cx| {
            let state = this.window_tracker.state();
            let path = this.window_tracker.save_path.clone();
            async move {
                let result = path
                    .as_ref()
                    .map_or_else(|| state.save(), |path| state.write_to(path));
                if let Err(error) = result {
                    eprintln!("warning: could not save window state on quit: {error}");
                }
            }
        })
        .detach();
        // A window-manager close asks before dropping unsaved work or a live recording.
        let close_view = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            close_view
                .update(cx, |this, cx| {
                    this.window_tracker.observe_window(window, cx);
                    this.window_tracker.persist();
                    if this.dirty || this.take_in_progress() {
                        this.replace_project(ReplaceProject::CloseWindow, window, cx);
                    }
                    !this.dirty && !this.take_in_progress()
                })
                .unwrap_or(true)
        });
        window.focus(
            if this.is_start_screen() {
                &this.focus_handle
            } else {
                &this.panel_focus[0]
            },
            cx,
        );
        // Wake immediately when either the render worker finishes a frame or a control request
        // arrives, avoiding up to 25 ms of idle polling latency on scrubs and edits.
        // We await `wake_signal` inside a `Send` background task so OS worker threads never wake
        // or drop a local `!Send` UI task waker, and skip spawning in headless `TestScheduler`.
        if this.env.immediate_wake {
            let wake_signal = wake;
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    let signal = wake_signal.clone();
                    let woken = cx
                        .background_executor()
                        .spawn(async move { signal.wait().await })
                        .await;
                    if !woken {
                        break;
                    }
                    if this
                        .update_in(cx, |this, window, cx| {
                            let render_changed = this.pump_results(window);
                            let before_gen = this.request_generation;
                            this.drain_control(cx);
                            if render_changed {
                                // A new preview frame only repaints the viewer pane; the
                                // editor-wide refresh stays for playback, where the
                                // transport and timeline follow the playhead anyway.
                                this.notify_viewer(cx);
                                if this.playing {
                                    cx.notify();
                                }
                            }
                            if this.request_generation != before_gen {
                                // A content-only edit already scoped its refresh
                                // (`ui_refreshed_generation`); anything else — a seek, a
                                // scrub, a control-triggered render — refreshes editor-wide
                                // so the timeline playhead and transport move. The scoped
                                // path still wakes the viewer pane: if that edit was applied
                                // by a mid-draw `drain_control`, its pane notify could not
                                // schedule a frame by itself.
                                if this.request_generation != this.ui_refreshed_generation {
                                    cx.notify();
                                } else {
                                    this.notify_viewer(cx);
                                }
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
        }
        // Drain low-frequency background pollers (thumbnails, ink queries, autosave, export).
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
                if this
                    .update_in(cx, |this, window, cx| {
                        if this.thumbnails.borrow_mut().poll() {
                            cx.notify();
                        }
                        if this.pump_results(window) {
                            this.notify_viewer(cx);
                            if this.playing {
                                cx.notify();
                            }
                        }
                        if this.viewer_state.poll_ink_queries() {
                            cx.notify();
                        }
                        if this.fields.poll_typeset() {
                            cx.notify();
                        }
                        this.drain_control(cx);
                        this.expire_presented_waiters();
                        this.pump_subtitle_job(cx);
                        if this.pump_recording(cx) {
                            cx.notify();
                        }
                        if this.clock.has_error() {
                            this.error =
                                Some("Audio playback failed; pause and play to retry".into());
                            cx.notify();
                        }
                        this.autosave_tick(cx);
                        // Background-job progress is redrawn at 4 Hz, including
                        // project opens from the start screen.
                        let export_changed = this.pump_export_queue();
                        let refresh_progress =
                            this.last_export_tick.elapsed() >= Duration::from_millis(250);
                        let refresh_open = refresh_progress && this.open_progress().is_some();
                        let refresh_jobs = refresh_progress
                            && (this.export_queue.is_busy()
                                || this.reframe_panel.as_ref().is_some_and(|p| p.busy)
                                || this.scene_panel.as_ref().is_some_and(|p| p.busy));
                        if refresh_open
                            || (!this.is_start_screen() && (export_changed || refresh_jobs))
                        {
                            this.last_export_tick = Instant::now();
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
        this
    }

    /// Schedule the debounced window-state save (see
    /// [`crate::window_state::SAVE_DEBOUNCE`]): one trailing write after the geometry
    /// stops changing. A pending save reads the freshest tracker state when it fires, so
    /// resize/move bursts collapse into a single write.
    pub(crate) fn schedule_window_state_save(&mut self, cx: &mut Context<Self>) {
        if self.window_save_task.is_some() {
            return;
        }
        self.window_save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(crate::window_state::SAVE_DEBOUNCE)
                .await;
            // The editor may already be gone (window closed before the timer fired);
            // the close/quit paths persist in that case.
            this.update(cx, |this, _cx| {
                this.window_save_task = None;
                this.window_tracker.persist();
            })
            .ok();
        }));
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        self.wake.close();
    }
}

impl Focusable for Editor {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Window height (logical pixels) below which the editor uses its compact density.
pub(crate) const COMPACT_WINDOW_HEIGHT: f32 = 800.;

impl Editor {
    /// Track the window height: short windows hide the timeline overview strip and slim the
    /// transport, and a first run (no saved layout) in one starts with small track rows so more
    /// than a few tracks fit. A saved track height is never overridden.
    fn apply_density(&mut self, window: &Window) {
        let height = f32::from(window.viewport_size().height);
        self.compact_height = height < COMPACT_WINDOW_HEIGHT;
        if !self.density_decided && !self.is_start_screen() {
            if self.density_probe != Some(height) {
                self.density_probe = Some(height);
                window.request_animation_frame();
                return;
            }
            self.density_decided = true;
            if !self.env.adaptive_density {
                return;
            }
            self.dock.track_height = crate::layout::first_run_track_height(
                self.dock.track_height,
                self.compact_height,
                self.dock_persisted,
            );
        }
    }
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ui_renders = self.ui_renders.saturating_add(1);
        self.advance_timeline_zoom(window);
        self.pump_results(window);
        self.drain_control(cx);
        self.expire_presented_waiters();
        if self.bench.is_some() {
            self.bench_tick(window, cx);
        }
        self.pump_export_queue();
        self.flush_notices(window, cx);

        if self.playing {
            self.record_playback_ui_render();
            let duration = animathio_export::duration(&self.project)
                .0
                .max(self.play_limit.0)
                .max(1);
            let range = if self.loop_playback {
                self.marks.range(duration)
            } else {
                None
            }
            .unwrap_or_else(|| TimeRange::new(Time(0), Time(duration)).expect("positive duration"));
            let raw = self.clock.now();
            let (now, stopped) =
                editing::playback_position(raw, range, self.shuttle.0, self.loop_playback);
            if now != raw {
                let _ = self.clock.seek(now);
            }
            if stopped {
                let _ = self.clock.pause();
                self.playing = false;
                self.stop_playback_stats();
                self.shuttle = Shuttle::default();
                self.play_limit = Time(0);
            }
            self.position = now;
            let due = due_frame(&self.project, now);
            if due != self.last_requested
                && let Some(due) = due
            {
                self.request_playback_render(due);
            }
            window.request_animation_frame();
        }

        self.apply_density(window);
        self.refresh_menus(cx);
        let title = self.window_title();
        if self.window_title != title {
            window.set_window_title(&title);
            self.window_title = title;
        }
        let workspace = if self.is_start_screen() {
            self.start_screen(cx)
        } else {
            self.workspace(window, cx)
        };
        let gesture_view = cx.entity().downgrade();
        let mut root = div()
            .child(
                canvas(
                    |_, _, _| {},
                    move |_, (), window, _| {
                        Self::capture_color_gesture(gesture_view.clone(), window);
                    },
                )
                .absolute()
                .size_full(),
            )
            .size_full()
            .relative()
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if this.pool_drag.is_some() {
                    this.pool_drag_pos = event.position;
                    cx.notify();
                }
            }))
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .text_size(cx.theme().font_size)
            .font_family(cx.theme().font_family.clone())
            .key_context("Editor")
            .capture_key_up(cx.listener(|this, event: &KeyUpEvent, _, _| {
                if event.keystroke.key == "k" {
                    this.k_held = false;
                }
            }))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if this.is_start_screen() && event.keystroke.key == "enter" {
                    this.new_project_with_preset(animathio_control::ExportPreset::Youtube1080p, cx);
                    cx.stop_propagation();
                }
            }))
            .child(self.menu_bar(window, cx))
            .child(workspace);
        root = root.child(self.status_line(cx));
        if let Some(panel) = self.export_queue_panel(window, cx) {
            root = root.child(panel);
        }
        if let Some(panel) = self.scene_view(window, cx) {
            root = root.child(panel);
        }
        if let Some(panel) = self.reframe_view(window, cx) {
            root = root.child(panel);
        }
        if let Some(panel) = self.autocut_panel(window, cx) {
            root = root.child(panel);
        }
        if let Some(panel) = self.duck_panel(window, cx) {
            root = root.child(panel);
        }
        if let Some(panel) = self.subtitle_panel(cx) {
            root = root.child(panel);
        }
        if let Some(panel) = self.marker_panel(window, cx) {
            root = root.child(panel);
        }
        if let Some(menu) = self.context_menu_dropdown(window, cx) {
            root = root.child(menu);
        }
        if let Some(ghost) = self.pool_drag_ghost(cx) {
            root = root.child(ghost);
        }
        actions::attach(root, cx)
    }
}

impl Editor {
    pub(crate) fn seed_window_tracker(
        &mut self,
        bounds: gpui::WindowBounds,
        uuid: Option<[u8; 16]>,
    ) {
        let path = self.window_tracker.save_path.take();
        self.window_tracker = crate::window_state::BoundsTracker::seeded(bounds, uuid);
        self.window_tracker.save_path = path;
    }
}

#[cfg(test)]
mod capture_hook_tests {
    use super::plugin_matches_capture_kind as matches;

    #[test]
    fn plugin_kinds_match_their_own_id_only() {
        assert!(matches("org.animathio.latex", "latex"));
        assert!(matches("org.animathio.graph", "graph"));
        assert!(matches("org.animathio.text", "text"));
        assert!(matches("org.animathio.shapes", "shapes"));
        // "animathio" contains "math": a substring match would select every plugin clip.
        assert!(!matches("org.animathio.shapes", "latex"));
        assert!(!matches("org.animathio.text", "graph"));
        assert!(!matches("org.animathio.latex", "shapes"));
    }
}
