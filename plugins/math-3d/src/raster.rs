//! A small deterministic software rasterizer: perspective orbit camera, z-buffered
//! triangles with Gouraud lighting, depth-tested lines, translucent layers blended back to
//! front, supersampled and resolved to straight-alpha RGBA8. Everything is `f32` arithmetic inside the sandbox, so the
//! same parameters give the same bytes on every host.

use std::ops::{Add, Mul, Sub};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

pub const fn vec3(x: f32, y: f32, z: f32) -> Vec3 {
    Vec3 { x, y, z }
}

impl Vec3 {
    pub fn dot(self, o: Vec3) -> f32 {
        self.x * o.x + self.y * o.y + self.z * o.z
    }
    pub fn cross(self, o: Vec3) -> Vec3 {
        vec3(
            self.y * o.z - self.z * o.y,
            self.z * o.x - self.x * o.z,
            self.x * o.y - self.y * o.x,
        )
    }
    pub fn length(self) -> f32 {
        self.dot(self).sqrt()
    }
    pub fn normalized(self) -> Vec3 {
        let len = self.length();
        if len > 1e-12 {
            self * (1.0 / len)
        } else {
            Vec3::default()
        }
    }
    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.z.is_finite()
    }
}

impl Add for Vec3 {
    type Output = Vec3;
    fn add(self, o: Vec3) -> Vec3 {
        vec3(self.x + o.x, self.y + o.y, self.z + o.z)
    }
}

impl Sub for Vec3 {
    type Output = Vec3;
    fn sub(self, o: Vec3) -> Vec3 {
        vec3(self.x - o.x, self.y - o.y, self.z - o.z)
    }
}

impl Mul<f32> for Vec3 {
    type Output = Vec3;
    fn mul(self, s: f32) -> Vec3 {
        vec3(self.x * s, self.y * s, self.z * s)
    }
}

/// Straight-alpha color with channels in 0..=1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

/// The orbit camera, in manim's `ThreeDCamera` conventions: world z is up, `phi` is the
/// polar angle from +z and `theta` the azimuth around z, both in radians. At `phi = 0`,
/// `theta = -90°` the camera looks straight down and the xy-plane appears like a 2D scene.
pub struct Camera {
    right: Vec3,
    up: Vec3,
    toward: Vec3,
    focal_distance: f32,
    /// Pixels per world unit at the focal plane (supersampled pixels).
    scale: f32,
    cx: f32,
    cy: f32,
}

/// A projected point: supersampled pixel position and `key = 1 / (f - z)`, which is linear
/// in screen space and larger for nearer points.
#[derive(Clone, Copy, Debug)]
pub struct Projected {
    pub x: f32,
    pub y: f32,
    pub key: f32,
}

/// Points closer to the camera than this (world units) are not drawn.
const NEAR: f32 = 0.05;

impl Camera {
    pub fn new(
        phi: f32,
        theta: f32,
        focal_distance: f32,
        frame_height: f32,
        width: f32,
        height: f32,
    ) -> Camera {
        let (sin_phi, cos_phi) = phi.sin_cos();
        let (sin_theta, cos_theta) = theta.sin_cos();
        let toward = vec3(sin_phi * cos_theta, sin_phi * sin_theta, cos_phi);
        let right = vec3(-sin_theta, cos_theta, 0.0);
        let up = toward.cross(right);
        Camera {
            right,
            up,
            toward,
            focal_distance,
            scale: height / frame_height,
            cx: width / 2.0,
            cy: height / 2.0,
        }
    }

    /// Unit vector from the scene towards the camera.
    pub fn toward(&self) -> Vec3 {
        self.toward
    }

    /// Unit vector pointing right on the camera screen.
    pub fn right(&self) -> Vec3 {
        self.right
    }

    /// Unit vector pointing up on the camera screen.
    pub fn up(&self) -> Vec3 {
        self.up
    }

    /// Camera distance used for perspective projection.
    pub fn focal_distance(&self) -> f32 {
        self.focal_distance
    }

