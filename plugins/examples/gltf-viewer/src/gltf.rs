//! A small, bounded glTF 2.0 loader: binary `.glb` files and `.gltf` JSON whose buffers are
//! embedded as `data:` URIs. It flattens the default scene into world-space triangles with
//! one base colour each (the material's `baseColorFactor`). Textures, vertex colours,
//! skins, morph targets, animations, sparse accessors and non-triangle primitives are not
//! drawn; each kind of skipped content is reported once in [`Model::warnings`].
//!
//! The `import-gltf` example importer includes this file too, so what it reports matches
//! what the viewer draws.

use serde_json::Value;

/// Most triangles one model may have.
pub const MAX_TRIANGLES: usize = 1_000_000;
/// Deepest node hierarchy followed.
const MAX_DEPTH: usize = 64;
/// Most node visits while flattening a scene (instancing can repeat subtrees).
const MAX_NODE_VISITS: usize = 100_000;

const GLB_MAGIC: u32 = 0x4654_6C67; // "glTF"
const CHUNK_JSON: u32 = 0x4E4F_534A;
const CHUNK_BIN: u32 = 0x004E_4942;

/// One triangle in world space, with a linear-light RGBA base colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Triangle {
    pub positions: [[f32; 3]; 3],
    /// Linear RGBA from the material; `None` uses the clip's fallback colour.
    pub color: Option<[f32; 4]>,
}

/// A flattened scene.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Model {
    pub triangles: Vec<Triangle>,
    /// Content that was skipped, one line per kind.
    pub warnings: Vec<String>,
}

/// The JSON part of a glTF asset and its GLB binary chunk, if any.
pub struct Document<'a> {
    pub json: Value,
    pub bin: Option<&'a [u8]>,
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let chunk = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
}

/// Split a `.glb` container or parse `.gltf` JSON.
pub fn parse_document(bytes: &[u8]) -> Result<Document<'_>, String> {
    if u32_at(bytes, 0) != Some(GLB_MAGIC) {
        let json = serde_json::from_slice(bytes).map_err(|e| format!("not glTF: {e}"))?;
        return Ok(Document { json, bin: None });
    }
    if u32_at(bytes, 4) != Some(2) {
        return Err("only glTF 2.0 binary files are supported".into());
    }
    let length = u32_at(bytes, 8).ok_or("truncated GLB header")? as usize;
    let bytes = bytes
        .get(..length)
        .ok_or("GLB is shorter than its header says")?;
    let mut offset = 12;
    let mut json = None;
    let mut bin = None;
    while offset < bytes.len() {
        let chunk_len = u32_at(bytes, offset).ok_or("truncated GLB chunk")? as usize;
        let kind = u32_at(bytes, offset + 4).ok_or("truncated GLB chunk")?;
        let start = offset + 8;
        let data = start
            .checked_add(chunk_len)
            .and_then(|end| bytes.get(start..end))
            .ok_or("GLB chunk runs past the end of the file")?;
        match kind {
            CHUNK_JSON if json.is_none() => {
                json = Some(
                    serde_json::from_slice(data).map_err(|e| format!("invalid GLB JSON: {e}"))?,
                )
            }
            CHUNK_BIN if bin.is_none() && json.is_some() => bin = Some(data),
            _ => {}
        }
        offset = start + chunk_len.div_ceil(4) * 4;
    }
    Ok(Document {
        json: json.ok_or("GLB has no JSON chunk")?,
        bin,
    })
}

/// Decode standard base64 (padding optional, no whitespace).
pub fn decode_base64(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut acc = 0_u32;
    let mut bits = 0;
    for byte in text.trim_end_matches('=').bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("invalid base64 in data URI".into()),
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// The payload of a base64 `data:` URI, or `None` for any other URI.
pub fn data_uri(uri: &str) -> Option<Result<Vec<u8>, String>> {
    let rest = uri.strip_prefix("data:")?;
    let (header, payload) = rest.split_once(',')?;
    if !header.ends_with(";base64") {
        return Some(Err("only base64 data URIs are supported".into()));
    }
    Some(decode_base64(payload))
}

fn array<'a>(json: &'a Value, key: &str) -> &'a [Value] {
    json.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn index(value: &Value, key: &str) -> Option<usize> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
}

