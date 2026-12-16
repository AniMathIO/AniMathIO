//! Evaluation of the small expression fragments Manim scripts use for
//! positioning, colouring and timing (numbers, vectors, colours, string literals).

use crate::Rgba;
use crate::pyparse::Node;

/// A resolved expression value, kept deliberately small.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    /// String literal (quotes and raw-string prefixes stripped).
    Str(String),
    /// Numeric literal or numeric-constant expression.
    Num(f64),
    /// Two-component vector (Manim z is ignored for 2D scenes).
    Vec2 { x: f64, y: f64 },
    /// Three-component vector (3D mobjects keep the z component).
    Vec3 { x: f64, y: f64, z: f64 },
    /// Resolved colour.
    Color(Rgba),
    /// Unresolved identifier (e.g. a mobject variable name).
    Ident(String),
    /// Python `None`.
    PythonNone,
    /// Anything the importer does not interpret.
    Unknown,
}

/// Evaluate an expression node to a [`Value`].
pub(crate) fn eval(node: &Node<'_>, source: &str) -> Value {
    eval_at_depth(node, source, 0)
}

fn eval_at_depth(node: &Node<'_>, source: &str, depth: usize) -> Value {
    if depth > 64 {
        return Value::Unknown;
    }
    match node.kind() {
        "string" => Value::Str(unquote(node, source)),
        "concatenated_string" => {
            let mut joined = String::new();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                joined.push_str(&unquote(&child, source));
            }
            Value::Str(joined)
        }
        "integer" | "float" => number_literal(node, source).map_or(Value::Unknown, Value::Num),
        "identifier" => eval_identifier(node, source),
        "list" | "tuple" => eval_sequence(node, source, depth),
        "parenthesized_expression" => node.named_child(0).map_or(Value::Unknown, |inner| {
            eval_at_depth(&inner, source, depth + 1)
        }),
        "unary_operator" => eval_unary(node, source, depth),
        "binary_operator" => eval_binary(node, source, depth),
        "call" => eval_call(node, source, depth),
        "attribute" => eval_attribute(node, source),
        "none" => Value::PythonNone,
        _ => Value::Unknown,
    }
}

/// Extract a number, if the value is one.
pub(crate) fn as_number(value: &Value) -> Option<f64> {
    match value {
        Value::Num(n) => Some(*n),
        _ => None,
    }
}

/// Extract a 2D vector, if the value is one (the z component is dropped).
pub(crate) fn as_vector(value: &Value) -> Option<(f64, f64)> {
    match value {
        Value::Vec2 { x, y } | Value::Vec3 { x, y, .. } => Some((*x, *y)),
        _ => None,
    }
}

/// Extract a 3D vector, if the value is one (2D vectors get z = 0).
pub(crate) fn as_vector3(value: &Value) -> Option<(f64, f64, f64)> {
    match value {
        Value::Vec2 { x, y } => Some((*x, *y, 0.0)),
        Value::Vec3 { x, y, z } => Some((*x, *y, *z)),
        _ => None,
    }
}

/// Extract a string, if the value is one.
pub(crate) fn as_string(value: &Value) -> Option<&str> {
    match value {
        Value::Str(s) => Some(s),
        _ => None,
    }
}

/// Extract an identifier, if the value is one.
pub(crate) fn as_ident(value: &Value) -> Option<&str> {
    match value {
        Value::Ident(s) => Some(s),
        _ => None,
    }
}

/// Resolve a colour from a name, hex string or colour value.
pub(crate) fn as_color(value: &Value) -> Option<Rgba> {
    match value {
        Value::Color(c) => Some(*c),
        Value::Str(s) => parse_hex_color(s),
        Value::Ident(name) => manim_color(name),
        _ => None,
    }
}

