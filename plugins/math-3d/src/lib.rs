//! First-party `math-3d` raster-source plugin (ABI 1.4): parametric surfaces and solids,
//! 3D axes and vectors, seen through a keyframeable orbit camera in manim's conventions
//! (`phi`/`theta`, z up). Every pixel is computed in the sandbox by a deterministic
//! z-buffered software rasterizer, so CPU preview, GPU preview and export show the same
//! frame. The parameters are documented in `docs/plugins.md` ("math-3d").

// `!(x > limit)` deliberately rejects NaN as well as small values.
#![allow(clippy::neg_cmp_op_on_partial_ord)]

wit_bindgen::generate!({
    path: "../../crates/plugin-api/wit",
    world: "raster-source-plugin",
});

mod expr;
mod objects;
mod raster;

use std::collections::HashMap;
use std::f32::consts::{PI, TAU};

use animathio::plugin::host;
use animathio::plugin::types::*;
use exports::animathio::plugin::raster_source::{Guest as RasterSource, RasterFrame};
use expr::{Expr, Vars};
use objects::ObjectSpec;
use raster::{vec3, Camera, Canvas, Edge, Projected, Rgba, Vec3, Vertex};

struct Math3d;

const TICKS_PER_SECOND: f64 = 705_600_000.0;
/// World units visible across the frame height at `zoom = 1` (manim's frame height).
const FRAME_HEIGHT: f32 = 8.0;
/// Most vectors the `vectors` parameter draws.
const MAX_VECTORS: usize = 16;
/// Ticks drawn per axis at most; a finer step is coarsened.
const MAX_TICKS: f64 = 200.0;
/// Tick positions visited per axis at most: a huge `min` over a small step can
/// pin the loop counter past `f64`'s integer precision, where `k += 1.0` no
/// longer advances it, so visits need their own clamp.
const MAX_TICKS_VISITS: usize = MAX_TICKS as usize;
/// Reference font size (pixels) used when shaping axis tick labels via `host::shape_text`.
const LABEL_REF_SIZE: f32 = 64.0;
/// Curve flattening tolerance in reference font pixels.
const LABEL_FLAT_TOL: f32 = 0.15;

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color { r, g, b, a: 255 }
}

// manim's BLUE_D / BLUE_E checkerboard, WHITE axes and YELLOW vectors.
const COLOR: Color = rgb(0x29, 0xab, 0xca);
const COLOR2: Color = rgb(0x23, 0x6b, 0x8e);
const AXIS_COLOR: Color = rgb(0xff, 0xff, 0xff);
const VECTOR_COLOR: Color = rgb(0xff, 0xff, 0x00);
// manim's LIGHT_GREY surface strokes, kept faint so dense grids do not hide the fill.
const MESH: Rgba = Rgba {
    r: 0.73,
    g: 0.73,
    b: 0.73,
    a: 0.45,
};

/// How far grid lines are pulled towards the camera, so their surface does not hide them.
const MESH_BIAS: f32 = 0.004;

const OBJECTS: [&str; 7] = [
    "none",
    "sphere",
    "cube",
    "torus",
    "cylinder",
    "cone",
    "parametric",
];
const QUALITIES: [&str; 3] = ["draft", "standard", "high"];

/// The free keyframeable numbers expressions read as `k1` to `k4`: they give timeline
/// keyframes to anything written as an expression (per-object fields, ranges, vectors).
const CONTROL_IDS: [&str; expr::CONTROLS] = ["k1", "k2", "k3", "k4"];
const CONTROL_LIMIT: f64 = 10_000.0;

/// A per-object number parameter: one definition shared by the manifest schema and the
/// `objects` JSON parsing, so both clamp and default the same way.
pub(crate) struct NumberField {
    pub id: &'static str,
    pub label: &'static str,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub step: f64,
}

impl NumberField {
    const fn new(
        id: &'static str,
        label: &'static str,
        min: f64,
        max: f64,
        default: f64,
        step: f64,
    ) -> NumberField {
        NumberField {
            id,
            label,
            min,
            max,
            default,
            step,
        }
    }

    /// The flat parameter's value, clamped to the schema range.
    fn get(&self, params: &Params) -> f64 {
        params.number(self.id, self.default, self.min, self.max)
    }

    fn spec(&self) -> ParamSpec {
        number(
            self.id,
            self.label,
            self.min,
            self.max,
            self.default,
            self.step,
        )
    }
}

/// The number parameters every object carries, in manifest order.
pub(crate) static OBJECT_NUMBERS: [NumberField; 11] = [
    NumberField::new("size", "Size", 0.01, 100.0, 1.0, 0.05),
    NumberField::new("height", "Height", 0.01, 100.0, 2.0, 0.05),
    NumberField::new("tube_radius", "Tube radius", 0.01, 50.0, 0.35, 0.01),
    NumberField::new("center_x", "Center x", -100.0, 100.0, 0.0, 0.1),
    NumberField::new("center_y", "Center y", -100.0, 100.0, 0.0, 0.1),
    NumberField::new("center_z", "Center z", -100.0, 100.0, 0.0, 0.1),
    NumberField::new("opacity", "Opacity", 0.0, 1.0, 1.0, 0.05),
    NumberField::new("resolution", "Resolution", 2.0, 96.0, 24.0, 1.0),
    NumberField::new("rotate_x", "Rotate X", -3600.0, 3600.0, 0.0, 1.0),
    NumberField::new("rotate_y", "Rotate Y", -3600.0, 3600.0, 0.0, 1.0),
    NumberField::new("rotate_z", "Rotate Z", -3600.0, 3600.0, 0.0, 1.0),
];

fn object_number(id: &str) -> ParamSpec {
    OBJECT_NUMBERS
        .iter()
        .find(|f| f.id == id)
        .expect("documented object number")
        .spec()
}

// ---------------------------------------------------------------------------
// Parameters

struct Params<'a>(&'a [ParamEntry]);

impl Params<'_> {
    fn get(&self, id: &str) -> Option<&ParamValue> {
        self.0.iter().find(|e| e.id == id).map(|e| &e.value)
    }
    fn number(&self, id: &str, default: f64, min: f64, max: f64) -> f64 {
        match self.get(id) {
            Some(ParamValue::Number(v)) if v.is_finite() => v.clamp(min, max),
            _ => default,
        }
    }
    fn flag(&self, id: &str, default: bool) -> bool {
        match self.get(id) {
            Some(ParamValue::Bool(v)) => *v,
            _ => default,
        }
    }
    fn color(&self, id: &str, default: Color) -> Color {
        match self.get(id) {
            Some(ParamValue::Color(c)) => *c,
            _ => default,
        }
    }
    fn text<'s>(&'s self, id: &str, default: &'s str) -> &'s str {
        match self.get(id) {
            Some(ParamValue::String(s)) | Some(ParamValue::EnumChoice(s)) => s,
            _ => default,
        }
    }
}

fn number(id: &str, label: &str, min: f64, max: f64, default: f64, step: f64) -> ParamSpec {
    ParamSpec {
        id: id.into(),
        label: label.into(),
        kind: ParamKind::Number(NumberRange {
            min,
            max,
            default,
            step,
        }),
    }
}

fn control(index: usize) -> ParamSpec {
    let id = CONTROL_IDS[index];
    number(
        id,
        &format!("Control {id}"),
        -CONTROL_LIMIT,
        CONTROL_LIMIT,
        0.0,
        0.1,
    )
}

fn color(id: &str, label: &str, default: Color) -> ParamSpec {
    ParamSpec {
        id: id.into(),
        label: label.into(),
        kind: ParamKind::Color(ColorParam { default }),
    }
}

