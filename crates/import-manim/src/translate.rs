//! Interpretation of a parsed Manim scene into a validated v2 [`Project`],
//! rebuilt exclusively through [`Command`]s. Positions are mapped from the
//! Manim frame (14.22 × 8 units, origin at the canvas centre) to normalized
//! coordinates; the timeline is rebuilt sequentially from `self.play`/`self.wait`.

use crate::ast::{
    self, Anim, AnimKind, AxisRange, BLUE_D, BLUE_E, DeclKind, Method, MobjectDecl, MobjectExpr,
    MobjectExprKind, Stmt, StmtKind, Style3d,
};
use crate::{Asset, ImportError, ManimOptions, Report, Rgba};
use animathio_core::{
    Asset as CoreAsset, AssetId, Clip, ClipId, ClipKind, Command, FrameRate, Interpolation,
    Keyframe, Project, TICKS_PER_SECOND, Target, Time, TimeRange, Track, TrackId, Transform,
    TransformProperty,
};
use animathio_plugin_api::sources::{PathElement, Shape, Stroke};
use std::collections::BTreeMap;
use std::path::{Component, Path};

/// Manim frame width in scene units.
const FRAME_WIDTH: f64 = 14.22;
/// Manim frame height in scene units.
const FRAME_HEIGHT: f64 = 8.0;
/// Output canvas resolution, as in Manim's default config.
const CANVAS_WIDTH: u32 = 1920;
/// Output canvas height.
const CANVAS_HEIGHT: u32 = 1080;
/// Pixels per Manim scene unit (1920 / 14.22 ≈ 1080 / 8).
const PX_PER_UNIT: f64 = 135.0;
/// Default output frame rate.
const DEFAULT_FPS: u32 = 30;
/// Default animation run time in seconds.
const DEFAULT_RUN_TIME: f64 = 1.0;
/// Manim's default `next_to` buffer in scene units.
const NEXT_TO_BUFF: f64 = 0.25;
/// Manim's default `to_edge` buffer in scene units.
const TO_EDGE_BUFF: f64 = 0.5;
/// Nominal on-screen stroke width in pixels.
const STROKE_PX: f64 = 4.0;
/// Nominal size of an unresolved image, in scene units.
const IMAGE_SIZE: (f64, f64) = (6.0, 4.0);
/// Reverse-domain plugin id for the `latex` plugin (Tex/MathTex clips).
const LATEX_PLUGIN: &str = "org.animathio.latex";
/// Reverse-domain plugin id for the `math-3d` plugin (3D mobject clips).
const MATH_3D_PLUGIN: &str = "org.animathio.math-3d";
/// Maximum size of a single embedded image, in bytes.
const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
/// Image file extensions accepted for embedding.
const ALLOWED_IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "svg"];
/// One successfully resolved image: `(name, media type, bytes)`.
type ResolvedImage = (String, String, Vec<u8>);
/// Resolution result: either a validated image or a rejection reason.
type ImageResolution = Result<ResolvedImage, String>;

/// Interpreted, mutable state for one mobject.
#[derive(Clone, Debug)]
struct Mobject {
    kind: Kind,
    center: (f64, f64),
    /// Depth of a 3D mobject's centre (2D mobjects keep it at 0).
    center_z: f64,
    scale: f64,
    /// Rotation in radians, Manim convention (counter-clockwise, y-up).
    rotation: f64,
    /// Natural extent in scene units, used for `next_to`/`to_edge` layout.
    size: (f64, f64),
    /// Base normalized scale: shapes use `size / frame`, text/latex/images use 1.
    normalized_scale: (f64, f64),
    /// Base opacity.
    opacity: f64,
    /// Fill of a 3D shape.
    style: Option<Box<Style3d>>,
}

/// One timed camera change in scene seconds.
#[derive(Clone, Copy, Debug)]
struct CameraEvent {
    time: f64,
    kind: CameraEventKind,
}

#[derive(Clone, Copy, Debug)]
enum CameraEventKind {
    SetOrientation {
        phi: Option<f64>,
        theta: Option<f64>,
        zoom: Option<f64>,
    },
    SetSpin(f64),
}

/// One half-open scene-time interval `[start, end)` (in ticks) with constant
/// `phi`, `zoom` and `spin` (deg/s) and linearly integrated `theta`.
#[derive(Clone, Copy, Debug)]
struct CameraSegment {
    start: i64,
    end: i64,
    phi: f64,
    theta_start: f64,
    spin: f64,
    zoom: f64,
}

/// Camera state projected onto one 3D clip's local time.
struct ClipCamera {
    initial: CameraState,
    keyframes: Vec<(Target, Time, f64, Interpolation)>,
    theta_wrap_overflow: bool,
}

/// Maximum number of 720-degree wrap splits emitted for one clip's `theta`
/// track, preventing pathological spin rates from producing huge keyframe lists.
const MAX_THETA_WRAPS: usize = 256;
/// `math-3d` clamps `theta` to `[-720, 720]` degrees.
const THETA_LIMIT: f64 = 720.0;
/// Most objects one shared-depth clip may hold: the math-3d plugin rejects a
/// longer `objects` list with a `limit-exceeded` diagnostic, so a bigger group
/// splits into several clips that share the same camera.
const MAX_OBJECTS_PER_CLIP: usize = 16;
/// Slope of the appear/disappear window expressions: one second outside the
/// window moves the value by this much, so every sampled frame outside the
/// window clamps to 0 while no frame inside lands in the translucent band
/// (frames are at least milliseconds apart, the band is microseconds wide).
const WINDOW_SCALE: f64 = 1_000_000.0;

/// How one 3D mobject's on-screen time is expressed inside a shared `objects`
/// entry. The plugin clamps every per-object number to its schema range on
/// every frame, so a steep linear window is a hard cut and a linear ramp is an
/// exact fade; anything else (eased or stacked fades, animated centres) cannot
/// be one entry, and the mobject keeps its own clip.
#[derive(Clone, Copy, Debug)]
enum ShareKind {
    /// No animation: on screen from `appear` until it is removed.
    Static,
    /// One linear opacity fade: 0 -> 1 (`from = 0`) or 1 -> 0 (`from = 1`),
    /// starting at `start` scene seconds and lasting `run` seconds.
    Fade { from: f64, start: f64, run: f64 },
}

/// One planned shared-depth clip: 3D mobjects that are on screen together, in
/// declaration order, each with how it joins and its own time range.
struct GroupPlan {
    /// `(name, share kind, appear, end)` in declaration order.
    members: Vec<(String, ShareKind, f64, f64)>,
}

/// Scene-wide `ThreeDScene` camera state, as `math-3d` degrees. Manim's
/// `ThreeDCamera` starts looking straight down (`phi = 0`, `theta = -90`).
#[derive(Clone, Copy, Debug)]
struct CameraState {
    phi: f64,
    theta: f64,
    zoom: f64,
    spin: f64,
}

impl Default for CameraState {
    fn default() -> Self {
        Self {
            phi: 0.0,
            theta: -90.0,
            zoom: 1.0,
            spin: 0.0,
        }
    }
}

/// Resolved clip source for one mobject.
#[derive(Clone, Debug)]
enum Kind {
    Text {
        text: String,
        font_size_px: f64,
        color: Rgba,
    },
    Tex {
        source: String,
        mode: String,
        size_px: f64,
        color: Rgba,
    },
    Shape {
        geom: ShapeGeom,
        stroke: Option<Rgba>,
        fill: Option<Rgba>,
    },
    Image {
        path: String,
    },
    /// A `math-3d` raster-source clip (the `ThreeDScene` subset).
    ThreeD {
        geom: ThreeDGeom,
    },
    /// A known 3D mobject the mapping cannot express; the skip warning was
    /// already emitted at declaration, so it never reaches a clip.
    Unsupported3D,
}

/// Mapped `math-3d` object geometry in scene units.
#[derive(Clone, Debug)]
enum ThreeDGeom {
    Axes {
        x_range: Option<AxisRange>,
        y_range: Option<AxisRange>,
        z_range: Option<AxisRange>,
    },
    Sphere {
        radius: f64,
    },
    Cube {
        side: f64,
    },
    Torus {
        major: f64,
        minor: Option<f64>,
    },
    Cylinder {
        radius: f64,
        height: f64,
        direction: (f64, f64, f64),
    },
    Cone {
        base_radius: f64,
        height: f64,
        direction: (f64, f64, f64),
    },
    Prism {
        dimensions: (f64, f64, f64),
    },
    Line {
        direction: (f64, f64, f64),
        length: f64,
        thickness: f64,
    },
    Arrow {
        direction: (f64, f64, f64),
        length: f64,
        thickness: f64,
        tip_height: f64,
        tip_radius: f64,
    },
    Surface {
        x_expr: String,
        y_expr: String,
        z_expr: String,
        u_range: (f64, f64),
        v_range: (f64, f64),
    },
}

/// Shape geometry in local scene units (centred, y-up).
#[derive(Clone, Debug)]
enum ShapeGeom {
    Rect,
    Ellipse,
    Path { verbs: Vec<LocalVerb> },
}

/// Path verb in local, centred scene units.
#[derive(Clone, Debug)]
enum LocalVerb {
    Move((f64, f64)),
    Line((f64, f64)),
    Close,
}

/// One pending keyframe, in absolute scene seconds.
#[derive(Clone, Debug)]
struct KeyEvent {
    clip: String,
    target: Target,
    time: f64,
    value: f64,
    interp: Interpolation,
}

/// Sequential interpretation state.
#[derive(Default)]
struct State {
    mobjects: BTreeMap<String, Mobject>,
    groups: BTreeMap<String, Vec<String>>,
    order: Vec<String>,
    decl_pos: BTreeMap<String, (usize, usize, String)>,
    first_appear: BTreeMap<String, f64>,
    last_end: BTreeMap<String, f64>,
    events: Vec<KeyEvent>,
    cursor: f64,
    camera_events: Vec<CameraEvent>,
}

pub(crate) fn translate(
    source: &str,
    options: &ManimOptions,
) -> Result<(Project, Vec<Asset>, Report), ImportError> {
    let mut report = Report::default();
    let (scene, parse_warnings) =
        ast::parse(source, options.scene.as_deref()).map_err(|e| match e {
            ast::ParseError::NoScene => ImportError::NoScene,
            ast::ParseError::SceneNotFound(name) => ImportError::SceneNotFound(name),
        })?;
    report.warnings.extend(parse_warnings);

    let mut state = State::default();

    // Hoist mobject declarations so the timeline pass can reference them in any
    // statement order; declarations do not advance the cursor. Group members are
    // resolved lazily, so `VGroup(a, b)` may reference members declared later.
    for stmt in &scene.statements {
        if let StmtKind::Declare { name, expr } = &stmt.kind {
            if state.mobjects.contains_key(name) || state.groups.contains_key(name) {
                report.warn(
                    stmt.line,
                    stmt.column,
                    format!("mobject `{name}` is declared more than once; the later value wins"),
                    stmt.snippet.clone(),
                );
            }
            define_expr(expr, name, &mut state, &mut report);
            state
                .decl_pos
                .insert(name.clone(), (stmt.line, stmt.column, stmt.snippet.clone()));
        }
    }

    for stmt in &scene.statements {
        interpret(stmt, &mut state, &mut report);
    }

    let scene_end = state.cursor.max(1.0);
    build_project(scene_end, &state, options, report)
}

#[allow(clippy::too_many_lines)] // One arm per statement kind keeps the dispatcher together.
fn interpret(stmt: &Stmt, state: &mut State, report: &mut Report) {
    match &stmt.kind {
        StmtKind::Declare { .. } => {}
        StmtKind::Unsupported { message } => {
            report.warn(
                stmt.line,
                stmt.column,
                message.clone(),
                stmt.snippet.clone(),
            );
        }
        StmtKind::Wait { seconds } => {
            state.cursor += seconds.max(0.0);
        }
        StmtKind::Add { targets } => {
            for target in targets {
                let Some(name) = resolve_expr(target, state, report) else {
                    continue;
                };
                for member in target_members(&name, state) {
                    if state.mobjects.contains_key(&member) {
                        state.first_appear.entry(member).or_insert(state.cursor);
                    } else {
                        report.warn(
                            stmt.line,
                            stmt.column,
                            format!("self.add of unknown mobject `{member}`"),
                            stmt.snippet.clone(),
                        );
                    }
                }
            }
        }
        StmtKind::Remove { targets } => {
            for target in targets {
                let Some(name) = resolve_expr(target, state, report) else {
                    continue;
                };
                for member in target_members(&name, state) {
                    if state.mobjects.contains_key(&member) {
                        state.last_end.insert(member, state.cursor);
                    } else {
                        report.warn(
                            stmt.line,
                            stmt.column,
                            format!("self.remove of unknown mobject `{member}`"),
                            stmt.snippet.clone(),
                        );
                    }
                }
            }
        }
        StmtKind::SetCameraOrientation {
            phi,
            theta,
            zoom,
            unsupported,
        } => {
            if phi.is_some() || theta.is_some() || zoom.is_some() {
                state.camera_events.push(CameraEvent {
                    time: state.cursor,
                    kind: CameraEventKind::SetOrientation {
                        phi: *phi,
                        theta: *theta,
                        zoom: *zoom,
                    },
                });
            }
            if !unsupported.is_empty() {
                report.warn(
                    stmt.line,
                    stmt.column,
                    format!(
                        "camera option{} {} {} not supported; ignored",
                        if unsupported.len() == 1 { "" } else { "s" },
                        unsupported.join(", "),
                        if unsupported.len() == 1 { "is" } else { "are" },
                    ),
                    stmt.snippet.clone(),
                );
            }
        }
        StmtKind::BeginCameraRotation { rate } => {
            state.camera_events.push(CameraEvent {
                time: state.cursor,
                kind: CameraEventKind::SetSpin(*rate),
            });
        }
        StmtKind::Mutate {
            target,
            method,
            animated,
        } => {
            if *animated {
                report.warn(
                    stmt.line,
                    stmt.column,
                    format!("`{target}.animate` outside `self.play` ignored"),
                    stmt.snippet.clone(),
                );
                return;
            }
            let Some(mut mob) = state.mobjects.get(target).cloned() else {
                report.warn(
                    stmt.line,
                    stmt.column,
                    format!("method call on unknown mobject `{target}`"),
                    stmt.snippet.clone(),
                );
                return;
            };
            let placement = placement_for(method, &mob, state);
            apply_method(
                &mut mob,
                method,
                placement,
                stmt.line,
                stmt.column,
                &stmt.snippet,
                report,
            );
            state.mobjects.insert(target.clone(), mob);
        }
        StmtKind::MutateExpr { expr, animated } => {
            if *animated {
                report.warn(
                    stmt.line,
                    stmt.column,
                    "`<expr>.animate` outside `self.play` ignored".to_owned(),
                    stmt.snippet.clone(),
                );
                return;
            }
            // Evaluating the expression applies its chained methods as side
            // effects (e.g. `VGroup(a, b).arrange(DOWN)` repositions members).
            let _ = resolve_expr(expr, state, report);
        }
        StmtKind::Play {
            animations,
            run_time,
            rate_func,
        } => {
            interpret_play(
                animations,
                *run_time,
                rate_func.as_deref(),
                state,
                stmt,
                report,
            );
        }
    }
}

