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

use std::f32::consts::{PI, TAU};

use animathio::plugin::types::*;
use exports::animathio::plugin::raster_source::{Guest as RasterSource, RasterFrame};
use expr::Expr;
use objects::ObjectSpec;
use raster::{vec3, Camera, Canvas, Projected, Rgba, Vec3, Vertex};

struct Math3d;

const TICKS_PER_SECOND: f64 = 705_600_000.0;
/// World units visible across the frame height at `zoom = 1` (manim's frame height).
const FRAME_HEIGHT: f32 = 8.0;
/// Most vectors the `vectors` parameter draws.
const MAX_VECTORS: usize = 16;
/// Ticks drawn per axis at most; a finer step is coarsened.
const MAX_TICKS: f64 = 200.0;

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
pub(crate) static OBJECT_NUMBERS: [NumberField; 8] = [
    NumberField::new("size", "Size", 0.01, 100.0, 1.0, 0.05),
    NumberField::new("height", "Height", 0.01, 100.0, 2.0, 0.05),
    NumberField::new("tube_radius", "Tube radius", 0.01, 50.0, 0.35, 0.01),
    NumberField::new("center_x", "Center x", -100.0, 100.0, 0.0, 0.1),
    NumberField::new("center_y", "Center y", -100.0, 100.0, 0.0, 0.1),
    NumberField::new("center_z", "Center z", -100.0, 100.0, 0.0, 0.1),
    NumberField::new("opacity", "Opacity", 0.0, 1.0, 1.0, 0.05),
    NumberField::new("resolution", "Resolution", 2.0, 96.0, 24.0, 1.0),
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
            version: "1.1.0".into(),
            description: "3D math scenes: parametric surfaces and solids, 3D axes and vectors, \
                          keyframeable orbit camera"
                .into(),
            kinds: vec!["raster-source".into()],
            metadata: vec![
                unit("phi", "deg"),
                unit("theta", "deg"),
                unit("spin", "deg/s"),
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
                // Vectors from the origin.
                text("vectors", "Vectors", ""),
                color("vector_color", "Vector color", VECTOR_COLOR),
                number("vector_scale", "Vector growth", 0.0, 1.0, 1.0, 0.01),
                choice("quality", "Quality", &QUALITIES, "standard"),
            ],
        }
    }
}

// ---------------------------------------------------------------------------
// Parsing helpers for the string parameters