fn flag(id: &str, label: &str, default: bool) -> ParamSpec {
    ParamSpec {
        id: id.into(),
        label: label.into(),
        kind: ParamKind::Bool(BoolParam { default }),
    }
}

fn text(id: &str, label: &str, default: &str) -> ParamSpec {
    ParamSpec {
        id: id.into(),
        label: label.into(),
        kind: ParamKind::String(StringParam {
            default: default.into(),
        }),
    }
}

fn choice(id: &str, label: &str, options: &[&str], default: &str) -> ParamSpec {
    ParamSpec {
        id: id.into(),
        label: label.into(),
        kind: ParamKind::EnumChoice(EnumParam {
            options: options.iter().map(|o| (*o).into()).collect(),
            default: default.into(),
        }),
    }
}

fn fail(code: &str, message: String) -> Diagnostic {
    Diagnostic {
        code: code.into(),
        message,
        metadata: Vec::new(),
    }
}

impl Guest for Math3d {
    fn describe() -> Manifest {
        let unit = |id: &str, unit: &str| (format!("param.{id}.unit"), unit.to_owned());
        Manifest {
            name: "Math 3D".into(),
            version: "1.4.0".into(),
            description: "3D math scenes: parametric surfaces and solids, 3D axes and vectors, \
                          keyframeable orbit camera"
                .into(),
            kinds: vec!["raster-source".into()],
            metadata: vec![
                unit("phi", "deg"),
                unit("theta", "deg"),
                unit("spin", "deg/s"),
                unit("rotate_x", "deg"),
                unit("rotate_y", "deg"),
                unit("rotate_z", "deg"),
            ],
            params: vec![
                // Camera (manim `set_camera_orientation` / `begin_ambient_camera_rotation`).
                number("phi", "Camera phi", 0.0, 180.0, 70.0, 1.0),
                number("theta", "Camera theta", -720.0, 720.0, -60.0, 1.0),
                number("spin", "Camera spin", -720.0, 720.0, 0.0, 1.0),
                number("zoom", "Zoom", 0.05, 20.0, 1.0, 0.05),
                number("focal_distance", "Focal distance", 2.0, 1000.0, 20.0, 1.0),
                // Object (the flat single-object parameters; `objects` replaces them).
                choice("object", "Object", &OBJECTS, "sphere"),
                object_number("size"),
                object_number("height"),
                object_number("tube_radius"),
                object_number("center_x"),
                object_number("center_y"),
                object_number("center_z"),
                color("color", "Color", COLOR),
                color("color2", "Checker color", COLOR2),
                flag("checkerboard", "Checkerboard", true),
                object_number("opacity"),
                object_number("resolution"),
                flag("mesh", "Mesh lines", true),
                // Several objects in one shared depth buffer (a JSON list; empty keeps
                // the flat single-object parameters above).
                text("objects", "Objects (JSON)", ""),
                // Parametric surface (object = parametric).
                text("x_expr", "x(u, v)", "u"),
                text("y_expr", "y(u, v)", "v"),
                text("z_expr", "z(u, v)", "0.5 sin(u) cos(v)"),
                text("u_range", "u range", "-3, 3"),
                text("v_range", "v range", "-3, 3"),
                // Axes (manim `ThreeDAxes`).
                flag("axes", "Axes", true),
                text("x_range", "Axis x range", "-4, 4, 1"),
                text("y_range", "Axis y range", "-4, 4, 1"),
                text("z_range", "Axis z range", "-3, 3, 1"),
                color("axis_color", "Axis color", AXIS_COLOR),
                flag("axis_labels", "Axis labels", false),
                // Vectors from the origin.
                text("vectors", "Vectors", ""),
                color("vector_color", "Vector color", VECTOR_COLOR),
                number("vector_scale", "Vector growth", 0.0, 1.0, 1.0, 0.01),
                choice("quality", "Quality", &QUALITIES, "standard"),
                // Per-object rotation (degrees about the object's own centre, X then Y
                // then Z; appended at the end to keep existing parameter ids/order stable).
                object_number("rotate_x"),
                object_number("rotate_y"),
                object_number("rotate_z"),
                // Free controls for expressions, appended for the same reason.
                control(0),
                control(1),
                control(2),
                control(3),
            ],
        }
    }
}

// ---------------------------------------------------------------------------
// Parsing helpers for the string parameters

/// `"a, b"` or `"a, b, step"`, each an expression of `t` and the controls.
fn parse_range(text: &str, vars: Vars, id: &str) -> Result<Vec<f64>, Diagnostic> {
    let values = text
        .split(',')
        .map(|part| expr::parse(part.trim(), &vars.k).map(|e| e.eval(0.0, 0.0, vars.t)))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| fail("invalid-input", format!("{id}: {e}")))?;
    if !(2..=3).contains(&values.len()) || values.iter().any(|v| !v.is_finite()) {
        return Err(fail(
            "invalid-input",
            format!("{id}: expected `min, max` or `min, max, step` with finite numbers"),
        ));
    }
    Ok(values)
}

fn parse_hex_color(text: &str) -> Option<Color> {
    let hex = text.strip_prefix('#')?;
    let byte = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok();
    match hex.len() {
        6 => Some(rgb(byte(0)?, byte(2)?, byte(4)?)),
        8 => Some(Color {
            r: byte(0)?,
            g: byte(2)?,
            b: byte(4)?,
            a: byte(6)?,
        }),
        _ => None,
    }
}

/// `"x, y, z [#rrggbb]; ..."`: components are expressions of `t` and the controls.
fn parse_vectors(text: &str, vars: Vars, default: Color) -> Result<Vec<(Vec3, Color)>, Diagnostic> {
    let mut vectors = Vec::new();
    for item in text.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if vectors.len() == MAX_VECTORS {
            return Err(fail(
                "invalid-input",
                format!("vectors: at most {MAX_VECTORS} vectors"),
            ));
        }
        let (coords, color) = match item.find('#') {
            Some(at) => {
                let color = parse_hex_color(item[at..].trim()).ok_or_else(|| {
                    fail("invalid-input", format!("vectors: bad color in `{item}`"))
                })?;
                (&item[..at], color)
            }
            None => (item, default),
        };
        let c = coords
            .split(',')
            .map(|part| expr::parse(part.trim(), &vars.k).map(|e| e.eval(0.0, 0.0, vars.t) as f32))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| fail("invalid-input", format!("vectors: {e}")))?;
        let [x, y, z] = c[..] else {
            return Err(fail(
                "invalid-input",
                format!("vectors: `{item}` needs three components"),
            ));
        };
        vectors.push((vec3(x, y, z), color));
    }
    Ok(vectors)
}

// ---------------------------------------------------------------------------
// Scene building

/// A parametric patch sampled on a regular grid.
struct Patch<'a> {
    f: Box<dyn Fn(f32, f32) -> Vec3 + 'a>,
    u: (f32, f32),
    v: (f32, f32),
    nu: usize,
    nv: usize,
    /// Checkerboard colors, alternating per grid cell.
    colors: [Rgba; 2],
    lit: bool,
    mesh: bool,
}

struct Light {
    dir: Vec3,
    eye: Vec3,
}

impl Light {
    /// Lambert + Blinn-Phong for both sides of a surface: facing along `n`, then against it.
    fn shades(&self, p: Vec3, n: Vec3) -> [Shade; 2] {
        let view = (self.eye - p).normalized();
        let half = (self.dir + view).normalized();
        let (diffuse, specular) = (n.dot(self.dir), n.dot(half));
        [1.0, -1.0].map(|side| Shade {
            k: 0.3 + 0.7 * (diffuse * side).max(0.0),
            specular: (specular * side).max(0.0).powi(32) * 0.25,
        })
    }
}

/// The light arriving at one side of a vertex, whatever the color there.
#[derive(Clone, Copy)]
struct Shade {
    k: f32,
    specular: f32,
}