    /// Supersampled pixels per world unit at the focal plane.
    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn project(&self, p: Vec3) -> Option<Projected> {
        let depth = self.focal_distance - p.dot(self.toward);
        if !(depth > NEAR) || !p.is_finite() {
            return None;
        }
        let perspective = self.focal_distance / depth;
        let x = self.cx + p.dot(self.right) * perspective * self.scale;
        let y = self.cy - p.dot(self.up) * perspective * self.scale;
        // Keep far-away garbage out of the fixed-point-free edge functions.
        if x.abs() > 1e6 || y.abs() > 1e6 {
            return None;
        }
        Some(Projected {
            x,
            y,
            key: 1.0 / depth,
        })
    }
}

/// A supersampled color + depth buffer.
pub struct Canvas {
    width: usize,
    height: usize,
    samples: usize,
    color: Vec<[u8; 4]>,
    depth: Vec<f32>,
    /// Inclusive-exclusive `[min_x, min_y, max_x, max_y]` bounding box of written subpixels.
    dirty: [usize; 4],
    /// Translucent triangles waiting for [`Canvas::blend_layers`].
    layers: Vec<Layer>,
}

/// A translucent triangle held back until everything opaque is drawn.
struct Layer {
    vertices: [Vertex; 3],
    bias: f32,
    /// Where it sorts among the layers; larger is nearer.
    key: f32,
    /// Grid lines write depth, so two lines over one pixel blend once. Surfaces do not,
    /// so a surface behind another always shows through.
    write_depth: bool,
}

/// A directed line segment in reference glyph coordinates (y down).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Edge {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

/// A vertex ready to rasterize: projected position plus its lit color.
#[derive(Clone, Copy)]
pub struct Vertex {
    pub p: Projected,
    pub color: Rgba,
}

impl Canvas {
    pub fn new(width: u32, height: u32, samples: u32) -> Canvas {
        let (w, h) = ((width * samples) as usize, (height * samples) as usize);
        Canvas {
            width: w,
            height: h,
            samples: samples as usize,
            color: vec![[0; 4]; w * h],
            depth: vec![0.0; w * h],
            dirty: [w, h, 0, 0],
            layers: Vec::new(),
        }
    }

    pub fn width(&self) -> f32 {
        self.width as f32
    }

    pub fn height(&self) -> f32 {
        self.height as f32
    }

    #[inline]
    fn mark_dirty(&mut self, min_x: usize, min_y: usize, max_x: usize, max_y: usize) {
        self.dirty[0] = self.dirty[0].min(min_x);
        self.dirty[1] = self.dirty[1].min(min_y);
        self.dirty[2] = self.dirty[2].max(max_x);
        self.dirty[3] = self.dirty[3].max(max_y);
    }

    /// Fill a triangle, interpolating vertex colors; `bias` pulls it towards the camera
    /// in the depth test (used by lines lying on surfaces).
    pub fn triangle(&mut self, a: Vertex, b: Vertex, c: Vertex, bias: f32) {
        self.fill(a, b, c, bias, true);
    }

    /// Queue a translucent surface triangle, sorted among the layers at `key`.
    pub fn translucent_triangle(&mut self, vertices: [Vertex; 3], key: f32) {
        self.layers.push(Layer {
            vertices,
            bias: 0.0,
            key,
            write_depth: false,
        });
    }

    /// Queue a line lying on a translucent surface; `key` must not be farther than the
    /// triangles it borders, so it blends on top of them.
    pub fn translucent_line(
        &mut self,
        a: Projected,
        b: Projected,
        width: f32,
        color: Rgba,
        bias: f32,
        key: f32,
    ) {
        for vertices in line_quad(a, b, width, color).into_iter().flatten() {
            self.layers.push(Layer {
                vertices,
                bias,
                key,
                write_depth: true,
            });
        }
    }

