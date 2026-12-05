//! Translation of Python `Surface` lambda bodies into `math-3d` parametric
//! expressions. `math-3d` accepts `+ - * / ^`, parentheses, the variables `u`,
//! `v` and `t`, the constants `pi` and `e`, and the functions
//! `sin cos tan asin acos atan exp ln log sqrt abs floor`. Python writes `**`
//! for powers and usually prefixes `NumPy` or `math` functions, so the two need
//! a mechanical rewrite; anything the expression language cannot express is
//! refused with a reason rather than guessed.
//!
//! Precedence and associativity line up (`**` right-associative like `^`,
//! unary minus between the products and the power), so the translation keeps
//! the Python tree's shape: the only parentheses are the ones the source had.

use crate::eval::text_of;
use crate::pyparse::Node;

/// Whether `s` is a plain ASCII Python identifier (`[A-Za-z_][A-Za-z0-9_]*`).
fn is_plain_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Extract the lambda's parameter names and body node. The tree parser keeps
/// only the body, so the header (`lambda a, b:`) is recovered from the source
/// text; Manim `Surface` callables are plain two-parameter lambdas.
pub(crate) fn lambda_parts<'t>(node: &Node<'t>, source: &str) -> Option<(Vec<String>, Node<'t>)> {
    if node.kind() != "lambda" {
        return None;
    }
    let body = node.child_by_field_name("body")?;
    let text = text_of(node, source);
    let header = text.split(':').next()?.trim();
    let rest = header.strip_prefix("lambda")?.trim();
    if rest.is_empty() {
        return Some((Vec::new(), body));
    }
    let mut params = Vec::new();
    for part in rest.split(',') {
        let name = part.trim();
        if !is_plain_ident(name) {
            return None;
        }
        params.push(name.to_owned());
    }
    Some((params, body))
}

/// Translate a Python expression subtree into a `math-3d` expression string,
/// mapping the lambda's first parameter to `u` and the second to `v`.
pub(crate) fn translate(
    node: &Node<'_>,
    source: &str,
    params: &[String],
    depth: usize,
) -> Result<String, String> {
    if depth > 64 {
        return Err("the lambda body nests too deeply".to_owned());
    }
    match node.kind() {
        "integer" | "float" => number_literal(node, source),
        "identifier" => identifier(&text_of(node, source), params),
        // Keep the source's own grouping verbatim.
        "parenthesized_expression" => {
            let inner = node
                .named_child(0)
                .ok_or_else(|| "empty parenthesized expression".to_owned())?;
            Ok(format!(
                "({})",
                translate(&inner, source, params, depth + 1)?
            ))
        }
        "unary_operator" => {
            let argument = node
                .child_by_field_name("argument")
                .ok_or_else(|| "malformed unary operator".to_owned())?;
            let operator = node
                .child_by_field_name("operator")
                .map(|op| text_of(&op, source).trim().to_owned());
            let argument = translate(&argument, source, params, depth + 1)?;
            match operator.as_deref() {
                Some("-") => Ok(format!("-{argument}")),
                // Unary plus is the identity.
                Some("+") => Ok(argument),
                Some(other) => Err(format!(
                    "operator `{other}` is not supported in expressions"
                )),
                None => Err("malformed unary operator".to_owned()),
            }
        }
        "binary_operator" => {
            let left = node
                .child_by_field_name("left")
                .ok_or_else(|| "malformed binary operator".to_owned())?;
            let right = node
                .child_by_field_name("right")
                .ok_or_else(|| "malformed binary operator".to_owned())?;
            let operator = node
                .child_by_field_name("operator")
                .map(|op| text_of(&op, source).trim().to_owned());
            let op = match operator.as_deref() {
                Some("+") => "+",
                Some("-") => "-",
                Some("*") => "*",
                Some("/") => "/",
                // Python's `**` is the expression language's `^`.
                Some("**") => "^",
                Some(other) => {
                    return Err(format!(
                        "operator `{other}` is not supported in expressions"
                    ));
                }
                None => return Err("malformed binary operator".to_owned()),
            };
            let left = translate(&left, source, params, depth + 1)?;
            let right = translate(&right, source, params, depth + 1)?;
            Ok(format!("{left} {op} {right}"))
        }
        "call" => call(node, source, params, depth),
        "attribute" => {
            let object = field_text(node, "object", source);
            let attribute = field_text(node, "attribute", source);
            match (object.as_str(), attribute.as_str()) {
                ("np" | "numpy" | "math", "pi") => Ok("pi".to_owned()),
                ("np" | "numpy" | "math", "e") => Ok("e".to_owned()),
                ("np" | "numpy" | "math", "tau") => Ok("(2 * pi)".to_owned()),
                _ => Err(format!(
                    "unknown name `{object}.{attribute}` in the lambda body"
                )),
            }
        }
        other => Err(format!(
            "Python construct `{other}` cannot be translated into an expression"
        )),
    }
}