impl Shade {
    fn apply(self, base: Rgba) -> Rgba {
        let channel = |c: f32| (c * self.k + self.specular).min(1.0);
        Rgba {
            r: channel(base.r),
            g: channel(base.g),
            b: channel(base.b),
            a: base.a,
        }
    }
}

fn rgba(c: Color, opacity: f32) -> Rgba {
    Rgba {
        r: f32::from(c.r) / 255.0,
        g: f32::from(c.g) / 255.0,
        b: f32::from(c.b) / 255.0,
        a: f32::from(c.a) / 255.0 * opacity,
    }
}

/// The sampled grid of one patch. Triangles and grid lines are numbered from 0 in drawing
/// order (both triangles of each cell, then the lines along u, then those along v), so a
/// waiting translucent piece is only a number, not a copy of its vertices.
struct Sheet {
    nu: usize,
    nv: usize,
    colors: [Rgba; 2],
    lit: bool,
    points: Vec<Vec3>,
    normals: Vec<Vec3>,
    /// Both sides of every vertex, for a lit patch. Six triangles share a vertex.
    shades: Vec<[Shade; 2]>,
    projected: Vec<Option<Projected>>,
    /// Number of this sheet's first piece among all queued sheets.
    first: u32,
}

/// One piece of a [`Sheet`], as indices into its grid.
enum Piece {
    Triangle([usize; 3], Rgba),
    Line(usize, usize),
}

impl Sheet {
    fn index(&self, i: usize, j: usize) -> usize {
        j * (self.nu + 1) + i
    }

    /// The first number of the lines along u, the first of those along v, and the total.
    fn counts(&self) -> [usize; 3] {
        let triangles = self.nu * self.nv * 2;
        let along_u = triangles + self.nu * (self.nv + 1);
        [triangles, along_u, along_u + self.nv * (self.nu + 1)]
    }

    fn piece(&self, number: usize) -> Piece {
        let [triangles, along_u, _] = self.counts();
        if number < triangles {
            let (i, j) = (number / 2 % self.nu, number / 2 / self.nu);
            let (a, c) = (self.index(i, j), self.index(i + 1, j + 1));
            let tri = if number.is_multiple_of(2) {
                [a, self.index(i + 1, j), c]
            } else {
                [a, c, self.index(i, j + 1)]
            };
            Piece::Triangle(tri, self.colors[(i + j) % 2])
        } else if number < along_u {
            let k = number - triangles;
            let a = self.index(k % self.nu, k / self.nu);
            Piece::Line(a, a + 1)
        } else {
            let k = number - along_u;
            let (i, j) = (k / self.nv, k % self.nv);
            Piece::Line(self.index(i, j), self.index(i, j + 1))
        }
    }

    /// The face normal (not of unit length) of a triangle, or `None` without an area.
    fn face(&self, tri: [usize; 3]) -> Option<Vec3> {
        let [a, b, c] = tri.map(|k| self.points[k]);
        let face = (b - a).cross(c - a);
        (face.length() > 1e-12).then_some(face)
    }

    /// Where a triangle sorts among translucent pieces (larger is nearer), or `None` for
    /// one that is not drawn: behind the camera or without an area.
    fn triangle_key(&self, tri: [usize; 3]) -> Option<f32> {
        let [pa, pb, pc] = tri.map(|k| self.projected[k]);
        let key = (pa?.key + pb?.key + pc?.key) / 3.0;
        self.face(tri).map(|_| key)
    }

    /// The lit vertices of a triangle, or `None` for one that is not drawn.
    fn triangle(&self, tri: [usize; 3], color: Rgba, light: &Light) -> Option<[Vertex; 3]> {
        let [pa, pb, pc] = tri.map(|k| self.projected[k]);
        let corners = [pa?, pb?, pc?];
        let face = self.face(tri)?;
        if !self.lit {
            return Some(corners.map(|p| Vertex { p, color }));
        }
        let [a, b, c] = tri.map(|k| self.points[k]);
        // Light the side the camera sees: two-sided surfaces.
        let centroid = (a + b + c) * (1.0 / 3.0);
        let facing = if face.dot(light.eye - centroid) >= 0.0 {
            face.normalized()
        } else {
            face.normalized() * -1.0
        };
        let vertex = |corner: usize| {
            let k = tri[corner];
            let n = self.normals[k];
            let shade = if n.length() > 0.5 {
                self.shades[k][usize::from(n.dot(facing) < 0.0)]
            } else {
                // No normal of its own (a pole or an apex): the triangle's.
                light.shades(self.points[k], facing)[0]
            };
            Vertex {
                p: corners[corner],
                color: shade.apply(color),
            }
        };
        Some([vertex(0), vertex(1), vertex(2)])
    }
}

/// A translucent piece waiting for [`Scene::blend_layers`].
/// Ordered by depth (larger is nearer), then by number, so sorting compares plain integers.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Layer(u64);

impl Layer {
    /// `key` is the depth key, never negative or NaN: such floats order like their bits.
    /// `number` counts over all `Scene::sheets`.
    fn new(key: f32, number: u32) -> Layer {
        Layer(u64::from(key.to_bits()) << 32 | u64::from(number))
    }

    fn number(self) -> u32 {
        self.0 as u32
    }
}

struct Scene {
    canvas: Canvas,
    camera: Camera,
    light: Light,
    /// One output pixel in supersampled pixels.
    px: f32,
    /// Patches with translucent pieces, and those pieces in queueing order. A clip may
    /// queue over a million pieces in a small frame's memory, so each stays tiny.
    sheets: Vec<Sheet>,
    layers: Vec<Layer>,
}

impl Scene {
    fn new(canvas: Canvas, camera: Camera, light: Light, px: f32) -> Scene {
        Scene {
            canvas,
            camera,
            light,
            px,
            sheets: Vec::new(),
            layers: Vec::new(),
        }
    }

    fn patch(&mut self, patch: &Patch) {
        let (nu, nv) = (patch.nu, patch.nv);
        let du = (patch.u.1 - patch.u.0) / nu as f32;
        let dv = (patch.v.1 - patch.v.0) / nv as f32;
        let at = |i: usize, j: usize| (patch.u.0 + du * i as f32, patch.v.0 + dv * j as f32);
        let mut points = Vec::with_capacity((nu + 1) * (nv + 1));
        let mut normals = Vec::with_capacity((nu + 1) * (nv + 1));
        for j in 0..=nv {
            for i in 0..=nu {
                let (u, v) = at(i, j);
                points.push((patch.f)(u, v));
                normals.push(if patch.lit {
                    surface_normal(&patch.f, u, v, du, dv)
                } else {
                    Vec3::default()
                });
            }
        }
        let projected = points.iter().map(|p| self.camera.project(*p)).collect();
        let shades = if patch.lit {
            let vertices = points.iter().zip(&normals);
            vertices.map(|(p, n)| self.light.shades(*p, *n)).collect()
        } else {
            Vec::new()
        };
        let sheet = Sheet {
            nu,
            nv,
            colors: patch.colors,
            lit: patch.lit,
            points,
            normals,
            shades,
            projected,
            first: self
                .sheets
                .last()
                .map_or(0, |s| s.first + s.counts()[2] as u32),
        };
        if patch.colors.iter().any(|c| c.a < 1.0) {
            self.queue(sheet, patch.mesh);
            return;
        }
        let [triangles, _, all] = sheet.counts();
        for number in 0..if patch.mesh { all } else { triangles } {
            self.draw(&sheet, number, false);
        }
    }