    /// Draw the queued translucent layers back to front (equal keys in queueing order)
    /// over everything opaque, so the result does not depend on the order objects were
    /// given in. Triangles sort as a whole: intersecting ones are not split.
    pub fn blend_layers(&mut self) {
        let layers = std::mem::take(&mut self.layers);
        let mut order: Vec<(f32, usize)> = layers
            .iter()
            .enumerate()
            .map(|(i, layer)| (layer.key, i))
            .collect();
        order.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        for (_, i) in order {
            let layer = &layers[i];
            let [a, b, c] = layer.vertices;
            self.fill(a, b, c, layer.bias, layer.write_depth);
        }
    }

    fn fill(&mut self, a: Vertex, b: Vertex, c: Vertex, bias: f32, write_depth: bool) {
        let area = edge(a.p, b.p, c.p.x, c.p.y);
        if !(area.abs() > 1e-6) {
            return;
        }
        let min_x = a.p.x.min(b.p.x).min(c.p.x).floor().max(0.0) as usize;
        let max_x = (a.p.x.max(b.p.x).max(c.p.x).ceil().min(self.width as f32)) as usize;
        let min_y = a.p.y.min(b.p.y).min(c.p.y).floor().max(0.0) as usize;
        let max_y = (a.p.y.max(b.p.y).max(c.p.y).ceil().min(self.height as f32)) as usize;
        if min_x >= max_x || min_y >= max_y {
            return;
        }
        let inv = 1.0 / area;
        // Top-left fill rule, so shared edges are drawn exactly once.
        let bias_of = |p: Projected, q: Projected| {
            let (dx, dy) = (q.x - p.x, q.y - p.y);
            let top_left = if area > 0.0 {
                dy < 0.0 || (dy == 0.0 && dx > 0.0)
            } else {
                dy > 0.0 || (dy == 0.0 && dx < 0.0)
            };
            if top_left {
                0.0
            } else {
                -f32::EPSILON
            }
        };
        let (bias_a, bias_b, bias_c) = (bias_of(b.p, c.p), bias_of(c.p, a.p), bias_of(a.p, b.p));
        let (sa, sb, sc) = (
            -(c.p.y - b.p.y) * inv,
            -(a.p.y - c.p.y) * inv,
            -(b.p.y - a.p.y) * inv,
        );
        let (ca, cb, cc) = (
            (c.p.x - b.p.x, c.p.y - b.p.y),
            (a.p.x - c.p.x, a.p.y - c.p.y),
            (b.p.x - a.p.x, b.p.y - a.p.y),
        );
        let w = self.width;
        let mut wrote_min_x = w;
        let mut wrote_max_x = 0_usize;
        let mut wrote_min_y = self.height;
        let mut wrote_max_y = 0_usize;

        for y in min_y..max_y {
            let sy = y as f32 + 0.5;
            // Narrow `[min_x..max_x)` analytically with +/- 1px padding so diagonal
            // lines skip almost all empty bounding-box pixels while keeping exact math.
            let mut x_lo = min_x as f32;
            let mut x_hi = max_x as f32;
            for (slope, dx, dy, p, edge_bias) in [
                (sa, ca.0, ca.1, b.p, bias_a),
                (sb, cb.0, cb.1, c.p, bias_b),
                (sc, cc.0, cc.1, a.p, bias_c),
            ] {
                if slope.abs() > 1e-12 {
                    let row_const = (dx * (sy - p.y) + dy * p.x) * inv + edge_bias;
                    let x_cross = -row_const / slope;
                    if x_cross.is_finite() {
                        if slope > 0.0 {
                            x_lo = x_lo.max((x_cross - 1.5).floor());
                        } else {
                            x_hi = x_hi.min((x_cross + 0.5).ceil());
                        }
                    }
                }
            }
            let span_min = (x_lo.clamp(min_x as f32, max_x as f32) as usize).min(max_x);
            let span_max = (x_hi.clamp(span_min as f32, max_x as f32) as usize).min(max_x);
            if span_min >= span_max {
                continue;
            }
            let row = y * w;
            let mut row_wrote = false;
            for x in span_min..span_max {
                let sx = x as f32 + 0.5;
                let wa = edge(b.p, c.p, sx, sy) * inv;
                let wb = edge(c.p, a.p, sx, sy) * inv;
                let wc = edge(a.p, b.p, sx, sy) * inv;
                if wa + bias_a < 0.0 || wb + bias_b < 0.0 || wc + bias_c < 0.0 {
                    continue;
                }
                let key = (wa * a.p.key + wb * b.p.key + wc * c.p.key) * (1.0 + bias);
                let index = row + x;
                if key <= self.depth[index] {
                    continue;
                }
                if write_depth {
                    self.depth[index] = key;
                }
                let src = Rgba {
                    r: wa * a.color.r + wb * b.color.r + wc * c.color.r,
                    g: wa * a.color.g + wb * b.color.g + wc * c.color.g,
                    b: wa * a.color.b + wb * b.color.b + wc * c.color.b,
                    a: (wa * a.color.a + wb * b.color.a + wc * c.color.a).clamp(0.0, 1.0),
                };
                self.color[index] = over(src, self.color[index]);
                wrote_min_x = wrote_min_x.min(x);
                wrote_max_x = wrote_max_x.max(x + 1);
                row_wrote = true;
            }
            if row_wrote {
                wrote_min_y = wrote_min_y.min(y);
                wrote_max_y = y + 1;
            }
        }
        if wrote_min_x < wrote_max_x && wrote_min_y < wrote_max_y {
            self.mark_dirty(wrote_min_x, wrote_min_y, wrote_max_x, wrote_max_y);
        }
    }