/// Resolve a Manim colour constant (e.g. `BLUE`) to its RGBA value.
pub(crate) fn manim_color(name: &str) -> Option<Rgba> {
    let hex = match name.to_ascii_uppercase().as_str() {
        "WHITE" => "#FFFFFF",
        "BLACK" => "#000000",
        "GRAY" | "GREY" | "GRAY_C" | "GREY_C" => "#888888",
        "LIGHT_GRAY" | "LIGHT_GREY" | "GRAY_B" | "GREY_B" => "#BBBBBB",
        "DARK_GRAY" | "DARK_GREY" | "GRAY_D" | "GREY_D" => "#444444",
        "RED" | "RED_C" => "#FC6255",
        "GREEN" | "GREEN_C" => "#83C167",
        "BLUE" | "BLUE_C" => "#58C4DD",
        "YELLOW" | "YELLOW_C" => "#FFFF00",
        "ORANGE" => "#FF862F",
        "PURPLE" | "PURPLE_C" => "#9A72AC",
        "PINK" => "#D147BD",
        "TEAL" | "TEAL_C" => "#5CD0B3",
        "GOLD" => "#C7A52C",
        "MAROON" => "#B03060",
        "SILVER" => "#C0C0C0",
        "BROWN" => "#A52A2A",
        // Manim's shades. `_C` is listed with the bare name above where they agree.
        "BLUE_A" => "#C7E9F1",
        "BLUE_B" => "#9CDCEB",
        "BLUE_D" => "#29ABCA",
        "BLUE_E" | "DARK_BLUE" => "#236B8E",
        "TEAL_A" => "#ACEAD7",
        "TEAL_B" => "#76DDC0",
        "TEAL_D" => "#55C1A7",
        "TEAL_E" => "#49A88F",
        "GREEN_A" => "#C9E2AE",
        "GREEN_B" => "#A6CF8C",
        "GREEN_D" => "#77B05D",
        "GREEN_E" => "#699C52",
        "YELLOW_A" => "#FFF1B6",
        "YELLOW_B" => "#FFEA94",
        "YELLOW_D" => "#F4D345",
        "YELLOW_E" => "#E8C11C",
        "GOLD_A" => "#F7C797",
        "GOLD_B" => "#F9B775",
        "GOLD_C" => "#F0AC5F",
        "GOLD_D" => "#E1A158",
        "GOLD_E" => "#C78D46",
        "RED_A" => "#F7A1A3",
        "RED_B" => "#FF8080",
        "RED_D" => "#E65A4C",
        "RED_E" => "#CF5044",
        "MAROON_A" => "#ECABC1",
        "MAROON_B" => "#EC92AB",
        "MAROON_C" => "#C55F73",
        "MAROON_D" => "#A24D61",
        "MAROON_E" => "#94424F",
        "PURPLE_A" => "#CAA3E8",
        "PURPLE_B" => "#B189C6",
        "PURPLE_D" => "#715582",
        "PURPLE_E" => "#644172",
        "GRAY_A" | "GREY_A" => "#DDDDDD",
        "GRAY_E" | "GREY_E" => "#222222",
        _ => return None,
    };
    parse_hex_color(hex)
}

/// Parse `#RGB`, `#RGBA`, `#RRGGBB` or `#RRGGBBAA` into an RGBA colour.
pub(crate) fn parse_hex_color(value: &str) -> Option<Rgba> {
    let hex = value.trim();
    let hex = hex.strip_prefix('#').unwrap_or(hex);
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |range: std::ops::Range<usize>| u8::from_str_radix(&hex[range], 16).ok();
    match hex.len() {
        3 => Some([byte(0..1)? * 17, byte(1..2)? * 17, byte(2..3)? * 17, 255]),
        4 => Some([
            byte(0..1)? * 17,
            byte(1..2)? * 17,
            byte(2..3)? * 17,
            byte(3..4)? * 17,
        ]),
        6 => Some([byte(0..2)?, byte(2..4)?, byte(4..6)?, 255]),
        8 => Some([byte(0..2)?, byte(2..4)?, byte(4..6)?, byte(6..8)?]),
        _ => None,
    }
}

/// Source text of a node.
pub(crate) fn text_of(node: &Node<'_>, source: &str) -> String {
    node.utf8_text(source.as_bytes())
        .map_or_default(str::to_owned)
}

/// Strip a Python string literal's quotes and (raw/unicode/bytes) prefix.
/// Escape processing is intentionally skipped: Manim LaTeX sources are raw
/// strings, and this matches the v1 translator's behaviour.
pub(crate) fn unquote(node: &Node<'_>, source: &str) -> String {
    unquote_str(&text_of(node, source))
}

