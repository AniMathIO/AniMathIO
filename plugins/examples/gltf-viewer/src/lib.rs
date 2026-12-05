//! Example raster-source plugin (ABI 1.5): draws a glTF 2.0 model through a keyframeable
//! orbit camera. The model is a project asset picked in the `model` parameter and read with
//! the opt-in `read-asset` host import (`capabilities = ["asset-read"]`). Every pixel is
//! computed in the sandbox with a depth-buffered, flat-shaded software rasterizer, so the
//! frame is identical in CPU preview, GPU preview and export.

wit_bindgen::generate!({
    path: "../../../crates/plugin-api/wit",
    world: "asset-raster-source-plugin",
});

mod gltf;

use animathio::plugin::asset_read::read_asset;
use animathio::plugin::types::*;
use exports::animathio::plugin::raster_source::{Guest as RasterSource, RasterFrame};

struct GltfViewer;

/// Fallback colour for primitives without a material (sRGB).
const DEFAULT_COLOR: Color = Color {
    r: 200,
    g: 205,
    b: 215,
    a: 255,
};
/// Vertical field of view of the perspective camera.
const FOV_DEGREES: f32 = 40.0;

fn param<'a>(params: &'a [ParamEntry], id: &str) -> Option<&'a ParamValue> {
    params.iter().find(|entry| entry.id == id).map(|e| &e.value)
}

fn number(params: &[ParamEntry], id: &str, default: f64, min: f64, max: f64) -> f64 {
    match param(params, id) {
        Some(ParamValue::Number(value)) if value.is_finite() => value.clamp(min, max),
        _ => default,
    }
}