    /// A depth-tested line `width` supersampled pixels wide, as a screen-aligned quad.
    pub fn line(&mut self, a: Projected, b: Projected, width: f32, color: Rgba, bias: f32) {
        for [p, q, r] in line_quad(a, b, width, color).into_iter().flatten() {
            self.triangle(p, q, r, bias);
        }
    }

    /// Fill closed contours using the non-zero winding rule, scaled and translated in
    /// supersampled canvas coordinates and depth-tested at `key`.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_edges(
        &mut self,
        edges: &[Edge],
        bbox: [f32; 4],
        scale: f32,
        ox: f32,
        oy: f32,
        key: f32,
        color: Rgba,
        crossings: &mut Vec<(f32, i32)>,
    ) {
        if edges.is_empty() || !(scale > 0.0) || !(color.a > 0.0) {
            return;
        }
        let min_x = (bbox[0] * scale + ox).floor().max(0.0) as usize;
        let max_x = ((bbox[2] * scale + ox).ceil().min(self.width as f32)).max(0.0) as usize;
        let min_y = (bbox[1] * scale + oy).floor().max(0.0) as usize;
        let max_y = ((bbox[3] * scale + oy).ceil().min(self.height as f32)).max(0.0) as usize;
        if min_x >= max_x || min_y >= max_y {
            return;
        }
        let inv_scale = 1.0 / scale;
        for y in min_y..max_y {
            let sy = (y as f32 + 0.5 - oy) * inv_scale;
            crossings.clear();
            for e in edges {
                let dir = if e.y0 <= sy && e.y1 > sy {
                    1
                } else if e.y1 <= sy && e.y0 > sy {
                    -1
                } else {
                    continue;
                };
                let t = (sy - e.y0) / (e.y1 - e.y0);
                let x = (e.x0 + t * (e.x1 - e.x0)) * scale + ox;
                crossings.push((x, dir));
            }
            if crossings.len() < 2 {
                continue;
            }
            crossings.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            let mut winding = 0_i32;
            for pair in crossings.windows(2) {
                winding += pair[0].1;
                if winding != 0 {
                    let x0 = pair[0].0;
                    let x1 = pair[1].0;
                    if !(x1 > x0) {
                        continue;
                    }
                    let start_x = (x0 - 0.5).ceil().max(0.0) as usize;
                    let end_x = ((x1 - 0.5).ceil().min(self.width as f32)).max(0.0) as usize;
                    let row = y * self.width;
                    let mut row_wrote = false;
                    for x in start_x.max(min_x)..end_x.min(max_x) {
                        let index = row + x;
                        if key > self.depth[index] {
                            self.depth[index] = key;
                            self.color[index] = over(color, self.color[index]);
                            row_wrote = true;
                        }
                    }
                    if row_wrote {
                        self.mark_dirty(start_x.max(min_x), y, end_x.min(max_x), y + 1);
                    }
                }
            }
        }
    }

    /// Average each `samples x samples` block into one straight-alpha RGBA8 pixel.
    pub fn resolve(&self) -> Vec<u8> {
        let s = self.samples;
        let (w, h) = (self.width / s, self.height / s);
        let mut out = vec![0_u8; w * h * 4];
        if self.dirty[0] >= self.dirty[2] || self.dirty[1] >= self.dirty[3] {
            return out;
        }
        let ox0 = self.dirty[0] / s;
        let ox1 = self.dirty[2].div_ceil(s).min(w);
        let oy0 = self.dirty[1] / s;
        let oy1 = self.dirty[3].div_ceil(s).min(h);
        if s == 2 {
            for y in oy0..oy1 {
                let row0 = &self.color[y * 2 * self.width..];
                let row1 = &self.color[(y * 2 + 1) * self.width..];
                let out_row = &mut out[y * w * 4..(y + 1) * w * 4];
                for x in ox0..ox1 {
                    let c00 = row0[x * 2];
                    let c01 = row0[x * 2 + 1];
                    let c10 = row1[x * 2];
                    let c11 = row1[x * 2 + 1];
                    let (a0, a1, a2, a3) = (
                        u32::from(c00[3]),
                        u32::from(c01[3]),
                        u32::from(c10[3]),
                        u32::from(c11[3]),
                    );
                    let a = a0 + a1 + a2 + a3;
                    if a == 0 {
                        continue;
                    }
                    let offset = x * 4;
                    if a == 255 * 4 {
                        out_row[offset] = ((u32::from(c00[0])
                            + u32::from(c01[0])
                            + u32::from(c10[0])
                            + u32::from(c11[0])
                            + 2)
                            >> 2) as u8;
                        out_row[offset + 1] = ((u32::from(c00[1])
                            + u32::from(c01[1])
                            + u32::from(c10[1])
                            + u32::from(c11[1])
                            + 2)
                            >> 2) as u8;
                        out_row[offset + 2] = ((u32::from(c00[2])
                            + u32::from(c01[2])
                            + u32::from(c10[2])
                            + u32::from(c11[2])
                            + 2)
                            >> 2) as u8;
                        out_row[offset + 3] = 255;
                    } else {
                        let r = u32::from(c00[0]) * a0
                            + u32::from(c01[0]) * a1
                            + u32::from(c10[0]) * a2
                            + u32::from(c11[0]) * a3;
                        let g = u32::from(c00[1]) * a0
                            + u32::from(c01[1]) * a1
                            + u32::from(c10[1]) * a2
                            + u32::from(c11[1]) * a3;
                        let b = u32::from(c00[2]) * a0
                            + u32::from(c01[2]) * a1
                            + u32::from(c10[2]) * a2
                            + u32::from(c11[2]) * a3;
                        let half = a / 2;
                        out_row[offset] = ((r + half) / a) as u8;
                        out_row[offset + 1] = ((g + half) / a) as u8;
                        out_row[offset + 2] = ((b + half) / a) as u8;
                        out_row[offset + 3] = ((a + 2) >> 2) as u8;
                    }
                }
            }
            return out;
        }
        let n = (s * s) as u32;
        for y in oy0..oy1 {
            for x in ox0..ox1 {
                let (mut r, mut g, mut b, mut a) = (0_u32, 0_u32, 0_u32, 0_u32);
                for sy in 0..s {
                    for sx in 0..s {
                        let [cr, cg, cb, ca] = self.color[(y * s + sy) * self.width + x * s + sx];
                        let alpha = u32::from(ca);
                        r += u32::from(cr) * alpha;
                        g += u32::from(cg) * alpha;
                        b += u32::from(cb) * alpha;
                        a += alpha;
                    }
                }
                if a == 0 {
                    continue;
                }
                let offset = (y * w + x) * 4;
                let average = |sum: u32| ((sum + a / 2) / a) as u8;
                out[offset] = average(r);
                out[offset + 1] = average(g);
                out[offset + 2] = average(b);
                out[offset + 3] = ((a + n / 2) / n) as u8;
            }
        }
        out
    }
}