fn interpret_play(
    animations: &[Anim],
    play_run_time: Option<f64>,
    rate_func: Option<&str>,
    state: &mut State,
    stmt: &Stmt,
    report: &mut Report,
) {
    let base_run = play_run_time.unwrap_or(DEFAULT_RUN_TIME);
    let mut play_duration = base_run;
    for anim in animations {
        let run = match anim {
            Anim::Simple { run_time, .. } | Anim::Transform { run_time, .. } => {
                run_time.unwrap_or(base_run)
            }
            Anim::Animate { .. } | Anim::Unsupported { .. } => base_run,
        };
        play_duration = play_duration.max(run);
    }
    let interp = match rate_func {
        Some("linear") | None => Interpolation::Linear,
        Some("smooth") => Interpolation::EaseInOut,
        Some(other) => {
            report.warn(
                stmt.line,
                stmt.column,
                format!("unsupported rate_func `{other}`; using linear"),
                stmt.snippet.clone(),
            );
            Interpolation::Linear
        }
    };

    for anim in animations {
        let run = match anim {
            Anim::Simple { run_time, .. } | Anim::Transform { run_time, .. } => {
                run_time.unwrap_or(base_run)
            }
            Anim::Animate { .. } | Anim::Unsupported { .. } => base_run,
        };
        apply_anim(anim, run, interp, state, stmt, report);
    }
    state.cursor += play_duration;
}

#[allow(clippy::too_many_lines)]
fn apply_anim(
    anim: &Anim,
    run: f64,
    interp: Interpolation,
    state: &mut State,
    stmt: &Stmt,
    report: &mut Report,
) {
    match anim {
        Anim::Unsupported { text } => {
            report.warn(
                stmt.line,
                stmt.column,
                format!("unsupported animation: {text}"),
                stmt.snippet.clone(),
            );
        }
        Anim::Transform { source, target, .. } => {
            let Some(source_name) = resolve_expr(source, state, report) else {
                return;
            };
            let Some(target_name) = resolve_expr(target, state, report) else {
                return;
            };
            report.warn(
                stmt.line,
                stmt.column,
                format!("Transform(`{source_name}`, `{target_name}`) approximated by a crossfade"),
                stmt.snippet.clone(),
            );
            for member in target_members(&source_name, state) {
                crossfade(&member, run, interp, state);
            }
            for member in target_members(&target_name, state) {
                crossfade(&member, run, interp, state);
            }
        }
        Anim::Simple { kind, target, .. } => {
            let Some(name) = resolve_expr(target, state, report) else {
                return;
            };
            for member in target_members(&name, state) {
                apply_simple_anim(*kind, &member, run, interp, state, stmt, report);
            }
        }
        Anim::Animate { target, method } => {
            for member in target_members(target, state) {
                let Some(mob) = state.mobjects.get(&member).cloned() else {
                    report.warn(
                        stmt.line,
                        stmt.column,
                        format!("animation targets unknown mobject `{member}`"),
                        stmt.snippet.clone(),
                    );
                    continue;
                };
                state
                    .first_appear
                    .entry(member.clone())
                    .or_insert(state.cursor);
                let placement = placement_for(method, &mob, state);
                apply_animate(
                    &member, &mob, method, placement, run, interp, state, stmt, report,
                );
            }
        }
    }
}

/// Apply one simple animation to a single concrete mobject.
fn apply_simple_anim(
    kind: AnimKind,
    target: &str,
    run: f64,
    interp: Interpolation,
    state: &mut State,
    stmt: &Stmt,
    report: &mut Report,
) {
    let Some(mob) = state.mobjects.get(target).cloned() else {
        report.warn(
            stmt.line,
            stmt.column,
            format!("animation targets unknown mobject `{target}`"),
            stmt.snippet.clone(),
        );
        return;
    };
    state
        .first_appear
        .entry(target.to_owned())
        .or_insert(state.cursor);
    let start = state.cursor;
    let end = start + run;
    // A transform scale would zoom the whole canvas-sized raster, so a 3D
    // mobject grows with an opacity fade instead.
    if kind == AnimKind::GrowFromCenter
        && matches!(mob.kind, Kind::ThreeD { .. } | Kind::Unsupported3D)
    {
        report.warn(
            stmt.line,
            stmt.column,
            format!(
                "animation `GrowFromCenter` on 3D mobject `{target}` is approximated by an opacity fade"
            ),
            stmt.snippet.clone(),
        );
        push_opacity(state, target, start, 0.0, end, 1.0, interp);
        return;
    }
    match kind {
        AnimKind::Write => {
            if matches!(mob.kind, Kind::Tex { .. }) {
                push_event(
                    state,
                    target,
                    Target::Param("reveal".to_owned()),
                    start,
                    0.0,
                    interp,
                );
                push_event(
                    state,
                    target,
                    Target::Param("reveal".to_owned()),
                    end,
                    1.0,
                    interp,
                );
            } else {
                push_opacity(state, target, start, 0.0, end, 1.0, interp);
            }
        }
        AnimKind::Create | AnimKind::FadeIn => {
            push_opacity(state, target, start, 0.0, end, 1.0, interp);
        }
        AnimKind::GrowFromCenter => {
            push_opacity(state, target, start, 0.0, end, 1.0, interp);
            let full = mob_transform(&mob);
            push_scale(
                state,
                target,
                start,
                end,
                full.scale_x,
                full.scale_y,
                interp,
            );
        }
        AnimKind::FadeOut => {
            push_opacity(state, target, start, 1.0, end, 0.0, interp);
            state.last_end.insert(target.to_owned(), end);
        }
        AnimKind::Indicate => {
            report.warn(
                stmt.line,
                stmt.column,
                format!("animation `Indicate` on `{target}` is not supported; skipped"),
                stmt.snippet.clone(),
            );
        }
        AnimKind::Transform | AnimKind::ReplacementTransform => unreachable!(),
    }
}

fn crossfade(target: &str, run: f64, interp: Interpolation, state: &mut State) {
    if !state.mobjects.contains_key(target) {
        return;
    }
    state
        .first_appear
        .entry(target.to_owned())
        .or_insert(state.cursor);
    let start = state.cursor;
    let end = start + run;
    push_opacity(state, target, start, 0.0, end, 1.0, interp);
}

#[allow(clippy::too_many_arguments, clippy::float_cmp, clippy::too_many_lines)] // Exact equality decides whether a component moved.
fn apply_animate(
    target: &str,
    mob: &Mobject,
    method: &Method,
    placement: Option<(f64, f64)>,
    run: f64,
    interp: Interpolation,
    state: &mut State,
    stmt: &Stmt,
    report: &mut Report,
) {
    let mut mob = mob.clone();
    let start = state.cursor;
    let end = start + run;
    if matches!(mob.kind, Kind::ThreeD { .. } | Kind::Unsupported3D) {
        apply_animate_3d(target, &mut mob, method, run, interp, state, stmt, report);
        return;
    }
    let before = mob_transform(&mob);
    match method {
        Method::Shift { delta } => {
            mob.center.0 += delta.0;
            mob.center.1 += delta.1;
        }
        Method::MoveTo { point } => {
            mob.center = (point.0, point.1);
        }
        Method::NextTo { .. } | Method::ToEdge { .. } => {
            if let Some(center) = placement {
                mob.center = center;
            }
        }
        Method::Scale { factor } => {
            mob.scale *= factor;
        }
        Method::Rotate { angle } => {
            mob.rotation += angle;
        }
        Method::Arrange { .. } => {
            report.warn(
                stmt.line,
                stmt.column,
                format!("`.animate.arrange` on `{target}` is not supported; skipped"),
                stmt.snippet.clone(),
            );
            return;
        }
        Method::Unsupported { name } => {
            report.warn(
                stmt.line,
                stmt.column,
                format!("unsupported `.animate` method `{name}` on `{target}`"),
                stmt.snippet.clone(),
            );
            return;
        }
    }
    let after = mob_transform(&mob);
    if before.x != after.x {
        push_event(
            state,
            target,
            Target::Transform(TransformProperty::X),
            start,
            before.x,
            interp,
        );
        push_event(
            state,
            target,
            Target::Transform(TransformProperty::X),
            end,
            after.x,
            interp,
        );
    }
    if before.y != after.y {
        push_event(
            state,
            target,
            Target::Transform(TransformProperty::Y),
            start,
            before.y,
            interp,
        );
        push_event(
            state,
            target,
            Target::Transform(TransformProperty::Y),
            end,
            after.y,
            interp,
        );
    }
    if before.scale_x != after.scale_x {
        push_event(
            state,
            target,
            Target::Transform(TransformProperty::ScaleX),
            start,
            before.scale_x,
            interp,
        );
        push_event(
            state,
            target,
            Target::Transform(TransformProperty::ScaleX),
            end,
            after.scale_x,
            interp,
        );
    }
    if before.scale_y != after.scale_y {
        push_event(
            state,
            target,
            Target::Transform(TransformProperty::ScaleY),
            start,
            before.scale_y,
            interp,
        );
        push_event(
            state,
            target,
            Target::Transform(TransformProperty::ScaleY),
            end,
            after.scale_y,
            interp,
        );
    }
    if before.rotation != after.rotation {
        push_event(
            state,
            target,
            Target::Transform(TransformProperty::Rotation),
            start,
            before.rotation,
            interp,
        );
        push_event(
            state,
            target,
            Target::Transform(TransformProperty::Rotation),
            end,
            after.rotation,
            interp,
        );
    }
    state.mobjects.insert(target.to_owned(), mob);
}

fn apply_method(
    mob: &mut Mobject,
    method: &Method,
    placement: Option<(f64, f64)>,
    line: usize,
    column: usize,
    snippet: &str,
    report: &mut Report,
) {
    match method {
        Method::Shift { delta } => {
            mob.center.0 += delta.0;
            mob.center.1 += delta.1;
            mob.center_z += delta.2;
        }
        Method::MoveTo { point } => {
            mob.center = (point.0, point.1);
            mob.center_z = point.2;
        }
        Method::NextTo { .. } | Method::ToEdge { .. } => {
            if let Some(center) = placement {
                mob.center = center;
            }
        }
        Method::Scale { factor } => {
            mob.scale *= factor;
        }
        Method::Rotate { angle } => {
            if matches!(mob.kind, Kind::ThreeD { .. } | Kind::Unsupported3D) {
                report.warn(
                    line,
                    column,
                    "rotating a 3D mobject is not supported; skipped",
                    snippet,
                );
                return;
            }
            mob.rotation += angle;
        }
        Method::Arrange { .. } => {
            // Arranging is a group-level operation; a plain mobject ignores it.
        }
        Method::Unsupported { name } => {
            report.warn(
                line,
                column,
                format!("unsupported method `{name}`"),
                snippet,
            );
        }
    }
}

/// Animated movement of a 3D mobject: `shift`/`move_to` keyframe the clip's
/// `center_x/y/z` parameters, the only position a raster-source clip honours.
/// Everything else stays unsupported, as for static calls.
#[allow(clippy::too_many_arguments)] // Mirrors `apply_animate`'s signature.
#[allow(clippy::float_cmp)] // Exact equality decides whether a component moved.
fn apply_animate_3d(
    target: &str,
    mob: &mut Mobject,
    method: &Method,
    run: f64,
    interp: Interpolation,
    state: &mut State,
    stmt: &Stmt,
    report: &mut Report,
) {
    let start = state.cursor;
    let end = start + run;
    let (before, after) = match method {
        Method::Shift { delta } => {
            let before = (mob.center.0, mob.center.1, mob.center_z);
            mob.center.0 += delta.0;
            mob.center.1 += delta.1;
            mob.center_z += delta.2;
            (before, (mob.center.0, mob.center.1, mob.center_z))
        }
        Method::MoveTo { point } => {
            let before = (mob.center.0, mob.center.1, mob.center_z);
            mob.center = (point.0, point.1);
            mob.center_z = point.2;
            (before, (point.0, point.1, point.2))
        }
        Method::Unsupported { name } => {
            report.warn(
                stmt.line,
                stmt.column,
                format!("unsupported `.animate` method `{name}` on `{target}`"),
                stmt.snippet.clone(),
            );
            return;
        }
        _ => {
            report.warn(
                stmt.line,
                stmt.column,
                format!("`.animate` method on 3D mobject `{target}` is not supported; skipped"),
                stmt.snippet.clone(),
            );
            return;
        }
    };
    for (param, (from, to)) in [
        ("center_x", (before.0, after.0)),
        ("center_y", (before.1, after.1)),
        ("center_z", (before.2, after.2)),
    ] {
        if from == to {
            continue;
        }
        push_event(
            state,
            target,
            Target::Param(param.to_owned()),
            start,
            from,
            interp,
        );
        push_event(
            state,
            target,
            Target::Param(param.to_owned()),
            end,
            to,
            Interpolation::Linear,
        );
    }
    state.mobjects.insert(target.to_owned(), mob.clone());
}