    /// Hold back the pieces of a translucent patch until everything opaque is drawn.
    fn queue(&mut self, sheet: Sheet, mesh: bool) {
        let (nu, nv) = (sheet.nu, sheet.nv);
        let [triangles, along_u, all] = sheet.counts();
        self.layers.reserve(if mesh { all } else { triangles });
        // The nearest depth of each cell, which its grid lines must not sort behind.
        let mut cells = vec![0.0_f32; nu * nv];
        for number in 0..if mesh { all } else { triangles } {
            let key = match sheet.piece(number) {
                Piece::Triangle(tri, _) => {
                    let key = sheet.triangle_key(tri);
                    let nearest = &mut cells[number / 2];
                    *nearest = nearest.max(key.unwrap_or(0.0));
                    key
                }
                Piece::Line(a, b) => {
                    let (i, j) = (a % (nu + 1), a / (nu + 1));
                    // 0 (farthest) outside the grid.
                    let cell = |i: usize, j: usize| {
                        if i < nu && j < nv {
                            cells[j * nu + i]
                        } else {
                            0.0
                        }
                    };
                    let other = if number < along_u {
                        j.checked_sub(1).map(|j| cell(i, j))
                    } else {
                        i.checked_sub(1).map(|i| cell(i, j))
                    };
                    let beside = cell(i, j).max(other.unwrap_or(0.0));
                    sheet.projected[a]
                        .zip(sheet.projected[b])
                        .map(|(a, b)| beside.max((a.key + b.key) * 0.5 * (1.0 + MESH_BIAS)))
                }
            };
            if let Some(key) = key {
                let number = sheet.first + number as u32;
                self.layers.push(Layer::new(key, number));
            }
        }
        self.sheets.push(sheet);
    }

    /// Draw one piece of a patch. Translucent surfaces do not write depth, but grid lines
    /// do, so two lines over one pixel blend once.
    fn draw(&mut self, sheet: &Sheet, number: usize, translucent: bool) {
        match sheet.piece(number) {
            Piece::Triangle(tri, color) => {
                if let Some([a, b, c]) = sheet.triangle(tri, color, &self.light) {
                    if translucent {
                        self.canvas.translucent_triangle([a, b, c]);
                    } else {
                        self.canvas.triangle(a, b, c, 0.0);
                    }
                }
            }
            Piece::Line(a, b) => {
                if let (Some(a), Some(b)) = (sheet.projected[a], sheet.projected[b]) {
                    self.canvas.line(a, b, self.px, MESH, MESH_BIAS);
                }
            }
        }
    }

    /// Draw the queued translucent pieces back to front (equal keys in queueing order)
    /// over everything opaque, so the result does not depend on the order objects were
    /// given in. Triangles sort as a whole: intersecting ones are not split.
    fn blend_layers(&mut self) {
        let sheets = std::mem::take(&mut self.sheets);
        let mut layers = std::mem::take(&mut self.layers);
        layers.sort_unstable();
        for layer in layers {
            let number = layer.number();
            let sheet = &sheets[sheets.partition_point(|s| s.first <= number) - 1];
            self.draw(sheet, (number - sheet.first) as usize, true);
        }
    }

    /// A depth-tested 3D segment `width` output pixels wide.
    fn segment(&mut self, a: Vec3, b: Vec3, width: f32, color: Rgba) {
        if let (Some(pa), Some(pb)) = (self.camera.project(a), self.camera.project(b)) {
            self.canvas.line(pa, pb, width * self.px, color, 0.0);
        }
    }

    /// An arrow tip: a lit cone with its base at `base`, pointing along `dir`.
    fn cone(&mut self, base: Vec3, dir: Vec3, length: f32, radius: f32, color: Rgba) {
        let axis = dir.normalized();
        let helper = if axis.z.abs() < 0.9 {
            vec3(0.0, 0.0, 1.0)
        } else {
            vec3(1.0, 0.0, 0.0)
        };
        let e1 = axis.cross(helper).normalized();
        let e2 = axis.cross(e1);
        let f = move |u: f32, v: f32| {
            let (s, c) = u.sin_cos();
            base + axis * (length * v) + (e1 * c + e2 * s) * (radius * (1.0 - v))
        };
        self.patch(&Patch {
            f: Box::new(f),
            u: (0.0, TAU),
            v: (0.0, 1.0),
            nu: 12,
            nv: 1,
            colors: [color; 2],
            lit: true,
            mesh: false,
        });
    }

    fn arrow(&mut self, from: Vec3, to: Vec3, width: f32, tip: f32, color: Rgba) {
        let span = to - from;
        let length = span.length();
        if !(length > 1e-6) {
            return;
        }
        let tip = tip.min(length * 0.5);
        let base = from + span * ((length - tip) / length);
        self.segment(from, base, width, color);
        self.cone(base, span, tip, tip * 0.35, color);
    }
}

/// Unit normal from central differences, nudging off degenerate points (poles, apexes).
fn surface_normal(f: &dyn Fn(f32, f32) -> Vec3, u: f32, v: f32, du: f32, dv: f32) -> Vec3 {
    let (hu, hv) = (du * 0.01, dv * 0.01);
    for nudge in [0.0, 0.05, -0.05] {
        let v = v + dv * nudge;
        let tu = f(u + hu, v) - f(u - hu, v);
        let tv = f(u, v + hv) - f(u, v - hv);
        let n = tu.cross(tv);
        if n.length() > 1e-12 && n.is_finite() {
            return n.normalized();
        }
    }
    Vec3::default()
}

/// A 3x3 rotation matrix (row-major) for per-object X-then-Y-then-Z Euler rotations.
#[derive(Clone, Copy)]
struct Mat3([[f32; 3]; 3]);

impl Mat3 {
    /// Build a rotation matrix from degrees `[rx, ry, rz]`, applied X then Y then Z.
    /// Returns `None` for exact zero / full-turn rotations so unrotated objects keep
    /// bit-identical arithmetic.
    fn from_euler_xyz(deg: [f32; 3]) -> Option<Self> {
        let rx = f64::from(deg[0]).rem_euclid(360.0);
        let ry = f64::from(deg[1]).rem_euclid(360.0);
        let rz = f64::from(deg[2]).rem_euclid(360.0);
        if rx == 0.0 && ry == 0.0 && rz == 0.0 {
            return None;
        }
        let (sx, cx) = rx.to_radians().sin_cos();
        let (sy, cy) = ry.to_radians().sin_cos();
        let (sz, cz) = rz.to_radians().sin_cos();
        let rx_m = [[1.0, 0.0, 0.0], [0.0, cx, -sx], [0.0, sx, cx]];
        let ry_m = [[cy, 0.0, sy], [0.0, 1.0, 0.0], [-sy, 0.0, cy]];
        let rz_m = [[cz, -sz, 0.0], [sz, cz, 0.0], [0.0, 0.0, 1.0]];
        let m = mul_mat3(rz_m, mul_mat3(ry_m, rx_m));
        Some(Self([
            [m[0][0] as f32, m[0][1] as f32, m[0][2] as f32],
            [m[1][0] as f32, m[1][1] as f32, m[1][2] as f32],
            [m[2][0] as f32, m[2][1] as f32, m[2][2] as f32],
        ]))
    }

    fn mul_vec3(self, v: Vec3) -> Vec3 {
        vec3(
            self.0[0][0] * v.x + self.0[0][1] * v.y + self.0[0][2] * v.z,
            self.0[1][0] * v.x + self.0[1][1] * v.y + self.0[1][2] * v.z,
            self.0[2][0] * v.x + self.0[2][1] * v.y + self.0[2][2] * v.z,
        )
    }
}

