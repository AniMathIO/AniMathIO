//! The optional `objects` list: several objects sharing one clip's depth buffer.
//!
//! `objects` is a string parameter holding a JSON array; each entry carries the same
//! per-object parameters as the flat schema (`object`, `size`, `center_x`, `color`, ...),
//! with the same defaults. Numbers may be given as expressions of `t` (seconds) and the
//! controls `k1` to `k4`, like the range and vector parameters. An absent or empty
//! `objects` keeps the single-object parameters, so projects saved before the list existed
//! render unchanged.

use crate::expr::{self, Expr, Vars};
use crate::raster::{vec3, Rgba, Vec3};
use crate::{
    fail, parse_hex_color, parse_range, rgba, Color, Diagnostic, NumberField, ParamValue, Params,
    COLOR, COLOR2, OBJECTS, OBJECT_NUMBERS,
};

/// Most objects one `objects` list may hold.
pub(crate) const MAX_OBJECTS: usize = 16;
/// Longest accepted `objects` JSON, in bytes.
const MAX_LEN: usize = 65_536;
/// Deepest JSON nesting accepted (an array of flat objects needs 2), so hostile input
/// cannot exhaust the stack.
const MAX_DEPTH: usize = 8;

/// One object's resolved parameters, from the `objects` list or the flat schema.
pub(crate) struct ObjectSpec {
    pub kind: &'static str,
    pub center: Vec3,
    pub size: f32,
    pub height: f32,
    pub tube: f32,
    /// Fill colour with the opacity folded in; `color2` equals `color` without
    /// the checkerboard.
    pub color: Rgba,
    pub color2: Rgba,
    pub opacity: f32,
    pub resolution: usize,
    pub mesh: bool,
    /// Per-object Euler rotation in degrees `[rotate_x, rotate_y, rotate_z]`, applied X then Y then Z.
    pub rotate: [f32; 3],
    /// The parsed `x_expr`, `y_expr`, `z_expr` for `object = parametric`.
    pub exprs: Option<[Expr; 3]>,
    pub u_range: [f64; 2],
    pub v_range: [f64; 2],
}

/// The objects of one clip. An absent or empty list means "use the flat parameters".
pub(crate) fn parse_objects(params: &Params, vars: Vars) -> Result<Vec<ObjectSpec>, Diagnostic> {
    let text = match params.get("objects") {
        Some(ParamValue::String(s)) | Some(ParamValue::EnumChoice(s)) => s.trim(),
        _ => "",
    };
    if text.is_empty() {
        return Ok(Vec::new());
    }
    if text.len() > MAX_LEN {
        return Err(fail(
            "limit-exceeded",
            format!("objects: at most {MAX_LEN} bytes of JSON"),
        ));
    }
    let json = Json::parse(text).map_err(|e| fail("invalid-input", format!("objects: {e}")))?;
    let Json::Arr(items) = json else {
        return Err(fail(
            "invalid-input",
            "objects: expected a JSON array of objects".into(),
        ));
    };
    if items.len() > MAX_OBJECTS {
        return Err(fail(
            "limit-exceeded",
            format!("objects: at most {MAX_OBJECTS} objects"),
        ));
    }
    items
        .iter()
        .enumerate()
        .map(|(i, item)| spec(item, vars, i))
        .collect()
}

