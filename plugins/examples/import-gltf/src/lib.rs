//! Example importer plugin (ABI 1.1 importer world): turns a glTF 2.0 model into a project
//! with one `com.example.gltf-viewer` clip.
//!
//! A `.gltf` file usually keeps its geometry in external `.bin` files and its textures in
//! image files next to it. The viewer reads exactly one project asset, so the importer
//! packs the JSON, every buffer and every image it can find (through the bounded
//! `read-sibling` host import, plus `data:` URIs) into one self-contained `.glb`, registers
//! that as the clip's `model` asset and checks it with the viewer's own loader, so the
//! import reports what the viewer will skip. A `.glb` without external references is kept
//! byte for byte.

wit_bindgen::generate!({
    path: "../../../crates/plugin-api/wit",
    world: "importer-plugin",
});

#[path = "../../gltf-viewer/src/gltf.rs"]
mod gltf;

use animathio::plugin::import_files::read_sibling;
use animathio::plugin::types::*;
use exports::animathio::plugin::importer::{
    Guest as Importer, ImportMessage, ImportOutput, ImportSource, ImportedAsset,
    ImporterDescriptor, MessageSeverity,
};
use serde_json::{json, Value};

/// The raster-source plugin the imported clip uses.
pub const VIEWER_ID: &str = "com.example.gltf-viewer";
const TICKS_PER_SECOND: f64 = 705_600_000.0;
const MEDIA_TYPE: &str = "model/gltf-binary";

struct ImportGltf;

fn diagnostic(code: &str, message: impl Into<String>) -> Diagnostic {
    Diagnostic {
        code: code.into(),
        message: message.into(),
        metadata: Vec::new(),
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

fn message(severity: MessageSeverity, text: impl Into<String>) -> ImportMessage {
    ImportMessage {
        severity,
        line: 0,
        column: 0,
        message: text.into(),
        snippet: String::new(),
    }
}

impl Guest for ImportGltf {
    fn describe() -> Manifest {
        Manifest {
            name: "glTF Import".into(),
            version: "1.0.0".into(),
            description: "Example importer: a glTF 2.0 model as a glTF Viewer clip".into(),
            kinds: vec!["importer".into()],
            metadata: Vec::new(),
            params: Vec::new(),
        }
    }
}

/// Decode `%XX` escapes in a relative URI.
fn percent_decode(uri: &str) -> Result<String, String> {
    let bytes = uri.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = uri
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .ok_or_else(|| format!("invalid escape in URI {uri:?}"))?;
            out.push(hex);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| format!("URI {uri:?} is not UTF-8"))
}

/// Bytes behind a `uri`: a base64 `data:` URI or a file next to the source.
fn fetch(uri: &str) -> Result<Vec<u8>, String> {
    if let Some(decoded) = gltf::data_uri(uri) {
        return decoded;
    }
    if uri.contains("://") {
        return Err(format!("{uri} is not a local file"));
    }
    let path = percent_decode(uri)?;
    read_sibling(&path).map_err(|e| format!("{path}: {}", e.message))
}

fn image_media_type(uri: &str) -> &'static str {
    let lower = uri.to_ascii_lowercase();
    if lower.ends_with(".jpg") || lower.ends_with(".jpeg") || lower.starts_with("data:image/jpeg") {
        "image/jpeg"
    } else {
        "image/png"
    }
}