/// Map an identifier onto an expression name: lambda parameters become `u`/`v`
/// positionally, the math constants pass through.
fn identifier(name: &str, params: &[String]) -> Result<String, String> {
    // Lambda parameters map positionally first, so `lambda v, u:` or
    // `lambda t, s:` still bind their first parameter to `u`.
    match params.iter().position(|param| param == name) {
        Some(0) => return Ok("u".to_owned()),
        Some(_) => return Ok("v".to_owned()),
        None => {}
    }
    match name {
        "pi" | "e" => Ok(name.to_owned()),
        "PI" => Ok("pi".to_owned()),
        "TAU" => Ok("(2 * pi)".to_owned()),
        other => Err(format!("unknown name `{other}` in the lambda body")),
    }
}

/// Translate a function call: `np.sin(x)` style modules are accepted, `pow(a, b)`
/// becomes `(a ^ b)`, and every other function must exist in the expression language.
fn call(node: &Node<'_>, source: &str, params: &[String], depth: usize) -> Result<String, String> {
    let function = node
        .child_by_field_name("function")
        .ok_or_else(|| "malformed call".to_owned())?;
    let name = match function.kind() {
        "identifier" => text_of(&function, source),
        "attribute" => {
            let object = field_text(&function, "object", source);
            let attribute = field_text(&function, "attribute", source);
            if matches!(object.as_str(), "np" | "numpy" | "math") {
                attribute
            } else {
                return Err(format!("unknown function `{object}.{attribute}`"));
            }
        }
        other => return Err(format!("unsupported call form `{other}` in expressions")),
    };
    let arguments: Option<Vec<Node<'_>>> = node.child_by_field_name("arguments").map(|arguments| {
        let mut cursor = arguments.walk();
        arguments.named_children(&mut cursor).collect()
    });
    let arguments = arguments.ok_or_else(|| "call without arguments".to_owned())?;
    if name == "pow" {
        let [a, b] = arguments.as_slice() else {
            return Err("`pow` takes exactly two arguments".to_owned());
        };
        let a = translate(a, source, params, depth + 1)?;
        let b = translate(b, source, params, depth + 1)?;
        let a = parens_if_operand(&a);
        let b = parens_if_operand(&b);
        return Ok(format!("({a} ^ {b})"));
    }
    match name.as_str() {
        "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "exp" | "ln" | "log" | "sqrt"
        | "abs" | "floor" => {}
        other => {
            return Err(format!(
                "function `{other}` is not supported in expressions"
            ));
        }
    }
    let [argument] = arguments.as_slice() else {
        return Err(format!("`{name}` takes exactly one argument"));
    };
    let inner = translate(argument, source, params, depth + 1)?;
    Ok(format!("{name}({inner})"))
}

fn field_text(node: &Node<'_>, field: &str, source: &str) -> String {
    node.child_by_field_name(field)
        .map_or_default(|child| text_of(&child, source))
}

/// Parenthesize an operand that is a compound expression (`pow` only).
fn parens_if_operand(text: &str) -> String {
    let compound = text.contains(char::is_whitespace) || text.starts_with('-');
    if compound {
        format!("({text})")
    } else {
        text.to_owned()
    }
}