/// String-only variant of [`unquote`], shared with concatenated literals.
pub(crate) fn unquote_str(raw: &str) -> String {
    let s = raw.trim();
    let s = strip_prefixes(s);
    if s.len() >= 6 && s.starts_with("'''") && s.ends_with("'''") {
        return s[3..s.len() - 3].to_owned();
    }
    if s.len() >= 6 && s.starts_with("\"\"\"") && s.ends_with("\"\"\"") {
        return s[3..s.len() - 3].to_owned();
    }
    let bytes = s.as_bytes();
    if s.len() >= 2
        && ((bytes[0] == b'\'' && bytes[s.len() - 1] == b'\'')
            || (bytes[0] == b'"' && bytes[s.len() - 1] == b'"'))
    {
        s[1..s.len() - 1].to_owned()
    } else {
        s.to_owned()
    }
}

fn strip_prefixes(s: &str) -> &str {
    let mut rest = s;
    while rest
        .chars()
        .next()
        .is_some_and(|c| matches!(c, 'r' | 'R' | 'u' | 'U' | 'b' | 'B' | 'f' | 'F'))
        && rest.len() > 1
    {
        rest = &rest[1..];
    }
    rest
}

fn number_literal(node: &Node<'_>, source: &str) -> Option<f64> {
    let text = text_of(node, source);
    let clean: String = text.chars().filter(|c| *c != '_').collect();
    clean.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn eval_identifier(node: &Node<'_>, source: &str) -> Value {
    let name = text_of(node, source);
    if let Some(n) = numeric_constant(&name) {
        return Value::Num(n);
    }
    if let Some((x, y, z)) = direction(&name) {
        // Only the z-only directions carry depth; everything else stays 2D.
        return if z == 0.0 {
            Value::Vec2 { x, y }
        } else {
            Value::Vec3 { x, y, z }
        };
    }
    if let Some(c) = manim_color(&name) {
        return Value::Color(c);
    }
    Value::Ident(name)
}

fn numeric_constant(name: &str) -> Option<f64> {
    match name {
        "PI" => Some(std::f64::consts::PI),
        "TAU" => Some(std::f64::consts::TAU),
        "DEGREES" => Some(std::f64::consts::PI / 180.0),
        "E" => Some(std::f64::consts::E),
        _ => None,
    }
}

fn direction(name: &str) -> Option<(f64, f64, f64)> {
    match name {
        "UP" => Some((0.0, 1.0, 0.0)),
        "DOWN" => Some((0.0, -1.0, 0.0)),
        "LEFT" => Some((-1.0, 0.0, 0.0)),
        "RIGHT" => Some((1.0, 0.0, 0.0)),
        // ORIGIN has no effect; the z-only directions keep their z component
        // so 3D mobjects can shift in depth.
        "ORIGIN" => Some((0.0, 0.0, 0.0)),
        "OUT" => Some((0.0, 0.0, 1.0)),
        "IN" => Some((0.0, 0.0, -1.0)),
        "UL" => Some((-1.0, 1.0, 0.0)),
        "UR" => Some((1.0, 1.0, 0.0)),
        "DL" => Some((-1.0, -1.0, 0.0)),
        "DR" => Some((1.0, -1.0, 0.0)),
        _ => None,
    }
}

fn eval_sequence(node: &Node<'_>, source: &str, depth: usize) -> Value {
    let mut nums = Vec::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match eval_at_depth(&child, source, depth + 1) {
            Value::Num(n) => nums.push(n),
            _ => return Value::Unknown,
        }
    }
    match nums.as_slice() {
        [] => Value::Unknown,
        [x] => Value::Vec2 { x: *x, y: 0.0 },
        [x, y] => Value::Vec2 { x: *x, y: *y },
        // Three and more components keep the first three: 3D vectors.
        [x, y, z, ..] => Value::Vec3 {
            x: *x,
            y: *y,
            z: *z,
        },
    }
}

fn eval_unary(node: &Node<'_>, source: &str, depth: usize) -> Value {
    let op = operator_text(node, source);
    let argument = node.child_by_field_name("argument");
    let (Some(op), Some(argument)) = (op, argument) else {
        return Value::Unknown;
    };
    match (op.as_str(), eval_at_depth(&argument, source, depth + 1)) {
        ("-", Value::Num(n)) => Value::Num(-n),
        ("-", Value::Vec2 { x, y }) => Value::Vec2 { x: -x, y: -y },
        ("-", Value::Vec3 { x, y, z }) => Value::Vec3 {
            x: -x,
            y: -y,
            z: -z,
        },
        ("+", value) => value,
        _ => Value::Unknown,
    }
}

