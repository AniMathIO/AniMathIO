//! Frozen ABI 1.3 fixture: draws every glyph cluster of `text-layout::layout-text`
//! as a filled path, alternating two colours so cluster boundaries are visible.
//! Built once against the 1.3 WIT; see ../README.md. Never rebuilt by tests.

wit_bindgen::generate!({
    path: "../../../../plugin-api/wit",
    world: "text-layout-source-plugin",
});

use animathio::plugin::text_layout::layout_text;
use animathio::plugin::types::*;

struct Glyphs;

fn text_param(params: &[ParamEntry]) -> String {
    params
        .iter()
        .find_map(|entry| match (&*entry.id, &entry.value) {
            ("text", ParamValue::String(text)) => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "Hi!".to_owned())
}

impl Guest for Glyphs {
    fn describe() -> Manifest {
        Manifest {
            name: "glyphs".into(),
            version: "1.0.0".into(),
            description: "Frozen ABI 1.3 fixture: text-layout glyph clusters drawn as fills".into(),
            kinds: vec!["clip-source".into()],
            metadata: vec![],
            params: vec![ParamSpec {
                id: "text".into(),
                label: "Text".into(),
                kind: ParamKind::String(StringParam {
                    default: "Hi!".into(),
                }),
            }],
        }
    }

    fn render_clip(
        params: Vec<ParamEntry>,
        _time_ticks: i64,
        size: Size,
    ) -> Result<Scene, Diagnostic> {
        let lines = layout_text(&text_param(&params), 48.0, size, TextAlignment::Center)?;
        let colors = [
            Color {
                r: 240,
                g: 80,
                b: 60,
                a: 255,
            },
            Color {
                r: 60,
                g: 140,
                b: 240,
                a: 255,
            },
        ];
        let mut elements = Vec::new();
        for (index, cluster) in lines.iter().flat_map(|line| &line.clusters).enumerate() {
            for path in &cluster.outline {
                elements.push(DrawCommand::FillPath((path.clone(), colors[index % 2])));
            }
        }
        Ok(Scene {
            coordinate_space: CoordinateSpace::Canvas,
            elements,
        })
    }
}

export!(Glyphs);