/// Precompute a neighbour/edge-dependent centre before mutating `state.mobjects`.
fn placement_for(method: &Method, mob: &Mobject, state: &State) -> Option<(f64, f64)> {
    match method {
        Method::NextTo { other, direction } => {
            let neighbour = state.mobjects.get(other)?;
            Some(next_to_center(mob, neighbour, *direction))
        }
        Method::ToEdge { direction } => Some(to_edge_center(mob, *direction)),
        _ => None,
    }
}

fn next_to_center(mob: &Mobject, neighbour: &Mobject, direction: (f64, f64)) -> (f64, f64) {
    let half_width =
        f64::midpoint(mob.size.0 * mob.scale, neighbour.size.0 * neighbour.scale) + NEXT_TO_BUFF;
    let half_height =
        f64::midpoint(mob.size.1 * mob.scale, neighbour.size.1 * neighbour.scale) + NEXT_TO_BUFF;
    (
        neighbour.center.0 + direction.0 * half_width,
        neighbour.center.1 + direction.1 * half_height,
    )
}

fn to_edge_center(mob: &Mobject, direction: (f64, f64)) -> (f64, f64) {
    let half_width = mob.size.0 * mob.scale / 2.0;
    let half_height = mob.size.1 * mob.scale / 2.0;
    let x = if direction.0.abs() > 1e-9 {
        direction.0 * (FRAME_WIDTH / 2.0 - half_width - TO_EDGE_BUFF).max(0.0)
    } else {
        mob.center.0
    };
    let y = if direction.1.abs() > 1e-9 {
        direction.1 * (FRAME_HEIGHT / 2.0 - half_height - TO_EDGE_BUFF).max(0.0)
    } else {
        mob.center.1
    };
    (x, y)
}

fn push_opacity(
    state: &mut State,
    clip: &str,
    start: f64,
    start_value: f64,
    end: f64,
    end_value: f64,
    interp: Interpolation,
) {
    push_event(
        state,
        clip,
        Target::Transform(TransformProperty::Opacity),
        start,
        start_value,
        interp,
    );
    push_event(
        state,
        clip,
        Target::Transform(TransformProperty::Opacity),
        end,
        end_value,
        Interpolation::Linear,
    );
}

/// `GrowFromCenter`'s scale keyframes: both axes grow from 0 at `start` to the
/// full transform at `end`.
#[allow(clippy::too_many_arguments)] // One value per axis, mirroring `push_opacity`.
fn push_scale(
    state: &mut State,
    clip: &str,
    start: f64,
    end: f64,
    full_x: f64,
    full_y: f64,
    interp: Interpolation,
) {
    for (property, full) in [
        (TransformProperty::ScaleX, full_x),
        (TransformProperty::ScaleY, full_y),
    ] {
        push_event(state, clip, Target::Transform(property), start, 0.0, interp);
        push_event(state, clip, Target::Transform(property), end, full, interp);
    }
}

fn push_event(
    state: &mut State,
    clip: &str,
    target: Target,
    time: f64,
    value: f64,
    interp: Interpolation,
) {
    state.events.push(KeyEvent {
        clip: clip.to_owned(),
        target,
        time,
        value,
        interp,
    });
}

// ---------- inline mobject expressions ----------

enum Built {
    Mob(Mobject),
    Group(Vec<String>),
}

fn synthetic_name(expr: &MobjectExpr) -> String {
    format!("_anon_{}_{}", expr.line, expr.column)
}

/// Materialize an expression, returning the name it is known by in [`State`].
/// Named references are returned as-is; inline expressions get a synthetic id.
fn resolve_expr(expr: &MobjectExpr, state: &mut State, report: &mut Report) -> Option<String> {
    match &expr.kind {
        MobjectExprKind::Ref(name) => Some(name.clone()),
        MobjectExprKind::Unsupported(text) => {
            report.warn(
                expr.line,
                expr.column,
                format!("unsupported mobject expression: {text}"),
                expr.snippet.clone(),
            );
            None
        }
        _ => {
            let name = synthetic_name(expr);
            define_expr(expr, &name, state, report).then_some(name)
        }
    }
}

/// Define `expr` under `name` in the state (as a mobject or a group).
fn define_expr(expr: &MobjectExpr, name: &str, state: &mut State, report: &mut Report) -> bool {
    match build_expr(expr, state, report) {
        Ok(Built::Mob(mob)) => {
            if !state.mobjects.contains_key(name) {
                state.order.push(name.to_owned());
            }
            state.mobjects.insert(name.to_owned(), mob);
            state
                .decl_pos
                .entry(name.to_owned())
                .or_insert_with(|| (expr.line, expr.column, expr.snippet.clone()));
            true
        }
        Ok(Built::Group(members)) => {
            state.groups.insert(name.to_owned(), members);
            true
        }
        Err(message) => {
            report.warn(expr.line, expr.column, message, expr.snippet.clone());
            false
        }
    }
}

/// Build a resolved mobject or group value without naming it.
fn build_expr(expr: &MobjectExpr, state: &mut State, report: &mut Report) -> Result<Built, String> {
    match &expr.kind {
        MobjectExprKind::Ref(name) => state
            .mobjects
            .get(name)
            .cloned()
            .map(Built::Mob)
            .ok_or_else(|| format!("unknown mobject `{name}`")),
        MobjectExprKind::Factory(decl) => {
            for note in decl.style.iter().flat_map(|style| &style.notes) {
                report.warn(
                    expr.line,
                    expr.column,
                    format!("3D mobject: {note}"),
                    expr.snippet.clone(),
                );
            }
            if let DeclKind::Unsupported3D { name, reason } = &decl.kind {
                report.warn(
                    expr.line,
                    expr.column,
                    format!(
                        "3D mobject `{name}` is not supported by the math-3d mapping: {reason}"
                    ),
                    expr.snippet.clone(),
                );
            }
            Ok(Built::Mob(build_mobject("", decl)))
        }
        MobjectExprKind::Chain(base, method) => match build_expr(base, state, report)? {
            Built::Mob(mut mob) => {
                let placement = placement_for(method, &mob, state);
                apply_method(
                    &mut mob,
                    method,
                    placement,
                    expr.line,
                    expr.column,
                    &expr.snippet,
                    report,
                );
                Ok(Built::Mob(mob))
            }
            Built::Group(members) => {
                apply_group_method(&members, method, expr, state, report);
                Ok(Built::Group(members))
            }
        },
        MobjectExprKind::Group(members) => {
            let mut names = Vec::new();
            for member in members {
                if let Some(name) = resolve_expr(member, state, report) {
                    names.push(name);
                }
            }
            Ok(Built::Group(names))
        }
        MobjectExprKind::Unsupported(text) => Err(text.clone()),
    }
}

/// The concrete mobject names an expression refers to; groups expand to their
/// members recursively.
fn target_members(name: &str, state: &State) -> Vec<String> {
    let Some(members) = state.groups.get(name) else {
        return vec![name.to_owned()];
    };
    let mut out = Vec::new();
    for member in members {
        out.extend(target_members(member, state));
    }
    out
}

/// Apply a shared transform to every member of a group.
fn apply_group_method(
    members: &[String],
    method: &Method,
    expr: &MobjectExpr,
    state: &mut State,
    report: &mut Report,
) {
    match method {
        Method::Arrange { direction } => arrange_members(members, *direction, state),
        _ => {
            for member in members {
                let Some(mut mob) = state.mobjects.get(member).cloned() else {
                    continue;
                };
                let placement = placement_for(method, &mob, state);
                apply_method(
                    &mut mob,
                    method,
                    placement,
                    expr.line,
                    expr.column,
                    &expr.snippet,
                    report,
                );
                state.mobjects.insert(member.clone(), mob);
            }
        }
    }
}

/// Approximate `VGroup.arrange`: keep the first member where it is, then lay
/// the rest out one after another along `direction`.
fn arrange_members(members: &[String], direction: (f64, f64), state: &mut State) {
    let horizontal = direction.0.abs() > 1e-9;
    let mut previous_center: Option<(f64, f64)> = None;
    let mut previous_size = (0.0, 0.0);
    for name in members {
        let Some(mut mob) = state.mobjects.get(name).cloned() else {
            continue;
        };
        let this_size = (mob.size.0 * mob.scale, mob.size.1 * mob.scale);
        let center = match previous_center {
            None => mob.center,
            Some(prev) => {
                let (gap_x, gap_y) = if horizontal {
                    (
                        previous_size.0 / 2.0 + this_size.0 / 2.0 + NEXT_TO_BUFF,
                        0.0,
                    )
                } else {
                    (
                        0.0,
                        previous_size.1 / 2.0 + this_size.1 / 2.0 + NEXT_TO_BUFF,
                    )
                };
                (prev.0 + direction.0 * gap_x, prev.1 + direction.1 * gap_y)
            }
        };
        mob.center = center;
        state.mobjects.insert(name.clone(), mob);
        previous_center = Some(center);
        previous_size = this_size;
    }
}

// ---------- mobject construction ----------

fn build_mobject(_name: &str, decl: &MobjectDecl) -> Mobject {
    let (kind, size, normalized_scale, natural_center) = mobject_geometry(decl);
    let (cx, cy, cz) = decl.center.unwrap_or(natural_center);
    Mobject {
        kind,
        center: (cx, cy),
        center_z: cz,
        scale: 1.0,
        rotation: 0.0,
        size,
        normalized_scale,
        opacity: 1.0,
        style: decl.style.clone(),
    }
}

/// Geometry result of building a mobject from a declaration.
type MobGeometry = (Kind, (f64, f64), (f64, f64), (f64, f64, f64));