fn mul_mat3(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0_f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

/// The triangles of one object from its resolved parameters (an `objects` entry or the
/// flat parameters). Every object rasterizes into the clip's one z-buffer, so nearer
/// surfaces occlude farther ones however the objects are ordered.
fn object_patches<'a>(spec: &'a ObjectSpec, t: f64) -> Vec<Patch<'a>> {
    let colors = [spec.color, spec.color2];
    let center = spec.center;
    let rot = Mat3::from_euler_xyz(spec.rotate);
    let orient = move |v: Vec3| match rot {
        Some(m) => center + m.mul_vec3(v),
        None => center + v,
    };
    let size = spec.size;
    let height = spec.height;
    let tube = spec.tube;
    let n = spec.resolution;
    let mesh = spec.mesh;
    let patch = |f: Box<dyn Fn(f32, f32) -> Vec3 + 'a>, u, v, nu, nv| Patch {
        f,
        u,
        v,
        nu,
        nv,
        colors,
        lit: true,
        mesh,
    };
    let disk = move |z: f32, radius: f32, flip: bool| {
        Box::new(move |u: f32, r: f32| {
            let (s, c) = u.sin_cos();
            let u_sign = if flip { -1.0 } else { 1.0 };
            orient(vec3(radius * r * c, radius * r * s * u_sign, z))
        }) as Box<dyn Fn(f32, f32) -> Vec3>
    };
    match spec.kind {
        "none" => Vec::new(),
        "sphere" => vec![patch(
            Box::new(move |u, v| {
                let (su, cu) = u.sin_cos();
                let (sv, cv) = v.sin_cos();
                orient(vec3(cu * sv, su * sv, cv) * size)
            }),
            (0.0, TAU),
            (0.0, PI),
            n * 2,
            n,
        )],
        "cube" => {
            let h = size / 2.0;
            // Each face is one cell: (origin, edge u, edge v).
            let faces = [
                (
                    vec3(-h, -h, -h),
                    vec3(2.0 * h, 0.0, 0.0),
                    vec3(0.0, 2.0 * h, 0.0),
                ),
                (
                    vec3(-h, -h, h),
                    vec3(2.0 * h, 0.0, 0.0),
                    vec3(0.0, 2.0 * h, 0.0),
                ),
                (
                    vec3(-h, -h, -h),
                    vec3(2.0 * h, 0.0, 0.0),
                    vec3(0.0, 0.0, 2.0 * h),
                ),
                (
                    vec3(-h, h, -h),
                    vec3(2.0 * h, 0.0, 0.0),
                    vec3(0.0, 0.0, 2.0 * h),
                ),
                (
                    vec3(-h, -h, -h),
                    vec3(0.0, 2.0 * h, 0.0),
                    vec3(0.0, 0.0, 2.0 * h),
                ),
                (
                    vec3(h, -h, -h),
                    vec3(0.0, 2.0 * h, 0.0),
                    vec3(0.0, 0.0, 2.0 * h),
                ),
            ];
            faces
                .into_iter()
                .enumerate()
                .map(|(k, (o, eu, ev))| {
                    let mut face = patch(
                        Box::new(move |u, v| match rot {
                            Some(m) => center + m.mul_vec3(o + eu * u + ev * v),
                            None => center + o + eu * u + ev * v,
                        }),
                        (0.0, 1.0),
                        (0.0, 1.0),
                        1,
                        1,
                    );
                    face.colors = [colors[k % 2]; 2];
                    face
                })
                .collect()
        }
        "torus" => vec![patch(
            Box::new(move |u, v| {
                let (su, cu) = u.sin_cos();
                let (sv, cv) = v.sin_cos();
                let ring = size + tube * cv;
                orient(vec3(ring * cu, ring * su, tube * sv))
            }),
            (0.0, TAU),
            (0.0, TAU),
            n * 2,
            n,
        )],
        "cylinder" => vec![
            patch(
                Box::new(move |u, v| {
                    let (s, c) = u.sin_cos();
                    orient(vec3(size * c, size * s, height * (v - 0.5)))
                }),
                (0.0, TAU),
                (0.0, 1.0),
                n * 2,
                (n / 4).max(1),
            ),
            patch(
                disk(height / 2.0, size, false),
                (0.0, TAU),
                (0.0, 1.0),
                n * 2,
                1,
            ),
            patch(
                disk(-height / 2.0, size, true),
                (0.0, TAU),
                (0.0, 1.0),
                n * 2,
                1,
            ),
        ],
        "cone" => vec![
            patch(
                Box::new(move |u, v| {
                    let (s, c) = u.sin_cos();
                    let r = size * (1.0 - v);
                    orient(vec3(r * c, r * s, height * (v - 0.5)))
                }),
                (0.0, TAU),
                (0.0, 1.0),
                n * 2,
                (n / 4).max(1),
            ),
            patch(
                disk(-height / 2.0, size, true),
                (0.0, TAU),
                (0.0, 1.0),
                n * 2,
                1,
            ),
        ],
        "parametric" => {
            let [x, y, z] = spec.exprs.as_ref().expect("parsed for parametric objects");
            vec![patch(
                Box::new(move |u, v| {
                    let (u, v) = (f64::from(u), f64::from(v));
                    orient(vec3(
                        x.eval(u, v, t) as f32,
                        y.eval(u, v, t) as f32,
                        z.eval(u, v, t) as f32,
                    ))
                }),
                (spec.u_range[0] as f32, spec.u_range[1] as f32),
                (spec.v_range[0] as f32, spec.v_range[1] as f32),
                n,
                n,
            )]
        }
        // Both spec constructors validate `kind` against `OBJECTS`.
        _ => Vec::new(),
    }
}

/// The one object of the flat (pre-`objects`) parameters, with the same clamping and
/// defaults the schema declares. Old projects without an `objects` list keep rendering
/// exactly this way.
fn legacy_object_spec(
    params: &Params,
    vars: Vars,
    colors: [Rgba; 2],
    resolution: usize,
    mesh: bool,
    opacity: f32,
    exprs: &Option<[Expr; 3]>,
) -> Result<ObjectSpec, Diagnostic> {
    let field = |id: &str| {
        OBJECT_NUMBERS
            .iter()
            .find(|f| f.id == id)
            .expect("documented object number")
    };
    let name = params.text("object", "sphere");
    let kind = OBJECTS
        .iter()
        .copied()
        .find(|o| *o == name)
        .ok_or_else(|| fail("invalid-input", format!("object: unknown `{name}`")))?;
    let (exprs, u_range, v_range) = if kind == "parametric" {
        let u_range = parse_range(params.text("u_range", "-3, 3"), vars, "u_range")?;
        let v_range = parse_range(params.text("v_range", "-3, 3"), vars, "v_range")?;
        (
            exprs.clone(),
            [u_range[0], u_range[1]],
            [v_range[0], v_range[1]],
        )
    } else {
        (None, [0.0; 2], [0.0; 2])
    };
    Ok(ObjectSpec {
        kind,
        center: vec3(
            field("center_x").get(params) as f32,
            field("center_y").get(params) as f32,
            field("center_z").get(params) as f32,
        ),
        size: field("size").get(params) as f32,
        height: field("height").get(params) as f32,
        tube: field("tube_radius").get(params) as f32,
        color: colors[0],
        color2: colors[1],
        opacity,
        resolution,
        mesh,
        rotate: [
            field("rotate_x").get(params) as f32,
            field("rotate_y").get(params) as f32,
            field("rotate_z").get(params) as f32,
        ],
        exprs,
        u_range,
        v_range,
    })
}