/// `"a, b"` or `"a, b, step"`, each an expression of `t`.
fn parse_range(text: &str, t: f64, id: &str) -> Result<Vec<f64>, Diagnostic> {
    let values = text
        .split(',')
        .map(|part| expr::parse(part.trim()).map(|e| e.eval(0.0, 0.0, t)))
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

/// `"x, y, z [#rrggbb]; ..."`: components are expressions of `t`.
fn parse_vectors(text: &str, t: f64, default: Color) -> Result<Vec<(Vec3, Color)>, Diagnostic> {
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
            .map(|part| expr::parse(part.trim()).map(|e| e.eval(0.0, 0.0, t) as f32))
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
    /// Lambert + Blinn-Phong for a normal already facing the viewer.
    fn shade(&self, p: Vec3, n: Vec3, base: Rgba) -> Rgba {
        let view = (self.eye - p).normalized();
        let diffuse = n.dot(self.dir).max(0.0);
        let half = (self.dir + view).normalized();
        let specular = n.dot(half).max(0.0).powi(32) * 0.25;
        let k = 0.3 + 0.7 * diffuse;
        let channel = |c: f32| (c * k + specular).min(1.0);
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

struct Scene {
    canvas: Canvas,
    camera: Camera,
    light: Light,
    /// One output pixel in supersampled pixels.
    px: f32,
}

impl Scene {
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
        let index = |i: usize, j: usize| j * (nu + 1) + i;
        let projected: Vec<_> = points.iter().map(|p| self.camera.project(*p)).collect();
        for j in 0..nv {
            for i in 0..nu {
                let color = patch.colors[(i + j) % 2];
                let quad = [
                    index(i, j),
                    index(i + 1, j),
                    index(i + 1, j + 1),
                    index(i, j + 1),
                ];
                for tri in [[quad[0], quad[1], quad[2]], [quad[0], quad[2], quad[3]]] {
                    self.lit_triangle(&points, &normals, &projected, tri, color, patch.lit);
                }
            }
        }
        if patch.mesh {
            let width = self.px;
            let mut edge = |a: usize, b: usize| {
                if let (Some(pa), Some(pb)) = (projected[a], projected[b]) {
                    self.canvas.line(pa, pb, width, MESH, 0.004);
                }
            };
            for j in 0..=nv {
                for i in 0..nu {
                    edge(index(i, j), index(i + 1, j));
                }
            }
            for i in 0..=nu {
                for j in 0..nv {
                    edge(index(i, j), index(i, j + 1));
                }
            }
        }
    }

    fn lit_triangle(
        &mut self,
        points: &[Vec3],
        normals: &[Vec3],
        projected: &[Option<Projected>],
        tri: [usize; 3],
        color: Rgba,
        lit: bool,
    ) {
        let (Some(pa), Some(pb), Some(pc)) =
            (projected[tri[0]], projected[tri[1]], projected[tri[2]])
        else {
            return;
        };
        let (a, b, c) = (points[tri[0]], points[tri[1]], points[tri[2]]);
        let face = (b - a).cross(c - a);
        if !(face.length() > 1e-12) {
            return;
        }
        // Light the side the camera sees: two-sided surfaces.
        let centroid = (a + b + c) * (1.0 / 3.0);
        let facing = if face.dot(self.light.eye - centroid) >= 0.0 {
            face.normalized()
        } else {
            face.normalized() * -1.0
        };
        let shade = |p: Vec3, n: Vec3| {
            if !lit {
                return color;
            }
            let n = if n.dot(facing) < 0.0 { n * -1.0 } else { n };
            let n = if n.length() > 0.5 { n } else { facing };
            self.light.shade(p, n, color)
        };
        let va = Vertex {
            p: pa,
            color: shade(a, normals[tri[0]]),
        };
        let vb = Vertex {
            p: pb,
            color: shade(b, normals[tri[1]]),
        };
        let vc = Vertex {
            p: pc,
            color: shade(c, normals[tri[2]]),
        };
        self.canvas.triangle(va, vb, vc, 0.0);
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

/// The triangles of one object from its resolved parameters (an `objects` entry or the
/// flat parameters). Every object rasterizes into the clip's one z-buffer, so nearer
/// surfaces occlude farther ones however the objects are ordered.
fn object_patches<'a>(spec: &'a ObjectSpec, t: f64) -> Vec<Patch<'a>> {
    let colors = [spec.color, spec.color2];
    let center = spec.center;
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
            center + vec3(radius * r * c, radius * r * s * u_sign, z)
        }) as Box<dyn Fn(f32, f32) -> Vec3>
    };
    match spec.kind {
        "none" => Vec::new(),
        "sphere" => vec![patch(
            Box::new(move |u, v| {
                let (su, cu) = u.sin_cos();
                let (sv, cv) = v.sin_cos();
                center + vec3(cu * sv, su * sv, cv) * size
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
                        Box::new(move |u, v| center + o + eu * u + ev * v),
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
                center + vec3(ring * cu, ring * su, tube * sv)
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
                    center + vec3(size * c, size * s, height * (v - 0.5))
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
                    center + vec3(r * c, r * s, height * (v - 0.5))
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
                    center
                        + vec3(
                            x.eval(u, v, t) as f32,
                            y.eval(u, v, t) as f32,
                            z.eval(u, v, t) as f32,
                        )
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
    t: f64,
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
        let u_range = parse_range(params.text("u_range", "-3, 3"), t, "u_range")?;
        let v_range = parse_range(params.text("v_range", "-3, 3"), t, "v_range")?;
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
        exprs,
        u_range,
        v_range,
    })
}

fn draw_axes(scene: &mut Scene, params: &Params, t: f64) -> Result<(), Diagnostic> {
    let color = rgba(params.color("axis_color", AXIS_COLOR), 1.0);
    let axes = [
        (
            "x_range",
            "-4, 4, 1",
            vec3(1.0, 0.0, 0.0),
            vec3(0.0, 1.0, 0.0),
        ),
        (
            "y_range",
            "-4, 4, 1",
            vec3(0.0, 1.0, 0.0),
            vec3(1.0, 0.0, 0.0),
        ),
        (
            "z_range",
            "-3, 3, 1",
            vec3(0.0, 0.0, 1.0),
            vec3(1.0, 0.0, 0.0),
        ),
    ];
    for (id, default, dir, across) in axes {
        let range = parse_range(params.text(id, default), t, id)?;
        let (min, max) = (range[0].min(range[1]), range[0].max(range[1]));
        let step = range.get(2).copied().unwrap_or(1.0).abs();
        scene.arrow(dir * min as f32, dir * max as f32, 2.0, 0.25, color);
        if step > 0.0 && max > min {
            let step = step.max((max - min) / MAX_TICKS);
            let mut k = (min / step).ceil();
            while k * step <= max {
                let at = k * step;
                // The origin and the arrow tip get no tick.
                if at.abs() > step * 1e-6 && at < max - step * 1e-6 {
                    let p = dir * at as f32;
                    scene.segment(p - across * 0.08, p + across * 0.08, 2.0, color);
                }
                k += 1.0;
            }
        }
    }
    Ok(())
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
        let pixels = u64::from(width) * u64::from(height);
        // Supersampling is bounded by the sandbox's per-pixel memory allowance.
        let samples = match params.text("quality", "standard") {
            "draft" => 1,
            "high" if pixels <= 1_000_000 => 3,
            _ => 2,
        };

        // Parse the object descriptions first, so a typo is a clean diagnostic before
        // anything draws: the optional `objects` list, else the flat parameters.
        let specs = objects::parse_objects(&params, t)?;
        let legacy_exprs = if specs.is_empty() && params.text("object", "sphere") == "parametric" {
            let parse = |id: &str, default: &str| {
                expr::parse(params.text(id, default))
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
        let mut scene = Scene {
            canvas,
            camera,
            light,
            px: samples as f32,
        };

        if params.flag("axes", true) {
            draw_axes(&mut scene, &params, t)?;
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
                t,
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
        for (v, c) in parse_vectors(params.text("vectors", ""), t, vector_color)? {
            scene.arrow(Vec3::default(), v * grow, 3.0, 0.25, rgba(c, 1.0));
        }

        Ok(RasterFrame {
            width,
            height,
            pixels: scene.canvas.resolve(),
        })
    }
}

export!(Math3d);
