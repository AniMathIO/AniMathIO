//! Canvas presentation and command-based transform gestures.

use super::plugin_retry::{self, Cached, Outcome};
use super::*;
use crate::style::{self, color, hex, tint, tokens::TextRole as _};
use animathio_core::{AssetMap, SceneClip};
use animathio_render::Frame;
use std::collections::VecDeque;
use std::hash::{Hash as _, Hasher as _};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

/// Total time a viewer action may wait for plugin ink, even with multiple overlapping clips.
const INK_QUERY_TIMEOUT: Duration = Duration::from_millis(50);

pub(super) struct ViewerState {
    bounds: Bounds<Pixels>,
    /// The whole viewer stage element, so overlays can place themselves
    /// relative to it (the selection label sits on the selection box).
    stage: Bounds<Pixels>,
    source_sizes: BTreeMap<AssetId, Option<(u32, u32)>>,
    /// Ink bounds of the selected generated clip, keyed by what determines them.
    content: Option<ContentCache>,
    pending_content: Option<ContentQuery>,
    ink_queries: InkQueries,
    /// The clip under the pointer and its on-canvas box, drawn as a faint
    /// outline before a click selects it. Empty while playing or dragging.
    pub(super) hover: Option<(ClipId, Transform)>,
    pub grid: bool,
    pub checker: bool,
    drag: Option<GizmoDrag>,
    /// A press that cannot be resolved until a plugin's ink is known.
    press: Option<ViewerPress>,
    pub volume: f64,
    pub timecode_editing: bool,
    pub focus_timecode: bool,
}

impl ViewerState {
    /// Drop project-scoped cached source dimensions and ink bounds.
    pub(super) fn clear_caches(&mut self) {
        self.source_sizes.clear();
        self.content = None;
        self.pending_content = None;
        self.ink_queries.clear();
        self.hover = None;
        self.press = None;
    }

    /// Forget a press that is still waiting for plugin ink.
    pub(super) fn drop_press(&mut self) {
        self.press = None;
    }

    /// Accept a finished thumbnail and invalidate the view if it needs to redraw.
    pub(super) fn poll_ink_queries(&mut self) -> bool {
        self.ink_queries.poll()
    }

    #[cfg(test)]
    pub(super) fn bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }

    #[cfg(test)]
    pub(super) fn hover(&self) -> Option<(ClipId, Transform)> {
        self.hover
    }

    /// Offset of the clip's ink from its own centre, in unit-box fractions (zero without bounds).
    fn content_offset(&self, id: ClipId) -> [f64; 2] {
        self.content
            .as_ref()
            .filter(|cache| cache.id == id)
            .and_then(|cache| cache.rect)
            .map_or([0.; 2], |rect| rect.offset)
    }
}

impl Default for ViewerState {
    fn default() -> Self {
        Self {
            bounds: Bounds::default(),
            stage: Bounds::default(),
            source_sizes: BTreeMap::new(),
            content: None,
            pending_content: None,
            ink_queries: InkQueries::default(),
            hover: None,
            grid: false,
            checker: false,
            drag: None,
            press: None,
            volume: 1.0,
            timecode_editing: false,
            focus_timecode: false,
        }
    }
}

#[derive(Default)]
struct InkQueries {
    /// Finished plugin thumbnails by query key; `None` records a trap or host error, which is
    /// asked again after a backoff if it was temporary. A query that outlives the UI budget is
    /// never stored here: its worker keeps running and only its real result is cached.
    done: VecDeque<(u64, Cached<Option<Arc<Frame>>>)>,
    /// The single outstanding worker. A new query never queues behind it or duplicates it.
    pending: Option<PendingInk>,
    /// A finished job left something to redraw; the editor pump reads and clears it.
    redraw: bool,
    clock: plugin_retry::Clock,
    #[cfg(test)]
    blocking_waits: usize,
    /// Report every running query as over budget, like a plugin slower than the UI budget.
    #[cfg(test)]
    skip_waits: bool,
}

struct PendingInk {
    /// Cleared when the project changes, so an obsolete result cannot enter the cache.
    key: Option<u64>,
    receiver: Receiver<Outcome<Option<Frame>>>,
    /// A query for other inputs is waiting for the worker slot.
    deferred: bool,
    /// When the worker started, to detect a wedged worker.
    started: Instant,
    /// When the worker counts as wedged, from the host's sandbox limits. A wedged worker is
    /// abandoned: its slot frees, and its input is cached as a temporary fallback.
    wedged_after: Duration,
    /// An action already spent its budget waiting for this job. Later actions do not wait
    /// again: they show the fallback and the pump redraws when the job finishes.
    timed_out: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InkQueryError {
    Fallback,
    Pending,
}

fn ink_query_key(clip: &SceneClip, canvas: (u32, u32), plugin_generation: u64) -> u64 {
    hash_query_inputs(&(&clip.kind, &clip.params, canvas, plugin_generation))
}

fn hash_query_inputs(inputs: &impl serde::Serialize) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(inputs)
        .unwrap_or_default()
        .hash(&mut hasher);
    hasher.finish()
}

fn ink_thumbnail_size(canvas: (u32, u32)) -> (u32, u32) {
    let scale = 480. / canvas.0.max(canvas.1).max(1) as f32;
    (
        ((canvas.0 as f32 * scale).round() as u32).max(1),
        ((canvas.1 as f32 * scale).round() as u32).max(1),
    )
}

impl InkQueries {
    fn clear(&mut self) {
        self.done.clear();
        if let Some(pending) = &mut self.pending {
            pending.key = None;
        }
    }

    fn remember(&mut self, key: u64, outcome: Outcome<Option<Frame>>) -> Option<Arc<Frame>> {
        const MAX_DONE: usize = 4;
        let outcome = match outcome {
            Outcome::Final(frame) => Outcome::Final(frame.map(Arc::new)),
            Outcome::Temporary(frame) => Outcome::Temporary(frame.map(Arc::new)),
        };
        let previous = self
            .done
            .iter()
            .position(|(cached, _)| *cached == key)
            .and_then(|index| self.done.remove(index))
            .map(|(_, entry)| entry);
        if self.done.len() >= MAX_DONE {
            self.done.pop_front();
        }
        let entry = Cached::new(outcome, previous.as_ref(), self.clock.now());
        let frame = entry.value.clone();
        self.done.push_back((key, entry));
        frame
    }

    /// Take the outstanding job's result and cache it under its key, unless the project
    /// changed while it ran. Either way the view redraws if it now has a result to show or
    /// a deferred query can start.
    fn finish(&mut self, outcome: Outcome<Option<Frame>>) -> Option<Arc<Frame>> {
        let pending = self.pending.take()?;
        self.redraw |= pending.deferred || pending.key.is_some();
        self.remember(pending.key?, outcome)
    }

    /// Collect a finished job without waiting.
    fn collect(&mut self) {
        let Some(pending) = &self.pending else {
            return;
        };
        let outcome = match pending.receiver.try_recv() {
            Ok(outcome) => outcome,
            // The worker died without answering.
            Err(TryRecvError::Disconnected) => Outcome::Temporary(None),
            // A wedged worker is abandoned; its inputs are cached as the fallback until the
            // retry is due.
            Err(TryRecvError::Empty)
                if self.clock.now().saturating_duration_since(pending.started)
                    >= pending.wedged_after =>
            {
                Outcome::Temporary(None)
            }
            Err(TryRecvError::Empty) => return,
        };
        self.finish(outcome);
    }

    /// Collect a finished job. Returns whether the view should redraw since the last poll.
    fn poll(&mut self) -> bool {
        self.collect();
        std::mem::take(&mut self.redraw)
    }

    /// Wait up to `budget` for the outstanding job.
    fn wait(&mut self, budget: Duration) -> Result<Arc<Frame>, InkQueryError> {
        let Some(pending) = &mut self.pending else {
            return Err(InkQueryError::Fallback);
        };
        if budget.is_zero() || pending.timed_out {
            return Err(InkQueryError::Pending);
        }
        #[cfg(test)]
        {
            if self.skip_waits {
                return Err(InkQueryError::Pending);
            }
            self.blocking_waits += 1;
        }
        let outcome = match pending.receiver.recv_timeout(budget) {
            Ok(outcome) => outcome,
            Err(RecvTimeoutError::Disconnected) => Outcome::Temporary(None),
            Err(RecvTimeoutError::Timeout) => {
                pending.timed_out = true;
                return Err(InkQueryError::Pending);
            }
        };
        self.finish(outcome).ok_or(InkQueryError::Fallback)
    }

    fn render(
        &mut self,
        host: Option<&PluginHost>,
        clip: SceneClip,
        canvas: (u32, u32),
        deadline: Instant,
    ) -> Result<Arc<Frame>, InkQueryError> {
        let size = ink_thumbnail_size(canvas);
        let render = move |clip| {
            let scene = Scene {
                canvas,
                background: [0; 4],
                clips: vec![clip],
            };
            animathio_render::render(&scene, &mut animathio_render::RenderCtx::default(), size).ok()
        };
        if !matches!(clip.kind, ClipKind::Plugin { .. }) {
            return render(clip).map(Arc::new).ok_or(InkQueryError::Fallback);
        }

        // Hash the actual thumbnail inputs, including source time and transform.
        let key = hash_query_inputs(&(&clip, canvas, host.map_or(0, PluginHost::generation)));
        // Results can arrive between pump ticks; take them before looking up the cache.
        self.collect();
        let now = self.clock.now();
        if let Some((_, entry)) = self.done.iter().rev().find(|(cached, _)| *cached == key)
            && entry.is_current(now)
        {
            return entry.value.clone().ok_or(InkQueryError::Fallback);
        }
        let budget = deadline.saturating_duration_since(Instant::now());
        match self
            .pending
            .as_ref()
            .map(|pending| pending.key == Some(key))
        {
            // A later action keeps waiting for the same job within its own budget.
            Some(true) => return self.wait(budget),
            Some(false) => {
                if let Some(pending) = &mut self.pending {
                    pending.deferred = true;
                }
                return Err(InkQueryError::Pending);
            }
            None => {}
        }

        let host = host.ok_or(InkQueryError::Fallback)?;
        let job = host
            .prepare_ui_clip_query(clip, size)
            .map_err(|_| InkQueryError::Fallback)?;
        let (send, receiver) = mpsc::channel();
        let _worker = std::thread::Builder::new()
            .name("viewer-ink".into())
            .spawn(move || {
                let outcome = match job() {
                    Ok(clip) => Outcome::Final(render(clip)),
                    Err(error) => Outcome::from_error(&error, None),
                };
                let _ = send.send(outcome);
            })
            .map_err(|_| InkQueryError::Fallback)?;
        self.pending = Some(PendingInk {
            key: Some(key),
            receiver,
            deferred: false,
            started: now,
            wedged_after: plugin_retry::worker_wedged_after(&host.limits()),
            timed_out: false,
        });
        self.wait(budget)
    }
}