#[allow(clippy::too_many_lines)] // One arm per mobject kind keeps the size mapping together.
fn mobject_geometry(decl: &MobjectDecl) -> MobGeometry {
    match &decl.kind {
        DeclKind::Text {
            text,
            font_size,
            color,
        } => (
            Kind::Text {
                text: text.clone(),
                font_size_px: *font_size,
                color: *color,
            },
            estimate_text_size(text, *font_size),
            (1.0, 1.0),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::Tex {
            source,
            mode,
            size,
            color,
        } => (
            Kind::Tex {
                source: source.clone(),
                mode: mode.clone(),
                size_px: *size,
                color: *color,
            },
            estimate_text_size(source, *size),
            (1.0, 1.0),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::Circle {
            radius,
            color,
            fill,
        } => {
            let diameter = 2.0 * radius;
            (
                Kind::Shape {
                    geom: ShapeGeom::Ellipse,
                    stroke: Some(*color),
                    fill: *fill,
                },
                (diameter, diameter),
                (diameter / FRAME_WIDTH, diameter / FRAME_HEIGHT),
                (0.0, 0.0, 0.0),
            )
        }
        DeclKind::Square { side, color, fill } => (
            Kind::Shape {
                geom: ShapeGeom::Rect,
                stroke: Some(*color),
                fill: *fill,
            },
            (*side, *side),
            (side / FRAME_WIDTH, side / FRAME_HEIGHT),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::Rectangle {
            width,
            height,
            color,
            fill,
        } => (
            Kind::Shape {
                geom: ShapeGeom::Rect,
                stroke: Some(*color),
                fill: *fill,
            },
            (*width, *height),
            (width / FRAME_WIDTH, height / FRAME_HEIGHT),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::Dot { radius, color } => {
            let diameter = 2.0 * radius;
            (
                Kind::Shape {
                    geom: ShapeGeom::Ellipse,
                    stroke: None,
                    fill: Some(*color),
                },
                (diameter, diameter),
                (diameter / FRAME_WIDTH, diameter / FRAME_HEIGHT),
                (0.0, 0.0, 0.0),
            )
        }
        DeclKind::Line { start, end, color } => {
            let (verbs, center) = line_geometry(*start, *end);
            let size = verbs_size(&verbs);
            (
                Kind::Shape {
                    geom: ShapeGeom::Path { verbs },
                    stroke: Some(*color),
                    fill: None,
                },
                size,
                (size.0 / FRAME_WIDTH, size.1 / FRAME_HEIGHT),
                (center.0, center.1, 0.0),
            )
        }
        DeclKind::Arrow { start, end, color } => {
            let (verbs, center) = arrow_geometry(*start, *end);
            let size = verbs_size(&verbs);
            (
                Kind::Shape {
                    geom: ShapeGeom::Path { verbs },
                    stroke: Some(*color),
                    fill: None,
                },
                size,
                (size.0 / FRAME_WIDTH, size.1 / FRAME_HEIGHT),
                (center.0, center.1, 0.0),
            )
        }
        DeclKind::Polygon {
            vertices,
            color,
            fill,
        } => {
            let (verbs, center) = polygon_geometry(vertices);
            let size = verbs_size(&verbs);
            (
                Kind::Shape {
                    geom: ShapeGeom::Path { verbs },
                    stroke: Some(*color),
                    fill: *fill,
                },
                size,
                (size.0 / FRAME_WIDTH, size.1 / FRAME_HEIGHT),
                (center.0, center.1, 0.0),
            )
        }
        DeclKind::Image { path } => (
            Kind::Image { path: path.clone() },
            IMAGE_SIZE,
            (1.0, 1.0),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::ThreeDAxes {
            x_range,
            y_range,
            z_range,
        } => (
            Kind::ThreeD {
                geom: ThreeDGeom::Axes {
                    x_range: *x_range,
                    y_range: *y_range,
                    z_range: *z_range,
                },
            },
            axes_footprint(*x_range, *y_range),
            (1.0, 1.0),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::Sphere { radius } | DeclKind::Dot3D { radius } => (
            Kind::ThreeD {
                geom: ThreeDGeom::Sphere { radius: *radius },
            },
            (2.0 * radius, 2.0 * radius),
            (1.0, 1.0),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::Cube { side } => (
            Kind::ThreeD {
                geom: ThreeDGeom::Cube { side: *side },
            },
            (*side, *side),
            (1.0, 1.0),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::Torus { major, minor } => (
            Kind::ThreeD {
                geom: ThreeDGeom::Torus {
                    major: *major,
                    minor: *minor,
                },
            },
            (2.0 * major, 2.0 * major),
            (1.0, 1.0),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::Cylinder {
            radius,
            height,
            direction,
        } => (
            Kind::ThreeD {
                geom: ThreeDGeom::Cylinder {
                    radius: *radius,
                    height: *height,
                    direction: *direction,
                },
            },
            directional_footprint(*direction, *radius, *height),
            (1.0, 1.0),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::Cone {
            base_radius,
            height,
            direction,
        } => {
            // Manim's Cone is apex-at-origin, unlike the centered Cylinder: its
            // surface spans z in [-height, 0] and the base circle is lifted by
            // height * direction, all rotated about ORIGIN, so the base sits at
            // -height * direction and the bounding-box center at -(height/2) * d.
            // Keep that offset as the natural center (mirrors the Line3D/Arrow3D
            // midpoint handling) so a bare `Cone()` renders apex at the origin and
            // `.shift()`/`.move_to()` stay relative to Manim's placement.
            let natural_center = (
                -0.5 * height * direction.0,
                -0.5 * height * direction.1,
                -0.5 * height * direction.2,
            );
            (
                Kind::ThreeD {
                    geom: ThreeDGeom::Cone {
                        base_radius: *base_radius,
                        height: *height,
                        direction: *direction,
                    },
                },
                directional_footprint(*direction, *base_radius, *height),
                (1.0, 1.0),
                natural_center,
            )
        }
        DeclKind::Prism { dimensions } => (
            Kind::ThreeD {
                geom: ThreeDGeom::Prism {
                    dimensions: *dimensions,
                },
            },
            (dimensions.0, dimensions.1),
            (1.0, 1.0),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::Line3D {
            start,
            end,
            thickness,
        } => {
            let (direction, length, midpoint) = segment_3d(*start, *end);
            (
                Kind::ThreeD {
                    geom: ThreeDGeom::Line {
                        direction,
                        length,
                        thickness: *thickness,
                    },
                },
                directional_footprint(direction, *thickness, length),
                (1.0, 1.0),
                midpoint,
            )
        }
        DeclKind::Arrow3D {
            start,
            end,
            thickness,
            height,
            base_radius,
        } => {
            let (direction, length, midpoint) = segment_3d(*start, *end);
            (
                Kind::ThreeD {
                    geom: ThreeDGeom::Arrow {
                        direction,
                        length,
                        thickness: *thickness,
                        tip_height: *height,
                        tip_radius: *base_radius,
                    },
                },
                directional_footprint(direction, base_radius.max(*thickness), length),
                (1.0, 1.0),
                midpoint,
            )
        }
        DeclKind::Surface {
            x_expr,
            y_expr,
            z_expr,
            u_range,
            v_range,
        } => (
            Kind::ThreeD {
                geom: ThreeDGeom::Surface {
                    x_expr: x_expr.clone(),
                    y_expr: y_expr.clone(),
                    z_expr: z_expr.clone(),
                    u_range: *u_range,
                    v_range: *v_range,
                },
            },
            (u_range.1 - u_range.0, v_range.1 - v_range.0),
            (1.0, 1.0),
            (0.0, 0.0, 0.0),
        ),
        DeclKind::Unsupported3D { .. } => {
            (Kind::Unsupported3D, IMAGE_SIZE, (1.0, 1.0), (0.0, 0.0, 0.0))
        }
    }
}

fn segment_3d(
    start: (f64, f64, f64),
    end: (f64, f64, f64),
) -> ((f64, f64, f64), f64, (f64, f64, f64)) {
    let (dx, dy, dz) = (end.0 - start.0, end.1 - start.1, end.2 - start.2);
    let length = (dx * dx + dy * dy + dz * dz).sqrt();
    let direction = if length > 1e-12 {
        (dx / length, dy / length, dz / length)
    } else {
        (0.0, 0.0, 1.0)
    };
    let midpoint = (
        f64::midpoint(start.0, end.0),
        f64::midpoint(start.1, end.1),
        f64::midpoint(start.2, end.2),
    );
    (direction, length, midpoint)
}

fn directional_footprint(dir: (f64, f64, f64), radius: f64, height: f64) -> (f64, f64) {
    let span_x = height * dir.0.abs() + 2.0 * radius * (1.0 - dir.0 * dir.0).max(0.0).sqrt();
    let span_y = height * dir.1.abs() + 2.0 * radius * (1.0 - dir.1 * dir.1).max(0.0).sqrt();
    (span_x, span_y)
}

/// Planar extent of a `ThreeDAxes` from its x/y ranges (layout only; the axes
/// are drawn by the plugin at the origin).
fn axes_footprint(x_range: Option<AxisRange>, y_range: Option<AxisRange>) -> (f64, f64) {
    let span = |range: Option<AxisRange>| range.map_or(8.0, |range| range.max - range.min);
    (span(x_range), span(y_range))
}

fn estimate_text_size(text: &str, font_size_px: f64) -> (f64, f64) {
    let chars = text.chars().count().max(1) as f64;
    (
        (font_size_px * 0.55 * chars) / PX_PER_UNIT,
        font_size_px / PX_PER_UNIT,
    )
}

fn line_geometry(start: (f64, f64), end: (f64, f64)) -> (Vec<LocalVerb>, (f64, f64)) {
    let center = (f64::midpoint(start.0, end.0), f64::midpoint(start.1, end.1));
    (
        vec![
            LocalVerb::Move((start.0 - center.0, start.1 - center.1)),
            LocalVerb::Line((end.0 - center.0, end.1 - center.1)),
        ],
        center,
    )
}

fn arrow_geometry(start: (f64, f64), end: (f64, f64)) -> (Vec<LocalVerb>, (f64, f64)) {
    let (dx, dy) = (end.0 - start.0, end.1 - start.1);
    let length = (dx * dx + dy * dy).sqrt();
    let (ux, uy) = if length > 1e-12 {
        (dx / length, dy / length)
    } else {
        (1.0, 0.0)
    };
    let tip_len = 0.25_f64.min(length * 0.25);
    let half_width = 0.15_f64.min(length * 0.15);
    let (bx1, by1) = (
        end.0 - ux * tip_len - uy * half_width,
        end.1 - uy * tip_len + ux * half_width,
    );
    let (bx2, by2) = (
        end.0 - ux * tip_len + uy * half_width,
        end.1 - uy * tip_len - ux * half_width,
    );
    let center = bbox_center(&[start, end, (bx1, by1), (bx2, by2)]);
    (
        vec![
            LocalVerb::Move((start.0 - center.0, start.1 - center.1)),
            LocalVerb::Line((end.0 - center.0, end.1 - center.1)),
            LocalVerb::Move((bx1 - center.0, by1 - center.1)),
            LocalVerb::Line((end.0 - center.0, end.1 - center.1)),
            LocalVerb::Line((bx2 - center.0, by2 - center.1)),
        ],
        center,
    )
}

fn polygon_geometry(vertices: &[(f64, f64)]) -> (Vec<LocalVerb>, (f64, f64)) {
    let center = bbox_center(vertices);
    let mut verbs = Vec::with_capacity(vertices.len() + 1);
    for (index, (x, y)) in vertices.iter().enumerate() {
        let point = (x - center.0, y - center.1);
        if index == 0 {
            verbs.push(LocalVerb::Move(point));
        } else {
            verbs.push(LocalVerb::Line(point));
        }
    }
    verbs.push(LocalVerb::Close);
    (verbs, center)
}

fn bbox_center(points: &[(f64, f64)]) -> (f64, f64) {
    let Some((min_x, min_y, max_x, max_y)) = bounds(points) else {
        return (0.0, 0.0);
    };
    (min_x + (max_x - min_x) / 2.0, min_y + (max_y - min_y) / 2.0)
}

fn verbs_size(verbs: &[LocalVerb]) -> (f64, f64) {
    let points: Vec<(f64, f64)> = verbs
        .iter()
        .filter_map(|v| match v {
            LocalVerb::Move(p) | LocalVerb::Line(p) => Some(*p),
            LocalVerb::Close => None,
        })
        .collect();
    let Some((min_x, min_y, max_x, max_y)) = bounds(&points) else {
        return (1.0, 1.0);
    };
    ((max_x - min_x).max(1e-9), (max_y - min_y).max(1e-9))
}

fn bounds(points: &[(f64, f64)]) -> Option<(f64, f64, f64, f64)> {
    let mut iter = points.iter();
    let (first_x, first_y) = *iter.next()?;
    let mut min_x = first_x;
    let mut min_y = first_y;
    let mut max_x = first_x;
    let mut max_y = first_y;
    for (x, y) in iter {
        min_x = min_x.min(*x);
        min_y = min_y.min(*y);
        max_x = max_x.max(*x);
        max_y = max_y.max(*y);
    }
    Some((min_x, min_y, max_x, max_y))
}

// ---------- transform mapping ----------

fn mob_transform(mob: &Mobject) -> Transform {
    Transform {
        x: 0.5 + mob.center.0 / FRAME_WIDTH,
        y: 0.5 - mob.center.1 / FRAME_HEIGHT,
        scale_x: mob.normalized_scale.0 * mob.scale,
        scale_y: mob.normalized_scale.1 * mob.scale,
        // Screen y is down, so negate to preserve Manim's counter-clockwise sense.
        rotation: -mob.rotation,
        opacity: mob.opacity,
    }
}

// ---------- shared-depth grouping ----------

/// Partition the clip-worthy 3D mobjects into shared-depth groups: connected
/// components of time overlap, each emitted as one math-3d clip with an
/// `objects` list. Returns the groups plus, for every 3D mobject that must
/// keep the old per-mobject clip, the reason why. A mobject that would form a
/// group alone is left out: a single-object scene imports exactly as before.
fn plan_3d_groups(state: &State, scene_end: f64) -> (Vec<GroupPlan>, BTreeMap<String, String>) {
    let mut kept = BTreeMap::new();
    let mut kept_ranges: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    let mut candidates: Vec<(String, ShareKind, f64, f64, usize)> = Vec::new();
    for (index, name) in state.order.iter().enumerate() {
        let Some(mob) = state.mobjects.get(name) else {
            continue;
        };
        if !matches!(mob.kind, Kind::ThreeD { .. }) {
            continue;
        }
        // Only mobjects that reach the timeline can share a clip; the project
        // builder below reports the same skips for the solo path.
        let Some(&appear) = state.first_appear.get(name) else {
            continue;
        };
        let end = state.last_end.get(name).copied().unwrap_or(scene_end);
        // The same tick-grid emptiness test the project builder applies, so a
        // range that rounds to nothing here cannot reach the timeline there.
        if secs_to_ticks(end).0 <= secs_to_ticks(appear).0 {
            continue;
        }
        if let Some(kind) = classify_3d_share(name, appear, state, &mut kept) {
            candidates.push((name.clone(), kind, appear, end, index));
        } else {
            kept_ranges.insert(name.clone(), (appear, end));
        }
    }

    // A fallback reason matters only where sharing was actually possible: a
    // mobject whose range overlaps no eligible 3D mobject keeps its own clip
    // with or without the reason, so it must not warn.
    kept.retain(|name, _| {
        let Some(&(appear, end)) = kept_ranges.get(name) else {
            return false;
        };
        let (appear_ticks, end_ticks) = (secs_to_ticks(appear).0, secs_to_ticks(end).0);
        candidates.iter().any(|(_, _, other_appear, other_end, _)| {
            appear_ticks < secs_to_ticks(*other_end).0 && secs_to_ticks(*other_appear).0 < end_ticks
        })
    });

    // Sweep by start tick; components grow while ranges overlap. Touching
    // ranges ([0, 1) then [1, 2)) share no frame, so they stay apart.
    let tick = |seconds: f64| secs_to_ticks(seconds).0;
    let mut by_appear: Vec<usize> = (0..candidates.len()).collect();
    by_appear.sort_by_key(|&i| (tick(candidates[i].2), candidates[i].4));
    let mut components: Vec<(Vec<usize>, i64)> = Vec::new();
    for &i in &by_appear {
        let (appear, end) = (tick(candidates[i].2), tick(candidates[i].3));
        if let Some((members, component_end)) = components.last_mut()
            && appear < *component_end
        {
            *component_end = (*component_end).max(end);
            members.push(i);
            continue;
        }
        components.push((vec![i], end));
    }

    let mut plans = Vec::new();
    for (mut component, _) in components {
        // Entries follow declaration order.
        component.sort_by_key(|&i| candidates[i].4);
        let members = component_members(&component, &candidates, state, &mut kept);
        if members.len() > 1 {
            plans.push(GroupPlan { members });
        }
    }
    (plans, kept)
}

/// Pick one component's group members in declaration order. Axes mobjects are
/// absorbed only under the clip-level rule; everyone else joins; fallback
/// reasons are recorded in `kept` where they mean something.
fn component_members(
    component: &[usize],
    candidates: &[(String, ShareKind, f64, f64, usize)],
    state: &State,
    kept: &mut BTreeMap<String, String>,
) -> Vec<(String, ShareKind, f64, f64)> {
    // The component's shared span, on the tick grid the clip ranges use.
    let clip_start_ticks = component
        .iter()
        .map(|&i| secs_to_ticks(candidates[i].2).0)
        .min()
        .unwrap_or(0);
    let clip_end_ticks = component
        .iter()
        .map(|&i| secs_to_ticks(candidates[i].3).0)
        .max()
        .unwrap_or(0);
    let mut members = Vec::new();
    let mut axes_taken = false;
    // Reasons recorded below assume another eligible mobject shares this
    // component; a mobject alone in its component has nobody to group
    // with, so keeping its own clip needs no warning.
    let has_company = component.len() > 1;
    for &i in component {
        let (name, kind, appear, end, _) = &candidates[i];
        let is_axes = matches!(
            state.mobjects.get(name).map(|m| &m.kind),
            Some(Kind::ThreeD {
                geom: ThreeDGeom::Axes { .. },
            })
        );
        if is_axes {
            // The clip draws its one axes set at full opacity for the
            // whole clip (the per-entry opacity cannot reach it), so an
            // axes mobject joins only when it is on screen unmoving for
            // exactly that span; extra axes keep their own clips instead
            // of silently losing their ranges.
            let spans_whole_clip = matches!(kind, ShareKind::Static)
                && secs_to_ticks(*appear).0 == clip_start_ticks
                && secs_to_ticks(*end).0 == clip_end_ticks;
            if !spans_whole_clip {
                if has_company {
                    kept.insert(
                        name.clone(),
                        "the clip's axes draw at full opacity for the whole clip, so a fading \
                         or partial-span axes mobject keeps its own clip"
                            .to_owned(),
                    );
                }
                continue;
            }
            if axes_taken {
                if has_company {
                    kept.insert(
                        name.clone(),
                        "a shared-depth clip draws one axes set, so this axes mobject keeps its own clip"
                            .to_owned(),
                    );
                }
                continue;
            }
            axes_taken = true;
        }
        members.push((name.clone(), *kind, *appear, *end));
    }
    members
}

/// How one 3D mobject can join a shared-depth clip, or `None` with the reason
/// recorded in `kept`. The `objects` schema holds one linear fade per entry
/// (the plugin clamps per-object numbers every frame) and no centre keyframes.
#[allow(clippy::float_cmp)] // Fade values are pushed as literal 0.0/1.0, and a
// fade starts at the same `state.cursor` f64 that sets `first_appear`.
fn classify_3d_share(
    name: &str,
    appear: f64,
    state: &State,
    kept: &mut BTreeMap<String, String>,
) -> Option<ShareKind> {
    let mut animated_center = false;
    let mut fades: Vec<&KeyEvent> = Vec::new();
    for event in state.events.iter().filter(|e| e.clip == name) {
        match &event.target {
            Target::Param(param)
                if param == "center_x" || param == "center_y" || param == "center_z" =>
            {
                animated_center = true;
            }
            Target::Transform(TransformProperty::Opacity) => fades.push(event),
            _ => {}
        }
    }
    if animated_center {
        kept.insert(
            name.to_owned(),
            "its animated `center_x`/`center_y`/`center_z` keyframes cannot be expressed in one \
             shared-depth `objects` entry"
                .to_owned(),
        );
        return None;
    }
    if fades.is_empty() {
        return Some(ShareKind::Static);
    }
    if fades.len() > 2 {
        kept.insert(
            name.to_owned(),
            format!(
                "it has {} opacity fades, and one shared-depth `objects` entry holds a single fade",
                fades.len() / 2
            ),
        );
        return None;
    }
    let [start, finish] = fades.as_slice() else {
        // Odd number of events cannot happen: fades are pushed in pairs.
        kept.insert(
            name.to_owned(),
            "its opacity animation is not a whole number of fades".to_owned(),
        );
        return None;
    };
    let linear = start.interp == Interpolation::Linear;
    let timed = start.time < finish.time;
    let whole =
        (start.value == 0.0 && finish.value == 1.0) || (start.value == 1.0 && finish.value == 0.0);
    let one_tick = secs_to_ticks(finish.time).0 > secs_to_ticks(start.time).0;
    if !linear || !whole || !timed || !one_tick {
        kept.insert(
            name.to_owned(),
            if !linear {
                "its fade uses an eased curve, which one shared-depth `objects` entry cannot express"
                    .to_owned()
            } else if !timed {
                "its fade starts and ends at the same moment, which one shared-depth `objects` \
                 entry cannot express"
                    .to_owned()
            } else {
                "its opacity fade is not a whole 0-to-1 or 1-to-0 ramp".to_owned()
            },
        );
        return None;
    }
    // A fade-in that starts after the mobject first appears would hide it in
    // between; one entry cannot hold that window plus the ramp.
    if start.value == 0.0 && start.time != appear {
        kept.insert(
            name.to_owned(),
            "its fade starts after it first appears, and one shared-depth `objects` entry cannot \
             hold both"
                .to_owned(),
        );
        return None;
    }
    Some(ShareKind::Fade {
        from: start.value,
        start: start.time,
        run: finish.time - start.time,
    })
}

/// `min(x, 1)` via the abs identity — the expression language has no `min`
/// (`plugins/math-3d/src/expr.rs` offers `abs` and `floor` only). A steep
/// window cut must saturate at 1 before it multiplies a fade ramp: the plugin
/// clamps the finished expression's single value per frame, never its
/// factors, so an unclamped cut would swamp the ramp's fractional values and
/// the mobject would hard-cut instead of fading.
fn clamped_to_one(cut: &str) -> String {
    format!("({cut} + 1 - abs({cut} - 1)) / 2")
}

/// The per-entry `opacity` expression that renders one member's visibility
/// over the group's span, or `None` for a member on screen for the whole clip.
/// Boundaries are clip-local seconds on the tick grid the plugin samples, so a
/// window cuts exactly at the frame the mobject leaves the scene. Windows that
/// multiply a ramp are clamped to 1 (`clamped_to_one`), because the plugin
/// clamps the whole expression's value once per frame, not its factors.
fn share_opacity_expression(
    share: ShareKind,
    appear: f64,
    end: f64,
    group_start_ticks: i64,
    group_len_ticks: i64,
) -> Option<String> {
    let local = |seconds: f64| ticks_to_secs(secs_to_ticks(seconds).0 - group_start_ticks);
    let appear_cut = || format!("(t - {}) * {WINDOW_SCALE} + 1", fmt_num(local(appear)));
    let end_cut = || format!("({} - t) * {WINDOW_SCALE}", fmt_num(local(end)));
    match share {
        ShareKind::Static => {
            let starts_late = local(appear) > 1e-9;
            let ends_early = ticks_to_secs(group_len_ticks) - local(end) > 1e-9;
            match (starts_late, ends_early) {
                (false, false) => None,
                (true, false) => Some(appear_cut()),
                (false, true) => Some(end_cut()),
                (true, true) => Some(format!("({}) * ({})", appear_cut(), end_cut())),
            }
        }
        ShareKind::Fade { from, start, run } => {
            let at = local(start);
            let duration = ticks_to_secs(secs_to_ticks(start + run).0 - secs_to_ticks(start).0);
            if from == 0.0 {
                // Hidden before the ramp, 1 after it: the ramp's negative and
                // over-1 values clamp away. A member that leaves the scene
                // before the clip ends also needs a window, clamped to 1 so
                // the product stays the ramp value until the cut.
                let ramp = format!("(t - {}) / {}", fmt_num(at), fmt_num(duration));
                let ends_early = ticks_to_secs(group_len_ticks) - local(end) > 1e-9;
                if ends_early {
                    Some(format!("{ramp} * {}", clamped_to_one(&end_cut())))
                } else {
                    Some(ramp)
                }
            } else {
                // 1 before the ramp, 0 after it; a late appearance still
                // needs a window, clamped to 1 so the product stays the ramp
                // value on and after the appear tick instead of saturating.
                let ramp = format!("1 - (t - {}) / {}", fmt_num(at), fmt_num(duration));
                if local(appear) > 1e-9 {
                    Some(format!("{} * ({ramp})", clamped_to_one(&appear_cut())))
                } else {
                    Some(ramp)
                }
            }
        }
    }
}

/// The `math-3d` parameters of one shared-depth clip: the scene camera plus an
/// `objects` list holding every member's geometry. A non-empty list replaces
/// the flat single-object parameters, so none of them are emitted; the axes
/// flag and ranges come from the group's axes mobject, like a flat clip's.
fn three_d_group_params(
    members: &[(String, ShareKind, f64, f64)],
    state: &State,
    camera: &CameraState,
    group_start_ticks: i64,
    group_len_ticks: i64,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "axes": false,
        "phi": camera.phi,
        "theta": camera.theta,
        "zoom": camera.zoom,
        "spin": camera.spin,
    });
    let mut entries = Vec::new();
    for (name, share, appear, end) in members {
        let Some(mob) = state.mobjects.get(name) else {
            continue;
        };
        let Kind::ThreeD { geom } = &mob.kind else {
            unreachable!("a shared-depth group holds only mapped 3D mobjects");
        };
        if let ThreeDGeom::Axes {
            x_range,
            y_range,
            z_range,
        } = geom
        {
            params["axes"] = serde_json::json!(true);
            axes_ranges(&mut params, *x_range, *y_range, *z_range);
        }
        let opacity_expr =
            share_opacity_expression(*share, *appear, *end, group_start_ticks, group_len_ticks);
        for mut entry in three_d_entries(geom, mob) {
            if let Some(expression) = &opacity_expr {
                entry.insert("opacity".to_owned(), serde_json::json!(expression));
            }
            entries.push(serde_json::Value::Object(entry));
        }
    }
    params["objects"] = serde_json::Value::String(serde_json::Value::Array(entries).to_string());
    params
}

fn three_d_slot_count(kind: &Kind) -> usize {
    match kind {
        Kind::ThreeD {
            geom: ThreeDGeom::Arrow { .. },
        } => 2,
        Kind::ThreeD { .. } => 1,
        _ => 0,
    }
}

type GroupChunk = Vec<(String, ShareKind, f64, f64)>;

fn chunk_group_members(
    members: &[(String, ShareKind, f64, f64)],
    state: &State,
) -> (Vec<GroupChunk>, usize) {
    let mut chunks: Vec<GroupChunk> = Vec::new();
    let mut current_slots = 0_usize;
    let mut total_slots = 0_usize;
    for member in members {
        let slots = state
            .mobjects
            .get(&member.0)
            .map_or(1, |mob| three_d_slot_count(&mob.kind).max(1));
        if chunks.is_empty() || current_slots + slots > MAX_OBJECTS_PER_CLIP {
            chunks.push(Vec::new());
            current_slots = 0;
        }
        chunks
            .last_mut()
            .expect("chunks always has an entry after pushing")
            .push(member.clone());
        current_slots += slots;
        total_slots += slots;
    }
    (chunks, total_slots)
}

/// Emit one shared-depth group as one or more math-3d clips: a group past the
/// plugin's `objects` limit splits into same-camera chunks, with a warning
/// saying occlusion is then only correct within each chunk. Members carry no
/// keyframe events; their visibility lives in the entry `opacity` expressions.
#[allow(clippy::too_many_arguments)] // Mirrors the solo clip emission's inputs.
fn emit_shared_depth_group(
    group: &GroupPlan,
    state: &State,
    camera_segments: &[CameraSegment],
    warned_theta_wrap: &mut bool,
    track_index: &mut u64,
    clip_index: &mut u64,
    project: &mut Project,
    report: &mut Report,
) -> Result<(), ImportError> {
    let pos = state.decl_pos.get(&group.members[0].0);
    let appear = group
        .members
        .iter()
        .map(|m| m.2)
        .fold(f64::INFINITY, f64::min);
    let end = group.members.iter().map(|m| m.3).fold(0.0_f64, f64::max);
    let start_ticks = secs_to_ticks(appear);
    let end_ticks = secs_to_ticks(end);
    let (chunks, total_slots) = chunk_group_members(&group.members, state);
    if total_slots > MAX_OBJECTS_PER_CLIP {
        let count_label = if total_slots == group.members.len() {
            format!("{} 3D mobjects", group.members.len())
        } else {
            format!(
                "{} 3D mobjects ({total_slots} objects)",
                group.members.len()
            )
        };
        report.warn(
            pos.map_or(0, |p| p.0),
            pos.map_or(0, |p| p.1),
            format!(
                "{count_label} are on screen together but one math-3d `objects` list holds at \
                 most {MAX_OBJECTS_PER_CLIP} objects; split into {} clips with the same \
                 camera, so occlusion is only correct within each clip",
                chunks.len()
            ),
            pos.map_or("", |p| p.2.as_str()),
        );
    }
    let clip_camera = project_camera_for_clip(camera_segments, start_ticks, end_ticks);
    if clip_camera.theta_wrap_overflow && !*warned_theta_wrap {
        *warned_theta_wrap = true;
        report.warn(
            pos.map_or(0, |p| p.0),
            pos.map_or(0, |p| p.1),
            format!(
                "ambient camera rotation exceeds {MAX_THETA_WRAPS} wrap intervals; \
                 clamped for the remainder of the scene"
            ),
            pos.map_or("", |p| p.2.as_str()),
        );
    }
    let initial_camera = clip_camera.initial;
    for chunk in &chunks {
        let params = three_d_group_params(
            chunk,
            state,
            &initial_camera,
            start_ticks.0,
            end_ticks.0 - start_ticks.0,
        );
        emit_shared_depth_chunk(
            chunk,
            params,
            (start_ticks, end_ticks),
            &clip_camera.keyframes,
            track_index,
            clip_index,
            project,
        )?;
    }
    Ok(())
}

fn emit_shared_depth_chunk(
    chunk: &[(String, ShareKind, f64, f64)],
    params: serde_json::Value,
    range: (Time, Time),
    keyframes: &[(Target, Time, f64, Interpolation)],
    track_index: &mut u64,
    clip_index: &mut u64,
    project: &mut Project,
) -> Result<(), ImportError> {
    let track_name = chunk
        .iter()
        .map(|m| m.0.as_str())
        .collect::<Vec<&str>>()
        .join(" + ");
    *track_index += 1;
    *clip_index += 1;
    let track_id = TrackId(*track_index);
    let clip_id = ClipId(*clip_index);
    Command::AddTrack {
        track: Track::new(track_id, track_name),
        index: usize::try_from(*track_index - 1).unwrap_or(usize::MAX),
    }
    .apply(project)?;
    let clip = Clip {
        maintain_pitch: true,
        link_group: None,
        id: clip_id,
        kind: ClipKind::Plugin {
            plugin_id: MATH_3D_PLUGIN.to_owned(),
            params,
        },
        range: TimeRange::new(range.0, range.1)?,
        source_offset: Time(0),
        time_map: animathio_core::ClipTimeMap::default(),
        fit: animathio_core::Fit::Stretch,
        // A raster-source frame fills the canvas; the objects live in params.
        transform: Transform::default(),
        params: BTreeMap::new(),
        effects: Vec::new(),
        audio_effects: Vec::new(),
        animations: Vec::new(),
    };
    Command::AddClip {
        track: track_id,
        clip,
    }
    .apply(project)?;
    for (target, time, value, interpolation) in keyframes {
        Command::AddKeyframe {
            id: clip_id,
            target: target.clone(),
            time: *time,
            keyframe: Keyframe {
                value: (*value).into(),
                interpolation: *interpolation,
            },
        }
        .apply(project)?;
    }
    Ok(())
}

// ---------- project construction ----------

#[allow(clippy::too_many_lines)] // The rebuild is a single, ordered migration sequence.
fn build_project(
    scene_end: f64,
    state: &State,
    options: &ManimOptions,
    mut report: Report,
) -> Result<(Project, Vec<Asset>, Report), ImportError> {
    let mut project = Project::new(FrameRate::new(DEFAULT_FPS, 1)?);
    let scene_end_ticks = secs_to_ticks(scene_end);
    Command::SetSettings {
        width: CANVAS_WIDTH,
        height: CANVAS_HEIGHT,
        frame_rate: project.frame_rate(),
        background: [0, 0, 0, 255],
        duration: scene_end_ticks,
    }
    .apply(&mut project)?;

    let camera_segments = build_camera_segments(&state.camera_events, scene_end_ticks);
    // 3D mobjects that are on screen together share one depth buffer: they
    // become one math-3d clip with an `objects` list. Whatever one entry cannot
    // express keeps the old per-mobject clip, with a warning saying why.
    let (group_plans, kept_3d) = plan_3d_groups(state, scene_end);
    let member_group: BTreeMap<&str, usize> = group_plans
        .iter()
        .enumerate()
        .flat_map(|(group, plan)| plan.members.iter().map(move |m| (m.0.as_str(), group)))
        .collect();
    let mut emitted_groups = std::collections::BTreeSet::new();
    let mut warned_theta_wrap = false;
    let mut assets: BTreeMap<AssetId, Asset> = BTreeMap::new();
    let mut track_index = 0_u64;
    let mut clip_index = 0_u64;

    for name in &state.order {
        let Some(mob) = state.mobjects.get(name) else {
            continue;
        };
        if let Some(group) = member_group.get(name.as_str()).copied() {
            // A group is emitted once, at its first member in declaration order.
            if emitted_groups.insert(group) {
                emit_shared_depth_group(
                    &group_plans[group],
                    state,
                    &camera_segments,
                    &mut warned_theta_wrap,
                    &mut track_index,
                    &mut clip_index,
                    &mut project,
                    &mut report,
                )?;
            }
            continue;
        }
        let pos = state.decl_pos.get(name);
        let Some(appear) = state.first_appear.get(name).copied() else {
            report.warn(
                pos.map_or(0, |p| p.0),
                pos.map_or(0, |p| p.1),
                format!("mobject `{name}` is never added to the scene; skipped"),
                pos.map_or("", |p| p.2.as_str()),
            );
            continue;
        };
        let end = state.last_end.get(name).copied().unwrap_or(scene_end);
        let start_ticks = secs_to_ticks(appear);
        let end_ticks = secs_to_ticks(end);
        if end_ticks <= start_ticks {
            report.warn(
                pos.map_or(0, |p| p.0),
                pos.map_or(0, |p| p.1),
                format!("mobject `{name}` has an empty time range; skipped"),
                pos.map_or("", |p| p.2.as_str()),
            );
            continue;
        }

        // Resolve images once, before building the clip kind.
        let image = match &mob.kind {
            Kind::Image { path } => Some(resolve_image(path, options)),
            _ => None,
        };
        if matches!(mob.kind, Kind::Unsupported3D) {
            // The unsupported-3D warning was already emitted where the
            // mobject was declared; nothing reaches the timeline.
            continue;
        }
        if let Some(reason) = kept_3d.get(name.as_str()) {
            let (line, column, snippet) =
                pos.map_or((0, 0, String::new()), |p| (p.0, p.1, p.2.clone()));
            report.warn(
                line,
                column,
                format!("3D mobject `{name}` keeps its own math-3d clip: {reason}"),
                snippet,
            );
        }
        let clip_camera = if matches!(mob.kind, Kind::ThreeD { .. }) {
            let projected = project_camera_for_clip(&camera_segments, start_ticks, end_ticks);
            if projected.theta_wrap_overflow && !warned_theta_wrap {
                warned_theta_wrap = true;
                report.warn(
                    pos.map_or(0, |p| p.0),
                    pos.map_or(0, |p| p.1),
                    format!(
                        "ambient camera rotation exceeds {MAX_THETA_WRAPS} wrap intervals; \
                         clamped for the remainder of the scene"
                    ),
                    pos.map_or("", |p| p.2.as_str()),
                );
            }
            Some(projected)
        } else {
            None
        };
        let initial_camera = clip_camera
            .as_ref()
            .map_or_else(CameraState::default, |c| c.initial);
        let (kind, params) =
            build_clip_kind(mob, image.as_ref(), &initial_camera, &mut report, pos);
        if let Some(Ok((asset_name, media_type, bytes))) = &image {
            let id = AssetId::of(bytes);
            if !assets.contains_key(&id) {
                Command::AddAsset {
                    id: id.clone(),
                    asset: CoreAsset {
                        name: asset_name.clone(),
                        media_type: media_type.clone(),
                    },
                }
                .apply(&mut project)?;
            }
            assets.entry(id.clone()).or_insert_with(|| Asset {
                id,
                name: asset_name.clone(),
                media_type: media_type.clone(),
                bytes: bytes.clone(),
            });
            report.info(
                pos.map_or(0, |p| p.0),
                pos.map_or(0, |p| p.1),
                format!(
                    "embedded `{asset_name}` ({media_type}, {} bytes)",
                    bytes.len()
                ),
                pos.map_or("", |p| p.2.as_str()),
            );
        }

        track_index += 1;
        clip_index += 1;
        let track_id = TrackId(track_index);
        let clip_id = ClipId(clip_index);
        Command::AddTrack {
            track: Track::new(track_id, name.clone()),
            index: usize::try_from(track_index - 1).unwrap_or(usize::MAX),
        }
        .apply(&mut project)?;
        let clip = Clip {
            maintain_pitch: true,
            link_group: None,
            id: clip_id,
            kind,
            range: TimeRange::new(start_ticks, end_ticks)?,
            source_offset: Time(0),
            time_map: animathio_core::ClipTimeMap::default(),
            fit: animathio_core::Fit::Stretch,
            // A raster-source frame fills the canvas, so 3D clips keep a
            // neutral transform; the object's position lives in its params.
            transform: if matches!(mob.kind, Kind::ThreeD { .. }) {
                Transform::default()
            } else {
                mob_transform(mob)
            },
            params: params.into_iter().map(|(k, v)| (k, v.into())).collect(),
            effects: Vec::new(),
            audio_effects: Vec::new(),
            animations: Vec::new(),
        };
        Command::AddClip {
            track: track_id,
            clip,
        }
        .apply(&mut project)?;

        if let Some(clip_camera) = clip_camera {
            for (target, time, value, interpolation) in clip_camera.keyframes {
                Command::AddKeyframe {
                    id: clip_id,
                    target,
                    time,
                    keyframe: Keyframe {
                        value: value.into(),
                        interpolation,
                    },
                }
                .apply(&mut project)?;
            }
        }

        let uses_objects_list = matches!(
            mob.kind,
            Kind::ThreeD {
                geom: ThreeDGeom::Arrow { .. },
            }
        );
        let mut warned_arrow_center = false;
        for event in state.events.iter().filter(|e| e.clip == *name) {
            let is_center_param = matches!(
                &event.target,
                Target::Param(param)
                    if param == "center_x" || param == "center_y" || param == "center_z"
            );
            if uses_objects_list && is_center_param {
                if !warned_arrow_center && !kept_3d.contains_key(name.as_str()) {
                    warned_arrow_center = true;
                    report.warn(
                        pos.map_or(0, |p| p.0),
                        pos.map_or(0, |p| p.1),
                        format!(
                            "3D mobject `{name}` cannot animate its position: Arrow3D uses a \
                             two-object math-3d list where flat center keyframes do not apply"
                        ),
                        pos.map_or("", |p| p.2.as_str()),
                    );
                }
                continue;
            }
            let local_seconds = (event.time - appear).max(0.0);
            Command::AddKeyframe {
                id: clip_id,
                target: event.target.clone(),
                time: secs_to_ticks(local_seconds),
                keyframe: Keyframe {
                    value: event.value.into(),
                    interpolation: event.interp,
                },
            }
            .apply(&mut project)?;
        }
    }

    project.validate()?;
    let assets = assets.into_values().collect();
    Ok((project, assets, report))
}

fn build_clip_kind(
    mob: &Mobject,
    image: Option<&ImageResolution>,
    camera: &CameraState,
    report: &mut Report,
    pos: Option<&(usize, usize, String)>,
) -> (ClipKind, BTreeMap<String, f64>) {
    match &mob.kind {
        Kind::Text {
            text,
            font_size_px,
            color,
        } => (
            animathio_plugin_api::sources::text(
                text.clone(),
                (*font_size_px / f64::from(CANVAS_HEIGHT)).clamp(f64::EPSILON, 16.0),
                *color,
            ),
            BTreeMap::new(),
        ),
        Kind::Tex {
            source,
            mode,
            size_px,
            color,
        } => {
            let mut params = BTreeMap::new();
            params.insert("reveal".to_owned(), 1.0);
            (
                ClipKind::Plugin {
                    plugin_id: LATEX_PLUGIN.to_owned(),
                    params: serde_json::json!({
                        "source": source,
                        "mode": mode,
                        "size": size_px,
                        "color": hex(*color),
                    }),
                },
                params,
            )
        }
        Kind::Shape { geom, stroke, fill } => {
            let shape = plugin_shape(geom);
            let stroke_width = {
                let scale_x = mob.normalized_scale.0 * mob.scale;
                if scale_x > 0.0 {
                    STROKE_PX / (scale_x * f64::from(CANVAS_WIDTH))
                } else {
                    0.0
                }
            };
            (
                animathio_plugin_api::sources::shape(
                    shape,
                    *fill,
                    stroke.map(|color| Stroke {
                        color,
                        width: stroke_width,
                    }),
                ),
                BTreeMap::new(),
            )
        }
        Kind::ThreeD { geom } => (
            ClipKind::Plugin {
                plugin_id: MATH_3D_PLUGIN.to_owned(),
                params: three_d_params(geom, mob, camera),
            },
            BTreeMap::new(),
        ),
        Kind::Unsupported3D => unreachable!("skipped before clip construction"),
        Kind::Image { path } => match image {
            Some(Ok((_, _, bytes))) => (ClipKind::Image(AssetId::of(bytes)), BTreeMap::new()),
            Some(Err(reason)) => {
                report.warn(
                    pos.map_or(0, |p| p.0),
                    pos.map_or(0, |p| p.1),
                    format!("ImageMobject `{path}` rejected: {reason}"),
                    pos.map_or("", |p| p.2.as_str()),
                );
                (
                    ClipKind::Error(format!("unavailable image: {path} ({reason})")),
                    BTreeMap::new(),
                )
            }
            None => {
                report.warn(
                    pos.map_or(0, |p| p.0),
                    pos.map_or(0, |p| p.1),
                    format!("ImageMobject `{path}` not found; using a placeholder"),
                    pos.map_or("", |p| p.2.as_str()),
                );
                (
                    ClipKind::Error(format!("missing image: {path}")),
                    BTreeMap::new(),
                )
            }
        },
    }
}

/// The `math-3d` parameters for one 3D mobject: the object geometry, its
/// centre (including the animation scale) and the scene's camera. Every 3D
/// clip carries the camera explicitly, starting from Manim's `ThreeDCamera`
/// default (looking straight down), so the result never depends on plugin
/// defaults.
fn three_d_params(geom: &ThreeDGeom, mob: &Mobject, camera: &CameraState) -> serde_json::Value {
    let mut params = serde_json::json!({
        "axes": false,
        "phi": camera.phi,
        "theta": camera.theta,
        "zoom": camera.zoom,
        "spin": camera.spin,
    });
    if let ThreeDGeom::Axes {
        x_range,
        y_range,
        z_range,
    } = geom
    {
        params["axes"] = serde_json::json!(true);
        axes_ranges(&mut params, *x_range, *y_range, *z_range);
    }
    let mut entries = three_d_entries(geom, mob);
    if let Some(entry) = (entries.len() == 1).then(|| entries.pop()).flatten() {
        if let Some(map) = params.as_object_mut() {
            map.extend(entry);
        }
    } else {
        let list = entries.into_iter().map(serde_json::Value::Object).collect();
        params["objects"] = serde_json::Value::String(serde_json::Value::Array(list).to_string());
    }
    params
}

fn three_d_entries(
    geom: &ThreeDGeom,
    mob: &Mobject,
) -> Vec<serde_json::Map<String, serde_json::Value>> {
    let center = (mob.center.0, mob.center.1, mob.center_z);
    let mut entries = geometry_entries(geom, mob, center);
    if let Some(style) = &mob.style {
        for entry in &mut entries {
            apply_style(entry, geom, style);
        }
    }
    entries
}

/// Put a shape's fill on its entry, leaving out what `math-3d` already defaults to (its
/// defaults are Manim's `Surface` checkerboard). Opacity travels in the colours' alpha,
/// so the entry's `opacity` stays free for fades and on-screen windows.
fn apply_style(
    entry: &mut serde_json::Map<String, serde_json::Value>,
    geom: &ThreeDGeom,
    style: &Style3d,
) {
    let (first, second) = style.colors;
    if style.opacity < 1.0 || (first, second) != (BLUE_D, BLUE_E) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 0..=255
        let rgba = |[r, g, b, a]: Rgba| {
            let alpha = (f64::from(a) * style.opacity).round() as u8;
            serde_json::json!([r, g, b, alpha])
        };
        entry.insert("color".to_owned(), rgba(first));
        if first == second {
            entry.insert("checkerboard".to_owned(), serde_json::json!(false));
        } else {
            entry.insert("color2".to_owned(), rgba(second));
        }
    }
    let Some((u, v)) = style.resolution else {
        return;
    };
    // Manim counts faces along u and v; `math-3d` has one number, which it doubles
    // around spheres, tori, cylinders and cones.
    let parametric = entry.get("object").and_then(|o| o.as_str()) == Some("parametric");
    let resolution = match geom {
        ThreeDGeom::Sphere { .. } | ThreeDGeom::Torus { .. } => (u / 2.0).ceil().max(v),
        ThreeDGeom::Surface { .. } => u.max(v),
        // Manim's `v` runs around these.
        ThreeDGeom::Cylinder { .. } | ThreeDGeom::Cone { .. } if parametric => v,
        ThreeDGeom::Cylinder { .. } | ThreeDGeom::Cone { .. } => (v / 2.0).ceil(),
        _ => return,
    };
    entry.insert(
        "resolution".to_owned(),
        serde_json::json!(resolution.clamp(2.0, 96.0).round()),
    );
}

#[allow(clippy::too_many_lines)] // One arm per 3D primitive keeps the mapping together.
fn geometry_entries(
    geom: &ThreeDGeom,
    mob: &Mobject,
    center: (f64, f64, f64),
) -> Vec<serde_json::Map<String, serde_json::Value>> {
    match geom {
        ThreeDGeom::Axes { .. } => vec![object_entry("none", center)],
        ThreeDGeom::Sphere { radius } => {
            let mut entry = object_entry("sphere", center);
            entry.insert("size".to_owned(), serde_json::json!(radius * mob.scale));
            vec![entry]
        }
        ThreeDGeom::Cube { side } => {
            let mut entry = object_entry("cube", center);
            entry.insert("size".to_owned(), serde_json::json!(side * mob.scale));
            vec![entry]
        }
        ThreeDGeom::Torus { major, minor } => {
            let mut entry = object_entry("torus", center);
            entry.insert("size".to_owned(), serde_json::json!(major * mob.scale));
            entry.insert(
                "tube_radius".to_owned(),
                serde_json::json!(minor.unwrap_or(major / 4.0) * mob.scale),
            );
            vec![entry]
        }
        ThreeDGeom::Cylinder {
            radius,
            height,
            direction,
        } => vec![cylinder_entry(
            *radius * mob.scale,
            *height * mob.scale,
            *direction,
            center,
        )],
        ThreeDGeom::Cone {
            base_radius,
            height,
            direction,
        } => vec![cone_entry(
            *base_radius * mob.scale,
            *height * mob.scale,
            *direction,
            center,
        )],
        ThreeDGeom::Prism { dimensions } => vec![prism_entry(
            (
                dimensions.0 * mob.scale,
                dimensions.1 * mob.scale,
                dimensions.2 * mob.scale,
            ),
            center,
        )],
        ThreeDGeom::Line {
            direction,
            length,
            thickness,
        } => vec![line_3d_entry(
            *thickness * mob.scale,
            *length * mob.scale,
            *direction,
            center,
        )],
        ThreeDGeom::Arrow {
            direction,
            length,
            thickness,
            tip_height,
            tip_radius,
        } => {
            let scaled_len = length * mob.scale;
            let tip_h = tip_height.min(length * 0.5) * mob.scale;
            let shaft_len = scaled_len - tip_h;
            let shaft_center = offset_point(center, *direction, -0.5 * tip_h);
            let tip_center = offset_point(center, *direction, 0.5 * shaft_len);
            vec![
                line_3d_entry(*thickness * mob.scale, shaft_len, *direction, shaft_center),
                cone_entry(*tip_radius * mob.scale, tip_h, *direction, tip_center),
            ]
        }
        ThreeDGeom::Surface {
            x_expr,
            y_expr,
            z_expr,
            u_range,
            v_range,
        } => vec![parametric_entry(
            x_expr,
            y_expr,
            z_expr,
            &format!("{}, {}", fmt_num(u_range.0), fmt_num(u_range.1)),
            &format!("{}, {}", fmt_num(v_range.0), fmt_num(v_range.1)),
            center,
        )],
    }
}

fn object_entry(kind: &str, center: (f64, f64, f64)) -> serde_json::Map<String, serde_json::Value> {
    let mut entry = serde_json::Map::new();
    entry.insert("object".to_owned(), serde_json::json!(kind));
    entry.insert("center_x".to_owned(), serde_json::json!(center.0));
    entry.insert("center_y".to_owned(), serde_json::json!(center.1));
    entry.insert("center_z".to_owned(), serde_json::json!(center.2));
    entry
}

fn parametric_entry(
    x_expr: &str,
    y_expr: &str,
    z_expr: &str,
    u_range: &str,
    v_range: &str,
    center: (f64, f64, f64),
) -> serde_json::Map<String, serde_json::Value> {
    let mut entry = object_entry("parametric", center);
    entry.insert("x_expr".to_owned(), serde_json::json!(x_expr));
    entry.insert("y_expr".to_owned(), serde_json::json!(y_expr));
    entry.insert("z_expr".to_owned(), serde_json::json!(z_expr));
    entry.insert("u_range".to_owned(), serde_json::json!(u_range));
    entry.insert("v_range".to_owned(), serde_json::json!(v_range));
    entry
}

fn is_z_aligned(dir: (f64, f64, f64)) -> bool {
    dir.0.abs() <= 1e-9 && dir.1.abs() <= 1e-9
}

fn offset_point(center: (f64, f64, f64), dir: (f64, f64, f64), distance: f64) -> (f64, f64, f64) {
    (
        center.0 + dir.0 * distance,
        center.1 + dir.1 * distance,
        center.2 + dir.2 * distance,
    )
}

fn cylinder_entry(
    radius: f64,
    height: f64,
    direction: (f64, f64, f64),
    center: (f64, f64, f64),
) -> serde_json::Map<String, serde_json::Value> {
    if is_z_aligned(direction) {
        let mut entry = object_entry("cylinder", center);
        entry.insert("size".to_owned(), serde_json::json!(radius));
        entry.insert("height".to_owned(), serde_json::json!(height));
        return entry;
    }
    let (e1, e2) = basis_for_axis(direction);
    let half_h = 0.5 * height;
    let radial_u = "cos(u) * (3 - abs(v - 1) - abs(v - 2)) / 2";
    let radial_v = "sin(u) * (3 - abs(v - 1) - abs(v - 2)) / 2";
    let axial = "(abs(v - 1) - abs(v - 2))";
    let x_expr = format_linear_expr(&[
        (radius * e1.0, radial_u),
        (radius * e2.0, radial_v),
        (half_h * direction.0, axial),
    ]);
    let y_expr = format_linear_expr(&[
        (radius * e1.1, radial_u),
        (radius * e2.1, radial_v),
        (half_h * direction.1, axial),
    ]);
    let z_expr = format_linear_expr(&[
        (radius * e1.2, radial_u),
        (radius * e2.2, radial_v),
        (half_h * direction.2, axial),
    ]);
    let u_range = format!("0, {}", fmt_num(std::f64::consts::TAU));
    parametric_entry(&x_expr, &y_expr, &z_expr, &u_range, "0, 3", center)
}

fn cone_entry(
    base_radius: f64,
    height: f64,
    direction: (f64, f64, f64),
    center: (f64, f64, f64),
) -> serde_json::Map<String, serde_json::Value> {
    if is_z_aligned(direction) && direction.2 > 0.0 {
        let mut entry = object_entry("cone", center);
        entry.insert("size".to_owned(), serde_json::json!(base_radius));
        entry.insert("height".to_owned(), serde_json::json!(height));
        return entry;
    }
    let (e1, e2) = basis_for_axis(direction);
    let half_h = 0.5 * height;
    let radial_u = "cos(u) * (1 - abs(v - 1))";
    let radial_v = "sin(u) * (1 - abs(v - 1))";
    let axial = "(v - 2 + abs(v - 1))";
    let x_expr = format_linear_expr(&[
        (base_radius * e1.0, radial_u),
        (base_radius * e2.0, radial_v),
        (half_h * direction.0, axial),
    ]);
    let y_expr = format_linear_expr(&[
        (base_radius * e1.1, radial_u),
        (base_radius * e2.1, radial_v),
        (half_h * direction.1, axial),
    ]);
    let z_expr = format_linear_expr(&[
        (base_radius * e1.2, radial_u),
        (base_radius * e2.2, radial_v),
        (half_h * direction.2, axial),
    ]);
    let u_range = format!("0, {}", fmt_num(std::f64::consts::TAU));
    parametric_entry(&x_expr, &y_expr, &z_expr, &u_range, "0, 2", center)
}

fn prism_entry(
    dimensions: (f64, f64, f64),
    center: (f64, f64, f64),
) -> serde_json::Map<String, serde_json::Value> {
    let (dx, dy, dz) = dimensions;
    if (dx - dy).abs() <= 1e-9 && (dy - dz).abs() <= 1e-9 {
        let mut entry = object_entry("cube", center);
        entry.insert("size".to_owned(), serde_json::json!(dx));
        return entry;
    }
    let (hx, hy, hz) = (0.5 * dx, 0.5 * dy, 0.5 * dz);
    let x_expr = format_linear_expr(&[(
        hx,
        "(1 - u + abs(u - 1) + abs(u - 2) - abs(u - 3)) * (3 - abs(v - 1) - abs(v - 2)) / 2",
    )]);
    let y_expr = format_linear_expr(&[(
        hy,
        "(u - 3 - abs(u - 1) + abs(u - 2) + abs(u - 3)) * (3 - abs(v - 1) - abs(v - 2)) / 2",
    )]);
    let z_expr = format_linear_expr(&[(hz, "(abs(v - 1) - abs(v - 2))")]);
    parametric_entry(&x_expr, &y_expr, &z_expr, "0, 4", "0, 3", center)
}

fn line_3d_entry(
    thickness: f64,
    length: f64,
    direction: (f64, f64, f64),
    center: (f64, f64, f64),
) -> serde_json::Map<String, serde_json::Value> {
    if is_z_aligned(direction) {
        let mut entry = object_entry("cylinder", center);
        entry.insert("size".to_owned(), serde_json::json!(thickness));
        entry.insert("height".to_owned(), serde_json::json!(length));
        return entry;
    }
    let (e1, e2) = basis_for_axis(direction);
    let half_len = 0.5 * length;
    // Same capped sweep as `cylinder_entry`: v in [1, 2] is the wall and the
    // outer quarters pinch the radius to zero, closing the ends. Manim's
    // Line3D inherits Cylinder's show_ends=True, which the z-aligned fast
    // path already gets from the plugin's native capped cylinder.
    let radial_u = "cos(u) * (3 - abs(v - 1) - abs(v - 2)) / 2";
    let radial_v = "sin(u) * (3 - abs(v - 1) - abs(v - 2)) / 2";
    let axial = "(abs(v - 1) - abs(v - 2))";
    let x_expr = format_linear_expr(&[
        (thickness * e1.0, radial_u),
        (thickness * e2.0, radial_v),
        (half_len * direction.0, axial),
    ]);
    let y_expr = format_linear_expr(&[
        (thickness * e1.1, radial_u),
        (thickness * e2.1, radial_v),
        (half_len * direction.1, axial),
    ]);
    let z_expr = format_linear_expr(&[
        (thickness * e1.2, radial_u),
        (thickness * e2.2, radial_v),
        (half_len * direction.2, axial),
    ]);
    let u_range = format!("0, {}", fmt_num(std::f64::consts::TAU));
    parametric_entry(&x_expr, &y_expr, &z_expr, &u_range, "0, 3", center)
}

fn basis_for_axis(d: (f64, f64, f64)) -> ((f64, f64, f64), (f64, f64, f64)) {
    let helper = if d.2.abs() < 0.9 {
        (0.0, 0.0, 1.0)
    } else {
        (1.0, 0.0, 0.0)
    };
    let e1 = normalize3(cross3(d, helper));
    let e2 = normalize3(cross3(d, e1));
    (e1, e2)
}

fn cross3(a: (f64, f64, f64), b: (f64, f64, f64)) -> (f64, f64, f64) {
    (
        a.1 * b.2 - a.2 * b.1,
        a.2 * b.0 - a.0 * b.2,
        a.0 * b.1 - a.1 * b.0,
    )
}

fn normalize3(v: (f64, f64, f64)) -> (f64, f64, f64) {
    let len = (v.0 * v.0 + v.1 * v.1 + v.2 * v.2).sqrt();
    if len > 1e-12 && len.is_finite() {
        (v.0 / len, v.1 / len, v.2 / len)
    } else {
        (0.0, 0.0, 1.0)
    }
}

fn format_linear_expr(terms: &[(f64, &str)]) -> String {
    let mut out = String::new();
    for &(coeff, factor) in terms {
        if !coeff.is_finite() || coeff.abs() <= 1e-12 {
            continue;
        }
        let mag = fmt_clean(coeff.abs());
        if mag == "0" {
            continue;
        }
        if out.is_empty() {
            if coeff < 0.0 {
                out.push('-');
            }
        } else if coeff < 0.0 {
            out.push_str(" - ");
        } else {
            out.push_str(" + ");
        }
        if factor == "1" {
            out.push_str(&mag);
        } else if mag == "1" {
            out.push_str(factor);
        } else {
            out.push_str(&mag);
            out.push_str(" * ");
            out.push_str(factor);
        }
    }
    if out.is_empty() {
        out.push('0');
    }
    out
}

fn fmt_clean(value: f64) -> String {
    if !value.is_finite() || value.abs() < 1e-12 {
        return "0".to_owned();
    }
    let rounded = (value * 1e9).round() / 1e9;
    if rounded.abs() < 1e-12 {
        fmt_num(value)
    } else {
        fmt_num(rounded)
    }
}

/// Write the axis ranges the script gave, as `math-3d` range strings; ranges
/// the script omits keep the plugin defaults.
fn axes_ranges(
    params: &mut serde_json::Value,
    x_range: Option<AxisRange>,
    y_range: Option<AxisRange>,
    z_range: Option<AxisRange>,
) {
    for (name, range) in [
        ("x_range", x_range),
        ("y_range", y_range),
        ("z_range", z_range),
    ] {
        if let Some(range) = range {
            params[name] = serde_json::json!(axis_range_string(&range));
        }
    }
}

/// An axis range as the `math-3d` string `min, max[, step]`.
fn axis_range_string(range: &AxisRange) -> String {
    match range.step {
        Some(step) => format!(
            "{}, {}, {}",
            fmt_num(range.min),
            fmt_num(range.max),
            fmt_num(step)
        ),
        None => format!("{}, {}", fmt_num(range.min), fmt_num(range.max)),
    }
}

/// Format a number the way the `math-3d` expression tokenizer accepts: plain
/// decimal notation, no exponent, no trailing `.0`.
pub(crate) fn fmt_num(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e15 {
        return format!("{}", value as i64);
    }
    format!("{value}")
}

fn plugin_shape(geom: &ShapeGeom) -> Shape {
    match geom {
        ShapeGeom::Rect => Shape::Rect,
        ShapeGeom::Ellipse => Shape::Ellipse,
        ShapeGeom::Path { verbs } => Shape::Path(plugin_path(verbs)),
    }
}

fn plugin_path(verbs: &[LocalVerb]) -> Vec<PathElement> {
    let points: Vec<(f64, f64)> = verbs
        .iter()
        .filter_map(|v| match v {
            LocalVerb::Move(p) | LocalVerb::Line(p) => Some(*p),
            LocalVerb::Close => None,
        })
        .collect();
    let Some((min_x, min_y, max_x, max_y)) = bounds(&points) else {
        return Vec::new();
    };
    let width = max_x - min_x;
    let height = max_y - min_y;
    let map = |point: (f64, f64)| -> [f64; 2] {
        let u = if width > 0.0 {
            (point.0 - min_x) / width
        } else {
            0.5
        };
        let v = if height > 0.0 {
            (max_y - point.1) / height
        } else {
            0.5
        };
        [u, v]
    };
    verbs
        .iter()
        .map(|verb| match verb {
            LocalVerb::Move(point) => PathElement::MoveTo(map(*point)),
            LocalVerb::Line(point) => PathElement::LineTo(map(*point)),
            LocalVerb::Close => PathElement::Close,
        })
        .collect()
}

fn resolve_image(path: &str, options: &ManimOptions) -> ImageResolution {
    let relative = Path::new(path);

    // Absolute paths and traversal components are never resolved: a malicious
    // scene must not be able to read arbitrary local files into the archive.
    // On Windows, `/image.png` has a root but no drive, so `is_absolute`
    // would miss it even though it must not be joined to the script directory.
    if relative.has_root() {
        return Err(format!("absolute path `{path}` is not allowed"));
    }
    for component in relative.components() {
        match component {
            Component::ParentDir => {
                return Err(format!("`..` path component in `{path}` is not allowed"));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("unsupported path component in `{path}`"));
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }

    let extension = relative
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    let Some(extension) = extension else {
        return Err(format!("image `{path}` has no file extension"));
    };
    if !ALLOWED_IMAGE_EXTENSIONS.contains(&extension.as_str()) {
        return Err(format!(
            "image `{path}` has unsupported extension `.{extension}`"
        ));
    }
    let name = relative
        .file_name()
        .map_or_else(|| "image".to_owned(), |n| n.to_string_lossy().into_owned());

    let bytes = if let Some(files) = &options.files {
        let normalized = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        let bytes = files
            .read(&normalized, MAX_IMAGE_BYTES)
            .map_err(|error| format!("cannot read image `{path}`: {error}"))?;
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(format!(
                "image `{path}` exceeds the {MAX_IMAGE_BYTES} byte size limit"
            ));
        }
        bytes
    } else {
        read_from_script_dir(path, relative, options)?
    };
    verify_magic(&extension, &bytes)?;

    let media_type = media_type_for(&extension);
    Ok((name, media_type, bytes))
}

/// Native read of `relative` below the canonical script directory.
fn read_from_script_dir(
    path: &str,
    relative: &Path,
    options: &ManimOptions,
) -> Result<Vec<u8>, String> {
    // Images are resolved relative to the script directory; without one the
    // importer cannot tell where the file is, so it refuses to guess.
    let Some(script_dir) = &options.script_dir else {
        return Err("no script directory was provided".to_owned());
    };
    let base = script_dir.canonicalize().map_err(|error| {
        format!(
            "cannot canonicalize script directory `{}`: {error}",
            script_dir.display()
        )
    })?;

    let candidate = base.join(relative);

    // Canonicalize so a symlink pointing outside the script directory is
    // refused rather than followed.
    let candidate = candidate
        .canonicalize()
        .map_err(|error| format!("image `{path}` is not readable: {error}"))?;
    if !candidate.starts_with(&base) {
        return Err(format!(
            "image `{path}` resolves outside the script directory"
        ));
    }

    let metadata = candidate
        .metadata()
        .map_err(|error| format!("cannot stat image `{path}`: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("image `{path}` is not a regular file"));
    }
    if metadata.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image `{path}` exceeds the {MAX_IMAGE_BYTES} byte size limit"
        ));
    }

    std::fs::read(&candidate).map_err(|error| format!("cannot read image `{path}`: {error}"))
}

fn verify_magic(extension: &str, bytes: &[u8]) -> Result<(), String> {
    let valid = match extension {
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" | "jpeg" => {
            bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF
        }
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        "bmp" => bytes.starts_with(b"BM"),
        // SVG is XML text, not a raster format; the extension allowlist is the
        // content check for it.
        "svg" => true,
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(format!(
            "image content does not match its `.{extension}` extension"
        ))
    }
}

fn media_type_for(extension: &str) -> String {
    match extension {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        _ => "application/octet-stream",
    }
    .to_owned()
}

fn hex([r, g, b, _]: Rgba) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

fn secs_to_ticks(seconds: f64) -> Time {
    let ticks = (seconds * TICKS_PER_SECOND as f64).round();
    Time(ticks.clamp(i64::MIN as f64, i64::MAX as f64) as i64)
}

fn ticks_to_secs(ticks: i64) -> f64 {
    ticks as f64 / TICKS_PER_SECOND as f64
}

// ---------- timed 3D camera projection ----------

/// One clip-local slice of `theta` after wrapping into `math-3d`'s `[-720, 720]`
/// parameter range.
#[derive(Clone, Copy, Debug)]
struct ThetaSlice {
    local_start: i64,
    local_end: i64,
    theta_start: f64,
    theta_end: f64,
    spin: f64,
}

fn build_camera_segments(events: &[CameraEvent], scene_end: Time) -> Vec<CameraSegment> {
    let mut segments = Vec::new();
    let mut state = CameraState::default();
    let mut prev = 0_i64;
    for event in events {
        let at = secs_to_ticks(event.time).0;
        if at > prev {
            segments.push(CameraSegment {
                start: prev,
                end: at,
                phi: state.phi,
                theta_start: state.theta,
                spin: state.spin,
                zoom: state.zoom,
            });
            state.theta += state.spin * ticks_to_secs(at - prev);
            prev = at;
        }
        match event.kind {
            CameraEventKind::SetOrientation { phi, theta, zoom } => {
                if let Some(phi) = phi {
                    state.phi = phi;
                }
                if let Some(theta) = theta {
                    state.theta = theta;
                }
                if let Some(zoom) = zoom {
                    state.zoom = zoom;
                }
            }
            CameraEventKind::SetSpin(rate) => {
                state.spin = rate;
            }
        }
    }
    let end = scene_end.0.max(prev);
    segments.push(CameraSegment {
        start: prev,
        end,
        phi: state.phi,
        theta_start: state.theta,
        spin: state.spin,
        zoom: state.zoom,
    });
    segments
}

fn wrap_theta_for_plugin(theta: f64) -> f64 {
    if (-THETA_LIMIT..=THETA_LIMIT).contains(&theta) {
        theta
    } else {
        (theta + 360.0).rem_euclid(THETA_LIMIT) - 360.0
    }
}

fn push_wrapped_theta_slices(
    local_range: (i64, i64),
    theta_start: f64,
    spin: f64,
    out: &mut Vec<ThetaSlice>,
    wraps: &mut usize,
) -> bool {
    let (local_start, local_end) = local_range;
    let mut cur_t = local_start;
    let mut cur_theta = wrap_theta_for_plugin(theta_start);
    if spin.abs() <= 1e-12 {
        out.push(ThetaSlice {
            local_start,
            local_end,
            theta_start: cur_theta,
            theta_end: cur_theta,
            spin: 0.0,
        });
        return false;
    }
    if cur_theta >= THETA_LIMIT && spin > 0.0 {
        cur_theta -= THETA_LIMIT;
    } else if cur_theta <= -THETA_LIMIT && spin < 0.0 {
        cur_theta += THETA_LIMIT;
    }
    loop {
        let end_theta = cur_theta + spin * ticks_to_secs(local_end - cur_t);
        if (-THETA_LIMIT..=THETA_LIMIT).contains(&end_theta) {
            out.push(ThetaSlice {
                local_start: cur_t,
                local_end,
                theta_start: cur_theta,
                theta_end: end_theta,
                spin,
            });
            return false;
        }
        let limit = if spin > 0.0 {
            THETA_LIMIT
        } else {
            -THETA_LIMIT
        };
        let dt_to_limit = (limit - cur_theta) / spin;
        let ticks_to_limit = (dt_to_limit * TICKS_PER_SECOND as f64).round() as i64;
        let hit_t = (cur_t + ticks_to_limit.max(1)).min(local_end);
        let hit_theta =
            (cur_theta + spin * ticks_to_secs(hit_t - cur_t)).clamp(-THETA_LIMIT, THETA_LIMIT);
        out.push(ThetaSlice {
            local_start: cur_t,
            local_end: hit_t,
            theta_start: cur_theta,
            theta_end: hit_theta,
            spin,
        });
        if hit_t >= local_end {
            return false;
        }
        if *wraps >= MAX_THETA_WRAPS {
            out.push(ThetaSlice {
                local_start: hit_t,
                local_end,
                theta_start: limit,
                theta_end: limit,
                spin: 0.0,
            });
            return true;
        }
        *wraps += 1;
        cur_t = hit_t;
        // `limit` is ±720 (two full turns), so subtracting it keeps the angle
        // congruent mod 360 while resetting near 0.
        cur_theta = hit_theta - limit;
    }
}

fn emit_step_param(
    target_name: &str,
    points: &[(i64, f64)],
    keyframes: &mut Vec<(Target, Time, f64, Interpolation)>,
) {
    let Some(&(_, first)) = points.first() else {
        return;
    };
    let mut changes = vec![(0_i64, first)];
    let mut last = first;
    for &(local_t, value) in points.iter().skip(1) {
        if (value - last).abs() > 1e-9 {
            changes.push((local_t, value));
            last = value;
        }
    }
    if changes.len() > 1 {
        let target = Target::Param(target_name.to_owned());
        for (local_t, value) in changes {
            keyframes.push((target.clone(), Time(local_t), value, Interpolation::Hold));
        }
    }
}

fn emit_theta_keyframes(
    slices: &[ThetaSlice],
    keyframes: &mut Vec<(Target, Time, f64, Interpolation)>,
) {
    let Some(first) = slices.first() else {
        return;
    };
    let constant = slices
        .iter()
        .all(|s| s.spin.abs() <= 1e-12 && (s.theta_start - first.theta_start).abs() <= 1e-9);
    if constant {
        return;
    }
    let target = Target::Param("theta".to_owned());
    let mut last_hold: Option<f64> = None;
    for (idx, slice) in slices.iter().enumerate() {
        let next = slices.get(idx + 1);
        if slice.spin.abs() <= 1e-12 {
            if last_hold.is_some_and(|v| (v - slice.theta_start).abs() <= 1e-9) {
                continue;
            }
            keyframes.push((
                target.clone(),
                Time(slice.local_start),
                slice.theta_start,
                Interpolation::Hold,
            ));
            last_hold = Some(slice.theta_start);
            continue;
        }
        last_hold = None;
        let jumps_at_end = next.is_some_and(|n| (n.theta_start - slice.theta_end).abs() > 1e-9);
        if jumps_at_end {
            if slice.local_end > slice.local_start + 1 {
                keyframes.push((
                    target.clone(),
                    Time(slice.local_start),
                    slice.theta_start,
                    Interpolation::Linear,
                ));
                let pre_t = slice.local_end - 1;
                let pre_theta =
                    slice.theta_start + slice.spin * ticks_to_secs(pre_t - slice.local_start);
                keyframes.push((target.clone(), Time(pre_t), pre_theta, Interpolation::Hold));
            } else {
                keyframes.push((
                    target.clone(),
                    Time(slice.local_start),
                    slice.theta_start,
                    Interpolation::Hold,
                ));
            }
        } else {
            keyframes.push((
                target.clone(),
                Time(slice.local_start),
                slice.theta_start,
                Interpolation::Linear,
            ));
            if next.is_none() {
                keyframes.push((
                    target.clone(),
                    Time(slice.local_end),
                    slice.theta_end,
                    Interpolation::Hold,
                ));
            }
        }
    }
}

fn project_camera_for_clip(segments: &[CameraSegment], start: Time, end: Time) -> ClipCamera {
    let mut phi_points = Vec::new();
    let mut zoom_points = Vec::new();
    let mut theta_slices = Vec::new();
    let mut wraps = 0_usize;
    let mut theta_wrap_overflow = false;

    for seg in segments {
        if seg.end <= start.0 || seg.start >= end.0 {
            continue;
        }
        let s = seg.start.max(start.0);
        let e = seg.end.min(end.0);
        let local_start = s - start.0;
        let local_end = e - start.0;
        let theta_start = seg.theta_start + seg.spin * ticks_to_secs(s - seg.start);
        phi_points.push((local_start, seg.phi));
        zoom_points.push((local_start, seg.zoom));
        theta_wrap_overflow |= push_wrapped_theta_slices(
            (local_start, local_end),
            theta_start,
            seg.spin,
            &mut theta_slices,
            &mut wraps,
        );
    }

    let initial = match (
        phi_points.first(),
        theta_slices.first(),
        zoom_points.first(),
    ) {
        (Some(&(_, phi)), Some(theta), Some(&(_, zoom))) => CameraState {
            phi,
            theta: theta.theta_start,
            zoom,
            spin: 0.0,
        },
        _ => CameraState::default(),
    };

    let mut keyframes = Vec::new();
    emit_step_param("phi", &phi_points, &mut keyframes);
    emit_theta_keyframes(&theta_slices, &mut keyframes);
    emit_step_param("zoom", &zoom_points, &mut keyframes);

    ClipCamera {
        initial,
        keyframes,
        theta_wrap_overflow,
    }
}