fn floats<const N: usize>(value: Option<&Value>) -> Option<[f32; N]> {
    let items = value?.as_array()?;
    if items.len() != N {
        return None;
    }
    let mut out = [0.0; N];
    for (slot, item) in out.iter_mut().zip(items) {
        let v = item.as_f64()? as f32;
        if !v.is_finite() {
            return None;
        }
        *slot = v;
    }
    Some(out)
}

type Mat4 = [f32; 16];
const IDENTITY: Mat4 = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

/// Column-major product `a * b`.
fn mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [0.0; 16];
    for col in 0..4 {
        for row in 0..4 {
            out[col * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[col * 4 + k]).sum();
        }
    }
    out
}

fn transform_point(m: &Mat4, p: [f32; 3]) -> [f32; 3] {
    [
        m[0] * p[0] + m[4] * p[1] + m[8] * p[2] + m[12],
        m[1] * p[0] + m[5] * p[1] + m[9] * p[2] + m[13],
        m[2] * p[0] + m[6] * p[1] + m[10] * p[2] + m[14],
    ]
}

/// A node's local matrix: `matrix`, or translation * rotation * scale.
fn local_matrix(node: &Value) -> Mat4 {
    if let Some(m) = floats::<16>(node.get("matrix")) {
        return m;
    }
    let [tx, ty, tz] = floats::<3>(node.get("translation")).unwrap_or([0.0; 3]);
    let [x, y, z, w] = floats::<4>(node.get("rotation")).unwrap_or([0.0, 0.0, 0.0, 1.0]);
    let [sx, sy, sz] = floats::<3>(node.get("scale")).unwrap_or([1.0; 3]);
    [
        (1.0 - 2.0 * (y * y + z * z)) * sx,
        2.0 * (x * y + z * w) * sx,
        2.0 * (x * z - y * w) * sx,
        0.0,
        2.0 * (x * y - z * w) * sy,
        (1.0 - 2.0 * (x * x + z * z)) * sy,
        2.0 * (y * z + x * w) * sy,
        0.0,
        2.0 * (x * z + y * w) * sz,
        2.0 * (y * z - x * w) * sz,
        (1.0 - 2.0 * (x * x + y * y)) * sz,
        0.0,
        tx,
        ty,
        tz,
        1.0,
    ]
}

/// A bounds-checked view of one accessor's elements.
struct Accessor<'a> {
    data: &'a [u8],
    stride: usize,
    count: usize,
    component_type: u64,
}

impl Accessor<'_> {
    fn vec3(&self, i: usize) -> [f32; 3] {
        let at = i * self.stride;
        let f = |k: usize| {
            let b = &self.data[at + k * 4..at + k * 4 + 4];
            f32::from_le_bytes([b[0], b[1], b[2], b[3]])
        };
        [f(0), f(1), f(2)]
    }

    fn index(&self, i: usize) -> usize {
        let at = i * self.stride;
        match self.component_type {
            5121 => usize::from(self.data[at]),
            5123 => usize::from(u16::from_le_bytes([self.data[at], self.data[at + 1]])),
            _ => u32::from_le_bytes([
                self.data[at],
                self.data[at + 1],
                self.data[at + 2],
                self.data[at + 3],
            ]) as usize,
        }
    }
}

struct Loader<'a> {
    json: &'a Value,
    buffers: Vec<Option<std::borrow::Cow<'a, [u8]>>>,
    model: Model,
    visits: usize,
}

impl<'a> Loader<'a> {
    fn warn(&mut self, message: &str) {
        if !self.model.warnings.iter().any(|w| w == message) {
            self.model.warnings.push(message.to_owned());
        }
    }