/// The two triangles of a line, or `None` for one too short to have a direction.
fn line_quad(a: Projected, b: Projected, width: f32, color: Rgba) -> Option<[[Vertex; 3]; 2]> {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let len = (dx * dx + dy * dy).sqrt();
    if !(len > 1e-3) {
        return None;
    }
    let (nx, ny) = (-dy / len * width / 2.0, dx / len * width / 2.0);
    let at = |p: Projected, sx: f32, sy: f32| Vertex {
        p: Projected {
            x: p.x + sx,
            y: p.y + sy,
            key: p.key,
        },
        color,
    };
    let (a0, a1, b0, b1) = (
        at(a, nx, ny),
        at(a, -nx, -ny),
        at(b, nx, ny),
        at(b, -nx, -ny),
    );
    Some([[a0, a1, b1], [a0, b1, b0]])
}

fn edge(a: Projected, b: Projected, x: f32, y: f32) -> f32 {
    (b.x - a.x) * (y - a.y) - (b.y - a.y) * (x - a.x)
}

/// Straight-alpha source-over: whatever was drawn earlier (and lies behind, or was
/// accepted by the depth test) shows through translucent fragments.
fn over(src: Rgba, dst: [u8; 4]) -> [u8; 4] {
    if src.a >= 1.0 || dst[3] == 0 {
        return [
            to_byte(src.r),
            to_byte(src.g),
            to_byte(src.b),
            to_byte(src.a),
        ];
    }
    let da = f32::from(dst[3]) / 255.0 * (1.0 - src.a);
    let a = src.a + da;
    if !(a > 0.0) {
        return [0; 4];
    }
    let blend = |s: f32, d: u8| (s * src.a + f32::from(d) / 255.0 * da) / a;
    [
        to_byte(blend(src.r, dst[0])),
        to_byte(blend(src.g, dst[1])),
        to_byte(blend(src.b, dst[2])),
        to_byte(a),
    ]
}