/// Re-format a numeric literal without underscores or exponent notation, which
/// the `math-3d` tokenizer does not accept.
fn number_literal(node: &Node<'_>, source: &str) -> Result<String, String> {
    let text: String = text_of(node, source)
        .chars()
        .filter(|c| *c != '_')
        .collect();
    let value: f64 = text
        .parse()
        .map_err(|_| format!("numeric literal `{text}` is out of range"))?;
    if !value.is_finite() {
        return Err(format!("numeric literal `{text}` is out of range"));
    }
    Ok(crate::translate::fmt_num(value))
}

#[cfg(test)]
mod tests {
    use super::{lambda_parts, translate};
    use crate::pyparse;
    use crate::pyparse::Node;

    fn translated(body: &str) -> Result<String, String> {
        let source = format!("f = lambda u, v: {body}\n");
        let tree = pyparse::parse(&source);
        let lambda = find_lambda(&tree.root_node()).expect("lambda in source");
        let (params, body) = lambda_parts(&lambda, &source).expect("lambda parts");
        assert_eq!(params, ["u", "v"]);
        translate(&body, &source, &params, 0)
    }

    fn find_lambda<'t>(node: &Node<'t>) -> Option<Node<'t>> {
        if node.kind() == "lambda" {
            return Some(*node);
        }
        let mut cursor = node.walk();
        node.children(&mut cursor)
            .find_map(|child| find_lambda(&child))
    }

    fn translated_with(header: &str, body: &str) -> Result<String, String> {
        let source = format!("f = lambda {header}: {body}\n");
        let tree = pyparse::parse(&source);
        let lambda = find_lambda(&tree.root_node()).expect("lambda in source");
        let (params, body) = lambda_parts(&lambda, &source).expect("lambda parts");
        translate(&body, &source, &params, 0)
    }

    #[test]
    fn unary_operators_keep_their_meaning() {
        assert_eq!(translated("-u").unwrap(), "-u");
        assert_eq!(translated("+u * v").unwrap(), "u * v");
        assert!(translated("~u").is_err());
    }

    #[test]
    fn lambda_parameters_map_by_position() {
        assert_eq!(translated_with("v, u", "v - u").unwrap(), "u - v");
        assert_eq!(translated_with("t, s", "t * s").unwrap(), "u * v");
        assert_eq!(translated_with("u1, v1", "u1 + v1").unwrap(), "u + v");
        assert_eq!(translated_with("_a2, b_3", "_a2 * b_3").unwrap(), "u * v");
        assert!(translated_with("a, b", "t").is_err());
    }

    #[test]
    fn translates_python_surface_expressions() {
        assert_eq!(translated("u * v").unwrap(), "u * v");
        assert_eq!(
            translated("np.sin(u) * np.cos(v)").unwrap(),
            "sin(u) * cos(v)"
        );
        assert_eq!(translated("u ** 2 + v ** 2").unwrap(), "u ^ 2 + v ^ 2");
        assert_eq!(
            translated("math.sqrt(u ** 2 + v ** 2)").unwrap(),
            "sqrt(u ^ 2 + v ^ 2)"
        );
        assert_eq!(translated("-u / 2").unwrap(), "-u / 2");
        assert_eq!(translated("-(u + v)").unwrap(), "-(u + v)");
        assert_eq!(translated("np.pi").unwrap(), "pi");
        assert_eq!(translated("1.5e1").unwrap(), "15");
        assert_eq!(translated("pow(u, 2)").unwrap(), "(u ^ 2)");
        assert_eq!(translated("pow(u + 1, 2)").unwrap(), "((u + 1) ^ 2)");
        assert_eq!(translated("pow(u, 2) ** 3").unwrap(), "(u ^ 2) ^ 3");
        assert_eq!(translated("2 * pi * u").unwrap(), "2 * pi * u");
        assert_eq!(
            translated("0.5 * np.sin(2 * u + v)").unwrap(),
            "0.5 * sin(2 * u + v)"
        );
    }

    #[test]
    fn refuses_constructs_the_expression_language_cannot_express() {
        assert!(
            translated("np.maximum(u, v)")
                .unwrap_err()
                .contains("maximum")
        );
        assert!(
            translated("u if u > 0 else v")
                .unwrap_err()
                .contains("conditional_expression")
        );
        assert!(translated("w").unwrap_err().contains("unknown name `w`"));
        assert!(translated("1e309").unwrap_err().contains("out of range"));
    }
}