/// The ink bounds last computed for one clip and the key they were computed for.
struct ContentCache {
    id: ClipId,
    /// A fallback computed during playback must be reconsidered when playback stops.
    key: Option<u64>,
    rect: Option<ContentRect>,
}

/// Inputs of an unfinished gizmo query that playback can keep through frame changes.
struct ContentQuery {
    clip: SceneClip,
    canvas: (u32, u32),
    plugin_generation: u64,
    key: u64,
}

/// Where a generated clip actually draws, inside its own unit box (which spans -0.5..0.5 on both
/// axes): the centre offset and the size, both as fractions of that box.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ContentRect {
    offset: [f64; 2],
    size: [f64; 2],
}

struct GizmoDrag {
    id: ClipId,
    origin: Point<Pixels>,
    transform: Transform,
    handle: Handle,
    preserve_aspect: bool,
    visible_scale: [f64; 2],
    /// Offset of the clip's ink from its own centre, in unit-box fractions (zero without bounds).
    content_offset: [f64; 2],
    /// Last unwrapped rotation delta of a rotate drag, in radians.
    rotation: std::cell::Cell<f64>,
}

/// A left press on the viewer stage. When the clip under the pointer depends on plugin ink that
/// is still being computed, the press is kept and resolved once the ink is known: guessing
/// would select, and drag, a clip the user did not point at.
struct ViewerPress {
    pointer: Point<Pixels>,
    /// The canvas as it was on screen when the button went down.
    canvas: Bounds<Pixels>,
    /// Alt: pick the next clip down the stack instead of the topmost one.
    cycle: bool,
    click_count: usize,
    /// Playhead and selection at the press. If either changes first, the press is obsolete.
    position: Time,
    selected: Option<ClipId>,
    /// Ink answers so far, so each wait gets further down the stack however few thumbnails
    /// stay cached.
    ink: BTreeMap<ClipId, bool>,
    /// The button is up again: select, but start no drag.
    released: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Handle {
    Move,
    Scale(f64, f64),
    Rotate,
}

/// All geometry uses the same canvas mapping as the renderer: rotation happens
/// in display pixels, after normalized scale, around the clip centre.
#[allow(clippy::many_single_char_names)]
fn local_point(t: Transform, canvas: Bounds<Pixels>, x: f64, y: f64) -> Point<Pixels> {
    let w = f64::from(f32::from(canvas.size.width));
    let h = f64::from(f32::from(canvas.size.height));
    let (sin, cos) = t.rotation.sin_cos();
    let dx = x * t.scale_x * w;
    let dy = y * t.scale_y * h;
    canvas.origin
        + point(
            px((t.x * w + dx * cos - dy * sin) as f32),
            px((t.y * h + dx * sin + dy * cos) as f32),
        )
}

fn handles(t: Transform, canvas: Bounds<Pixels>) -> [(Point<Pixels>, Handle); 9] {
    let points = [
        (-0.5, -0.5),
        (0.0, -0.5),
        (0.5, -0.5),
        (0.5, 0.0),
        (0.5, 0.5),
        (0.0, 0.5),
        (-0.5, 0.5),
        (-0.5, 0.0),
    ];
    let mut result = [(Point::default(), Handle::Move); 9];
    for (index, (x, y)) in points.into_iter().enumerate() {
        result[index] = (local_point(t, canvas, x, y), Handle::Scale(x, y));
    }
    let top = local_point(t, canvas, 0.0, -0.5);
    result[8] = (
        top + point(
            px(t.rotation.sin() as f32 * 26.),
            px(-t.rotation.cos() as f32 * 26.),
        ),
        Handle::Rotate,
    );
    result
}

fn hit_handle(t: Transform, canvas: Bounds<Pixels>, pointer: Point<Pixels>) -> Option<Handle> {
    for (position, handle) in handles(t, canvas) {
        if f32::from(position.x - pointer.x).abs() < 9.
            && f32::from(position.y - pointer.y).abs() < 9.
        {
            return Some(handle);
        }
    }
    contains_clip(t, canvas, pointer).then_some(Handle::Move)
}

fn contains_clip(t: Transform, canvas: Bounds<Pixels>, pointer: Point<Pixels>) -> bool {
    let centre = local_point(t, canvas, 0., 0.);
    let dx = f64::from(f32::from(pointer.x - centre.x));
    let dy = f64::from(f32::from(pointer.y - centre.y));
    let (sin, cos) = t.rotation.sin_cos();
    (dx * cos + dy * sin).abs() <= (t.scale_x * f64::from(f32::from(canvas.size.width)) / 2.).abs()
        && (-dx * sin + dy * cos).abs()
            <= (t.scale_y * f64::from(f32::from(canvas.size.height)) / 2.).abs()
}

/// Probe dimensions once per asset; no decoded frames are retained by the gizmo.
fn media_size(
    kind: &ClipKind,
    assets: &AssetMap,
    cache: &mut BTreeMap<AssetId, Option<(u32, u32)>>,
) -> Option<(u32, u32)> {
    let (ClipKind::Image(id) | ClipKind::Video(id)) = kind else {
        return None;
    };
    *cache.entry(id.clone()).or_insert_with(|| {
        let bytes = assets.get(id)?;
        if matches!(kind, ClipKind::Image(_)) {
            image::ImageReader::new(std::io::Cursor::new(bytes.in_memory()?))
                .with_guessed_format()
                .ok()?
                .into_dimensions()
                .ok()
        } else {
            use animathio_media::MediaBackend as _;
            let info = animathio_media::FilmCraftBackend::new()
                .probe_asset("gizmo", bytes)
                .ok()?
                .video?;
            Some((info.width, info.height))
        }
    })
}

fn fitted_transform(
    clip: &animathio_core::SceneClip,
    canvas: (u32, u32),
    source: Option<(u32, u32)>,
) -> Transform {
    let mut t = clip.transform;
    if let Some(source) = source {
        let [_, _, w, h] = clip.fit.visible_rect(source, canvas, t);
        t.scale_x *= w;
        t.scale_y *= h;
    }
    t
}

/// The transform of the box around what a generated clip draws: `t` narrowed to the ink bounds,
/// with the centre moved by the bounds' offset from the clip's own centre.
fn content_transform(t: Transform, canvas: (u32, u32), rect: ContentRect) -> Transform {
    let w = f64::from(canvas.0.max(1));
    let h = f64::from(canvas.1.max(1));
    let (sin, cos) = t.rotation.sin_cos();
    let dx = rect.offset[0] * t.scale_x * w;
    let dy = rect.offset[1] * t.scale_y * h;
    Transform {
        x: t.x + (dx * cos - dy * sin) / w,
        y: t.y + (dx * sin + dy * cos) / h,
        scale_x: t.scale_x * rect.size[0],
        scale_y: t.scale_y * rect.size[1],
        ..t
    }
}

/// Render `clip` centred and unrotated, and return the box its non-transparent pixels span.
fn content_rect_of(
    queries: &mut InkQueries,
    host: Option<&PluginHost>,
    clip: &SceneClip,
    project_size: (u32, u32),
    deadline: Instant,
) -> Result<Option<ContentRect>, InkQueryError> {
    let mut single = clip.clone();
    single.effects.clear();
    single.transition = None;
    single.transform = Transform::default();
    let frame = queries.render(host, single, project_size, deadline)?;
    let (w, h) = (frame.size.0 as usize, frame.size.1 as usize);
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    for y in 0..h {
        for x in 0..w {
            if frame.pixels[(y * w + x) * 4 + 3] > 8 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    if x0 >= x1 || y0 >= y1 {
        return Ok(None);
    }
    // One pixel of breathing room so the box never cuts through the outline of a stroke.
    let (fx0, fx1) = (
        ((x0 as f64 - 1.) / w as f64).max(0.),
        ((x1 as f64 + 1.) / w as f64).min(1.),
    );
    let (fy0, fy1) = (
        ((y0 as f64 - 1.) / h as f64).max(0.),
        ((y1 as f64 + 1.) / h as f64).min(1.),
    );
    Ok(Some(ContentRect {
        offset: [f64::midpoint(fx0, fx1) - 0.5, f64::midpoint(fy0, fy1) - 0.5],
        size: [fx1 - fx0, fy1 - fy0],
    }))
}

/// The clips [`clips_under_pointer`] found.
#[derive(Debug, Default, PartialEq, Eq)]
struct PointerHits {
    /// Topmost first.
    clips: Vec<ClipId>,
    /// The search stopped at a clip whose ink is not known yet, so what is under the pointer
    /// from there down is open.
    undecided: bool,
}

/// Visible clips under `pointer`: the topmost one, or with `all` the whole stack. Media clips
/// hit anywhere inside their transformed bounds; plugin and vector clips (text, shapes, ...)
/// have a canvas-sized box but only draw part of it, so `has_ink` decides for those (`None`
/// while it does not know).
fn clips_under_pointer(
    project: &Project,
    time: Time,
    canvas: Bounds<Pixels>,
    pointer: Point<Pixels>,
    all: bool,
    has_ink: &mut dyn FnMut(&animathio_core::SceneClip) -> Option<bool>,
) -> PointerHits {
    let mut hits = PointerHits::default();
    if !canvas.contains(&pointer) {
        return hits;
    }
    for clip in evaluate(project, time).clips.iter().rev() {
        if matches!(clip.kind, ClipKind::Audio(_))
            || clip.transform.opacity <= 0.
            || !contains_clip(clip.transform, canvas, pointer)
        {
            continue;
        }
        match has_ink(clip) {
            Some(true) => {
                hits.clips.push(clip.id);
                if !all {
                    break;
                }
            }
            Some(false) => {}
            None => {
                hits.undecided = true;
                break;
            }
        }
    }
    hits
}

/// Whether `clip`, rendered alone at preview-thumbnail size, has visible pixels
/// within a few pixels of `pointer`; `None` while its thumbnail is still being
/// computed. Rendering problems count as a hit so a clip is never unselectable.
fn scene_clip_has_ink(
    queries: &mut InkQueries,
    host: Option<&PluginHost>,
    clip: &SceneClip,
    project_size: (u32, u32),
    canvas: Bounds<Pixels>,
    pointer: Point<Pixels>,
    deadline: Instant,
) -> Option<bool> {
    const RADIUS: i64 = 4;
    let mut single = clip.clone();
    // Effects and opacity must not hide the clip's own shape.
    single.effects.clear();
    single.transform.opacity = 1.;
    let frame = match queries.render(host, single, project_size, deadline) {
        Ok(frame) => frame,
        Err(error) => {
            let in_box = contains_clip(fitted_transform(clip, project_size, None), canvas, pointer);
            return (!in_box || error == InkQueryError::Fallback).then_some(in_box);
        }
    };
    let size = frame.size;
    let fx = f32::from(pointer.x - canvas.origin.x) / f32::from(canvas.size.width).max(1.);
    let fy = f32::from(pointer.y - canvas.origin.y) / f32::from(canvas.size.height).max(1.);
    let (cx, cy) = ((fx * size.0 as f32) as i64, (fy * size.1 as f32) as i64);
    Some((cy - RADIUS..=cy + RADIUS).any(|y| {
        (cx - RADIUS..=cx + RADIUS).any(|x| {
            (0..i64::from(size.0)).contains(&x)
                && (0..i64::from(size.1)).contains(&y)
                && frame.pixels[((y * i64::from(size.0) + x) * 4 + 3) as usize] > 8
        })
    }))
}

fn pick_from_stack(hits: &[ClipId], selected: Option<ClipId>, cycle: bool) -> Option<ClipId> {
    let index = if cycle {
        selected
            .and_then(|id| hits.iter().position(|hit| *hit == id))
            .map_or(0, |i| (i + 1) % hits.len().max(1))
    } else {
        0
    };
    hits.get(index).copied()
}

fn canvas_bounds(bounds: Bounds<Pixels>, size: (u32, u32), fit: ViewerFit) -> Bounds<Pixels> {
    let w = (f32::from(bounds.size.width) - 64.).max(1.);
    let h = (f32::from(bounds.size.height) - 72.).max(1.);
    let scale = match fit {
        ViewerFit::Contain => (w / size.0 as f32).min(h / size.1 as f32),
        ViewerFit::Fill => (w / size.0 as f32).max(h / size.1 as f32),
        ViewerFit::Actual => 1.,
    };
    let size = size_of(size, scale);
    Bounds::new(
        bounds.center() - point(size.width / 2., size.height / 2.),
        size,
    )
}
fn size_of((w, h): (u32, u32), scale: f32) -> Size<Pixels> {
    size(px(w as f32 * scale), px(h as f32 * scale))
}

/// Snap a translated box's centre or either edge to canvas centre/edges.
fn snap_axis(value: f64, extent: f64, threshold: f64) -> (f64, Option<f64>) {
    for guide in [0.5, 0., 1.] {
        for offset in [0., -extent / 2., extent / 2.] {
            if (value + offset - guide).abs() < threshold {
                return (guide - offset, Some(guide));
            }
        }
    }
    (value, None)
}

/// Smallest scale magnitude a handle drag may reach; the sign (mirroring) is kept.
const MIN_SCALE: f64 = 0.001;

/// `value` with its magnitude at least [`MIN_SCALE`] and its sign preserved.
fn min_magnitude(value: f64) -> f64 {
    if value.abs() >= MIN_SCALE {
        value
    } else if value.is_sign_negative() {
        -MIN_SCALE
    } else {
        MIN_SCALE
    }
}

/// The angle equal to `raw` modulo a full turn that lies nearest `previous`, so a
/// drag crossing the -x axis continues past pi instead of jumping by 2 pi.
fn unwrap_angle(raw: f64, previous: f64) -> f64 {
    let turn = std::f64::consts::TAU;
    raw + turn * ((previous - raw) / turn).round()
}

#[allow(clippy::many_single_char_names)]
fn dragged_transform(
    drag: &GizmoDrag,
    canvas: Bounds<Pixels>,
    pointer: Point<Pixels>,
    shift: bool,
    snap: bool,
) -> (Transform, [Option<f64>; 2]) {
    let mut t = drag.transform;
    let w = f64::from(f32::from(canvas.size.width)).max(1.);
    let h = f64::from(f32::from(canvas.size.height)).max(1.);
    let dx = f64::from(f32::from(pointer.x - drag.origin.x));
    let dy = f64::from(f32::from(pointer.y - drag.origin.y));
    let mut guides = [None, None];
    match drag.handle {
        Handle::Move => {
            t.x += dx / w;
            t.y += dy / h;
            if snap {
                let (sin, cos) = t.rotation.sin_cos();
                let sx = t.scale_x * drag.visible_scale[0];
                let sy = t.scale_y * drag.visible_scale[1];
                let ex = (sx * cos).abs() + (sy * h / w * sin).abs();
                let ey = (sy * cos).abs() + (sx * w / h * sin).abs();
                // The selection box is centred on the ink, which sits off the clip centre by the
                // rotated content offset; snap the box, not the clip origin.
                let (ox, oy) = (
                    drag.content_offset[0] * t.scale_x * w,
                    drag.content_offset[1] * t.scale_y * h,
                );
                let shift = [(ox * cos - oy * sin) / w, (ox * sin + oy * cos) / h];
                (t.x, guides[0]) = snap_axis(t.x + shift[0], ex, 6. / w);
                (t.y, guides[1]) = snap_axis(t.y + shift[1], ey, 6. / h);
                t.x -= shift[0];
                t.y -= shift[1];
            }
        }
        Handle::Scale(x, y) => {
            let (sin, cos) = t.rotation.sin_cos();
            let local_x = dx * cos + dy * sin;
            let local_y = -dx * sin + dy * cos;
            // Scale may be negative (mirrored); only keep it away from zero.
            if x != 0. {
                t.scale_x = min_magnitude(t.scale_x + local_x / (w * x));
            }
            if y != 0. {
                t.scale_y = min_magnitude(t.scale_y + local_y / (h * y));
            }
            if shift || drag.preserve_aspect {
                let factor = if x == 0. {
                    t.scale_y / min_magnitude(drag.transform.scale_y)
                } else {
                    t.scale_x / min_magnitude(drag.transform.scale_x)
                };
                t.scale_x = drag.transform.scale_x * factor;
                t.scale_y = drag.transform.scale_y * factor;
            }
        }
        Handle::Rotate => {
            let c = local_point(t, canvas, 0., 0.);
            let angle = |p: Point<Pixels>| {
                f64::from(f32::from(p.y - c.y)).atan2(f64::from(f32::from(p.x - c.x)))
            };
            let delta = unwrap_angle(angle(pointer) - angle(drag.origin), drag.rotation.get());
            drag.rotation.set(delta);
            t.rotation += delta;
            if shift {
                t.rotation = (t.rotation / (std::f64::consts::PI / 12.)).round()
                    * (std::f64::consts::PI / 12.);
            }
        }
    }
    (t, guides)
}

/// Shown over the viewer while the project has no clips.
const EMPTY_CANVAS_HINT: &str = "Import media or add an element from the Library.";

impl Editor {
    pub(super) fn selected_visual(&mut self) -> Option<(ClipId, Transform, Transform)> {
        self.selected_visual_until(Instant::now() + INK_QUERY_TIMEOUT)
    }

    /// The clips under `pointer` (see [`clips_under_pointer`]). `ink` holds the answers already
    /// known for generated clips and collects the new ones.
    fn viewer_hits(
        &mut self,
        canvas: Bounds<Pixels>,
        pointer: Point<Pixels>,
        all: bool,
        ink: &mut BTreeMap<ClipId, bool>,
        deadline: Instant,
    ) -> PointerHits {
        let size = project_size(&self.project);
        let host = self.plugin_host.as_ref();
        let assets = &self.assets;
        let ViewerState {
            source_sizes,
            ink_queries,
            ..
        } = &mut self.viewer_state;
        clips_under_pointer(
            &self.project,
            self.position,
            canvas,
            pointer,
            all,
            &mut |clip| match clip.kind {
                ClipKind::Image(_) | ClipKind::Video(_) => {
                    let source = media_size(&clip.kind, assets, source_sizes);
                    Some(contains_clip(
                        fitted_transform(clip, size, source),
                        canvas,
                        pointer,
                    ))
                }
                ClipKind::Plugin { .. } | ClipKind::Vector(_) => {
                    if let Some(known) = ink.get(&clip.id) {
                        return Some(*known);
                    }
                    let hit = scene_clip_has_ink(
                        ink_queries,
                        host,
                        clip,
                        size,
                        canvas,
                        pointer,
                        deadline,
                    )?;
                    ink.insert(clip.id, hit);
                    Some(hit)
                }
                _ => Some(true),
            },
        )
    }

    /// Handle a left press on the viewer stage.
    fn press_viewer(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.playing {
            self.seek_to(self.position, cx);
        }
        let press = ViewerPress {
            pointer: event.position,
            canvas: self.viewer_state.bounds,
            cycle: event.modifiers.alt,
            click_count: event.click_count,
            position: self.position,
            selected: self.selected,
            ink: BTreeMap::new(),
            released: false,
        };
        let deadline = Instant::now() + INK_QUERY_TIMEOUT;
        let handle = self
            .selected_visual_until(deadline)
            .and_then(|(_, _, t)| hit_handle(t, press.canvas, press.pointer));
        if !press.cycle && matches!(handle, Some(Handle::Scale(..) | Handle::Rotate)) {
            self.grab_selected(&press, deadline, window, cx);
        } else {
            self.pick_pressed(press, deadline, window, cx);
        }
    }

    /// Continue a press that waited for plugin ink. Called when an ink query finished; never
    /// blocks.
    pub(super) fn resume_viewer_press(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(press) = self.viewer_state.press.take() else {
            return;
        };
        if self.playing || self.position != press.position || self.selected != press.selected {
            return;
        }
        self.pick_pressed(press, Instant::now(), window, cx);
    }

    /// Select the clip under a press and grab it, or keep the press until the ink that decides
    /// it is known.
    fn pick_pressed(
        &mut self,
        mut press: ViewerPress,
        deadline: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hits = self.viewer_hits(
            press.canvas,
            press.pointer,
            press.cycle,
            &mut press.ink,
            deadline,
        );
        if hits.undecided {
            self.viewer_state.press = Some(press);
            return;
        }
        let picked = pick_from_stack(&hits.clips, self.selected, press.cycle);
        self.set_selection(picked.into_iter().collect(), picked, cx);
        cx.notify();
        self.grab_selected(&press, deadline, window, cx);
    }

    /// Start what a press does to the selected clip: open a double-clicked formula, or drag
    /// the clip by the handle under the pointer.
    fn grab_selected(
        &mut self,
        press: &ViewerPress,
        deadline: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((id, transform, fitted)) = self.selected_visual_until(deadline) else {
            return;
        };
        if press.click_count >= 2 && self.edit_math(id, window, cx) {
            return;
        }
        if press.released {
            return;
        }
        if self
            .project
            .tracks()
            .iter()
            .any(|track| track.is_locked() && track.clips().values().any(|clip| clip.id == id))
        {
            return;
        }
        if let Some(handle) = hit_handle(fitted, press.canvas, press.pointer) {
            self.viewer_state.drag = Some(GizmoDrag {
                id,
                origin: press.pointer,
                transform,
                handle: match handle {
                    Handle::Scale(x, y) => {
                        let offset = self.viewer_state.content_offset(id);
                        let along = |handle: f64, offset: f64, visible: f64| {
                            if handle == 0. {
                                0.
                            } else {
                                offset + handle * visible
                            }
                        };
                        Handle::Scale(
                            along(x, offset[0], fitted.scale_x / transform.scale_x),
                            along(y, offset[1], fitted.scale_y / transform.scale_y),
                        )
                    }
                    other => other,
                },
                visible_scale: [
                    fitted.scale_x / transform.scale_x,
                    fitted.scale_y / transform.scale_y,
                ],
                content_offset: self.viewer_state.content_offset(id),
                preserve_aspect: self
                    .find_clip(id)
                    .is_some_and(|clip| clip.fit == Fit::Contain),
                rotation: std::cell::Cell::new(0.),
            });
            self.pointer_down = true;
            cx.notify();
        }
    }

    /// The on-canvas box of `id` for the hover outline: media clips from their
    /// fitted bounds, generated clips from their ink bounds. The ink query
    /// reuses the picking thumbnails' worker and cache; while its result is
    /// still pending, no outline is drawn and the next pointer move shows it.
    fn hover_box(&mut self, id: ClipId, size: (u32, u32), deadline: Instant) -> Option<Transform> {
        let clip = evaluate(&self.project, self.position)
            .clips
            .into_iter()
            .find(|clip| clip.id == id)?;
        if matches!(clip.kind, ClipKind::Plugin { .. } | ClipKind::Vector(_)) {
            let host = self.plugin_host.as_ref();
            let rect = content_rect_of(
                &mut self.viewer_state.ink_queries,
                host,
                &clip,
                size,
                deadline,
            )
            .ok()
            .flatten();
            rect.map(|rect| content_transform(clip.transform, size, rect))
        } else {
            let source = media_size(
                &clip.kind,
                &self.assets,
                &mut self.viewer_state.source_sizes,
            );
            Some(fitted_transform(&clip, size, source))
        }
    }

    pub(super) fn selected_visual_until(
        &mut self,
        deadline: Instant,
    ) -> Option<(ClipId, Transform, Transform)> {
        let id = self.selected?;
        let clip = evaluate(&self.project, self.position)
            .clips
            .into_iter()
            .find(|c| c.id == id && !matches!(c.kind, ClipKind::Audio(_)))?;
        let source = media_size(
            &clip.kind,
            &self.assets,
            &mut self.viewer_state.source_sizes,
        );
        let canvas = project_size(&self.project);
        let mut fitted = fitted_transform(&clip, canvas, source);
        if matches!(clip.kind, ClipKind::Plugin { .. } | ClipKind::Vector(_))
            && let Some(rect) = self.content_rect(&clip, canvas, deadline)
        {
            fitted = content_transform(clip.transform, canvas, rect);
        }
        Some((id, clip.transform, fitted))
    }

    /// Forget the cached ink bounds so the next selection box is computed from scratch.
    #[cfg(test)]
    pub(super) fn drop_content_cache(&mut self) {
        self.viewer_state.content = None;
        self.viewer_state.pending_content = None;
        self.viewer_state.ink_queries.clear();
    }

    /// Whether a plugin ink query is still running on its worker.
    #[cfg(test)]
    pub(super) fn ink_query_running(&self) -> bool {
        self.viewer_state.ink_queries.pending.is_some()
    }

    /// Whether a viewer press is still waiting for plugin ink.
    #[cfg(test)]
    pub(super) fn viewer_press_waiting(&self) -> bool {
        self.viewer_state.press.is_some()
    }

    /// Treat every plugin ink query as slower than the UI budget, whatever the machine.
    #[cfg(test)]
    pub(super) fn make_ink_slow(&mut self) {
        self.viewer_state.ink_queries.skip_waits = true;
    }

    /// How many plugin ink queries entered a blocking wait.
    #[cfg(test)]
    pub(super) fn ink_query_wait_count(&self) -> usize {
        self.viewer_state.ink_queries.blocking_waits
    }

    /// The ink bounds of a generated clip. Playback holds existing bounds and collects
    /// unfinished bounds without waiting. When paused, the key quantises the playhead to
    /// the *output* frame index: plugin clips draw at the retimed `source_time`, which below
    /// 1x speed advances by less than one source frame per output frame, so a source-time
    /// key served stale bounds across several frames. Scrubbing inside one output frame
    /// draws (sub-tick) the same frame and hits; any other output frame, a param edit, a
    /// retime or move (the placement and retiming clock are in the key, so either at a
    /// paused playhead misses without a frame step) or a plugin reload misses.
    fn content_rect(
        &mut self,
        clip: &SceneClip,
        canvas: (u32, u32),
        deadline: Instant,
    ) -> Option<ContentRect> {
        let host = self.plugin_host.as_ref();
        let plugin_generation = host.map_or(0, PluginHost::generation);
        let query_key = ink_query_key(clip, canvas, plugin_generation);
        let output_frame = self
            .project
            .frame_rate()
            .time_to_frame(self.position, Rounding::Floor)
            .unwrap_or(i64::MAX);
        let retime = self
            .find_clip(clip.id)
            .map(|c| (c.range, c.time_map.clone(), c.source_offset));
        let key = hash_query_inputs(&(query_key, output_frame, retime));
        if let Some(cache) = &self.viewer_state.content
            && cache.id == clip.id
            && (cache.key == Some(key) || self.playing)
        {
            return cache.rect;
        }
        // Keep querying the same frame through playback, so its worker can tighten the
        // box even after the playhead moves. Keep that frame's key for queries after pause.
        let pending = self.viewer_state.pending_content.take().filter(|query| {
            self.playing
                && query.clip.id == clip.id
                && query.canvas == canvas
                && query.plugin_generation == plugin_generation
        });
        let (query_clip, content_key) = pending
            .as_ref()
            .map_or((clip, key), |query| (&query.clip, query.key));
        let deadline = if self.playing {
            Instant::now()
        } else {
            deadline
        };
        let (key, rect) = match content_rect_of(
            &mut self.viewer_state.ink_queries,
            host,
            query_clip,
            canvas,
            deadline,
        ) {
            Ok(rect) => (Some(content_key), rect),
            Err(InkQueryError::Fallback) if self.playing => (None, None),
            Err(error) => {
                self.viewer_state.content = None;
                if error == InkQueryError::Pending {
                    self.viewer_state.pending_content =
                        Some(pending.unwrap_or_else(|| ContentQuery {
                            clip: clip.clone(),
                            canvas,
                            plugin_generation,
                            key,
                        }));
                }
                return None;
            }
        };
        self.viewer_state.content = Some(ContentCache {
            id: clip.id,
            key,
            rect,
        });
        rect
    }

    pub(super) fn move_gizmo(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = &self.viewer_state.drag else {
            return;
        };
        let (t, _) = dragged_transform(
            drag,
            self.viewer_state.bounds,
            event.position,
            event.modifiers.shift,
            self.snapping,
        );
        let Some(clip) = self.find_clip(drag.id) else {
            return;
        };
        let values: Vec<(TransformProperty, f64)> = match drag.handle {
            Handle::Move => vec![(TransformProperty::X, t.x), (TransformProperty::Y, t.y)],
            Handle::Scale(..) => vec![
                (TransformProperty::ScaleX, t.scale_x),
                (TransformProperty::ScaleY, t.scale_y),
            ],
            Handle::Rotate => vec![(TransformProperty::Rotation, t.rotation)],
        };
        let commands = inspector::transform_edit_commands(clip, &values, self.position);
        self.preview_color(Command::Batch { commands }, cx);
    }

    pub(super) fn end_gizmo(&mut self) {
        self.viewer_state.drag = None;
        if let Some(press) = &mut self.viewer_state.press {
            press.released = true;
        }
    }

    pub(super) fn viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let image = self.image.clone();
        // The generation of `image`, captured together so paint marks exactly
        // the frame it draws as presented, even if a newer one arrives meanwhile.
        let image_generation = self.image_generation;
        let fit = self.viewer_fit;
        let safe = self.safe_areas;
        let grid = self.viewer_state.grid;
        let checker = self.viewer_state.checker;
        let selected = self.selected_visual();
        let dragging = self.viewer_state.drag.is_some();
        // The hover outline is skipped while playing or dragging: the boxes are
        // captured once per build and would lag the moving clips.
        let hover = if dragging || self.playing {
            None
        } else {
            self.viewer_state.hover
        };
        // The selected clip's name pill, shown at its box's top-left corner so
        // the user sees what a click picked (ux-audit 2.10).
        let selection_label = selected.as_ref().and_then(|(id, _, fitted)| {
            let clip = self.find_clip(*id)?;
            let stage = self.viewer_state.stage;
            let canvas = self.viewer_state.bounds;
            if canvas.size.width <= px(0.) || stage.size.width <= px(0.) {
                return None;
            }
            let corners = handles(*fitted, canvas);
            let (min_x, min_y) = corners[..8].iter().fold(
                (f32::INFINITY, f32::INFINITY),
                |(min_x, min_y), (corner, _)| {
                    (
                        f32::from(corner.x).min(min_x),
                        f32::from(corner.y).min(min_y),
                    )
                },
            );
            let name = clip_title(&self.project, clip, 0.0);
            let box_x = min_x - f32::from(stage.origin.x);
            let box_y = min_y - f32::from(stage.origin.y);
            // Above the box when there is room, else just inside it.
            let label_height = 26.;
            let above = box_y - label_height - 4.;
            let top = if above >= 2. { above } else { box_y + 4. };
            Some((box_x, top, name))
        });
        let weak = cx.entity().downgrade();
        let paint_weak = weak.clone();
        let viewport = div()
            .id("viewer-stage")
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .overflow_hidden()
            .bg(hex(color::STAGE))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.press_viewer(event, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                // A waiting press keeps the ink worker to itself.
                if this.viewer_state.drag.is_some()
                    || this.viewer_state.press.is_some()
                    || this.playing
                {
                    return;
                }
                let bounds = this.viewer_state.bounds;
                let size = project_size(&this.project);
                let deadline = Instant::now() + INK_QUERY_TIMEOUT;
                let hits = this.viewer_hits(
                    bounds,
                    event.position,
                    false,
                    &mut BTreeMap::new(),
                    deadline,
                );
                // Topmost hit that is not already selected; its outline
                // appears once its ink bounds are known (cached with the
                // picking thumbnails).
                let hover = hits
                    .clips
                    .first()
                    .copied()
                    .filter(|id| Some(*id) != this.selected)
                    .and_then(|id| this.hover_box(id, size, deadline).map(|t| (id, t)));
                if hover != this.viewer_state.hover {
                    this.viewer_state.hover = hover;
                    cx.notify();
                }
            }))
            .on_hover(cx.listener(|this, hovering: &bool, _, cx| {
                if !*hovering && this.viewer_state.hover.take().is_some() {
                    cx.notify();
                }
            }))
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let frame = canvas_bounds(bounds, (1920, 1080), fit);
                        let _ = weak.update(cx, |this, _| {
                            this.viewer_state.stage = bounds;
                            this.viewer_state.bounds =
                                canvas_bounds(bounds, project_size(&this.project), fit);
                        });
                        frame
                    },
                    move |bounds, _, window, cx| {
                        let frame = paint_weak
                            .update(cx, |this, _| this.viewer_state.bounds)
                            .unwrap_or(bounds);
                        for inset in [12., 8., 4.] {
                            let shadow = Bounds::from_corners(
                                frame.origin - point(px(inset), px(inset - 4.)),
                                frame.bottom_right() + point(px(inset), px(inset + 4.)),
                            );
                            window.paint_quad(fill(
                                shadow,
                                tint(color::VIEWER_SHADOW, style::Alpha::Body),
                            ));
                        }
                        window.with_content_mask(
                            Some(ContentMask {
                                bounds: frame.intersect(&bounds),
                            }),
                            |window| {
                                window.paint_quad(fill(frame, hex(color::BG)));
                                if checker {
                                    paint_checkerboard(frame, window, cx);
                                }
                                if let Some(image) = image {
                                    let _ = window.paint_image(
                                        frame,
                                        frame,
                                        Corners::default(),
                                        image,
                                        0,
                                        false,
                                    );
                                    let _ = paint_weak.update(cx, |this, _| {
                                        this.mark_image_presented(image_generation);
                                    });
                                }
                                if safe {
                                    paint_safe_areas(frame, window, cx);
                                }
                                if grid {
                                    for fraction in [1. / 3., 2. / 3.] {
                                        line(
                                            point(
                                                frame.origin.x + frame.size.width * fraction,
                                                frame.origin.y,
                                            ),
                                            point(
                                                frame.origin.x + frame.size.width * fraction,
                                                frame.bottom_right().y,
                                            ),
                                            tint(color::TEXT, style::Alpha::Subtle),
                                            window,
                                        );
                                        line(
                                            point(
                                                frame.origin.x,
                                                frame.origin.y + frame.size.height * fraction,
                                            ),
                                            point(
                                                frame.bottom_right().x,
                                                frame.origin.y + frame.size.height * fraction,
                                            ),
                                            tint(color::TEXT, style::Alpha::Subtle),
                                            window,
                                        );
                                    }
                                }
                            },
                        );
                        window.paint_quad(outline(frame, hex(color::BORDER), BorderStyle::Solid));
                        if let Some((hover_id, hover_t)) = hover
                            && selected.is_none_or(|(id, _, _)| id != hover_id)
                        {
                            paint_hover_outline(hover_t, frame, window);
                        }
                        if let Some((_, _, t)) = selected {
                            paint_gizmo(t, frame, dragging, window);
                        }
                    },
                )
                .size_full(),
            )
            .children(selection_label.map(|(left, top, name)| {
                div()
                    .debug_selector(|| "viewer-selection-label".into())
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .px_2()
                    .h(style::size::ROW_XS)
                    .flex()
                    .items_center()
                    .rounded(px(style::radius::PILL))
                    .bg(tint(color::BG, style::Alpha::Scrim))
                    .text_role(style::Role::Label)
                    .child(name)
            }));
        let header = div()
            .h(style::size::HEADER)
            .px_3()
            .flex()
            .items_center()
            .gap_1()
            .bg(hex(color::PANEL))
            .border_b_1()
            .border_color(hex(color::BORDER))
            .child(
                icons::icon(IconName::Monitor)
                    .small()
                    .text_color(hex(color::TEXT_SECONDARY)),
            )
            .child(
                div()
                    .flex_1()
                    .text_role(style::Role::Label)
                    .tabular()
                    .child(format!(
                        "{} × {}  {:.0}%",
                        project_size(&self.project).0,
                        project_size(&self.project).1,
                        f64::from(f32::from(self.viewer_state.bounds.size.width))
                            / f64::from(project_size(&self.project).0.max(1))
                            * 100.
                    )),
            )
            .child(
                Button::new("viewer-fit")
                    .ghost()
                    .small()
                    .label(match fit {
                        ViewerFit::Contain => "Fit",
                        ViewerFit::Fill => "Fill",
                        ViewerFit::Actual => "100%",
                    })
                    .dropdown_caret(true)
                    .tooltip("Viewer zoom")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_viewer_menu(cx))),
            )
            .child(
                icon_button(
                    "safe-areas",
                    icons::icon(IconName::SquareDashed),
                    "Action safe / title safe",
                    cx.listener(|this, _, _, cx| this.toggle_safe_areas(cx)),
                )
                .selected(safe),
            )
            .child(
                icon_button(
                    "viewer-grid",
                    icons::icon(IconName::Grid3x3),
                    "Rule of thirds",
                    cx.listener(|this, _, _, cx| {
                        this.viewer_state.grid = !this.viewer_state.grid;
                        cx.notify();
                    }),
                )
                .selected(grid),
            )
            .child(
                icon_button(
                    "viewer-background",
                    icons::icon(IconName::Blend),
                    "Checkerboard / black background",
                    cx.listener(|this, _, _, cx| {
                        this.viewer_state.checker = !this.viewer_state.checker;
                        cx.notify();
                    }),
                )
                .selected(checker),
            );
        let transport_height = self.transport_height();
        let mut root = div()
            .w_full()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .relative()
            .key_context("Viewer")
            .track_focus(&self.panel_focus[1])
            .text_color(hex(color::TEXT))
            .child(header)
            .child(viewport)
            .child(self.transport_controls(window, cx));
        if let Some((_, clip_transform, _)) = selected {
            // Match the Inspector units: percentages for position and scale, degrees for rotation.
            let mono = cx.theme().mono_font_family.clone();
            let pct =
                |value: f64| format!("{}%", super::inspector_units::format_degrees(value * 100.0));
            let deg = |value: f64| {
                format!(
                    "{}°",
                    super::inspector_units::format_degrees(value.to_degrees())
                )
            };
            let part = |name: &'static str, value: String| {
                div()
                    .flex()
                    .gap_1()
                    .child(name)
                    .child(div().font_family(mono.clone()).child(value))
            };
            root = root.child(
                div()
                    .debug_selector(|| "viewer-transform-hud".into())
                    .absolute()
                    .bottom(transport_height + Rems(0.8))
                    .left(Rems(1.0))
                    .px_2()
                    .h(style::size::ROW_XS)
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded(px(style::radius::PILL))
                    .bg(tint(color::BG, style::Alpha::Scrim))
                    .text_role(style::Role::Label)
                    .tabular()
                    .child(part("X", pct(clip_transform.x)))
                    .child(part("Y", pct(clip_transform.y)))
                    .child(part(
                        "S",
                        format!(
                            "{} / {}",
                            pct(clip_transform.scale_x),
                            pct(clip_transform.scale_y)
                        ),
                    ))
                    .child(part("R", deg(clip_transform.rotation))),
            );
        }
        if self
            .project
            .tracks()
            .iter()
            .all(|track| track.clips().is_empty())
        {
            let quick_actions = div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    style::primary_button("empty-add-latex", cx)
                        .debug_selector(|| "empty-add-latex".into())
                        .small()
                        .icon(icons::icon(IconName::Sigma))
                        .label("Add LaTeX…")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_math(
                                animathio_control::MathObjectKind::Latex,
                                None,
                                window,
                                cx,
                            );
                        })),
                )
                .child(
                    style::secondary_button("empty-add-text", cx)
                        .debug_selector(|| "empty-add-text".into())
                        .small()
                        .icon(icons::icon(IconName::Type))
                        .label("Add text")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.add_math_default(
                                animathio_control::MathObjectKind::Text,
                                this.position,
                                cx,
                            );
                        })),
                )
                .child(
                    style::secondary_button("empty-import-media", cx)
                        .debug_selector(|| "empty-import-media".into())
                        .small()
                        .icon(icons::icon(IconName::Plus))
                        .label("Import media…")
                        .on_click(cx.listener(|this, _, _, cx| this.import_media(cx))),
                );
            // A blank canvas guides the first action directly.
            root = root.child(
                div()
                    .id("viewer-empty-hint")
                    .debug_selector(|| "viewer-empty-hint".into())
                    .absolute()
                    .top(style::size::HEADER)
                    .bottom(transport_height)
                    .left_0()
                    .right_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px_4()
                    .text_center()
                    .child(style::empty_state(
                        Some(IconName::Clapperboard),
                        EMPTY_CANVAS_HINT,
                        Some(quick_actions.into_any_element()),
                    )),
            );
        }
        if self.viewer_menu_open {
            root = root.child(self.viewer_menu(cx));
        }
        root
    }

    #[allow(clippy::unused_self)]
    pub(super) fn viewer_menu(&self, cx: &mut Context<Self>) -> Div {
        let scale = crate::style::ui_scale();
        let mut menu = div()
            .absolute()
            .top(style::size::HEADER)
            .right(px(104. * scale))
            .w(px(140. * scale))
            .rounded(px(style::radius::OVERLAY))
            .bg(hex(color::RAISED))
            .border_1()
            .border_color(hex(color::BORDER))
            .p_1()
            .flex()
            .flex_col()
            .shadow_lg();
        for (index, (fit, label)) in [
            (ViewerFit::Contain, "Fit canvas"),
            (ViewerFit::Fill, "Fill viewer"),
            (ViewerFit::Actual, "100% actual size"),
        ]
        .into_iter()
        .enumerate()
        {
            menu = menu.child(
                div()
                    .id(("viewer-fit-item", index))
                    .px_2()
                    .py_1()
                    .cursor_pointer()
                    .hover(|s| s.bg(hex(color::HOVER)))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| this.select_viewer_fit(fit, cx))),
            );
        }
        menu
    }
}