/// Pack a glTF document and everything it references into one GLB. Returns the GLB and
/// messages about anything that could not be embedded.
pub fn pack(source: &[u8]) -> Result<(Vec<u8>, Vec<ImportMessage>), String> {
    let document = gltf::parse_document(source)?;
    let mut json = document.json;
    let mut messages = Vec::new();
    let empty = Vec::new();
    let buffers = json
        .get("buffers")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
        .clone();
    let has_external = buffers.iter().any(|b| b.get("uri").is_some())
        || json
            .get("images")
            .and_then(Value::as_array)
            .is_some_and(|images| images.iter().any(|i| i.get("uri").is_some()));
    if document.bin.is_some() && !has_external {
        // Already self-contained.
        return Ok((source.to_vec(), messages));
    }
    // Concatenate every buffer, 4-byte aligned, and remember where each one starts.
    let mut bin = Vec::new();
    let mut starts = Vec::with_capacity(buffers.len());
    for (i, buffer) in buffers.iter().enumerate() {
        let data = match buffer.get("uri").and_then(Value::as_str) {
            Some(uri) => fetch(uri).map_err(|e| format!("buffer {i}: {e}"))?,
            None if i == 0 => document.bin.map(<[u8]>::to_vec).unwrap_or_default(),
            None => return Err(format!("buffer {i} has no data")),
        };
        let declared = buffer
            .get("byteLength")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if (data.len() as u64) < declared {
            return Err(format!("buffer {i} is shorter than its byteLength"));
        }
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        starts.push(bin.len() as u64);
        bin.extend_from_slice(&data);
    }
    if let Some(views) = json.get_mut("bufferViews").and_then(Value::as_array_mut) {
        for (i, view) in views.iter_mut().enumerate() {
            let buffer = view
                .get("buffer")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            let start = usize::try_from(buffer)
                .ok()
                .and_then(|b| starts.get(b))
                .ok_or_else(|| format!("bufferView {i} refers to a missing buffer"))?;
            let offset = view.get("byteOffset").and_then(Value::as_u64).unwrap_or(0);
            view["buffer"] = json!(0);
            view["byteOffset"] = json!(start + offset);
        }
    }
    // Embed images that live in files or data URIs as buffer views.
    let image_uris: Vec<(usize, String)> = json
        .get("images")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(i, image)| Some((i, image.get("uri")?.as_str()?.to_owned())))
        .collect();
    for (i, uri) in image_uris {
        let data = match fetch(&uri) {
            Ok(data) => data,
            Err(error) => {
                messages.push(message(
                    MessageSeverity::Warning,
                    format!("image {i} was not embedded: {error}"),
                ));
                continue;
            }
        };
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let view = json!({"buffer": 0, "byteOffset": bin.len(), "byteLength": data.len()});
        bin.extend_from_slice(&data);
        let views = json
            .as_object_mut()
            .ok_or("glTF root is not an object")?
            .entry("bufferViews")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or("bufferViews is not an array")?;
        views.push(view);
        let view_index = views.len() - 1;
        let image = json["images"][i]
            .as_object_mut()
            .ok_or("image is not an object")?;
        image.remove("uri");
        image.insert("mimeType".into(), json!(image_media_type(&uri)));
        image.insert("bufferView".into(), json!(view_index));
    }
    while bin.len() % 4 != 0 {
        bin.push(0);
    }
    if buffers.is_empty() && bin.is_empty() {
        json.as_object_mut()
            .ok_or("glTF root is not an object")?
            .remove("buffers");
    } else {
        json["buffers"] = json!([{ "byteLength": bin.len() }]);
    }
    let mut text = serde_json::to_vec(&json).map_err(|e| e.to_string())?;
    while text.len() % 4 != 0 {
        text.push(b' ');
    }
    let total = 12 + 8 + text.len() + if bin.is_empty() { 0 } else { 8 + bin.len() };
    let total = u32::try_from(total).map_err(|_| "packed model is larger than 4 GiB")?;
    let mut glb = Vec::with_capacity(total as usize);
    glb.extend_from_slice(b"glTF");
    glb.extend_from_slice(&2_u32.to_le_bytes());
    glb.extend_from_slice(&total.to_le_bytes());
    glb.extend_from_slice(&(text.len() as u32).to_le_bytes());
    glb.extend_from_slice(b"JSON");
    glb.extend_from_slice(&text);
    if !bin.is_empty() {
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);
    }
    Ok((glb, messages))
}

/// The model's file name with a `.glb` extension.
fn glb_name(file_name: &str) -> String {
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(stem, _)| stem);
    let stem = if stem.is_empty() { "model" } else { stem };
    format!("{stem}.glb")
}

impl Importer for ImportGltf {
    fn list_importers() -> Vec<ImporterDescriptor> {
        vec![ImporterDescriptor {
            id: "gltf".into(),
            name: "glTF 2.0 model".into(),
            description: "A glTF Viewer clip showing the model, with external files embedded"
                .into(),
            extensions: vec!["glb".into(), "gltf".into()],
            params: vec![
                number_param("duration", "Duration", 0.5, 600.0, 5.0, 0.5),
                number_param("spin", "Spin", -360.0, 360.0, 0.0, 1.0),
            ],
        }]
    }

    fn run_import(
        importer: String,
        source: ImportSource,
        params: Vec<ParamEntry>,
    ) -> Result<ImportOutput, Diagnostic> {
        if importer != "gltf" {
            return Err(diagnostic(
                "invalid-input",
                format!("unknown importer {importer}"),
            ));
        }
        let (glb, mut messages) =
            pack(&source.bytes).map_err(|e| diagnostic("invalid-input", e))?;
        let model = gltf::load(&glb).map_err(|e| diagnostic("invalid-input", e))?;
        if model.triangles.is_empty() {
            messages.push(message(
                MessageSeverity::Warning,
                "the model has no triangles to draw",
            ));
        }
        messages.extend(
            model
                .warnings
                .iter()
                .map(|w| message(MessageSeverity::Warning, w.clone())),
        );
        messages.push(message(
            MessageSeverity::Info,
            format!("{} triangles", model.triangles.len()),
        ));
        let id = blake3::hash(&glb).to_hex().to_string();
        let name = glb_name(&source.file_name);
        let duration = number(&params, "duration", 5.0).clamp(0.5, 600.0);
        let spin = number(&params, "spin", 0.0).clamp(-360.0, 360.0);
        let end = (duration * TICKS_PER_SECOND).round() as i64;
        let commands = json!({
            "version": 1,
            "commands": [
                {"AddAsset": {"id": id, "asset": {"name": name, "media_type": MEDIA_TYPE}}},
                {"AddTrack": {"track": {"id": 1, "name": "3D model", "clips": {}}, "index": 0}},
                {"AddClip": {"track": 1, "clip": {
                    "id": 1,
                    "kind": {"Plugin": {"plugin_id": VIEWER_ID, "params": {}}},
                    "range": {"start": 0, "end": end},
                    "source_offset": 0,
                    "transform": {"x": 0.5, "y": 0.5, "scale_x": 1.0, "scale_y": 1.0,
                                  "rotation": 0.0, "opacity": 1.0},
                    "fit": "stretch",
                    "params": {"model": {"AssetRef": id}, "spin": {"Number": spin}},
                    "animations": []
                }}}
            ]
        });
        Ok(ImportOutput {
            commands: commands.to_string(),
            assets: vec![ImportedAsset {
                id,
                name,
                media_type: MEDIA_TYPE.into(),
                bytes: glb,
            }],
            messages,
        })
    }
}

export!(ImportGltf);