/// One `objects[i]` entry: every field is optional and defaults like the flat schema.
fn spec(json: &Json, vars: Vars, i: usize) -> Result<ObjectSpec, Diagnostic> {
    let Json::Obj(_) = json else {
        return Err(fail(
            "invalid-input",
            format!("objects[{i}]: expected a JSON object"),
        ));
    };
    let id = |field: &str| format!("objects[{i}].{field}");
    let field = |key: &str| {
        OBJECT_NUMBERS
            .iter()
            .find(|f| f.id == key)
            .expect("known object number")
    };
    let name = string_field(json, "object", "sphere");
    let kind = OBJECTS
        .iter()
        .copied()
        .find(|o| *o == name)
        .ok_or_else(|| {
            fail(
                "invalid-input",
                format!("{}: unknown `{name}`", id("object")),
            )
        })?;
    let center = vec3(
        number_field(json, field("center_x"), vars, &id("center_x"))?,
        number_field(json, field("center_y"), vars, &id("center_y"))?,
        number_field(json, field("center_z"), vars, &id("center_z"))?,
    );
    let opacity = number_field(json, field("opacity"), vars, &id("opacity"))?;
    let color = rgba(color_field(json, "color", COLOR, &id("color"))?, opacity);
    let color2 = if bool_field(json, "checkerboard", true) {
        rgba(color_field(json, "color2", COLOR2, &id("color2"))?, opacity)
    } else {
        color
    };
    let (exprs, u_range, v_range) = if kind == "parametric" {
        let parse_expr = |key: &str, default: &str| -> Result<Expr, Diagnostic> {
            expr::parse(string_field(json, key, default), &vars.k)
                .map_err(|e| fail("invalid-input", format!("{}: {e}", id(key))))
        };
        let exprs = [
            parse_expr("x_expr", "u")?,
            parse_expr("y_expr", "v")?,
            parse_expr("z_expr", "0.5 sin(u) cos(v)")?,
        ];
        let u_range = parse_range(string_field(json, "u_range", "-3, 3"), vars, &id("u_range"))?;
        let v_range = parse_range(string_field(json, "v_range", "-3, 3"), vars, &id("v_range"))?;
        (
            Some(exprs),
            [u_range[0], u_range[1]],
            [v_range[0], v_range[1]],
        )
    } else {
        (None, [0.0; 2], [0.0; 2])
    };
    let resolution =
        number_field(json, field("resolution"), vars, &id("resolution"))?.round() as usize;
    let rotate = [
        number_field(json, field("rotate_x"), vars, &id("rotate_x"))?,
        number_field(json, field("rotate_y"), vars, &id("rotate_y"))?,
        number_field(json, field("rotate_z"), vars, &id("rotate_z"))?,
    ];
    Ok(ObjectSpec {
        kind,
        center,
        size: number_field(json, field("size"), vars, &id("size"))?,
        height: number_field(json, field("height"), vars, &id("height"))?,
        tube: number_field(json, field("tube_radius"), vars, &id("tube_radius"))?,
        color,
        color2,
        opacity,
        resolution,
        mesh: bool_field(json, "mesh", true),
        rotate,
        exprs,
        u_range,
        v_range,
    })
}

/// A number parameter: a JSON number, or a string expression of `t` and the controls,
/// clamped to the schema range like the flat parameter would be.
fn number_field(json: &Json, field: &NumberField, vars: Vars, id: &str) -> Result<f32, Diagnostic> {
    let value = match json.get(field.id) {
        None | Some(Json::Null) => field.default,
        Some(Json::Num(n)) => *n,
        Some(Json::Str(text)) => expr::parse(text, &vars.k)
            .map_err(|e| fail("invalid-input", format!("{id}: {e}")))?
            .eval(0.0, 0.0, vars.t),
        Some(_) => field.default,
    };
    if !value.is_finite() {
        return Err(fail(
            "invalid-input",
            format!("{id}: expected a finite number"),
        ));
    }
    Ok(value.clamp(field.min, field.max) as f32)
}

/// `[r, g, b, a]` bytes or a `#rrggbb[aa]` string; anything else is a clean diagnostic.
fn color_field(json: &Json, key: &str, default: Color, id: &str) -> Result<Color, Diagnostic> {
    match json.get(key) {
        None | Some(Json::Null) => Ok(default),
        Some(Json::Arr(items)) if items.len() == 4 => {
            // A channel is a non-negative number, rounded and clamped to 255 like the
            // flat parameters; anything else is the same diagnostic as a bad colour.
            let channel = |v: &Json| -> Result<u8, Diagnostic> {
                match v {
                    Json::Num(n) if *n >= 0.0 => Ok(n.round().min(255.0) as u8),
                    _ => Err(fail(
                        "invalid-input",
                        format!("{id}: expected `[r, g, b, a]` or `#rrggbb`"),
                    )),
                }
            };
            Ok(Color {
                r: channel(&items[0])?,
                g: channel(&items[1])?,
                b: channel(&items[2])?,
                a: channel(&items[3])?,
            })
        }
        Some(Json::Str(hex)) => parse_hex_color(hex)
            .ok_or_else(|| fail("invalid-input", format!("{id}: bad colour `{hex}`"))),
        Some(_) => Err(fail(
            "invalid-input",
            format!("{id}: expected `[r, g, b, a]` or `#rrggbb`"),
        )),
    }
}