fn line(a: Point<Pixels>, b: Point<Pixels>, color: Hsla, window: &mut Window) {
    line_width(a, b, color, px(1.), window);
}

fn line_width(a: Point<Pixels>, b: Point<Pixels>, color: Hsla, width: Pixels, window: &mut Window) {
    let mut path = gpui::PathBuilder::stroke(width);
    path.move_to(a);
    path.line_to(b);
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

/// A faint accent outline around the clip the pointer is over, before a click
/// selects it (ux-audit 2.10). No handles: it only says "this is what a click
/// would pick".
fn paint_hover_outline(t: Transform, canvas: Bounds<Pixels>, window: &mut Window) {
    let points = handles(t, canvas);
    for (a, b) in [(0, 2), (2, 4), (4, 6), (6, 0)] {
        line_width(
            points[a].0,
            points[b].0,
            tint(color::ACCENT, style::Alpha::Edge),
            px(1.),
            window,
        );
    }
}

fn paint_gizmo(t: Transform, canvas: Bounds<Pixels>, dragging: bool, window: &mut Window) {
    let points = handles(t, canvas);
    // A dark understroke beneath the accent lines and handles keeps the
    // selection readable on any content, light or dark (ux-audit 2.10).
    for (a, b) in [(0, 2), (2, 4), (4, 6), (6, 0), (1, 8)] {
        line_width(
            points[a].0,
            points[b].0,
            tint(color::BG, style::Alpha::Scrim),
            px(3.),
            window,
        );
        line_width(
            points[a].0,
            points[b].0,
            hex(color::ACCENT),
            px(1.5),
            window,
        );
    }
    for (p, handle) in points {
        let bounds = Bounds::new(p - point(px(4.5), px(4.5)), size(px(9.), px(9.)));
        let halo = Bounds::new(p - point(px(5.5), px(5.5)), size(px(11.), px(11.)));
        let radius = px(5.5);
        window.paint_quad(if handle == Handle::Rotate {
            fill(halo, tint(color::BG, style::Alpha::Scrim)).corner_radii(radius)
        } else {
            fill(halo, tint(color::BG, style::Alpha::Scrim))
        });
        let quad = fill(bounds, hex(color::TEXT));
        window.paint_quad(if handle == Handle::Rotate {
            quad.corner_radii(radius)
        } else {
            quad
        });
        window.paint_quad(outline(bounds, hex(color::ACCENT), BorderStyle::Solid));
    }
    if !dragging {
        return;
    }
    // Accent guides appear when a translated edge/centre is snapped.
    let (sin, cos) = t.rotation.sin_cos();
    let w = f64::from(f32::from(canvas.size.width));
    let h = f64::from(f32::from(canvas.size.height));
    let ex = (t.scale_x * cos).abs() + (t.scale_y * h / w * sin).abs();
    let ey = (t.scale_y * cos).abs() + (t.scale_x * w / h * sin).abs();
    for guide in [0., 0.5, 1.] {
        if [t.x, t.x - ex / 2., t.x + ex / 2.]
            .iter()
            .any(|v| (v - guide).abs() < 0.0001)
        {
            line(
                canvas.origin + point(canvas.size.width * guide as f32, px(0.)),
                canvas.origin + point(canvas.size.width * guide as f32, canvas.size.height),
                tint(color::ACCENT, style::Alpha::Edge),
                window,
            );
        }
        if [t.y, t.y - ey / 2., t.y + ey / 2.]
            .iter()
            .any(|v| (v - guide).abs() < 0.0001)
        {
            line(
                canvas.origin + point(px(0.), canvas.size.height * guide as f32),
                canvas.origin + point(canvas.size.width, canvas.size.height * guide as f32),
                tint(color::ACCENT, style::Alpha::Edge),
                window,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use animathio_plugin_api::{PluginManifestToml, PluginPackage};
    use animathio_plugin_host::SandboxLimits;

    fn generated_clip(plugin_id: String) -> SceneClip {
        SceneClip {
            id: ClipId(1),
            track: TrackId(1),
            kind: ClipKind::Plugin {
                plugin_id,
                params: serde_json::json!({ "radius": 40 }),
            },
            fit: Fit::Contain,
            source_time: Time(0),
            source_taps: Vec::new(),
            transform: Transform::default(),
            params: BTreeMap::new(),
            effects: Vec::new(),
            transition: None,
        }
    }

    fn trap_package() -> PluginPackage {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let target = root.join("target/plugin-tests");
        let cargo = env!("CARGO");
        let mut build = if cfg!(target_os = "linux") {
            let mut command = std::process::Command::new("nice");
            command.args(["-n", "19", "ionice", "-c3", cargo]);
            command
        } else {
            std::process::Command::new(cargo)
        };
        let status = build
            .args([
                "build",
                "--locked",
                "--release",
                "--target",
                "wasm32-wasip2",
                "--manifest-path",
            ])
            .arg(root.join("plugins/trap/Cargo.toml"))
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_BUILD_JOBS", "3")
            .env("CARGO_PROFILE_DEV_DEBUG", "0")
            .status()
            .expect("build the looping WASM fixture");
        assert!(status.success(), "install the wasm32-wasip2 target");
        let manifest =
            PluginManifestToml::parse(include_str!("../../../../plugins/trap/plugin.toml"))
                .unwrap();
        let wasm = std::fs::read(target.join("wasm32-wasip2/release/trap.wasm")).unwrap();
        PluginPackage::new(manifest, wasm).unwrap()
    }

    #[core::prelude::v1::test]
    fn looping_plugin_falls_back_quickly_for_gizmos_and_picking() {
        let cache = tempfile::tempdir().unwrap();
        let mut host = PluginHost::with_limits(
            cache.path(),
            SandboxLimits {
                // Force the loop to outlive the UI budget and eventually hit the epoch limit.
                fuel_per_call: u64::MAX / 2,
                ..SandboxLimits::default()
            },
        )
        .unwrap();
        let mut clip = generated_clip(host.load_plugin_package(trap_package()).unwrap());
        clip.transform.scale_x = 0.5;
        let size = (480, 480);
        let stage = Bounds::new(Point::default(), gpui::size(px(480.), px(480.)));
        let inside = point(px(150.), px(100.));
        let outside = point(px(100.), px(100.));

        let mut gizmo = InkQueries::default();
        let start = Instant::now();
        assert_eq!(
            content_rect_of(
                &mut gizmo,
                Some(&host),
                &clip,
                size,
                start + INK_QUERY_TIMEOUT
            ),
            Err(InkQueryError::Pending)
        );
        assert!(start.elapsed() < Duration::from_millis(500));

        let mut picking = InkQueries::default();
        let start = Instant::now();
        let mut ink_at = |pointer, deadline| {
            scene_clip_has_ink(
                &mut picking,
                Some(&host),
                &clip,
                size,
                stage,
                pointer,
                deadline,
            )
        };
        assert_eq!(ink_at(inside, start + INK_QUERY_TIMEOUT), None);
        assert!(start.elapsed() < Duration::from_millis(500));
        // Outside the clip's box no ink can change the answer.
        assert_eq!(ink_at(outside, Instant::now()), Some(false));
        // The trap settles the pick: the clip stays selectable by its box.
        let until = Instant::now() + Duration::from_secs(30);
        while ink_at(inside, Instant::now()).is_none() {
            assert!(Instant::now() < until, "the looping worker never trapped");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(ink_at(inside, Instant::now()), Some(true));
        assert_eq!(ink_at(outside, Instant::now()), Some(false));

        // Once the worker reports the trap, the fallback is cached and no new worker starts
        // for the same inputs until the retry is due.
        let until = Instant::now() + Duration::from_secs(30);
        while !gizmo.poll() {
            assert!(Instant::now() < until, "the looping worker never trapped");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            content_rect_of(&mut gizmo, Some(&host), &clip, size, Instant::now()),
            Err(InkQueryError::Fallback)
        );
        assert!(gizmo.pending.is_none());
    }

    fn hello_host() -> (tempfile::TempDir, PluginHost, SceneClip) {
        let cache = tempfile::tempdir().unwrap();
        let mut host = PluginHost::new(cache.path()).unwrap();
        let package = PluginPackage::from_bytes(include_bytes!(
            "../../../../crates/plugin-host/tests/fixtures/hello-1.0.0.amplugin"
        ))
        .unwrap();
        let clip = generated_clip(host.load_plugin_package(package).unwrap());
        (cache, host, clip)
    }

    #[core::prelude::v1::test]
    fn clearing_ink_queries_discards_an_in_flight_result() {
        let (send, receiver) = mpsc::channel();
        let mut queries = InkQueries {
            pending: Some(PendingInk {
                key: Some(1),
                receiver,
                deferred: false,
                started: Instant::now(),
                wedged_after: TEST_WEDGED_AFTER,
                timed_out: false,
            }),
            ..InkQueries::default()
        };
        queries.clear();
        send.send(Outcome::Final(Some(Frame {
            size: (1, 1),
            pixels: vec![255; 4],
        })))
        .unwrap();
        assert!(!queries.poll());
        assert!(queries.pending.is_none());
        assert!(queries.done.is_empty());
    }

    /// A wedge limit for hand-made pending jobs in tests.
    const TEST_WEDGED_AFTER: Duration = Duration::from_secs(30);

    #[core::prelude::v1::test]
    fn a_wedged_ink_worker_is_replaced_and_its_input_retried_after_the_backoff() {
        let (_cache, host, clip) = hello_host();
        let size = (480, 480);
        let mut single = clip.clone();
        single.effects.clear();
        single.transition = None;
        single.transform = Transform::default();
        let key = hash_query_inputs(&(&single, size, host.generation()));
        // A worker that never answers: the test keeps its sender alive.
        let (_send, receiver) = mpsc::channel();
        let mut queries = InkQueries::default();
        queries.pending = Some(PendingInk {
            key: Some(key),
            receiver,
            deferred: false,
            started: queries.clock.now(),
            wedged_after: TEST_WEDGED_AFTER,
            timed_out: true,
        });
        queries
            .clock
            .advance(TEST_WEDGED_AFTER.saturating_sub(Duration::from_millis(1)));
        assert!(!queries.poll(), "not wedged yet");
        queries.clock.advance(Duration::from_millis(1));
        assert!(queries.poll(), "abandoning the worker redraws");
        assert!(queries.pending.is_none(), "the worker slot is free again");
        // The wedged input is cached as the fallback: no wait, no new worker.
        assert_eq!(
            content_rect_of(
                &mut queries,
                Some(&host),
                &clip,
                size,
                Instant::now() + Duration::from_secs(30)
            ),
            Err(InkQueryError::Fallback)
        );
        assert!(queries.pending.is_none());
        assert_eq!(queries.blocking_waits, 0);
        // Other inputs get a fresh worker.
        let mut other = clip.clone();
        other.source_time = Time(other.source_time.0 + 1);
        assert!(
            content_rect_of(
                &mut queries,
                Some(&host),
                &other,
                size,
                Instant::now() + Duration::from_secs(30)
            )
            .is_ok()
        );
        // Once the backoff passes, the wedged input gets a new worker and its real answer.
        queries.clock.advance(Duration::from_secs(2));
        assert!(
            content_rect_of(
                &mut queries,
                Some(&host),
                &clip,
                size,
                Instant::now() + Duration::from_secs(30)
            )
            .is_ok()
        );
    }

    #[core::prelude::v1::test]
    fn a_temporary_ink_failure_waits_for_the_backoff_and_a_permanent_one_stays() {
        let (_cache, host, clip) = hello_host();
        let size = (480, 480);
        let mut single = clip.clone();
        single.effects.clear();
        single.transition = None;
        single.transform = Transform::default();
        let key = hash_query_inputs(&(&single, size, host.generation()));
        let finished = |queries: &mut InkQueries, outcome| {
            let (send, receiver) = mpsc::channel();
            send.send(outcome).unwrap();
            queries.pending = Some(PendingInk {
                key: Some(key),
                receiver,
                deferred: false,
                started: queries.clock.now(),
                wedged_after: TEST_WEDGED_AFTER,
                timed_out: false,
            });
            assert!(queries.poll());
        };
        let query = |queries: &mut InkQueries| {
            content_rect_of(queries, Some(&host), &clip, size, Instant::now())
        };

        let mut queries = InkQueries::default();
        finished(&mut queries, Outcome::Temporary(None));
        queries.clock.advance(Duration::from_millis(1_999));
        assert_eq!(query(&mut queries), Err(InkQueryError::Fallback));
        assert!(queries.pending.is_none(), "no retry before the backoff");
        queries.clock.advance(Duration::from_millis(1));
        // The retry is due: a worker starts (the expired budget reports it as pending).
        assert_eq!(query(&mut queries), Err(InkQueryError::Pending));
        assert!(queries.pending.is_some(), "the retry started a worker");

        let mut queries = InkQueries::default();
        finished(&mut queries, Outcome::Final(None));
        queries.clock.advance(Duration::from_secs(1_000));
        assert_eq!(query(&mut queries), Err(InkQueryError::Fallback));
        assert!(
            queries.pending.is_none(),
            "a permanent failure is not retried"
        );
    }

    #[core::prelude::v1::test]
    fn a_running_job_that_outlived_one_budget_is_not_waited_on_again() {
        let (send, receiver) = mpsc::channel();
        let mut queries = InkQueries {
            pending: Some(PendingInk {
                key: Some(1),
                receiver,
                deferred: false,
                started: Instant::now(),
                wedged_after: TEST_WEDGED_AFTER,
                timed_out: false,
            }),
            ..InkQueries::default()
        };
        assert_eq!(
            queries.wait(Duration::from_millis(10)).err(),
            Some(InkQueryError::Pending)
        );
        assert_eq!(queries.blocking_waits, 1);
        let start = Instant::now();
        assert_eq!(
            queries.wait(Duration::from_secs(30)).err(),
            Some(InkQueryError::Pending)
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(queries.blocking_waits, 1, "the second action did not block");
        send.send(Outcome::Final(Some(Frame {
            size: (1, 1),
            pixels: vec![255; 4],
        })))
        .unwrap();
        assert!(queries.poll());
        assert!(
            queries
                .done
                .iter()
                .any(|(key, entry)| *key == 1 && entry.value.is_some())
        );
    }

    #[core::prelude::v1::test]
    fn expired_ui_budget_still_converges_to_exact_ink() {
        let (_cache, mut host, clip) = hello_host();
        let size = (480, 480);
        let mut queries = InkQueries::default();
        // An expired action budget makes the initial fallback deterministic even
        // with a quick plugin. The same worker must still populate the cache.
        assert_eq!(
            content_rect_of(&mut queries, Some(&host), &clip, size, Instant::now()),
            Err(InkQueryError::Pending)
        );
        let until = Instant::now() + Duration::from_secs(3);
        while !queries.poll() {
            assert!(
                Instant::now() < until,
                "the ink worker did not publish a result"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let reference = host.resolve(
            &Scene {
                canvas: size,
                clips: vec![clip.clone()],
                background: [0; 4],
            },
            size,
        );
        let expected = content_rect_of(
            &mut queries,
            None,
            &reference.clips[0],
            size,
            Instant::now(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            content_rect_of(&mut queries, Some(&host), &clip, size, Instant::now()),
            Ok(Some(expected))
        );
        let stage = Bounds::new(Point::default(), gpui::size(px(480.), px(480.)));
        assert_eq!(
            scene_clip_has_ink(
                &mut queries,
                Some(&host),
                &clip,
                size,
                stage,
                point(px(40.), px(40.)),
                Instant::now(),
            ),
            Some(false)
        );
    }

    #[core::prelude::v1::test]
    fn normal_plugin_keeps_exact_bounds_and_ink_picking() {
        let (_cache, mut host, clip) = hello_host();
        let size = (480, 480);
        let stage = Bounds::new(Point::default(), gpui::size(px(480.), px(480.)));

        let reference = host.resolve(
            &Scene {
                canvas: size,
                clips: vec![clip.clone()],
                background: [0; 4],
            },
            size,
        );
        let mut queries = InkQueries::default();
        let expected = content_rect_of(
            &mut queries,
            None,
            &reference.clips[0],
            size,
            Instant::now(),
        )
        .unwrap()
        .unwrap();
        // Leave headroom for scheduling on a loaded CI runner.
        let deadline = || Instant::now() + Duration::from_secs(3);
        let actual = content_rect_of(&mut queries, Some(&host), &clip, size, deadline())
            .unwrap()
            .unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            scene_clip_has_ink(
                &mut queries,
                Some(&host),
                &clip,
                size,
                stage,
                stage.center(),
                deadline(),
            ),
            Some(true)
        );
        assert_eq!(
            scene_clip_has_ink(
                &mut queries,
                Some(&host),
                &clip,
                size,
                stage,
                point(px(40.), px(40.)),
                deadline(),
            ),
            Some(false)
        );
    }

    #[core::prelude::v1::test]
    fn fitted_bounds_drive_gizmos_and_picking_without_hitting_letterbox_bars() {
        let canvas = Bounds::new(Point::default(), size(px(100.), px(100.)));
        let mut clip = animathio_core::SceneClip {
            id: ClipId(1),
            track: TrackId(1),
            kind: ClipKind::Image(AssetId::of(b"image")),
            fit: Fit::Contain,
            source_time: Time(0),
            source_taps: Vec::new(),
            transform: Transform::default(),
            params: BTreeMap::new(),
            effects: vec![],
            transition: None,
        };
        let fitted = fitted_transform(&clip, (100, 100), Some((200, 100)));
        assert!(!contains_clip(fitted, canvas, point(px(50.), px(10.))));
        assert!(contains_clip(fitted, canvas, point(px(50.), px(50.))));
        assert_eq!(
            hit_handle(fitted, canvas, point(px(0.), px(25.))),
            Some(Handle::Scale(-0.5, -0.5))
        );
        clip.fit = Fit::Cover;
        let fitted = fitted_transform(&clip, (100, 100), Some((200, 100)));
        assert!(contains_clip(fitted, canvas, point(px(50.), px(10.))));
        assert_eq!(fitted, Transform::default());
        clip.fit = Fit::Original;
        let fitted = fitted_transform(&clip, (100, 100), Some((20, 40)));
        assert!((fitted.scale_x - 0.2).abs() < 1e-9);
        assert!((fitted.scale_y - 0.4).abs() < 1e-9);
    }

    #[core::prelude::v1::test]
    fn pointer_hits_respect_stacking_bounds_audio_and_time() {
        let mut project = Project::default();
        for (track, clip_id, scale, kind) in [
            (1, 1, 1.0, ClipKind::Image(AssetId::of(b"back"))),
            (2, 2, 0.5, ClipKind::Image(AssetId::of(b"front"))),
            (3, 3, 1.0, ClipKind::Audio(AssetId::of(b"sound"))),
            (
                4,
                4,
                1.0,
                animathio_plugin_api::sources::text("Hi".into(), 0.1, [255; 4]),
            ),
        ] {
            Command::AddTrack {
                track: Track::new(TrackId(track), "T"),
                index: (track - 1) as usize,
            }
            .apply(&mut project)
            .unwrap();
            if let ClipKind::Image(id) | ClipKind::Audio(id) = &kind {
                Command::AddAsset {
                    id: id.clone(),
                    asset: animathio_core::Asset {
                        name: "a".into(),
                        media_type: "application/octet-stream".into(),
                    },
                }
                .apply(&mut project)
                .unwrap();
            }
            let mut clip = Clip::new(
                ClipId(clip_id),
                kind,
                animathio_core::TimeRange::new(Time(0), Time(TICKS_PER_SECOND)).unwrap(),
            );
            clip.transform.scale_x = scale;
            clip.transform.scale_y = scale;
            Command::AddClip {
                track: TrackId(track),
                clip,
            }
            .apply(&mut project)
            .unwrap();
        }
        let stage = Bounds::new(point(px(0.), px(0.)), size(px(800.), px(450.)));
        let ink = std::cell::Cell::new(Some(true));
        let hits = |x: f32, y: f32, time: Time, all: bool| {
            clips_under_pointer(
                &project,
                time,
                stage,
                point(px(x), px(y)),
                all,
                &mut |clip| {
                    if matches!(clip.kind, ClipKind::Plugin { .. } | ClipKind::Vector(_)) {
                        ink.get()
                    } else {
                        Some(true)
                    }
                },
            )
        };
        let at = |x: f32, y: f32, time: Time| {
            let hits = hits(x, y, time, true);
            assert!(!hits.undecided);
            hits.clips
        };
        // Centre: text on top, then both media clips, upper track first; audio never picks.
        assert_eq!(at(400., 225., Time(0)), [ClipId(4), ClipId(2), ClipId(1)]);
        // Without the whole stack, the search ends at the topmost hit.
        assert_eq!(hits(400., 225., Time(0), false).clips, [ClipId(4)]);
        // Unknown text ink leaves the pick open instead of guessing either clip.
        ink.set(None);
        for all in [false, true] {
            assert_eq!(
                hits(400., 225., Time(0), all),
                PointerHits {
                    clips: Vec::new(),
                    undecided: true
                }
            );
        }
        // Transparent text pixels do not pick the text clip, media still does.
        ink.set(Some(false));
        assert_eq!(at(400., 225., Time(0)), [ClipId(2), ClipId(1)]);
        // Outside the half-size clip only the large one remains.
        assert_eq!(at(50., 50., Time(0)), [ClipId(1)]);
        // Outside the canvas and after the clips end: nothing.
        assert_eq!(at(-5., 10., Time(0)).len(), 0);
        assert_eq!(at(400., 225., Time(2 * TICKS_PER_SECOND)).len(), 0);
    }

    #[core::prelude::v1::test]
    fn picking_selects_frontmost_cycles_and_clears_empty() {
        let hits = [ClipId(3), ClipId(2), ClipId(1)];
        assert_eq!(
            pick_from_stack(&hits, Some(ClipId(1)), false),
            Some(ClipId(3))
        );
        assert_eq!(
            pick_from_stack(&hits, Some(ClipId(3)), true),
            Some(ClipId(2))
        );
        assert_eq!(
            pick_from_stack(&hits, Some(ClipId(1)), true),
            Some(ClipId(3))
        );
        assert_eq!(
            pick_from_stack(&hits, Some(ClipId(99)), true),
            Some(ClipId(3))
        );
        assert_eq!(pick_from_stack(&[], Some(ClipId(1)), true), None);
    }
    #[core::prelude::v1::test]
    fn fit_and_rotated_hit_testing_share_canvas_coordinates() {
        let stage = Bounds::new(point(px(20.), px(30.)), size(px(800.), px(600.)));
        let frame = canvas_bounds(stage, (1920, 1080), ViewerFit::Contain);
        assert_eq!(frame.center(), stage.center());
        let t = Transform {
            scale_x: 0.2,
            scale_y: 0.3,
            rotation: 0.7,
            ..Transform::default()
        };
        assert_eq!(
            hit_handle(t, frame, local_point(t, frame, 0., 0.)),
            Some(Handle::Move)
        );
        assert_eq!(
            hit_handle(t, frame, local_point(t, frame, -0.5, -0.5)),
            Some(Handle::Scale(-0.5, -0.5))
        );
        assert_eq!(hit_handle(t, frame, stage.origin), None);
        assert!(contains_clip(t, frame, local_point(t, frame, 0.49, 0.49)));
        assert!(!contains_clip(t, frame, local_point(t, frame, 0.6, 0.)));
        assert!(contains_clip(
            Transform {
                scale_x: -t.scale_x,
                ..t
            },
            frame,
            frame.center()
        ));
    }
    #[core::prelude::v1::test]
    fn mirrored_scale_keeps_its_sign_and_never_reaches_zero() {
        let frame = Bounds::new(Point::default(), size(px(1000.), px(500.)));
        let drag = GizmoDrag {
            id: ClipId(1),
            origin: Point::default(),
            transform: Transform {
                scale_x: -0.4,
                scale_y: 0.4,
                ..Transform::default()
            },
            handle: Handle::Scale(0.5, 0.),
            preserve_aspect: false,
            visible_scale: [1., 1.],
            content_offset: [0., 0.],
            rotation: std::cell::Cell::new(0.),
        };
        // The right handle of a mirrored clip sits at -0.2 of the canvas width;
        // dragging it 100 px (0.1) further left grows the mirrored width.
        let (t, _) = dragged_transform(&drag, frame, point(px(-100.), px(0.)), false, false);
        assert!((t.scale_x + 0.6).abs() < 1e-9, "{}", t.scale_x);
        // Dragging it past the centre flips the mirror instead of clamping at +0.001.
        let (t, _) = dragged_transform(&drag, frame, point(px(1000.), px(0.)), false, false);
        assert!((t.scale_x - 1.6).abs() < 1e-9, "{}", t.scale_x);
        // Landing within the dead zone keeps the sign of the dragged value.
        let (t, _) = dragged_transform(&drag, frame, point(px(199.8), px(0.)), false, false);
        assert_eq!(t.scale_x, -MIN_SCALE);
        let (t, _) = dragged_transform(&drag, frame, point(px(200.2), px(0.)), false, false);
        assert_eq!(t.scale_x, MIN_SCALE);
        // Shift keeps the aspect ratio of a mirrored clip, sign included.
        let (t, _) = dragged_transform(&drag, frame, point(px(-100.), px(0.)), true, false);
        assert!((t.scale_x / t.scale_y + 1.).abs() < 1e-9);
        assert!((t.scale_x + 0.6).abs() < 1e-9);
        assert!(min_magnitude(0.) > 0. && min_magnitude(-0.) < 0.);
    }

    #[core::prelude::v1::test]
    fn rotation_unwraps_across_the_negative_x_axis() {
        use std::f64::consts::{PI, TAU};
        assert!((unwrap_angle(0.5, 0.) - 0.5).abs() < 1e-12);
        // Raw atan2 differences jump by 2 pi at the -x axis; unwrapping continues.
        let start = 3. * PI / 4.; // pointer angle at drag start, near the -x axis
        let mut previous = 0.;
        let mut path = Vec::new();
        for step in 0..=24 {
            let true_delta = f64::from(step) * PI / 12.; // 0..2 pi, counter-clockwise
            let now = (start + true_delta).sin().atan2((start + true_delta).cos());
            let raw = now - start;
            previous = unwrap_angle(raw, previous);
            path.push(previous);
            assert!((previous - true_delta).abs() < 1e-9, "{step}: {previous}");
        }
        assert!(path.windows(2).all(|pair| pair[1] > pair[0]));
        assert!((path[24] - TAU).abs() < 1e-9);
    }

    #[core::prelude::v1::test]
    fn move_snaps_the_ink_box_not_the_clip_origin() {
        let frame = Bounds::new(Point::default(), size(px(1000.), px(1000.)));
        let drag = GizmoDrag {
            id: ClipId(1),
            origin: Point::default(),
            transform: Transform {
                x: 0.5,
                y: 0.5,
                scale_x: 1.,
                scale_y: 1.,
                ..Transform::default()
            },
            handle: Handle::Move,
            preserve_aspect: false,
            visible_scale: [0.2, 0.2],
            // Ink centred 0.25 of the unit box right of the clip centre.
            content_offset: [0.25, 0.],
            rotation: std::cell::Cell::new(0.),
        };
        let (t, guides) = dragged_transform(&drag, frame, point(px(-250.), px(0.)), false, true);
        // Moving the origin 0.25 left puts the ink box centre on 0.5: snapped, origin at 0.25.
        assert!((t.x - 0.25).abs() < 1e-9, "{}", t.x);
        assert_eq!(guides[0], Some(0.5));
        // The origin on the centre line (ink off to the side) must not snap.
        let (t, guides) = dragged_transform(&drag, frame, point(px(0.), px(0.)), false, true);
        assert!((t.x - 0.5).abs() < 1e-9, "{}", t.x);
        assert_eq!(guides[0], None);
    }

    #[core::prelude::v1::test]
    fn move_snaps_edges_and_shift_scale_preserves_aspect() {
        let frame = Bounds::new(Point::default(), size(px(1000.), px(500.)));
        let drag = GizmoDrag {
            id: ClipId(1),
            origin: Point::default(),
            transform: Transform {
                x: 0.3,
                scale_x: 0.2,
                scale_y: 0.4,
                ..Transform::default()
            },
            handle: Handle::Move,
            preserve_aspect: false,
            visible_scale: [1., 1.],
            content_offset: [0., 0.],
            rotation: std::cell::Cell::new(0.),
        };
        let (t, guides) = dragged_transform(&drag, frame, point(px(99.), px(0.)), false, true);
        assert!((t.x - 0.4).abs() < 0.0001);
        assert_eq!(guides[0], Some(0.5));
        let drag = GizmoDrag {
            handle: Handle::Scale(0.5, 0.5),
            preserve_aspect: false,
            visible_scale: [1., 1.],
            content_offset: [0., 0.],
            rotation: std::cell::Cell::new(0.),
            ..drag
        };
        let (t, _) = dragged_transform(&drag, frame, point(px(50.), px(10.)), true, false);
        assert!((t.scale_y / t.scale_x - 2.).abs() < 0.0001);
    }
}