    fn accessor(&self, at: usize, comps: usize, types: &[u64]) -> Result<Accessor<'_>, String> {
        let accessor = array(self.json, "accessors")
            .get(at)
            .ok_or("accessor index out of range")?;
        if accessor.get("sparse").is_some() {
            return Err("sparse accessors are not supported".into());
        }
        let component_type = accessor
            .get("componentType")
            .and_then(Value::as_u64)
            .ok_or("accessor has no componentType")?;
        if !types.contains(&component_type) {
            return Err(format!(
                "unsupported accessor componentType {component_type}"
            ));
        }
        let expected = match comps {
            1 => "SCALAR",
            3 => "VEC3",
            _ => unreachable!(),
        };
        if accessor.get("type").and_then(Value::as_str) != Some(expected) {
            return Err(format!("accessor type must be {expected}"));
        }
        let count = index_of(accessor, "count")?;
        let size = match component_type {
            5121 => 1,
            5123 => 2,
            _ => 4,
        } * comps;
        let view_index = index(accessor, "bufferView").ok_or("accessor has no bufferView")?;
        let view = array(self.json, "bufferViews")
            .get(view_index)
            .ok_or("bufferView index out of range")?;
        let buffer = index(view, "buffer")
            .and_then(|b| self.buffers.get(b))
            .and_then(Option::as_ref)
            .ok_or("bufferView refers to a missing buffer")?;
        let view_offset = index(view, "byteOffset").unwrap_or(0);
        let view_len = index_of(view, "byteLength")?;
        let view_data = view_offset
            .checked_add(view_len)
            .and_then(|end| buffer.get(view_offset..end))
            .ok_or("bufferView runs past its buffer")?;
        let stride = index(view, "byteStride").unwrap_or(size);
        if stride < size {
            return Err("byteStride is smaller than the element".into());
        }
        let offset = index(accessor, "byteOffset").unwrap_or(0);
        let needed = if count == 0 {
            0
        } else {
            (count - 1)
                .checked_mul(stride)
                .and_then(|n| n.checked_add(size))
                .ok_or("accessor is too large")?
        };
        let data = offset
            .checked_add(needed)
            .and_then(|end| view_data.get(offset..end))
            .ok_or("accessor runs past its bufferView")?;
        Ok(Accessor {
            data,
            stride,
            count,
            component_type,
        })
    }

    fn material_color(&self, primitive: &Value) -> Option<[f32; 4]> {
        let material = array(self.json, "materials").get(index(primitive, "material")?)?;
        Some(
            floats::<4>(material.pointer("/pbrMetallicRoughness/baseColorFactor"))
                .unwrap_or([1.0; 4]),
        )
    }

    fn mesh(&mut self, mesh: usize, matrix: &Mat4) -> Result<(), String> {
        let json = self.json;
        let mesh = array(json, "meshes")
            .get(mesh)
            .ok_or("mesh index out of range")?;
        if mesh.get("weights").is_some() {
            self.warn("morph targets are ignored");
        }
        for primitive in array(mesh, "primitives") {
            if primitive.get("mode").and_then(Value::as_u64).unwrap_or(4) != 4 {
                self.warn("points, lines, strips and fans are not drawn");
                continue;
            }
            if primitive.pointer("/attributes/COLOR_0").is_some() {
                self.warn("vertex colours are ignored");
            }
            let color = self.material_color(primitive);
            let textured = index(primitive, "material")
                .and_then(|m| array(json, "materials").get(m))
                .is_some_and(|m| {
                    m.pointer("/pbrMetallicRoughness/baseColorTexture")
                        .is_some()
                });
            if textured {
                self.warn("textures are ignored; materials use their base colour");
            }
            let Some(position) = primitive
                .pointer("/attributes/POSITION")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
            else {
                self.warn("primitives without positions are skipped");
                continue;
            };
            let triangles = {
                let positions = match self.accessor(position, 3, &[5126]) {
                    Ok(positions) => positions,
                    Err(error) => return Err(format!("POSITION: {error}")),
                };
                let corners: Vec<usize> = match index(primitive, "indices") {
                    Some(indices) => {
                        let indices = self
                            .accessor(indices, 1, &[5121, 5123, 5125])
                            .map_err(|e| format!("indices: {e}"))?;
                        (0..indices.count).map(|i| indices.index(i)).collect()
                    }
                    None => (0..positions.count).collect(),
                };
                if corners.iter().any(|&i| i >= positions.count) {
                    return Err("an index is past the end of POSITION".into());
                }
                let mut triangles = Vec::with_capacity(corners.len() / 3);
                for tri in corners.chunks_exact(3) {
                    let p = [
                        transform_point(matrix, positions.vec3(tri[0])),
                        transform_point(matrix, positions.vec3(tri[1])),
                        transform_point(matrix, positions.vec3(tri[2])),
                    ];
                    if p.iter().flatten().all(|v| v.is_finite()) {
                        triangles.push(Triangle {
                            positions: p,
                            color,
                        });
                    }
                }
                triangles
            };
            if self.model.triangles.len() + triangles.len() > MAX_TRIANGLES {
                return Err(format!("model has more than {MAX_TRIANGLES} triangles"));
            }
            self.model.triangles.extend(triangles);
        }
        Ok(())
    }

    fn node(&mut self, node: usize, parent: &Mat4, depth: usize) -> Result<(), String> {
        self.visits += 1;
        if depth > MAX_DEPTH || self.visits > MAX_NODE_VISITS {
            return Err("node hierarchy is too deep or too large".into());
        }
        let json = self.json;
        let value = array(json, "nodes")
            .get(node)
            .ok_or("node index out of range")?;
        let matrix = mul(parent, &local_matrix(value));
        if value.get("skin").is_some() {
            self.warn("skins are ignored; meshes are drawn in their bind pose");
        }
        if let Some(mesh) = index(value, "mesh") {
            self.mesh(mesh, &matrix)?;
        }
        for child in array(value, "children") {
            let child = child.as_u64().ok_or("invalid child index")? as usize;
            self.node(child, &matrix, depth + 1)?;
        }
        Ok(())
    }
}