fn eval_binary(node: &Node<'_>, source: &str, depth: usize) -> Value {
    let op = operator_text(node, source);
    let left = node.child_by_field_name("left");
    let right = node.child_by_field_name("right");
    let (Some(op), Some(left), Some(right)) = (op, left, right) else {
        return Value::Unknown;
    };
    apply_binary(
        &op,
        &eval_at_depth(&left, source, depth + 1),
        &eval_at_depth(&right, source, depth + 1),
    )
}

fn apply_binary(op: &str, left: &Value, right: &Value) -> Value {
    reject_non_finite(binary_arithmetic(op, left, right))
}

/// Finite inputs can still overflow (`1e308 * 10`) or divide by zero
/// (`1 / 0`), and the `inf`/`NaN` result would leak into clip parameters and
/// timings that cannot hold it (and that JSON cannot round-trip). Such a
/// result degrades the whole expression to `Unknown`, which callers report
/// like any other unsupported value.
fn reject_non_finite(value: Value) -> Value {
    match value {
        Value::Num(n) if !n.is_finite() => Value::Unknown,
        Value::Vec2 { x, y } if !x.is_finite() || !y.is_finite() => Value::Unknown,
        Value::Vec3 { x, y, z } if !x.is_finite() || !y.is_finite() || !z.is_finite() => {
            Value::Unknown
        }
        _ => value,
    }
}

fn binary_arithmetic(op: &str, left: &Value, right: &Value) -> Value {
    use Value::{Num, Vec2, Vec3};
    match (left, right) {
        (Num(a), Num(b)) => match op {
            "+" => Num(a + b),
            "-" => Num(a - b),
            "*" => Num(a * b),
            "/" => Num(a / b),
            "//" => Num((a / b).floor()),
            "%" => Num(a % b),
            "**" => Num(a.powf(*b)),
            _ => Value::Unknown,
        },
        (Vec2 { x, y }, Num(s)) => match op {
            "*" => Vec2 { x: x * s, y: y * s },
            "/" => Vec2 { x: x / s, y: y / s },
            _ => Value::Unknown,
        },
        (Num(s), Vec2 { x, y }) => match op {
            "*" => Vec2 { x: s * x, y: s * y },
            _ => Value::Unknown,
        },
        (Vec3 { x, y, z }, Num(s)) => match op {
            "*" => Vec3 {
                x: x * s,
                y: y * s,
                z: z * s,
            },
            "/" => Vec3 {
                x: x / s,
                y: y / s,
                z: z / s,
            },
            _ => Value::Unknown,
        },
        (Num(s), Vec3 { x, y, z }) => match op {
            "*" => Vec3 {
                x: s * x,
                y: s * y,
                z: s * z,
            },
            _ => Value::Unknown,
        },
        (Vec2 { x: ax, y: ay }, Vec2 { x: bx, y: by }) => match op {
            "+" => Vec2 {
                x: ax + bx,
                y: ay + by,
            },
            "-" => Vec2 {
                x: ax - bx,
                y: ay - by,
            },
            // Component-wise product, consistent with the mixed 2D/3D arm below.
            "*" => Vec2 {
                x: ax * bx,
                y: ay * by,
            },
            _ => Value::Unknown,
        },
        // A 2D vector next to a 3D one is lifted to 3D (z = 0), so mixed
        // expressions like `RIGHT + OUT` still resolve; non-vector operands
        // stay `Unknown`.
        (Vec3 { .. } | Vec2 { .. }, Vec3 { .. } | Vec2 { .. }) => {
            let (Some((ax, ay, az)), Some((bx, by, bz))) = (as_vector3(left), as_vector3(right))
            else {
                return Value::Unknown;
            };
            match op {
                "+" => Vec3 {
                    x: ax + bx,
                    y: ay + by,
                    z: az + bz,
                },
                "-" => Vec3 {
                    x: ax - bx,
                    y: ay - by,
                    z: az - bz,
                },
                "*" => Vec3 {
                    x: ax * bx,
                    y: ay * by,
                    z: az * bz,
                },
                _ => Value::Unknown,
            }
        }
        _ => Value::Unknown,
    }
}

