//! Example raster-source plugin (ABI 1.4): a shaded 3D sphere with a latitude/longitude
//! grid, seen through a keyframeable orbit camera. Every pixel is computed in the sandbox,
//! so the frame is identical in CPU preview, GPU preview and export.

wit_bindgen::generate!({
    path: "../../../crates/plugin-api/wit",
    world: "raster-source-plugin",
});

use animathio::plugin::types::*;
use exports::animathio::plugin::raster_source::{Guest as RasterSource, RasterFrame};

struct OrbitSphere;

const DEFAULT_COLOR: Color = Color {
    r: 70,
    g: 150,
    b: 235,
    a: 255,
};

fn number(params: &[ParamEntry], id: &str, default: f64) -> f64 {
    params
        .iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| match entry.value {
            ParamValue::Number(value) if value.is_finite() => Some(value),
            _ => None,
        })
        .unwrap_or(default)
}

fn flag(params: &[ParamEntry], id: &str, default: bool) -> bool {
    params
        .iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| match entry.value {
            ParamValue::Bool(value) => Some(value),
            _ => None,
        })
        .unwrap_or(default)
}

fn color(params: &[ParamEntry]) -> Color {
    params
        .iter()
        .find(|entry| entry.id == "color")
        .and_then(|entry| match entry.value {
            ParamValue::Color(value) => Some(value),
            _ => None,
        })
        .unwrap_or(DEFAULT_COLOR)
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

impl Guest for OrbitSphere {
    fn describe() -> Manifest {
        Manifest {
            name: "Orbit Sphere".into(),
            version: "1.0.0".into(),
            description:
                "Example raster-source plugin: a lit 3D sphere with a keyframeable orbit camera"
                    .into(),
            kinds: vec!["raster-source".into()],
            metadata: vec![
                ("param.yaw.unit".into(), "deg".into()),
                ("param.pitch.unit".into(), "deg".into()),
                ("param.spin.unit".into(), "deg/s".into()),
            ],
            params: vec![
                number_param("yaw", "Camera yaw", -360.0, 360.0, 30.0, 1.0),
                number_param("pitch", "Camera pitch", -89.0, 89.0, 20.0, 1.0),
                number_param("spin", "Spin", -360.0, 360.0, 0.0, 1.0),
                number_param("radius", "Radius", 0.05, 0.5, 0.35, 0.01),
                ParamSpec {
                    id: "color".into(),
                    label: "Color".into(),
                    kind: ParamKind::Color(ColorParam {
                        default: DEFAULT_COLOR,
                    }),
                },
                ParamSpec {
                    id: "grid".into(),
                    label: "Grid".into(),
                    kind: ParamKind::Bool(BoolParam { default: true }),
                },
            ],
        }
    }
}

/// Distance from `angle` to the nearest multiple of `spacing`, in radians.
fn grid_distance(angle: f32, spacing: f32) -> f32 {
    let t = angle / spacing;
    (t - t.round()).abs() * spacing
}

impl RasterSource for OrbitSphere {
    fn render_frame(
        params: Vec<ParamEntry>,
        time_ticks: i64,
        size: Size,
    ) -> Result<RasterFrame, Diagnostic> {
        let (width, height) = (size.width, size.height);
        let seconds = time_ticks as f64 / 705_600_000.0;
        let yaw = (number(&params, "yaw", 30.0) + number(&params, "spin", 0.0) * seconds)
            .to_radians() as f32;
        let pitch = number(&params, "pitch", 20.0)
            .clamp(-89.0, 89.0)
            .to_radians() as f32;
        let radius_px =
            number(&params, "radius", 0.35).clamp(0.05, 0.5) as f32 * width.min(height) as f32;
        let base = color(&params);
        let grid = flag(&params, "grid", true);
        let (sin_yaw, cos_yaw) = yaw.sin_cos();
        let (sin_pitch, cos_pitch) = pitch.sin_cos();
        // Light from the upper left, in view space; the camera looks down -z.
        let light = {
            let (x, y, z) = (-0.45_f32, 0.55_f32, 0.7_f32);
            let len = (x * x + y * y + z * z).sqrt();
            (x / len, y / len, z / len)
        };
        let (cx, cy) = (width as f32 / 2.0, height as f32 / 2.0);
        let spacing = 15_f32.to_radians();
        let mut pixels = vec![0_u8; width as usize * height as usize * 4];
        for py in 0..height {
            for px in 0..width {
                let x = (px as f32 + 0.5 - cx) / radius_px;
                let y = (cy - (py as f32 + 0.5)) / radius_px;
                let r = (x * x + y * y).sqrt();
                // One pixel of antialiased edge.
                let coverage = ((1.0 - r) * radius_px + 0.5).clamp(0.0, 1.0);
                if coverage <= 0.0 {
                    continue;
                }
                let z = (1.0 - (x * x + y * y).min(1.0)).sqrt();
                // View-space normal, then object space: undo pitch (about x), then yaw (about y).
                let (ny, nz) = (
                    y * cos_pitch + z * sin_pitch,
                    -y * sin_pitch + z * cos_pitch,
                );
                let (ox, oz) = (x * cos_yaw - nz * sin_yaw, x * sin_yaw + nz * cos_yaw);
                let latitude = ny.clamp(-1.0, 1.0).asin();
                let longitude = ox.atan2(oz);
                let diffuse = (x * light.0 + y * light.1 + z * light.2).max(0.0);
                // Blinn-Phong highlight with the half vector between light and view (0, 0, 1).
                let half = {
                    let (hx, hy, hz) = (light.0, light.1, light.2 + 1.0);
                    let len = (hx * hx + hy * hy + hz * hz).sqrt();
                    (hx / len, hy / len, hz / len)
                };
                let specular = (x * half.0 + y * half.1 + z * half.2).max(0.0).powi(48) * 0.45;
                let mut shade = 0.22 + diffuse * 0.78;
                if grid {
                    let line = grid_distance(latitude, spacing)
                        .min(grid_distance(longitude, spacing) * latitude.cos());
                    if line * radius_px < 0.9 {
                        shade *= 0.6;
                    }
                }
                let channel = |value: u8| {
                    (f32::from(value) * shade + 255.0 * specular)
                        .round()
                        .clamp(0.0, 255.0) as u8
                };
                let offset = (py as usize * width as usize + px as usize) * 4;
                pixels[offset] = channel(base.r);
                pixels[offset + 1] = channel(base.g);
                pixels[offset + 2] = channel(base.b);
                pixels[offset + 3] = (f32::from(base.a) * coverage).round() as u8;
            }
        }
        Ok(RasterFrame {
            width,
            height,
            pixels,
        })
    }
}

export!(OrbitSphere);