fn number_param(id: &str, label: &str, min: f64, max: f64, default: f64, step: f64) -> ParamSpec {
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

fn diagnostic(code: &str, message: impl Into<String>) -> Diagnostic {
    Diagnostic {
        code: code.into(),
        message: message.into(),
        metadata: Vec::new(),
    }
}

impl Guest for GltfViewer {
    fn describe() -> Manifest {
        Manifest {
            name: "glTF Viewer".into(),
            version: "1.0.0".into(),
            description:
                "Example raster-source plugin: a glTF 2.0 model with a keyframeable orbit camera"
                    .into(),
            kinds: vec!["raster-source".into()],
            metadata: vec![
                ("param.yaw.unit".into(), "deg".into()),
                ("param.pitch.unit".into(), "deg".into()),
                ("param.spin.unit".into(), "deg/s".into()),
            ],
            params: vec![
                ParamSpec {
                    id: "model".into(),
                    label: "Model".into(),
                    kind: ParamKind::AssetRef(AssetRefParam {
                        media_type: "model/gltf-binary".into(),
                        default_asset: None,
                    }),
                },
                number_param("yaw", "Camera yaw", -360.0, 360.0, 30.0, 1.0),
                number_param("pitch", "Camera pitch", -89.0, 89.0, 20.0, 1.0),
                number_param("spin", "Spin", -360.0, 360.0, 0.0, 1.0),
                number_param("zoom", "Zoom", 0.25, 2.5, 1.0, 0.05),
                ParamSpec {
                    id: "color".into(),
                    label: "Fallback color".into(),
                    kind: ParamKind::Color(ColorParam {
                        default: DEFAULT_COLOR,
                    }),
                },
                ParamSpec {
                    id: "antialias".into(),
                    label: "Antialias".into(),
                    kind: ParamKind::Bool(BoolParam { default: true }),
                },
            ],
        }
    }
}

fn srgb_to_linear(value: u8) -> f32 {
    let c = f32::from(value) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f32) -> u8 {
    let c = value.clamp(0.0, 1.0);
    let s = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round() as u8
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize(v: [f32; 3]) -> Option<[f32; 3]> {
    let len = dot(v, v).sqrt();
    (len > 0.0 && len.is_finite()).then(|| [v[0] / len, v[1] / len, v[2] / len])
}

/// Camera settings for one frame.
struct View {
    yaw: f32,
    pitch: f32,
    zoom: f32,
    fallback: [f32; 3],
    samples: u32,
}

/// Draw `model` into a `width` x `height` straight-alpha RGBA8 frame.
fn render(model: &gltf::Model, view: &View, width: u32, height: u32) -> Vec<u8> {
    let mut out = vec![0_u8; width as usize * height as usize * 4];
    let Some(first) = model.triangles.first() else {
        return out;
    };
    // Bounding sphere around the box centre.
    let (mut lo, mut hi) = (first.positions[0], first.positions[0]);
    for p in model.triangles.iter().flat_map(|t| t.positions) {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    let center = [
        (lo[0] + hi[0]) / 2.0,
        (lo[1] + hi[1]) / 2.0,
        (lo[2] + hi[2]) / 2.0,
    ];
    let radius = model
        .triangles
        .iter()
        .flat_map(|t| t.positions)
        .map(|p| dot(sub(p, center), sub(p, center)))
        .fold(0.0_f32, f32::max)
        .sqrt()
        .max(1e-6);
    let half_fov = (FOV_DEGREES / 2.0).to_radians();
    // At zoom 1 the bounding sphere fills the shorter side with a 10% margin.
    let distance = radius / half_fov.sin() * 1.1 / view.zoom;
    let near = distance * 1e-3;
    let s = view.samples;
    let (sw, sh) = (width * s, height * s);
    let focal = sw.min(sh) as f32 / 2.0 / half_fov.tan();
    let (sin_yaw, cos_yaw) = view.yaw.sin_cos();
    let (sin_pitch, cos_pitch) = view.pitch.sin_cos();
    // Orbit: turn the model by -yaw about +y, then tilt it by pitch about +x, so the camera
    // appears to circle to the right and rise for positive angles.
    let to_view = |p: [f32; 3]| {
        let [x, y, z] = sub(p, center);
        let (x, z) = (x * cos_yaw - z * sin_yaw, x * sin_yaw + z * cos_yaw);
        let (y, z) = (y * cos_pitch - z * sin_pitch, y * sin_pitch + z * cos_pitch);
        [x, y, z]
    };
    let light = normalize([-0.45, 0.55, 0.7]).expect("nonzero light");
    let camera = [0.0, 0.0, distance];

    let samples = sw as usize * sh as usize;
    let mut depth = vec![0.0_f32; samples]; // 1 / distance; 0 is empty
    let mut color = vec![[0_u8; 3]; samples];
    for triangle in &model.triangles {
        let v = triangle.positions.map(to_view);
        let Some(mut normal) = normalize(cross(sub(v[1], v[0]), sub(v[2], v[0]))) else {
            continue;
        };
        // Two-sided lighting: face the normal towards the camera.
        if dot(normal, sub(camera, v[0])) < 0.0 {
            normal = normal.map(|c| -c);
        }
        let shade = 0.25 + 0.75 * dot(normal, light).max(0.0);
        let base = triangle.color.map_or(view.fallback, |c| [c[0], c[1], c[2]]);
        let rgb = base.map(|c| linear_to_srgb(c * shade));
        // Project; skip triangles that reach the camera plane.
        let mut screen = [[0.0_f32; 3]; 3];
        let mut behind = false;
        for (out, p) in screen.iter_mut().zip(v) {
            let d = distance - p[2];
            if d <= near {
                behind = true;
                break;
            }
            *out = [
                sw as f32 / 2.0 + focal * p[0] / d,
                sh as f32 / 2.0 - focal * p[1] / d,
                1.0 / d,
            ];
        }
        if behind {
            continue;
        }
        let edge = |a: [f32; 3], b: [f32; 3], x: f32, y: f32| {
            (b[0] - a[0]) * (y - a[1]) - (b[1] - a[1]) * (x - a[0])
        };
        let [a, b, c] = screen;
        let area = edge(a, b, c[0], c[1]);
        if area.abs() < 1e-9 || !area.is_finite() {
            continue;
        }
        let min_x = a[0].min(b[0]).min(c[0]).floor().max(0.0) as u32;
        let min_y = a[1].min(b[1]).min(c[1]).floor().max(0.0) as u32;
        let max_x = (a[0].max(b[0]).max(c[0]).ceil().min(sw as f32)) as u32;
        let max_y = (a[1].max(b[1]).max(c[1]).ceil().min(sh as f32)) as u32;
        for py in min_y..max_y {
            let y = py as f32 + 0.5;
            for px in min_x..max_x {
                let x = px as f32 + 0.5;
                let w0 = edge(b, c, x, y) / area;
                let w1 = edge(c, a, x, y) / area;
                let w2 = edge(a, b, x, y) / area;
                if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                    continue;
                }
                let z = w0 * a[2] + w1 * b[2] + w2 * c[2];
                let i = py as usize * sw as usize + px as usize;
                if z > depth[i] {
                    depth[i] = z;
                    color[i] = rgb;
                }
            }
        }
    }
    // Resolve the samples of each pixel: coverage becomes alpha.
    let per_pixel = (s * s) as u32;
    for py in 0..height {
        for px in 0..width {
            let (mut sum, mut covered) = ([0_u32; 3], 0_u32);
            for sy in 0..s {
                for sx in 0..s {
                    let i = (py * s + sy) as usize * sw as usize + (px * s + sx) as usize;
                    if depth[i] > 0.0 {
                        covered += 1;
                        for k in 0..3 {
                            sum[k] += u32::from(color[i][k]);
                        }
                    }
                }
            }
            if covered == 0 {
                continue;
            }
            let o = (py as usize * width as usize + px as usize) * 4;
            for k in 0..3 {
                out[o + k] = ((sum[k] + covered / 2) / covered) as u8;
            }
            out[o + 3] = ((covered * 255 + per_pixel / 2) / per_pixel) as u8;
        }
    }
    out
}

impl RasterSource for GltfViewer {
    fn render_frame(
        params: Vec<ParamEntry>,
        time_ticks: i64,
        size: Size,
    ) -> Result<RasterFrame, Diagnostic> {
        let model_id = match param(&params, "model") {
            Some(ParamValue::AssetRef(id)) if !id.is_empty() => id.clone(),
            _ => return Err(diagnostic("invalid-input", "pick a glTF model (.glb)")),
        };
        let bytes = read_asset(&model_id)?;
        let model = gltf::load(&bytes).map_err(|e| diagnostic("invalid-input", e))?;
        drop(bytes);
        let seconds = time_ticks as f64 / 705_600_000.0;
        let fallback = match param(&params, "color") {
            Some(ParamValue::Color(c)) => *c,
            _ => DEFAULT_COLOR,
        };
        let antialias = !matches!(param(&params, "antialias"), Some(ParamValue::Bool(false)));
        let view = View {
            yaw: (number(&params, "yaw", 30.0, -360.0, 360.0)
                + number(&params, "spin", 0.0, -360.0, 360.0) * seconds)
                .to_radians() as f32,
            pitch: number(&params, "pitch", 20.0, -89.0, 89.0).to_radians() as f32,
            zoom: number(&params, "zoom", 1.0, 0.25, 2.5) as f32,
            fallback: [
                srgb_to_linear(fallback.r),
                srgb_to_linear(fallback.g),
                srgb_to_linear(fallback.b),
            ],
            samples: if antialias { 2 } else { 1 },
        };
        let pixels = render(&model, &view, size.width, size.height);
        Ok(RasterFrame {
            width: size.width,
            height: size.height,
            pixels,
        })
    }
}

export!(GltfViewer);