fn eval_call(node: &Node<'_>, source: &str, depth: usize) -> Value {
    let Some(function) = node.child_by_field_name("function") else {
        return Value::Unknown;
    };
    if function.kind() == "attribute" {
        let object = function
            .child_by_field_name("object")
            .map_or_default(|o| text_of(&o, source));
        let attribute = function
            .child_by_field_name("attribute")
            .map_or_default(|a| text_of(&a, source));
        if (object == "np" || object == "numpy")
            && attribute == "array"
            && let Some(arguments) = node.child_by_field_name("arguments")
            && let Some(first) = arguments.named_child(0)
        {
            return eval_at_depth(&first, source, depth + 1);
        }
    }
    Value::Unknown
}

fn eval_attribute(node: &Node<'_>, source: &str) -> Value {
    let object = node
        .child_by_field_name("object")
        .map_or_default(|o| text_of(&o, source));
    let attribute = node
        .child_by_field_name("attribute")
        .map_or_default(|a| text_of(&a, source));
    match (object.as_str(), attribute.as_str()) {
        ("np" | "numpy", "pi") => Value::Num(std::f64::consts::PI),
        _ => Value::Unknown,
    }
}

fn operator_text(node: &Node<'_>, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !child.is_named()
            && let Ok(text) = child.utf8_text(source.as_bytes())
        {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{Value, apply_binary, eval};
    use crate::pyparse;

    fn eval_expr(expr: &str) -> Value {
        let source = format!("x = {expr}\n");
        let tree = pyparse::parse(&source);
        let stmt = tree.root_node().named_child(0).expect("statement");
        let assign = stmt.named_child(0).expect("assignment");
        let rhs = assign.child_by_field_name("right").expect("rhs");
        eval(&rhs, &source)
    }

    #[test]
    fn scales_and_combines_vec3_without_treating_non_vectors_as_zero() {
        assert_eq!(
            eval_expr("2 * OUT"),
            Value::Vec3 {
                x: 0.0,
                y: 0.0,
                z: 2.0,
            }
        );
        assert_eq!(
            eval_expr("OUT * 2"),
            Value::Vec3 {
                x: 0.0,
                y: 0.0,
                z: 2.0,
            }
        );
        assert_eq!(
            eval_expr("OUT / 2"),
            Value::Vec3 {
                x: 0.0,
                y: 0.0,
                z: 0.5,
            }
        );
        assert_eq!(
            eval_expr("RIGHT + 2 * OUT"),
            Value::Vec3 {
                x: 1.0,
                y: 0.0,
                z: 2.0,
            }
        );
        assert_eq!(eval_expr("OUT + unknown_var"), Value::Unknown);
        assert_eq!(
            apply_binary(
                "+",
                &Value::Vec3 {
                    x: 0.0,
                    y: 0.0,
                    z: 1.0,
                },
                &Value::Unknown,
            ),
            Value::Unknown
        );
        assert_eq!(eval_expr("OUT + 2"), Value::Unknown);
        assert_eq!(eval_expr("2 / OUT"), Value::Unknown);
    }

    #[test]
    fn non_finite_arithmetic_degrades_to_unknown() {
        // Division by zero and overflow must not leak `inf`/`NaN` into the
        // project; they degrade like any other unsupported expression.
        assert_eq!(eval_expr("1 / 0"), Value::Unknown);
        assert_eq!(eval_expr("0.0 / 0.0"), Value::Unknown);
        assert_eq!(eval_expr("1e308 * 10"), Value::Unknown);
        assert_eq!(eval_expr("1e308 ** 2"), Value::Unknown);
        assert_eq!(eval_expr("(1, 2) * 1e308"), Value::Unknown);
        assert_eq!(
            apply_binary(
                "+",
                &Value::Vec2 {
                    x: 1.0,
                    y: f64::INFINITY,
                },
                &Value::Vec2 { x: 1.0, y: 1.0 },
            ),
            Value::Unknown
        );
    }

    #[test]
    fn vec2_times_vec2_is_component_wise_like_the_mixed_arm() {
        assert_eq!(
            eval_expr("(2, 3) * (4, 5)"),
            Value::Vec2 { x: 8.0, y: 15.0 }
        );
        // Division between vectors stays unsupported.
        assert_eq!(eval_expr("(2, 3) / (4, 5)"), Value::Unknown);
    }
}