fn to_byte(value: f32) -> u8 {
    (value * 255.0).round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_triangle(canvas: &mut Canvas, a: Vertex, b: Vertex, c: Vertex, bias: f32) {
        let area = edge(a.p, b.p, c.p.x, c.p.y);
        if !(area.abs() > 1e-6) {
            return;
        }
        let min_x = a.p.x.min(b.p.x).min(c.p.x).floor().max(0.0) as usize;
        let max_x = (a.p.x.max(b.p.x).max(c.p.x).ceil().min(canvas.width as f32)) as usize;
        let min_y = a.p.y.min(b.p.y).min(c.p.y).floor().max(0.0) as usize;
        let max_y = (a.p.y.max(b.p.y).max(c.p.y).ceil().min(canvas.height as f32)) as usize;
        let inv = 1.0 / area;
        let bias_of = |p: Projected, q: Projected| {
            let (dx, dy) = (q.x - p.x, q.y - p.y);
            let top_left = if area > 0.0 {
                dy < 0.0 || (dy == 0.0 && dx > 0.0)
            } else {
                dy > 0.0 || (dy == 0.0 && dx < 0.0)
            };
            if top_left {
                0.0
            } else {
                -f32::EPSILON
            }
        };
        let (bias_a, bias_b, bias_c) = (bias_of(b.p, c.p), bias_of(c.p, a.p), bias_of(a.p, b.p));
        for y in min_y..max_y {
            let sy = y as f32 + 0.5;
            for x in min_x..max_x {
                let sx = x as f32 + 0.5;
                let wa = edge(b.p, c.p, sx, sy) * inv;
                let wb = edge(c.p, a.p, sx, sy) * inv;
                let wc = edge(a.p, b.p, sx, sy) * inv;
                if wa + bias_a < 0.0 || wb + bias_b < 0.0 || wc + bias_c < 0.0 {
                    continue;
                }
                let key = (wa * a.p.key + wb * b.p.key + wc * c.p.key) * (1.0 + bias);
                let index = y * canvas.width + x;
                if key <= canvas.depth[index] {
                    continue;
                }
                canvas.depth[index] = key;
                let src = Rgba {
                    r: wa * a.color.r + wb * b.color.r + wc * c.color.r,
                    g: wa * a.color.g + wb * b.color.g + wc * c.color.g,
                    b: wa * a.color.b + wb * b.color.b + wc * c.color.b,
                    a: (wa * a.color.a + wb * b.color.a + wc * c.color.a).clamp(0.0, 1.0),
                };
                canvas.color[index] = over(src, canvas.color[index]);
            }
        }
    }

    fn reference_resolve(canvas: &Canvas) -> Vec<u8> {
        let s = canvas.samples;
        let (w, h) = (canvas.width / s, canvas.height / s);
        let n = (s * s) as u32;
        let mut out = vec![0_u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let (mut r, mut g, mut b, mut a) = (0_u32, 0_u32, 0_u32, 0_u32);
                for sy in 0..s {
                    for sx in 0..s {
                        let [cr, cg, cb, ca] =
                            canvas.color[(y * s + sy) * canvas.width + x * s + sx];
                        let alpha = u32::from(ca);
                        r += u32::from(cr) * alpha;
                        g += u32::from(cg) * alpha;
                        b += u32::from(cb) * alpha;
                        a += alpha;
                    }
                }
                let offset = (y * w + x) * 4;
                let average = |sum: u32| (sum + a / 2).checked_div(a).unwrap_or(0) as u8;
                out[offset] = average(r);
                out[offset + 1] = average(g);
                out[offset + 2] = average(b);
                out[offset + 3] = ((a + n / 2) / n) as u8;
            }
        }
        out
    }

    #[test]
    fn optimized_triangle_and_resolve_match_reference_bit_for_bit() {
        let mut fast = Canvas::new(120, 90, 2);
        let mut ref_c = Canvas::new(120, 90, 2);
        let tris = [
            (
                Vertex {
                    p: Projected {
                        x: 12.2,
                        y: 10.7,
                        key: 0.1,
                    },
                    color: Rgba {
                        r: 0.9,
                        g: 0.2,
                        b: 0.3,
                        a: 1.0,
                    },
                },
                Vertex {
                    p: Projected {
                        x: 210.8,
                        y: 38.4,
                        key: 0.12,
                    },
                    color: Rgba {
                        r: 0.1,
                        g: 0.8,
                        b: 0.4,
                        a: 1.0,
                    },
                },
                Vertex {
                    p: Projected {
                        x: 45.1,
                        y: 162.9,
                        key: 0.15,
                    },
                    color: Rgba {
                        r: 0.2,
                        g: 0.3,
                        b: 0.95,
                        a: 1.0,
                    },
                },
            ),
            // Translucent overlapping diagonal sliver (mesh line style)
            (
                Vertex {
                    p: Projected {
                        x: 5.0,
                        y: 5.0,
                        key: 0.2,
                    },
                    color: Rgba {
                        r: 0.73,
                        g: 0.73,
                        b: 0.73,
                        a: 0.45,
                    },
                },
                Vertex {
                    p: Projected {
                        x: 225.0,
                        y: 170.0,
                        key: 0.18,
                    },
                    color: Rgba {
                        r: 0.73,
                        g: 0.73,
                        b: 0.73,
                        a: 0.45,
                    },
                },
                Vertex {
                    p: Projected {
                        x: 226.4,
                        y: 168.0,
                        key: 0.18,
                    },
                    color: Rgba {
                        r: 0.73,
                        g: 0.73,
                        b: 0.73,
                        a: 0.45,
                    },
                },
            ),
        ];
        for (a, b, c) in tris {
            fast.triangle(a, b, c, 0.004);
            reference_triangle(&mut ref_c, a, b, c, 0.004);
        }
        assert_eq!(fast.color, ref_c.color);
        assert_eq!(fast.depth, ref_c.depth);
        assert_eq!(fast.resolve(), reference_resolve(&ref_c));
    }
}