fn bool_field(json: &Json, key: &str, default: bool) -> bool {
    match json.get(key) {
        Some(Json::Bool(v)) => *v,
        _ => default,
    }
}

fn string_field<'a>(json: &'a Json, key: &str, default: &'a str) -> &'a str {
    match json.get(key) {
        Some(Json::Str(s)) => s,
        _ => default,
    }
}

// ---------------------------------------------------------------------------
// A small JSON subset parser (no dependencies inside the sandbox)

/// The JSON values the `objects` list may contain.
#[derive(Debug, PartialEq)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn parse(text: &str) -> Result<Json, String> {
        let mut parser = Parser { src: text, pos: 0 };
        parser.skip_ws();
        let value = parser.value(0)?;
        parser.skip_ws();
        if parser.pos != parser.src.len() {
            return Err(parser.err("trailing characters"));
        }
        Ok(value)
    }

    /// The value of `key` (the last one wins, as serde_json stores duplicate keys).
    fn get(&self, key: &str) -> Option<&Json> {
        let Json::Obj(entries) = self else {
            return None;
        };
        entries.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

impl Parser<'_> {
    fn err(&self, expected: &str) -> String {
        format!("{} at byte {}", expected, self.pos)
    }

    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > MAX_DEPTH {
            return Err(self.err("nesting is too deep"));
        }
        match self.peek() {
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => self.string().map(Json::Str),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'n') => self.literal("null", Json::Null),
            Some(b'-') | Some(b'0'..=b'9') => self.number(),
            _ => Err(self.err("a JSON value")),
        }
    }

    fn literal(&mut self, text: &str, value: Json) -> Result<Json, String> {
        if self.src.as_bytes()[self.pos..].starts_with(text.as_bytes()) {
            self.pos += text.len();
            Ok(value)
        } else {
            Err(self.err(text))
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, String> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Arr(items));
        }
        loop {
            self.skip_ws();
            items.push(self.value(depth + 1)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Arr(items));
                }
                _ => return Err(self.err("',' or ']'")),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, String> {
        self.pos += 1;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Obj(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("a string key"));
            }
            let key = self.string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err("':'"));
            }
            self.pos += 1;
            self.skip_ws();
            let value = self.value(depth + 1)?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Obj(entries));
                }
                _ => return Err(self.err("',' or '}'")),
            }
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.pos += 1; // the opening quote
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(b) = self.peek() else {
                return Err(self.err("the closing quote"));
            };
            self.pos += 1;
            match b {
                b'"' => {
                    return String::from_utf8(out).map_err(|_| self.err("valid UTF-8 in string"))
                }
                b'\\' => {
                    let Some(escape) = self.peek() else {
                        return Err(self.err("an escaped character"));
                    };
                    self.pos += 1;
                    match escape {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let c = self.unicode_escape()?;
                            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                        }
                        _ => return Err(self.err("a valid escape")),
                    }
                }
                0x00..=0x1f => return Err(self.err("no control characters in string")),
                _ => out.push(b),
            }
        }
    }

    fn unicode_escape(&mut self) -> Result<char, String> {
        let first = self.hex4()?;
        if !(0xD800..0xE000).contains(&u32::from(first)) {
            return char::from_u32(u32::from(first)).ok_or_else(|| self.err("a valid \\u escape"));
        }
        if !(0xD800..0xDC00).contains(&u32::from(first)) {
            return Err(self.err("no lone surrogate in \\u escape"));
        }
        if self.peek() != Some(b'\\') {
            return Err(self.err("a low surrogate"));
        }
        self.pos += 1;
        if self.peek() != Some(b'u') {
            return Err(self.err("a low surrogate"));
        }
        self.pos += 1;
        let second = self.hex4()?;
        if !(0xDC00..0xE000).contains(&u32::from(second)) {
            return Err(self.err("a low surrogate"));
        }
        let combined = 0x10000 + ((u32::from(first) - 0xD800) << 10) + (u32::from(second) - 0xDC00);
        char::from_u32(combined).ok_or_else(|| self.err("a valid surrogate pair"))
    }

    fn hex4(&mut self) -> Result<u16, String> {
        let mut value: u16 = 0;
        for _ in 0..4 {
            let Some(b) = self.peek() else {
                return Err(self.err("four hex digits"));
            };
            let Some(digit) = (b as char).to_digit(16) else {
                return Err(self.err("four hex digits"));
            };
            self.pos += 1;
            value = value * 16 + u16::try_from(digit).expect("hex digit");
        }
        Ok(value)
    }

    /// Strict JSON numbers: no leading `+`, no leading zeros, a digit on both sides
    /// of the decimal point. Evaluated with `str::parse`, so rounding matches Rust.
    fn number(&mut self) -> Result<Json, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err("a number")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("a digit after the decimal point"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("an exponent digit"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let text = &self.src[start..self.pos];
        let value: f64 = text.parse().map_err(|_| self.err("a finite number"))?;
        if !value.is_finite() {
            return Err(self.err("a finite number"));
        }
        Ok(Json::Num(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str, t: f64) -> Result<Vec<ObjectSpec>, Diagnostic> {
        let entries = [crate::ParamEntry {
            id: "objects".into(),
            value: ParamValue::String(text.into()),
        }];
        parse_objects(&Params(&entries), Vars { t, k: [0.0; 4] })
    }

    fn one(text: &str) -> ObjectSpec {
        parse(text, 0.0).expect("parses").remove(0)
    }

    fn error(text: &str) -> Diagnostic {
        match parse(text, 0.0) {
            Ok(specs) => panic!("unexpectedly parsed {} objects", specs.len()),
            Err(d) => d,
        }
    }

    #[test]
    fn empty_and_whitespace_keep_the_single_object_params() {
        assert!(parse("", 0.0).unwrap().is_empty());
        assert!(parse("   \n\t ", 0.0).unwrap().is_empty());
    }

    #[test]
    fn defaults_match_the_flat_schema() {
        let spec = one("[{}]");
        assert_eq!(spec.kind, "sphere");
        assert_eq!(spec.center, vec3(0.0, 0.0, 0.0));
        assert_eq!(spec.size, 1.0);
        assert_eq!(spec.height, 2.0);
        assert_eq!(spec.tube, 0.35);
        assert_eq!(spec.opacity, 1.0);
        assert_eq!(spec.resolution, 24);
        assert!(spec.mesh);
        assert_eq!(spec.rotate, [0.0, 0.0, 0.0]);
        assert!(spec.exprs.is_none());
        let first = rgba(COLOR, 1.0);
        assert_eq!(spec.color, first);
        assert_eq!(spec.color2, rgba(COLOR2, 1.0));
    }

    #[test]
    fn fields_colours_and_checks_parse() {
        let spec = one(r#"[{ "object": "torus", "size": 2, "tube_radius": 0.6,
                 "color": [252, 98, 85, 255], "checkerboard": false,
                 "mesh": false, "resolution": 48 }]"#);
        assert_eq!(spec.kind, "torus");
        assert_eq!(spec.size, 2.0);
        assert_eq!(spec.tube, 0.6);
        assert_eq!(
            spec.color,
            Rgba {
                r: 252.0 / 255.0,
                g: 98.0 / 255.0,
                b: 85.0 / 255.0,
                a: 1.0
            }
        );
        // Without the checkerboard both colours are the first one.
        assert_eq!(spec.color2, spec.color);
        assert!(!spec.mesh);
        assert_eq!(spec.resolution, 48);
    }

    #[test]
    fn numbers_may_be_expressions_of_t() {
        let spec = parse(
            r#"[{ "size": "1 + t", "center_z": "2 sin(pi / 2)", "opacity": "t / 10",
                 "rotate_x": "15 * t", "rotate_y": 30, "rotate_z": "45 * t" }]"#,
            2.0,
        )
        .expect("parses")
        .remove(0);
        assert_eq!(spec.size, 3.0);
        assert_eq!(spec.center, vec3(0.0, 0.0, 2.0));
        assert_eq!(spec.opacity, 0.2);
        assert_eq!(spec.rotate, [30.0, 30.0, 90.0]);
    }

    #[test]
    fn numbers_and_expressions_read_the_controls() {
        let entries = [crate::ParamEntry {
            id: "objects".into(),
            value: ParamValue::String(
                r#"[{ "object": "parametric", "center_x": "k1", "size": "1 + k2",
                     "z_expr": "k3 u", "u_range": "0, k4" }]"#
                    .into(),
            ),
        }];
        let vars = Vars {
            t: 0.0,
            k: [-2.0, 0.5, 3.0, 6.0],
        };
        let spec = parse_objects(&Params(&entries), vars)
            .expect("parses")
            .remove(0);
        assert_eq!(spec.center, vec3(-2.0, 0.0, 0.0));
        assert_eq!(spec.size, 1.5);
        let [_, _, z] = spec.exprs.as_ref().expect("parametric");
        assert_eq!(z.eval(2.0, 0.0, 0.0), 6.0);
        assert_eq!(spec.u_range, [0.0, 6.0]);
    }

    #[test]
    fn values_are_clamped_like_the_flat_parameters() {
        let spec = one(
            r#"[{ "size": 500, "opacity": -1, "resolution": 24.7, "rotate_x": 5000, "rotate_z": -5000 }]"#,
        );
        assert_eq!(spec.size, 100.0);
        assert_eq!(spec.opacity, 0.0);
        assert_eq!(spec.resolution, 25);
        assert_eq!(spec.rotate, [3600.0, 0.0, -3600.0]);
    }

    #[test]
    fn parametric_entries_parse_their_expressions_and_ranges() {
        let spec = one(
            r#"[{ "object": "parametric", "x_expr": "cos(u)", "z_expr": "0.5 sin(t + v)",
                 "u_range": "0, 2pi", "v_range": "-1, 1, 0.5" }]"#,
        );
        let [x, y, z] = spec.exprs.as_ref().expect("parametric");
        assert_eq!(x.eval(0.0, 0.0, 0.0), 1.0);
        assert_eq!(y.eval(0.5, 0.0, 0.0), 0.0);
        assert!((z.eval(0.0, 1.0, 0.5) - 0.5 * 1.5_f64.sin()).abs() < 1e-12);
        assert_eq!(spec.u_range, [0.0, (2.0 * std::f64::consts::PI)]);
        assert_eq!(spec.v_range, [-1.0, 1.0]);
    }

    #[test]
    fn malformed_json_is_a_diagnostic() {
        for text in [
            "42",
            "\"torus\"",
            "{",
            "[",
            "[{",
            "[1]",
            "[[]]]",
            "[] trailing",
        ] {
            let d = error(text);
            assert_eq!(d.code, "invalid-input", "{text}: {}", d.message);
            assert!(d.message.starts_with("objects"), "{text}: {}", d.message);
        }
    }

    #[test]
    fn field_errors_name_the_object_and_field() {
        let d = error(r#"[{ "object": "wedge" }]"#);
        assert!(
            d.message.contains("objects[0].object") && d.message.contains("wedge"),
            "{}",
            d.message
        );
        let d = error(r#"[{ "size": "1 +" }]"#);
        assert!(d.message.contains("objects[0].size"), "{}", d.message);
        let d = error(r#"[{ "rotate_z": "1 +" }]"#);
        assert!(d.message.contains("objects[0].rotate_z"), "{}", d.message);
        let d = error(r##"[{ "color": "#zz0000" }]"##);
        assert!(d.message.contains("objects[0].color"), "{}", d.message);
        let d = error(r#"[{ "color": [1, 2] }]"#);
        assert!(d.message.contains("objects[0].color"), "{}", d.message);
        let d = error(r#"[{}, { "object": "parametric", "z_expr": "sin(u" }]"#);
        assert!(d.message.contains("objects[1].z_expr"), "{}", d.message);
        let d = error(r#"[{ "object": "parametric", "u_range": "1" }]"#);
        assert!(d.message.contains("objects[0].u_range"), "{}", d.message);
        // Wrong-typed values fall back to the default instead of failing.
        assert_eq!(one(r#"[{ "size": [1, 2, 3] }]"#).size, 1.0);
    }

    #[test]
    fn colour_channels_must_be_numbers() {
        // A non-number or negative channel is the same diagnostic as a bad colour.
        for (text, field) in [
            (r#"[{ "color": [1, 2, 3, "x"] }]"#, "color"),
            (r#"[{ "color": [1, 2, 3, null] }]"#, "color"),
            (r#"[{ "color": [1, -2, 3, 4] }]"#, "color"),
            (r#"[{ "color2": [true, false, true, true] }]"#, "color2"),
        ] {
            let d = error(text);
            assert_eq!(d.code, "invalid-input", "{text}: {}", d.message);
            assert!(
                d.message.contains(&format!("objects[0].{field}")),
                "{text}: {}",
                d.message
            );
        }
        // High channels still clamp like the flat parameters instead of failing.
        let spec = one(r#"[{ "color": [300, 98, 85, 255] }]"#);
        assert_eq!(
            spec.color,
            Rgba {
                r: 1.0,
                g: 98.0 / 255.0,
                b: 85.0 / 255.0,
                a: 1.0
            }
        );
    }

    #[test]
    fn the_list_is_capped() {
        let list = format!("[{}]", vec!["{}"; MAX_OBJECTS + 1].join(","));
        let d = error(&list);
        assert_eq!(d.code, "limit-exceeded");
        let d = error(&format!("[{}]", vec!["\"x\""; 3].join(",")));
        assert!(d.message.contains("objects[0]"), "{}", d.message);
    }

    #[test]
    fn the_list_is_capped_at_64_kib_of_json() {
        // Exactly 64 KiB still parses; the padding is whitespace inside the array.
        let exact = format!("[{}{}]", " ".repeat(MAX_LEN - 4), "{}");
        assert_eq!(exact.len(), MAX_LEN);
        assert!(parse(&exact, 0.0).is_ok());
        // One byte more is a limit-exceeded diagnostic.
        let d = error(&format!("[{}{}]", " ".repeat(MAX_LEN - 3), "{}"));
        assert_eq!(d.code, "limit-exceeded", "{}", d.message);
        assert!(d.message.contains(&MAX_LEN.to_string()), "{}", d.message);
    }

    #[test]
    fn json_value_basics() {
        let value = Json::parse(
            r#"{ "a": [1, -2.5, 1e2], "b": "x\n\u00e9\ud83d\ude00", "c": true, "d": null }"#,
        )
        .expect("parses");
        assert_eq!(
            value.get("a"),
            Some(&Json::Arr(vec![
                Json::Num(1.0),
                Json::Num(-2.5),
                Json::Num(100.0)
            ]))
        );
        assert_eq!(value.get("b"), Some(&Json::Str("x\né😀".into())));
        assert_eq!(value.get("c"), Some(&Json::Bool(true)));
        assert_eq!(value.get("d"), Some(&Json::Null));
        assert_eq!(value.get("missing"), None);
        assert_eq!(Json::parse("  []  ").unwrap(), Json::Arr(Vec::new()));
        for bad in [
            "",
            "+1",
            "01",
            "1.",
            ".5",
            "1e",
            "--1",
            "{\"a\":}",
            "[1,]",
            "\"\\q\"",
            "\"\\ud83d\"",
            "[[[[[[[[[1]]]]]]]]]",
            "[1] x",
            "tru",
            "nul",
        ] {
            assert!(Json::parse(bad).is_err(), "{bad} should not parse");
        }
        // A lone high surrogate is rejected; the pair encodes an emoji.
        assert!(Json::parse(r#"["\ud800"]"#).is_err());
        assert!(Json::parse(r#"["\udc00\ud800"]"#).is_err());
        assert!(Json::parse(r#"["\ud83d\ude00"]"#).is_ok());
    }
}