fn tick_label(at: f64, step: f64) -> String {
    let tol = step.min(1.0) * 1e-6;
    if (at - at.round()).abs() < tol {
        let rounded = at.round();
        let clean = if rounded == 0.0 { 0.0 } else { rounded };
        return format!("{clean:.0}");
    }
    let decimals = if step > 0.0 && step < 1.0 {
        ((-step.log10()).ceil().max(0.0) as usize + 2).min(6)
    } else {
        3
    };
    let formatted = format!("{at:.decimals$}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" {
        "0".into()
    } else {
        trimmed.to_owned()
    }
}

struct LabelGlyph {
    edges: Vec<Edge>,
    bbox: [f32; 4],
}

#[derive(Default)]
struct LabelCache {
    entries: HashMap<String, LabelGlyph>,
}

impl LabelCache {
    fn get(&mut self, text: &str) -> Result<&LabelGlyph, Diagnostic> {
        if !self.entries.contains_key(text) {
            let paths = host::shape_text(text, LABEL_REF_SIZE)?;
            let glyph = flatten_paths(&paths, LABEL_FLAT_TOL);
            self.entries.insert(text.to_owned(), glyph);
        }
        Ok(self.entries.get(text).expect("inserted label"))
    }
}

fn push_edge(edges: &mut Vec<Edge>, a: [f32; 2], b: [f32; 2]) {
    if a[0].is_finite()
        && a[1].is_finite()
        && b[0].is_finite()
        && b[1].is_finite()
        && (a[0] != b[0] || a[1] != b[1])
    {
        edges.push(Edge {
            x0: a[0],
            y0: a[1],
            x1: b[0],
            y1: b[1],
        });
    }
}

fn flatten_quad(
    p0: [f32; 2],
    p1: [f32; 2],
    p2: [f32; 2],
    tol_sq: f32,
    depth: u8,
    edges: &mut Vec<Edge>,
) {
    let dx = 0.5 * p1[0] - 0.25 * (p0[0] + p2[0]);
    let dy = 0.5 * p1[1] - 0.25 * (p0[1] + p2[1]);
    if depth == 0 || dx * dx + dy * dy <= tol_sq {
        push_edge(edges, p0, p2);
        return;
    }
    let q0 = [(p0[0] + p1[0]) * 0.5, (p0[1] + p1[1]) * 0.5];
    let q1 = [(p1[0] + p2[0]) * 0.5, (p1[1] + p2[1]) * 0.5];
    let mid = [(q0[0] + q1[0]) * 0.5, (q0[1] + q1[1]) * 0.5];
    flatten_quad(p0, q0, mid, tol_sq, depth - 1, edges);
    flatten_quad(mid, q1, p2, tol_sq, depth - 1, edges);
}

fn flatten_cubic(
    p0: [f32; 2],
    p1: [f32; 2],
    p2: [f32; 2],
    p3: [f32; 2],
    tol_sq: f32,
    depth: u8,
    edges: &mut Vec<Edge>,
) {
    let d1x = p1[0] - (2.0 * p0[0] + p3[0]) / 3.0;
    let d1y = p1[1] - (2.0 * p0[1] + p3[1]) / 3.0;
    let d2x = p2[0] - (p0[0] + 2.0 * p3[0]) / 3.0;
    let d2y = p2[1] - (p0[1] + 2.0 * p3[1]) / 3.0;
    if depth == 0 || (d1x * d1x + d1y * d1y).max(d2x * d2x + d2y * d2y) <= tol_sq {
        push_edge(edges, p0, p3);
        return;
    }
    let mid = |a: [f32; 2], b: [f32; 2]| [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
    let q0 = mid(p0, p1);
    let q1 = mid(p1, p2);
    let q2 = mid(p2, p3);
    let r0 = mid(q0, q1);
    let r1 = mid(q1, q2);
    let m = mid(r0, r1);
    flatten_cubic(p0, q0, r0, m, tol_sq, depth - 1, edges);
    flatten_cubic(m, r1, q2, p3, tol_sq, depth - 1, edges);
}

fn flatten_paths(paths: &[Vec<PathVerb>], tol: f32) -> LabelGlyph {
    let tol_sq = tol * tol;
    let mut edges = Vec::new();
    for contour in paths {
        let mut start: Option<[f32; 2]> = None;
        let mut cur = [0.0_f32; 2];
        for verb in contour {
            match *verb {
                PathVerb::MoveTo(p) => {
                    if let Some(s) = start {
                        push_edge(&mut edges, cur, s);
                    }
                    cur = [p.x, p.y];
                    start = Some(cur);
                }
                PathVerb::LineTo(p) => {
                    let next = [p.x, p.y];
                    push_edge(&mut edges, cur, next);
                    cur = next;
                }
                PathVerb::QuadTo((c, p)) => {
                    let next = [p.x, p.y];
                    flatten_quad(cur, [c.x, c.y], next, tol_sq, 5, &mut edges);
                    cur = next;
                }
                PathVerb::CubicTo((c1, c2, p)) => {
                    let next = [p.x, p.y];
                    flatten_cubic(cur, [c1.x, c1.y], [c2.x, c2.y], next, tol_sq, 5, &mut edges);
                    cur = next;
                }
                PathVerb::Close => {
                    if let Some(s) = start {
                        push_edge(&mut edges, cur, s);
                        cur = s;
                    }
                    start = None;
                }
            }
        }
        if let Some(s) = start {
            push_edge(&mut edges, cur, s);
        }
    }
    let mut bbox = [
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    ];
    for e in &edges {
        bbox[0] = bbox[0].min(e.x0).min(e.x1);
        bbox[1] = bbox[1].min(e.y0).min(e.y1);
        bbox[2] = bbox[2].max(e.x0).max(e.x1);
        bbox[3] = bbox[3].max(e.y0).max(e.y1);
    }
    if edges.is_empty() {
        bbox = [0.0; 4];
    }
    LabelGlyph { edges, bbox }
}

/// Draws the three axes with their ticks; returns how many ticks it drew.
fn draw_axes(scene: &mut Scene, params: &Params, vars: Vars) -> Result<usize, Diagnostic> {
    let color = rgba(params.color("axis_color", AXIS_COLOR), 1.0);
    let show_labels = params.flag("axis_labels", false) && color.a > 0.0;
    let mut labels = show_labels.then(LabelCache::default);
    let mut crossings = Vec::new();
    let mut drawn = 0_usize;
    let short = (scene.canvas.width().min(scene.canvas.height()) / scene.px).max(1.0);
    let font_px = (short * 0.025).clamp(7.0, 48.0);
    let scale_out = scene.camera.scale() / scene.px;

    let axes = [
        (
            "x_range",
            "-4, 4, 1",
            vec3(1.0, 0.0, 0.0),
            vec3(0.0, 1.0, 0.0),
            1.0_f32,
        ),
        (
            "y_range",
            "-4, 4, 1",
            vec3(0.0, 1.0, 0.0),
            vec3(1.0, 0.0, 0.0),
            -1.0_f32,
        ),
        (
            "z_range",
            "-3, 3, 1",
            vec3(0.0, 0.0, 1.0),
            vec3(1.0, 0.0, 0.0),
            -1.0_f32,
        ),
    ];
    for (id, default, dir, across, perp_sign) in axes {
        let range = parse_range(params.text(id, default), vars, id)?;
        let (min, max) = (range[0].min(range[1]), range[0].max(range[1]));
        let step = range.get(2).copied().unwrap_or(1.0).abs();
        scene.arrow(dir * min as f32, dir * max as f32, 2.0, 0.25, color);
        if step > 0.0 && max > min {
            let step = step.max((max - min) / MAX_TICKS);
            let axis_screen = (dir.dot(scene.camera.right()), -dir.dot(scene.camera.up()));
            let axis_len = (axis_screen.0 * axis_screen.0 + axis_screen.1 * axis_screen.1).sqrt();
            let normal = if axis_len > 0.15 {
                let (ax, ay) = (axis_screen.0 / axis_len, axis_screen.1 / axis_len);
                Some((-ay * perp_sign, ax * perp_sign))
            } else {
                None
            };
            let stride = ((font_px * 0.9 / (step as f32 * scale_out)).ceil() as i64).max(1);
            // The step scaling keeps healthy ranges to ~MAX_TICKS visits, but a
            // huge `min` over a small step can push `k` beyond f64's integer
            // precision, where `k += 1.0` no longer advances it and the loop
            // spins until the host's fuel backstop traps the frame. Clamp the
            // visits too; past the clamp, ticks are repeats of a stalled
            // position or sit within a step of `max`, which the filter below
            // skips anyway.
            let mut visited = 0_usize;
            let mut k = (min / step).ceil();
            while k * step <= max && visited < MAX_TICKS_VISITS {
                let at = k * step;
                // The origin and the arrow tip get no tick.
                if at.abs() > step * 1e-6 && at < max - step * 1e-6 {
                    drawn += 1;
                    let p = dir * at as f32;
                    scene.segment(p - across * 0.08, p + across * 0.08, 2.0, color);
                    let show_this = stride == 1
                        || (k - (k / stride as f64).round() * stride as f64).abs() < 1e-6;
                    if show_this {
                        if let (Some(cache), Some((nx, ny))) = (labels.as_mut(), normal) {
                            if let Some(pa) = scene.camera.project(p) {
                                let glyph = cache.get(&tick_label(at, step))?;
                                if !glyph.edges.is_empty() {
                                    let label_scale = font_px * scene.px / LABEL_REF_SIZE;
                                    let w = (glyph.bbox[2] - glyph.bbox[0]) * label_scale;
                                    let h = (glyph.bbox[3] - glyph.bbox[1]) * label_scale;
                                    let perspective = pa.key * scene.camera.focal_distance();
                                    let gap = (0.08 * scene.camera.scale() * perspective
                                        + (font_px * 0.2).max(2.0) * scene.px)
                                        .max(4.0 * scene.px);
                                    let dist = gap + 0.5 * (w * nx.abs() + h * ny.abs());
                                    let cx = pa.x + nx * dist;
                                    let cy = pa.y + ny * dist;
                                    let rcx = (glyph.bbox[0] + glyph.bbox[2]) * 0.5;
                                    let rcy = (glyph.bbox[1] + glyph.bbox[3]) * 0.5;
                                    scene.canvas.fill_edges(
                                        &glyph.edges,
                                        glyph.bbox,
                                        label_scale,
                                        cx - rcx * label_scale,
                                        cy - rcy * label_scale,
                                        pa.key,
                                        color,
                                        &mut crossings,
                                    );
                                }
                            }
                        }
                    }
                }
                visited += 1;
                k += 1.0;
            }
        }
    }
    Ok(drawn)
}

impl RasterSource for Math3d {
    fn render_frame(
        params: Vec<ParamEntry>,
        time_ticks: i64,
        size: Size,
    ) -> Result<RasterFrame, Diagnostic> {
        let params = Params(&params);
        let (width, height) = (size.width, size.height);
        if width == 0 || height == 0 {
            return Ok(RasterFrame {
                width,
                height,
                pixels: Vec::new(),
            });
        }
        let t = time_ticks as f64 / TICKS_PER_SECOND;
        let vars = Vars {
            t,
            k: CONTROL_IDS.map(|id| params.number(id, 0.0, -CONTROL_LIMIT, CONTROL_LIMIT)),
        };
        let pixels = u64::from(width) * u64::from(height);
        // Supersampling is bounded by the sandbox's per-pixel memory allowance.
        let samples = match params.text("quality", "standard") {
            "draft" => 1,
            "high" if pixels <= 1_000_000 => 3,
            _ => 2,
        };

        // Parse the object descriptions first, so a typo is a clean diagnostic before
        // anything draws: the optional `objects` list, else the flat parameters.
        let specs = objects::parse_objects(&params, vars)?;
        let legacy_exprs = if specs.is_empty() && params.text("object", "sphere") == "parametric" {
            let parse = |id: &str, default: &str| {
                expr::parse(params.text(id, default), &vars.k)
                    .map_err(|e| fail("invalid-input", format!("{id}: {e}")))
            };
            Some([
                parse("x_expr", "u")?,
                parse("y_expr", "v")?,
                parse("z_expr", "0.5 sin(u) cos(v)")?,
            ])
        } else {
            None
        };

        let phi = params.number("phi", 70.0, 0.0, 180.0);
        let theta = params.number("theta", -60.0, -720.0, 720.0)
            + params.number("spin", 0.0, -720.0, 720.0) * t;
        let zoom = params.number("zoom", 1.0, 0.05, 20.0) as f32;
        let focal = params.number("focal_distance", 20.0, 2.0, 1000.0) as f32;
        let canvas = Canvas::new(width, height, samples);
        let camera = Camera::new(
            phi.to_radians() as f32,
            // Reduce before narrowing, so long spins keep their precision.
            theta.rem_euclid(360.0).to_radians() as f32,
            focal,
            FRAME_HEIGHT / zoom,
            canvas.width(),
            canvas.height(),
        );
        // manim's default light source, fixed in the world: 9 DOWN + 7 LEFT + 10 OUT.
        let light = Light {
            dir: vec3(-7.0, -9.0, 10.0).normalized(),
            eye: camera.toward() * focal,
        };
        let mut scene = Scene::new(canvas, camera, light, samples as f32);

        if params.flag("axes", true) {
            draw_axes(&mut scene, &params, vars)?;
        }
        let opacity = params.number("opacity", 1.0, 0.0, 1.0) as f32;
        let checker = params.flag("checkerboard", true);
        let first = rgba(params.color("color", COLOR), opacity);
        let second = if checker {
            rgba(params.color("color2", COLOR2), opacity)
        } else {
            first
        };
        let resolution = params.number("resolution", 24.0, 2.0, 96.0).round() as usize;
        let mesh = params.flag("mesh", true);
        if specs.is_empty() {
            // One object from the flat parameters: how every project saved before
            // `objects` existed still renders.
            let spec = legacy_object_spec(
                &params,
                vars,
                [first, second],
                resolution,
                mesh,
                opacity,
                &legacy_exprs,
            )?;
            if spec.opacity > 0.0 {
                for patch in object_patches(&spec, t) {
                    scene.patch(&patch);
                }
            }
        } else {
            // Several objects sharing one z-buffer: nearer surfaces occlude farther
            // ones, whatever order the list holds them in.
            for spec in &specs {
                if spec.opacity > 0.0 {
                    for patch in object_patches(spec, t) {
                        scene.patch(&patch);
                    }
                }
            }
        }
        let grow = params.number("vector_scale", 1.0, 0.0, 1.0) as f32;
        let vector_color = params.color("vector_color", VECTOR_COLOR);
        for (v, c) in parse_vectors(params.text("vectors", ""), vars, vector_color)? {
            scene.arrow(Vec3::default(), v * grow, 3.0, 0.25, rgba(c, 1.0));
        }
        scene.blend_layers();

        Ok(RasterFrame {
            width,
            height,
            pixels: scene.canvas.resolve(),
        })
    }
}

export!(Math3d);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_label_formats_integers_and_decimals_cleanly() {
        assert_eq!(tick_label(3.0, 1.0), "3");
        assert_eq!(tick_label(-4.0, 1.0), "-4");
        assert_eq!(tick_label(3.0000000000000004, 0.1), "3");
        assert_eq!(tick_label(0.5, 0.5), "0.5");
        assert_eq!(tick_label(-0.25, 0.25), "-0.25");
        assert_eq!(tick_label(0.125, 0.125), "0.125");
        assert_eq!(tick_label(-1e-12, 0.5), "0");
    }

    /// A `Scene` as `render_frame` builds it (default camera, 320x240, no AA),
    /// so the tick tests exercise the real projection path.
    fn axes_scene() -> Scene {
        let canvas = Canvas::new(320, 240, 1);
        let camera = Camera::new(
            70.0_f64.to_radians() as f32,
            (-60.0_f64).rem_euclid(360.0).to_radians() as f32,
            20.0,
            FRAME_HEIGHT,
            canvas.width(),
            canvas.height(),
        );
        let light = Light {
            dir: vec3(-7.0, -9.0, 10.0).normalized(),
            eye: camera.toward() * 20.0,
        };
        Scene::new(canvas, camera, light, 1.0)
    }

    /// Axis ranges for a `Params`; note the expression language has no `1e9`
    /// literals (`e` is Euler's number), so huge values are written in full.
    fn axis_ranges(x: &str, y: &str, z: &str) -> Vec<ParamEntry> {
        [("x_range", x), ("y_range", y), ("z_range", z)]
            .into_iter()
            .map(|(id, value)| ParamEntry {
                id: id.into(),
                value: ParamValue::String(value.into()),
            })
            .collect()
    }

    #[test]
    fn huge_axis_range_draws_at_most_max_ticks_per_axis() {
        // The reported hang shape: a huge min against a unit step. The step
        // coarsening keeps the loop at MAX_TICKS visits, and the drawn count
        // stays inside the same bound. `y`/`z` get ranges whose step is coarser
        // than their extent, so every drawn tick below belongs to the x axis.
        let start = std::time::Instant::now();
        let params = axis_ranges("-1000000000, 1, 1", "-0.5, 0.5, 1", "-0.5, 0.5, 1");
        let mut scene = axes_scene();
        let drawn = draw_axes(&mut scene, &Params(&params), Vars::default()).expect("axes draw");
        assert!(drawn > 0, "huge range drew no ticks");
        assert!(
            drawn <= MAX_TICKS_VISITS,
            "huge range drew {drawn} ticks, limit is {MAX_TICKS_VISITS}"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "huge range took {:?}; the tick loop is not bounded",
            start.elapsed()
        );
    }

    #[test]
    fn degenerate_axis_range_with_unrepresentable_step_stays_bounded() {
        // Regression: against the range below, `k` starts at about -1.76e18,
        // past f64's integer precision, so `k += 1.0` stops advancing it and
        // the unclamped loop spun until the host's fuel backstop trapped the
        // frame. Without the visit clamp this test never finishes.
        let params = axis_ranges(
            "-9000000000000000000, -8999999999999998976, 1",
            "-0.5, 0.5, 1",
            "-0.5, 0.5, 1",
        );
        let mut scene = axes_scene();
        let drawn = draw_axes(&mut scene, &Params(&params), Vars::default()).expect("axes draw");
        assert!(
            drawn <= MAX_TICKS_VISITS,
            "degenerate range drew {drawn} ticks, limit is {MAX_TICKS_VISITS}"
        );
    }

    #[test]
    fn default_axis_range_tick_count_is_unchanged() {
        let params = axis_ranges("-4, 4, 1", "-4, 4, 1", "-3, 3, 1");
        let mut scene = axes_scene();
        let drawn = draw_axes(&mut scene, &Params(&params), Vars::default()).expect("axes draw");
        // 7 x-ticks + 7 y-ticks + 5 z-ticks: origins and arrow tips get none.
        assert_eq!(drawn, 19);
    }

    #[test]
    fn scanline_fill_preserves_glyph_holes_and_depth() {
        // Outer square [0..10] clockwise (in y-down), inner hole [3..7] counter-clockwise.
        let pt = |x, y| Point { x, y };
        let outer = vec![
            PathVerb::MoveTo(pt(0.0, 0.0)),
            PathVerb::LineTo(pt(10.0, 0.0)),
            PathVerb::LineTo(pt(10.0, 10.0)),
            PathVerb::LineTo(pt(0.0, 10.0)),
            PathVerb::Close,
        ];
        let inner = vec![
            PathVerb::MoveTo(pt(3.0, 3.0)),
            PathVerb::LineTo(pt(3.0, 7.0)),
            PathVerb::LineTo(pt(7.0, 7.0)),
            PathVerb::LineTo(pt(7.0, 3.0)),
            PathVerb::Close,
        ];
        let glyph = flatten_paths(&[outer, inner], 0.15);
        let mut canvas = Canvas::new(12, 12, 1);
        let mut crossings = Vec::new();
        let white = Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 1.0,
        };
        canvas.fill_edges(
            &glyph.edges,
            glyph.bbox,
            1.0,
            1.0,
            1.0,
            0.5,
            white,
            &mut crossings,
        );
        // Occlude the bottom half with a nearer red triangle (key = 0.8 > 0.5).
        let red = Rgba {
            r: 1.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };
        let v = |x, y| Vertex {
            p: Projected { x, y, key: 0.8 },
            color: red,
        };
        canvas.triangle(v(0.0, 8.0), v(12.0, 8.0), v(6.0, 12.0), 0.0);
        let pixels = canvas.resolve();
        let px = |x: usize, y: usize| -> [u8; 4] {
            let at = (y * 12 + x) * 4;
            pixels[at..at + 4].try_into().unwrap()
        };
        // Solid rim at (2, 2) is white.
        assert_eq!(px(2, 2), [255, 255, 255, 255]);
        // Inner hole at (5, 5) remains transparent.
        assert_eq!(px(5, 5), [0, 0, 0, 0]);
        // Nearer red triangle at (6, 9) occludes the glyph.
        assert_eq!(px(6, 9), [255, 0, 0, 255]);
    }

    #[test]
    fn flatten_paths_subdivides_quad_and_cubic_curves() {
        let pt = |x, y| Point { x, y };
        let path = vec![vec![
            PathVerb::MoveTo(pt(0.0, 0.0)),
            PathVerb::QuadTo((pt(5.0, 10.0), pt(10.0, 0.0))),
            PathVerb::CubicTo((pt(10.0, -5.0), pt(0.0, -5.0), pt(0.0, 0.0))),
            PathVerb::Close,
        ]];
        let glyph = flatten_paths(&path, 0.25);
        assert!(glyph.edges.len() > 4);
        assert!(glyph.bbox[0] >= -0.01 && glyph.bbox[2] <= 10.01);
    }

    #[test]
    fn euler_xyz_rotates_in_x_then_y_then_z_order() {
        assert!(Mat3::from_euler_xyz([0.0, 0.0, 0.0]).is_none());
        assert!(Mat3::from_euler_xyz([360.0, -360.0, 720.0]).is_none());

        let close = |a: Vec3, b: Vec3| {
            assert!((a - b).length() < 1e-6, "expected {b:?}, got {a:?}");
        };
        let rx = Mat3::from_euler_xyz([90.0, 0.0, 0.0]).unwrap();
        close(rx.mul_vec3(vec3(0.0, 1.0, 0.0)), vec3(0.0, 0.0, 1.0));
        let ry = Mat3::from_euler_xyz([0.0, 90.0, 0.0]).unwrap();
        close(ry.mul_vec3(vec3(0.0, 0.0, 1.0)), vec3(1.0, 0.0, 0.0));
        let rz = Mat3::from_euler_xyz([0.0, 0.0, 90.0]).unwrap();
        close(rz.mul_vec3(vec3(1.0, 0.0, 0.0)), vec3(0.0, 1.0, 0.0));

        // X then Y: (0, 1, 0) -> (0, 0, 1) -> (1, 0, 0).
        let rxy = Mat3::from_euler_xyz([90.0, 90.0, 0.0]).unwrap();
        close(rxy.mul_vec3(vec3(0.0, 1.0, 0.0)), vec3(1.0, 0.0, 0.0));
    }
}