fn index_of(value: &Value, key: &str) -> Result<usize, String> {
    index(value, key).ok_or_else(|| format!("missing or invalid {key}"))
}

/// Flatten the default scene of `bytes` (or the first scene, or every root node when
/// there are no scenes). External buffer URIs are refused: the importer embeds them.
pub fn load(bytes: &[u8]) -> Result<Model, String> {
    let document = parse_document(bytes)?;
    let json = &document.json;
    let version = json.pointer("/asset/version").and_then(Value::as_str);
    if !version.is_some_and(|v| v.starts_with("2.")) {
        return Err("only glTF 2.0 is supported".into());
    }
    let mut buffers = Vec::new();
    for (i, buffer) in array(json, "buffers").iter().enumerate() {
        let data = match buffer.get("uri").and_then(Value::as_str) {
            None if i == 0 => document.bin.map(std::borrow::Cow::Borrowed),
            None => None,
            Some(uri) => match data_uri(uri) {
                Some(decoded) => Some(std::borrow::Cow::Owned(decoded?)),
                None => {
                    return Err(format!(
                        "buffer {i} is an external file ({uri}); import the model with the glTF importer to embed it"
                    ));
                }
            },
        };
        buffers.push(data);
    }
    let mut loader = Loader {
        json,
        buffers,
        model: Model::default(),
        visits: 0,
    };
    if !array(json, "animations").is_empty() {
        loader.warn("animations are ignored");
    }
    let scenes = array(json, "scenes");
    let roots: Vec<usize> = match index(json, "scene").or((!scenes.is_empty()).then_some(0)) {
        Some(scene) => array(
            scenes.get(scene).ok_or("scene index out of range")?,
            "nodes",
        )
        .iter()
        .map(|n| n.as_u64().map(|n| n as usize).ok_or("invalid scene node"))
        .collect::<Result<_, _>>()?,
        None => {
            // No scenes: draw every node that is no other node's child.
            let nodes = array(json, "nodes");
            let mut is_child = vec![false; nodes.len()];
            for node in nodes {
                for child in array(node, "children") {
                    if let Some(slot) = child.as_u64().and_then(|c| is_child.get_mut(c as usize)) {
                        *slot = true;
                    }
                }
            }
            (0..nodes.len()).filter(|&n| !is_child[n]).collect()
        }
    };
    for root in roots {
        loader.node(root, &IDENTITY, 0)?;
    }
    Ok(loader.model)
}
