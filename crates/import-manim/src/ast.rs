//! Parse of a Manim scene (via [`crate::pyparse`], a tree-sitter-python-shaped
//! syntax tree) into a small, owned intermediate representation. Expression
//! fragments are evaluated here via [`crate::eval`]; no syntax-tree types escape
//! this module.

use crate::eval::{self, Value};
use crate::pyexpr;
use crate::pyparse::{self, Node};
use crate::{Rgba, Warning};

/// The default Manim mobject colour.
const WHITE: Rgba = [255, 255, 255, 255];
/// Manim's `BLUE`, `BLUE_D` and `BLUE_E`.
const BLUE: Rgba = [0x58, 0xC4, 0xDD, 255];
pub(crate) const BLUE_D: Rgba = [0x29, 0xAB, 0xCA, 255];
pub(crate) const BLUE_E: Rgba = [0x23, 0x6B, 0x8E, 255];

/// A parsed scene: one class plus its ordered `construct` statements.
#[derive(Debug)]
pub(crate) struct Scene {
    /// Selected scene class name (exercised by the ported v1 parser tests).
    #[allow(dead_code)]
    pub name: String,
    pub statements: Vec<Stmt>,
}

/// One statement with its source location.
#[derive(Debug)]
pub(crate) struct Stmt {
    pub kind: StmtKind,
    pub line: usize,
    pub column: usize,
    pub snippet: String,
}

/// Interpreted statement kinds.
#[derive(Debug)]
pub(crate) enum StmtKind {
    /// `var = MobjectFactory(...)`, `var = VGroup(...)` or a chained inline
    /// constructor such as `var = Circle().scale(2)`.
    Declare { name: String, expr: MobjectExpr },
    /// `target.method(...)` (possibly through `.animate`, which is rejected here
    /// because `.animate` belongs inside `self.play`).
    Mutate {
        target: String,
        method: Method,
        animated: bool,
    },
    /// A method call on an inline (non-identifier) mobject expression, e.g.
    /// `VGroup(a, b).arrange(DOWN)` or `Circle().scale(2)`.
    MutateExpr { expr: MobjectExpr, animated: bool },
    /// `self.play(...)`.
    Play {
        animations: Vec<Anim>,
        run_time: Option<f64>,
        rate_func: Option<String>,
    },
    /// `self.wait(seconds)`.
    Wait { seconds: f64 },
    /// `self.add(a, b, ...)`.
    Add { targets: Vec<MobjectExpr> },
    /// `self.remove(a, b, ...)`.
    Remove { targets: Vec<MobjectExpr> },
    /// `self.set_camera_orientation(phi=..., theta=..., zoom=...)` (angles in
    /// degrees, converted from Manim's radians). `unsupported` names kwargs
    /// the mapping ignores, warned about at interpretation time.
    SetCameraOrientation {
        phi: Option<f64>,
        theta: Option<f64>,
        zoom: Option<f64>,
        unsupported: Vec<String>,
    },
    /// `self.begin_ambient_camera_rotation(rate=r)` (rate in degrees per
    /// second) and `self.stop_ambient_camera_rotation()` (rate 0).
    BeginCameraRotation { rate: f64 },
    /// A construct the importer cannot interpret.
    Unsupported { message: String },
}

/// One animation inside `self.play(...)`.
#[derive(Debug, Clone)]
pub(crate) enum Anim {
    /// `Write(x)`, `FadeIn(x)`, etc.
    Simple {
        kind: AnimKind,
        target: MobjectExpr,
        run_time: Option<f64>,
    },
    /// `x.animate.shift(...)` and friends.
    Animate { target: String, method: Method },
    /// `Transform(a, b)` / `ReplacementTransform(a, b)`.
    Transform {
        source: MobjectExpr,
        target: MobjectExpr,
        run_time: Option<f64>,
    },
    /// An animation the importer cannot interpret.
    Unsupported { text: String },
}

/// Recognised Manim animation names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnimKind {
    Write,
    Create,
    FadeIn,
    FadeOut,
    GrowFromCenter,
    Indicate,
    Transform,
    ReplacementTransform,
}

/// Recognised mobject methods (with or without `.animate`).
#[derive(Debug, Clone)]
pub(crate) enum Method {
    Shift {
        delta: (f64, f64, f64),
    },
    MoveTo {
        point: (f64, f64, f64),
    },
    NextTo {
        other: String,
        direction: (f64, f64),
    },
    ToEdge {
        direction: (f64, f64),
    },
    Scale {
        factor: f64,
    },
    Rotate {
        angle: f64,
    },
    Arrange {
        direction: (f64, f64),
    },
    Unsupported {
        name: String,
    },
}

/// A mobject constructor call.
#[derive(Debug, Clone)]
pub(crate) struct MobjectDecl {
    pub kind: DeclKind,
    /// Constructor-provided centre (`Dot(point=...)`, `Dot3D(point=...)`), if any.
    pub center: Option<(f64, f64, f64)>,
    /// How a 3D shape is filled; `None` for everything else.
    pub style: Option<Box<Style3d>>,
}

/// The fill of a 3D shape, resolved to what Manim would draw.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Style3d {
    /// The two checkerboard colours; equal for a solid fill.
    pub colors: (Rgba, Rgba),
    /// `fill_opacity`.
    pub opacity: f64,
    /// `resolution` as `(u, v)`, when the script gave one.
    pub resolution: Option<(f64, f64)>,
    /// Constructor arguments that could not be honoured, one warning each.
    pub notes: Vec<String>,
}

/// A mobject expression with its source position: a named reference, an inline
/// constructor, a `VGroup` or a chained method call on any of those.
#[derive(Debug, Clone)]
pub(crate) struct MobjectExpr {
    pub line: usize,
    pub column: usize,
    pub snippet: String,
    pub kind: MobjectExprKind,
}

/// The shape of a mobject expression.
#[derive(Debug, Clone)]
pub(crate) enum MobjectExprKind {
    /// `a` — a reference to an already-declared mobject.
    Ref(String),
    /// `Circle()` — an inline mobject constructor.
    Factory(MobjectDecl),
    /// `VGroup(a, b)` — a group of member expressions.
    Group(Vec<MobjectExpr>),
    /// `expr.method(...)`.
    Chain(Box<MobjectExpr>, Method),
    /// An expression that looks like a mobject but is not supported.
    Unsupported(String),
}

/// The parsed mobject constructor arguments.
#[derive(Debug, Clone)]
pub(crate) enum DeclKind {
    Text {
        text: String,
        font_size: f64,
        color: Rgba,
    },
    Tex {
        source: String,
        mode: String,
        size: f64,
        color: Rgba,
    },
    Circle {
        radius: f64,
        color: Rgba,
        fill: Option<Rgba>,
    },
    Square {
        side: f64,
        color: Rgba,
        fill: Option<Rgba>,
    },
    Rectangle {
        width: f64,
        height: f64,
        color: Rgba,
        fill: Option<Rgba>,
    },
    Line {
        start: (f64, f64),
        end: (f64, f64),
        color: Rgba,
    },
    Arrow {
        start: (f64, f64),
        end: (f64, f64),
        color: Rgba,
    },
    Dot {
        radius: f64,
        color: Rgba,
    },
    Polygon {
        vertices: Vec<(f64, f64)>,
        color: Rgba,
        fill: Option<Rgba>,
    },
    Image {
        path: String,
    },
    /// `ThreeDAxes(x_range=[...], ...)`: axes plus per-axis ranges.
    ThreeDAxes {
        x_range: Option<AxisRange>,
        y_range: Option<AxisRange>,
        z_range: Option<AxisRange>,
    },
    /// `Sphere(radius=r)`.
    Sphere {
        radius: f64,
    },
    /// `Cube(side_length=s)`.
    Cube {
        side: f64,
    },
    /// `Torus(major_radius=R, minor_radius=r)`; `None` uses Manim's `major / 4`.
    Torus {
        major: f64,
        minor: Option<f64>,
    },
    /// `Surface(lambda u, v: (x, y, z), u_range=[...], v_range=[...])` with the
    /// lambda translated into `math-3d` expression syntax.
    Surface {
        x_expr: String,
        y_expr: String,
        z_expr: String,
        u_range: (f64, f64),
        v_range: (f64, f64),
    },
    /// `Cylinder(radius=r, height=h, direction=d)`.
    Cylinder {
        radius: f64,
        height: f64,
        direction: (f64, f64, f64),
    },
    /// `Cone(base_radius=r, height=h, direction=d)`.
    Cone {
        base_radius: f64,
        height: f64,
        direction: (f64, f64, f64),
    },
    /// `Prism(dimensions=[dx, dy, dz])`.
    Prism {
        dimensions: (f64, f64, f64),
    },
    /// `Dot3D(point=p, radius=r)`.
    Dot3D {
        radius: f64,
    },
    /// `Line3D(start=a, end=b, thickness=t)`.
    Line3D {
        start: (f64, f64, f64),
        end: (f64, f64, f64),
        thickness: f64,
    },
    /// `Arrow3D(start=a, end=b, thickness=t, height=h, base_radius=r)`.
    Arrow3D {
        start: (f64, f64, f64),
        end: (f64, f64, f64),
        thickness: f64,
        height: f64,
        base_radius: f64,
    },
    /// A known 3D mobject the `math-3d` mapping does not cover (or whose
    /// arguments could not be translated). The interpreter warns once with
    /// `reason` and never turns it into a clip.
    Unsupported3D {
        name: String,
        reason: String,
    },
}

/// A Manim axis range `x_range=[min, max[, step]]`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AxisRange {
    pub min: f64,
    pub max: f64,
    pub step: Option<f64>,
}

/// Why a scene could not be selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParseError {
    NoScene,
    SceneNotFound(String),
}

/// Parse `source`, selecting the requested scene (or the first `Scene` subclass).
pub(crate) fn parse(
    source: &str,
    requested: Option<&str>,
) -> Result<(Scene, Vec<Warning>), ParseError> {
    let mut warnings = Vec::new();
    let tree = pyparse::parse(source);
    let root = tree.root_node();
    collect_errors(&root, source, &mut warnings);

    let (class, name) = find_scene_class(&root, source, requested)?;
    let mut statements = Vec::new();
    if let Some(construct) = find_construct(&class, source)
        && let Some(body) = construct.child_by_field_name("body")
    {
        walk_block(&body, source, &mut statements, &mut warnings);
    }
    Ok((Scene { name, statements }, warnings))
}

fn collect_errors(node: &Node<'_>, source: &str, warnings: &mut Vec<Warning>) {
    let mut pending = vec![*node];
    while let Some(node) = pending.pop() {
        if node.is_error() || node.is_missing() {
            let pos = node.start_position();
            warnings.push(Warning {
                line: pos.row + 1,
                column: pos.column + 1,
                message: "parse error".to_owned(),
                snippet: snippet_at(&node, source),
            });
        } else {
            let mut cursor = node.walk();
            pending.extend(node.children(&mut cursor));
        }
    }
}

/// Bound the whole construct before any recursive parsing or evaluation begins.
fn excessive_depth<'tree>(node: &Node<'tree>) -> Option<Node<'tree>> {
    let mut pending = vec![(*node, 0)];
    while let Some((node, depth)) = pending.pop() {
        if depth > 64 || node.kind() == pyparse::TOO_DEEP {
            return Some(node);
        }
        let mut cursor = node.walk();
        pending.extend(
            node.named_children(&mut cursor)
                .map(|child| (child, depth + 1)),
        );
    }
    None
}

fn find_scene_class<'t>(
    root: &Node<'t>,
    source: &str,
    requested: Option<&str>,
) -> Result<(Node<'t>, String), ParseError> {
    let mut fallback: Option<(Node<'_>, String)> = None;
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        if child.kind() != "class_definition" || !is_scene_class(&child, source) {
            continue;
        }
        let name = child
            .child_by_field_name("name")
            .map_or_default(|n| eval::text_of(&n, source));
        if let Some(requested) = requested {
            if name == requested {
                return Ok((child, name));
            }
        } else if fallback.is_none() {
            fallback = Some((child, name));
        }
    }
    if requested.is_some() {
        return Err(ParseError::SceneNotFound(
            requested.unwrap_or_default().to_owned(),
        ));
    }
    fallback.ok_or(ParseError::NoScene)
}

fn is_scene_class(class: &Node<'_>, source: &str) -> bool {
    let Some(superclasses) = class.child_by_field_name("superclasses") else {
        return false;
    };
    let mut cursor = superclasses.walk();
    for base in superclasses.named_children(&mut cursor) {
        let name = match base.kind() {
            "identifier" => eval::text_of(&base, source),
            "attribute" => base
                .child_by_field_name("attribute")
                .map_or_default(|a| eval::text_of(&a, source)),
            _ => continue,
        };
        if name == "Scene" || name.ends_with("Scene") {
            return true;
        }
    }
    false
}

fn find_construct<'t>(class: &Node<'t>, source: &str) -> Option<Node<'t>> {
    let body = class.child_by_field_name("body")?;
    let mut cursor = body.walk();
    for stmt in body.named_children(&mut cursor) {
        if stmt.kind() == "function_definition" {
            let name = stmt
                .child_by_field_name("name")
                .map_or_default(|n| eval::text_of(&n, source));
            if name == "construct" {
                return Some(stmt);
            }
        }
    }
    None
}

fn walk_block(block: &Node<'_>, source: &str, out: &mut Vec<Stmt>, warnings: &mut Vec<Warning>) {
    let mut cursor = block.walk();
    for statement in block.named_children(&mut cursor) {
        if let Some(deep) = excessive_depth(&statement) {
            let pos = deep.start_position();
            warnings.push(Warning {
                line: pos.row + 1,
                column: pos.column + 1,
                message: "construct exceeds maximum AST depth of 64; skipped".to_owned(),
                snippet: snippet_at(&statement, source),
            });
            continue;
        }
        if let Some(stmt) = parse_statement(&statement, source) {
            out.push(stmt);
        }
    }
}

fn parse_statement(node: &Node<'_>, source: &str) -> Option<Stmt> {
    let (line, column, snippet) = position(node, source);
    // The tree (like tree-sitter-python) wraps simple statements in an `expression_statement`;
    // unwrap to the statement proper before dispatching.
    let mut inner = *node;
    while inner.kind() == "expression_statement" {
        inner = inner.named_child(0)?;
    }
    let kind = match inner.kind() {
        "call" => parse_call_statement(&inner, source)?,
        "assignment" => parse_assignment(&inner, source),
        "augmented_assignment" => StmtKind::Unsupported {
            message: "unsupported construct: augmented_assignment".to_owned(),
        },
        // Harmless and ubiquitous.
        "pass_statement"
        | "return_statement"
        | "import_statement"
        | "import_from_statement"
        | "future_import_statement" => return None,
        other => StmtKind::Unsupported {
            message: format!("unsupported construct: {other}"),
        },
    };
    Some(Stmt {
        kind,
        line,
        column,
        snippet,
    })
}

fn parse_assignment(node: &Node<'_>, source: &str) -> StmtKind {
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        return StmtKind::Unsupported {
            message: "unsupported assignment target".to_owned(),
        };
    };
    if left.kind() != "identifier" {
        return StmtKind::Unsupported {
            message: "unsupported assignment target".to_owned(),
        };
    }
    let name = eval::text_of(&left, source);
    // `target.method(...)` on an identifier mutates that named mobject in place.
    if let Some((target, method, animated)) = parse_method_chain(&right, source) {
        return StmtKind::Mutate {
            target,
            method,
            animated,
        };
    }
    // A factory, VGroup or chained inline constructor becomes a declaration.
    // Bare identifier aliases (`x = y`) stay unsupported.
    if let Some(expr) = parse_mobject_expr(&right, source)
        && !matches!(&expr.kind, MobjectExprKind::Ref(_))
    {
        return StmtKind::Declare { name, expr };
    }
    StmtKind::Unsupported {
        message: format!(
            "unsupported assignment: {name} = {}",
            eval::text_of(&right, source)
        ),
    }
}

fn parse_factory(call: &Node<'_>, name: &str, source: &str) -> Option<MobjectDecl> {
    let mut decl = parse_factory_kind(call, name, source)?;
    // A shape that was already rejected keeps no style: it has its own warning.
    if !matches!(decl.kind, DeclKind::Unsupported3D { .. }) {
        let function = call.child_by_field_name("function")?;
        decl.style = style_3d(&eval::text_of(&function, source), call, source).map(Box::new);
    }
    Some(decl)
}

/// Manim's fill rules per 3D class. `Surface` and its subclasses paint a `BLUE_D` / `BLUE_E`
/// checkerboard over `fill_color` unless `checkerboard_colors` is falsy (`Cone` starts
/// that way); `Cube` and `Prism` are solid and translucent; `Dot3D` and `Arrow3D` take
/// `color` (white). `color` changes no fill elsewhere, except on `Line3D`.
fn style_3d(factory: &str, call: &Node<'_>, source: &str) -> Option<Style3d> {
    let (checkered, default_fill, default_opacity) = match factory {
        "Sphere" | "Torus" | "Surface" | "Cylinder" | "Line3D" => (true, BLUE_D, 1.0),
        "Cone" => (false, BLUE_D, 1.0),
        "Cube" | "Prism" => (false, BLUE, 0.75),
        "Dot3D" | "Arrow3D" => (false, WHITE, 1.0),
        _ => return None,
    };
    let mut notes = Vec::new();
    let color_arg = |name: &str, notes: &mut Vec<String>| {
        let node = kwarg_node(call, name, source)?;
        if eval::text_of(&node, source) == "None" {
            return None;
        }
        let color = eval::as_color(&eval::eval(&node, source));
        if color.is_none() {
            notes.push(format!(
                "`{name}` is not a colour constant or hex string; using Manim's default"
            ));
        }
        color
    };
    let color = color_arg("color", &mut notes);
    let takes_color = matches!(factory, "Dot3D" | "Arrow3D")
        || (factory == "Line3D" && kwarg_node(call, "color", source).is_some());
    let colors = if takes_color {
        let color = color.unwrap_or(default_fill);
        (color, color)
    } else {
        if color.is_some() {
            notes.push(format!(
                "`color` does not change the fill of a Manim `{factory}`; use `fill_color`"
            ));
        }
        let given_fill = color_arg("fill_color", &mut notes);
        let fill = given_fill.unwrap_or(default_fill);
        let board = match kwarg_node(call, "checkerboard_colors", source) {
            // Not a parameter of the solid boxes.
            _ if matches!(factory, "Cube" | "Prism") => None,
            None => checkered.then_some((BLUE_D, BLUE_E)),
            Some(node) => checkerboard(&node, source, &mut notes),
        };
        if given_fill.is_some() && board.is_some() {
            notes.push(
                "`fill_color` is hidden by the checkerboard; pass `checkerboard_colors=False`"
                    .to_owned(),
            );
        }
        board.unwrap_or((fill, fill))
    };
    let opacity = match kwarg_node(call, "fill_opacity", source) {
        None => default_opacity,
        Some(node) => match eval::as_number(&eval::eval(&node, source)) {
            Some(value) if value.is_finite() => value.clamp(0.0, 1.0),
            _ => {
                notes.push("`fill_opacity` is not a number; using Manim's default".to_owned());
                default_opacity
            }
        },
    };
    let resolution = kwarg_node(call, "resolution", source).and_then(|node| {
        let pair = match eval::as_number(&eval::eval(&node, source)) {
            Some(n) => Some((n, n)),
            None => match number_list(&node, source).as_deref() {
                Some([u, v]) => Some((*u, *v)),
                _ => None,
            },
        };
        if pair.is_none() {
            notes.push("`resolution` is not a number or a pair; using the default".to_owned());
        }
        pair
    });
    Some(Style3d {
        colors,
        opacity,
        resolution,
        notes,
    })
}

/// `checkerboard_colors`: `False` / `None` for a solid fill, else a list of colours.
/// `math-3d` alternates two, so further ones are dropped with a note.
fn checkerboard(node: &Node<'_>, source: &str, notes: &mut Vec<String>) -> Option<(Rgba, Rgba)> {
    if matches!(eval::text_of(node, source).as_str(), "False" | "None") {
        return None;
    }
    let mut colors = Vec::new();
    if matches!(node.kind(), "list" | "tuple") {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            colors.push(eval::as_color(&eval::eval(&child, source)));
        }
    }
    match colors.as_slice() {
        [Some(one)] => return Some((*one, *one)),
        [Some(first), Some(second), rest @ ..] => {
            if !rest.is_empty() {
                notes.push("only the first two `checkerboard_colors` are used".to_owned());
            }
            return Some((*first, *second));
        }
        _ => {}
    }
    notes.push(
        "`checkerboard_colors` is not a list of colour constants or hex strings; \
         using Manim's default"
            .to_owned(),
    );
    Some((BLUE_D, BLUE_E))
}

#[allow(clippy::too_many_lines)] // One arm per supported mobject factory keeps the mapping together.
fn parse_factory_kind(call: &Node<'_>, _name: &str, source: &str) -> Option<MobjectDecl> {
    let function = call.child_by_field_name("function")?;
    if function.kind() != "identifier" {
        return None;
    }
    let factory = eval::text_of(&function, source);
    let (positional, kwargs) = call_arguments(call, source);
    let color = kwarg(&kwargs, "color").and_then(eval::as_color);
    let fill = kwarg(&kwargs, "fill_color").and_then(eval::as_color);
    let center = kwarg(&kwargs, "point").and_then(eval::as_vector3);

    let kind = match factory.as_str() {
        "Text" => DeclKind::Text {
            text: positional
                .first()
                .and_then(eval::as_string)
                .unwrap_or_default()
                .to_owned(),
            font_size: kwarg(&kwargs, "font_size")
                .and_then(eval::as_number)
                .unwrap_or(48.0),
            color: color.unwrap_or(WHITE),
        },
        "Tex" | "MathTex" => DeclKind::Tex {
            source: positional
                .first()
                .and_then(eval::as_string)
                .unwrap_or_default()
                .to_owned(),
            mode: if factory == "Tex" { "tex" } else { "mathtex" }.to_owned(),
            size: kwarg(&kwargs, "font_size")
                .or_else(|| kwarg(&kwargs, "size"))
                .and_then(eval::as_number)
                .unwrap_or(48.0),
            color: color.unwrap_or(WHITE),
        },
        "Circle" => DeclKind::Circle {
            radius: kwarg(&kwargs, "radius")
                .and_then(eval::as_number)
                .or_else(|| positional.first().and_then(eval::as_number))
                .unwrap_or(1.0),
            color: color.unwrap_or(WHITE),
            fill,
        },
        "Square" => DeclKind::Square {
            side: kwarg(&kwargs, "side_length")
                .and_then(eval::as_number)
                .or_else(|| positional.first().and_then(eval::as_number))
                .unwrap_or(2.0),
            color: color.unwrap_or(WHITE),
            fill,
        },
        "Rectangle" => DeclKind::Rectangle {
            width: kwarg(&kwargs, "width")
                .and_then(eval::as_number)
                .or_else(|| positional.first().and_then(eval::as_number))
                .unwrap_or(4.0),
            height: kwarg(&kwargs, "height")
                .and_then(eval::as_number)
                .or_else(|| positional.get(1).and_then(eval::as_number))
                .unwrap_or(2.0),
            color: color.unwrap_or(WHITE),
            fill,
        },
        "Line" => DeclKind::Line {
            start: positional
                .first()
                .and_then(eval::as_vector)
                .unwrap_or((-1.0, 0.0)),
            end: positional
                .get(1)
                .and_then(eval::as_vector)
                .unwrap_or((1.0, 0.0)),
            color: color.unwrap_or(WHITE),
        },
        "Arrow" => DeclKind::Arrow {
            start: positional
                .first()
                .and_then(eval::as_vector)
                .unwrap_or((-1.0, 0.0)),
            end: positional
                .get(1)
                .and_then(eval::as_vector)
                .unwrap_or((1.0, 0.0)),
            color: color.unwrap_or(WHITE),
        },
        "Dot" => DeclKind::Dot {
            radius: kwarg(&kwargs, "radius")
                .and_then(eval::as_number)
                .unwrap_or(0.08),
            color: color.unwrap_or(WHITE),
        },
        "Polygon" => DeclKind::Polygon {
            vertices: polygon_vertices(call, source),
            color: color.unwrap_or(WHITE),
            fill,
        },
        "ImageMobject" => DeclKind::Image {
            path: positional
                .first()
                .and_then(eval::as_string)
                .unwrap_or_default()
                .to_owned(),
        },
        "ThreeDAxes" | "Axes3D" => return axes_decl(call, source),
        "Sphere" => DeclKind::Sphere {
            radius: kwarg(&kwargs, "radius")
                .and_then(eval::as_number)
                .or_else(|| positional.first().and_then(eval::as_number))
                .unwrap_or(1.0),
        },
        "Cube" => DeclKind::Cube {
            side: kwarg(&kwargs, "side_length")
                .and_then(eval::as_number)
                .or_else(|| positional.first().and_then(eval::as_number))
                .unwrap_or(2.0),
        },
        "Torus" => DeclKind::Torus {
            major: kwarg(&kwargs, "major_radius")
                .and_then(eval::as_number)
                .or_else(|| positional.first().and_then(eval::as_number))
                .unwrap_or(1.0),
            minor: kwarg(&kwargs, "minor_radius")
                .and_then(eval::as_number)
                .or_else(|| positional.get(1).and_then(eval::as_number)),
        },
        "Cylinder" => return Some(cylinder_decl(&positional, &kwargs)),
        "Cone" => return Some(cone_decl(&positional, &kwargs)),
        "Prism" => return Some(prism_decl(&positional, &kwargs)),
        "Dot3D" => return Some(dot3d_decl(&positional, &kwargs)),
        "Line3D" => return Some(line3d_decl(&positional, &kwargs)),
        "Arrow3D" => return Some(arrow3d_decl(&positional, &kwargs)),
        "Surface" => return surface_decl(call, source),
        other if is_unmapped_3d_factory(other) => DeclKind::Unsupported3D {
            name: factory.clone(),
            reason: "not in the supported 3D subset".to_owned(),
        },
        _ => return None,
    };
    Some(MobjectDecl {
        kind,
        center,
        style: None,
    })
}

fn unsupported_3d(name: &str, reason: impl Into<String>) -> MobjectDecl {
    MobjectDecl {
        kind: DeclKind::Unsupported3D {
            name: name.to_owned(),
            reason: reason.into(),
        },
        center: None,
        style: None,
    }
}

fn positive_number_arg(
    kwargs: &[(String, Value)],
    positional: &[Value],
    keys: &[&str],
    pos: usize,
    default: f64,
) -> Result<f64, String> {
    let value = keys
        .iter()
        .find_map(|key| kwarg(kwargs, key))
        .or_else(|| positional.get(pos));
    let Some(value) = value else {
        return Ok(default);
    };
    match eval::as_number(value) {
        Some(n) if n.is_finite() && n > 0.0 => Ok(n),
        _ => Err(format!("`{}` must be a positive finite number", keys[0])),
    }
}

fn vector3_arg(
    kwargs: &[(String, Value)],
    positional: &[Value],
    key: &str,
    pos: usize,
    default: (f64, f64, f64),
) -> Result<(f64, f64, f64), String> {
    let value = kwarg(kwargs, key).or_else(|| positional.get(pos));
    let Some(value) = value else {
        return Ok(default);
    };
    match eval::as_vector3(value) {
        Some(v) if v.0.is_finite() && v.1.is_finite() && v.2.is_finite() => Ok(v),
        _ => Err(format!("`{key}` must be a finite 3D vector")),
    }
}

fn direction_arg(
    kwargs: &[(String, Value)],
    positional: &[Value],
    pos: usize,
) -> Result<(f64, f64, f64), String> {
    let value = kwarg(kwargs, "direction").or_else(|| positional.get(pos));
    let Some(value) = value else {
        return Ok((0.0, 0.0, 1.0));
    };
    let Some((x, y, z)) = eval::as_vector3(value) else {
        return Err("`direction` must be a 3D vector".to_owned());
    };
    let len = (x * x + y * y + z * z).sqrt();
    if !len.is_finite() || len <= 1e-9 {
        return Err("`direction` must be a non-zero finite vector".to_owned());
    }
    Ok((x / len, y / len, z / len))
}

fn cylinder_decl(positional: &[Value], kwargs: &[(String, Value)]) -> MobjectDecl {
    let radius = match positive_number_arg(kwargs, positional, &["radius"], 0, 1.0) {
        Ok(r) => r,
        Err(reason) => return unsupported_3d("Cylinder", reason),
    };
    let height = match positive_number_arg(kwargs, positional, &["height"], 1, 2.0) {
        Ok(h) => h,
        Err(reason) => return unsupported_3d("Cylinder", reason),
    };
    let direction = match direction_arg(kwargs, positional, 2) {
        Ok(d) => d,
        Err(reason) => return unsupported_3d("Cylinder", reason),
    };
    MobjectDecl {
        kind: DeclKind::Cylinder {
            radius,
            height,
            direction,
        },
        center: None,
        style: None,
    }
}

fn cone_decl(positional: &[Value], kwargs: &[(String, Value)]) -> MobjectDecl {
    let base_radius =
        match positive_number_arg(kwargs, positional, &["base_radius", "radius"], 0, 1.0) {
            Ok(r) => r,
            Err(reason) => return unsupported_3d("Cone", reason),
        };
    let height = match positive_number_arg(kwargs, positional, &["height"], 1, 1.0) {
        Ok(h) => h,
        Err(reason) => return unsupported_3d("Cone", reason),
    };
    let direction = match direction_arg(kwargs, positional, 2) {
        Ok(d) => d,
        Err(reason) => return unsupported_3d("Cone", reason),
    };
    MobjectDecl {
        kind: DeclKind::Cone {
            base_radius,
            height,
            direction,
        },
        center: None,
        style: None,
    }
}

fn prism_decl(positional: &[Value], kwargs: &[(String, Value)]) -> MobjectDecl {
    let value = kwarg(kwargs, "dimensions").or_else(|| positional.first());
    let dimensions = match value {
        None => (3.0, 2.0, 1.0),
        Some(Value::Vec3 { x, y, z })
            if x.is_finite()
                && y.is_finite()
                && z.is_finite()
                && *x > 0.0
                && *y > 0.0
                && *z > 0.0 =>
        {
            (*x, *y, *z)
        }
        Some(_) => {
            return unsupported_3d("Prism", "`dimensions` must be three positive numbers");
        }
    };
    MobjectDecl {
        kind: DeclKind::Prism { dimensions },
        center: None,
        style: None,
    }
}

fn dot3d_decl(positional: &[Value], kwargs: &[(String, Value)]) -> MobjectDecl {
    let point = match vector3_arg(kwargs, positional, "point", 0, (0.0, 0.0, 0.0)) {
        Ok(p) => p,
        Err(reason) => return unsupported_3d("Dot3D", reason),
    };
    let radius = match positive_number_arg(kwargs, positional, &["radius"], 1, 0.08) {
        Ok(r) => r,
        Err(reason) => return unsupported_3d("Dot3D", reason),
    };
    MobjectDecl {
        kind: DeclKind::Dot3D { radius },
        center: Some(point),
        style: None,
    }
}

fn line3d_decl(positional: &[Value], kwargs: &[(String, Value)]) -> MobjectDecl {
    let start = match vector3_arg(kwargs, positional, "start", 0, (-1.0, 0.0, 0.0)) {
        Ok(s) => s,
        Err(reason) => return unsupported_3d("Line3D", reason),
    };
    let end = match vector3_arg(kwargs, positional, "end", 1, (1.0, 0.0, 0.0)) {
        Ok(e) => e,
        Err(reason) => return unsupported_3d("Line3D", reason),
    };
    let thickness = match positive_number_arg(kwargs, positional, &["thickness"], 2, 0.02) {
        Ok(t) => t,
        Err(reason) => return unsupported_3d("Line3D", reason),
    };
    let (dx, dy, dz) = (end.0 - start.0, end.1 - start.1, end.2 - start.2);
    let len = (dx * dx + dy * dy + dz * dz).sqrt();
    if !len.is_finite() || len <= 1e-9 {
        return unsupported_3d("Line3D", "`start` and `end` must be distinct finite points");
    }
    MobjectDecl {
        kind: DeclKind::Line3D {
            start,
            end,
            thickness,
        },
        center: None,
        style: None,
    }
}

fn arrow3d_decl(positional: &[Value], kwargs: &[(String, Value)]) -> MobjectDecl {
    let start = match vector3_arg(kwargs, positional, "start", 0, (-1.0, 0.0, 0.0)) {
        Ok(s) => s,
        Err(reason) => return unsupported_3d("Arrow3D", reason),
    };
    let end = match vector3_arg(kwargs, positional, "end", 1, (1.0, 0.0, 0.0)) {
        Ok(e) => e,
        Err(reason) => return unsupported_3d("Arrow3D", reason),
    };
    let thickness = match positive_number_arg(kwargs, positional, &["thickness"], 2, 0.02) {
        Ok(t) => t,
        Err(reason) => return unsupported_3d("Arrow3D", reason),
    };
    let height = match positive_number_arg(kwargs, positional, &["height"], 3, 0.3) {
        Ok(h) => h,
        Err(reason) => return unsupported_3d("Arrow3D", reason),
    };
    let base_radius = match positive_number_arg(kwargs, positional, &["base_radius"], 4, 0.08) {
        Ok(r) => r,
        Err(reason) => return unsupported_3d("Arrow3D", reason),
    };
    let (dx, dy, dz) = (end.0 - start.0, end.1 - start.1, end.2 - start.2);
    let len = (dx * dx + dy * dy + dz * dz).sqrt();
    if !len.is_finite() || len <= 1e-9 {
        return unsupported_3d(
            "Arrow3D",
            "`start` and `end` must be distinct finite points",
        );
    }
    MobjectDecl {
        kind: DeclKind::Arrow3D {
            start,
            end,
            thickness,
            height,
            base_radius,
        },
        center: None,
        style: None,
    }
}

/// Well-known Manim 3D factories the mapping does not cover; they get one
/// clear skip warning instead of the generic unsupported-assignment note.
fn is_unmapped_3d_factory(name: &str) -> bool {
    matches!(name, "ParametricFunction")
}

/// `ThreeDAxes(x_range=[min, max[, step]], ...)`: per-axis ranges become
/// `math-3d` range strings; a range that is not a list of two or three
/// numbers degrades to a clear unsupported-3D warning.
fn axes_decl(call: &Node<'_>, source: &str) -> Option<MobjectDecl> {
    let unsupported = |reason: String| {
        Some(MobjectDecl {
            kind: DeclKind::Unsupported3D {
                name: "ThreeDAxes".to_owned(),
                reason,
            },
            center: None,
            style: None,
        })
    };
    let range = |name: &str| -> Option<AxisRange> {
        let node = kwarg_node(call, name, source)?;
        let numbers = number_list(&node, source)?;
        match numbers.as_slice() {
            [min, max] => Some(AxisRange {
                min: *min,
                max: *max,
                step: None,
            }),
            [min, max, step, ..] => Some(AxisRange {
                min: *min,
                max: *max,
                step: Some(*step),
            }),
            _ => None,
        }
    };
    let mut ranges = [
        ("x_range", range("x_range")),
        ("y_range", range("y_range")),
        ("z_range", range("z_range")),
    ];
    for (name, parsed) in &mut ranges {
        if parsed.is_none() && has_kwarg(call, name, source) {
            return unsupported(format!("`{name}` must be a list of two or three numbers"));
        }
    }
    let [x_range, y_range, z_range] = ranges.map(|(_, parsed)| parsed);
    Some(MobjectDecl {
        kind: DeclKind::ThreeDAxes {
            x_range,
            y_range,
            z_range,
        },
        center: None,
        style: None,
    })
}

/// `Surface(lambda u, v: (x, y, z), u_range=[...], v_range=[...])`. The lambda
/// body is translated into `math-3d` expression syntax here, where the syntax
/// tree is still available; an untranslatable body degrades to a clear
/// unsupported-3D warning.
fn surface_decl(call: &Node<'_>, source: &str) -> Option<MobjectDecl> {
    let unsupported = |reason: String| {
        Some(MobjectDecl {
            kind: DeclKind::Unsupported3D {
                name: "Surface".to_owned(),
                reason,
            },
            center: None,
            style: None,
        })
    };
    let lambda = argument_nodes(call)
        .into_iter()
        .find(|node| node.kind() == "lambda")?;
    let Some((params, body)) = pyexpr::lambda_parts(&lambda, source) else {
        return unsupported("the surface callable is not a lambda".to_owned());
    };
    if params.len() != 2 {
        return unsupported(format!(
            "the surface lambda must take exactly two parameters, found {}",
            params.len()
        ));
    }
    let (x_expr, y_expr, z_expr) = match surface_components(&body, source, &params) {
        Ok(components) => components,
        Err(reason) => return unsupported(reason),
    };
    let parse_range = |name: &str| -> Result<(f64, f64), String> {
        let Some(node) = kwarg_node(call, name, source) else {
            return Ok((0.0, 1.0));
        };
        let Some(numbers) = number_list(&node, source) else {
            return Err(format!("`{name}` must be a list of two or three numbers"));
        };
        match numbers.as_slice() {
            [min, max] | [min, max, _] if min.is_finite() && max.is_finite() => Ok((*min, *max)),
            _ => Err(format!("`{name}` must be a list of two or three numbers")),
        }
    };
    let u_range = match parse_range("u_range") {
        Ok(range) => range,
        Err(reason) => return unsupported(reason),
    };
    let v_range = match parse_range("v_range") {
        Ok(range) => range,
        Err(reason) => return unsupported(reason),
    };
    Some(MobjectDecl {
        kind: DeclKind::Surface {
            x_expr,
            y_expr,
            z_expr,
            u_range,
            v_range,
        },
        center: None,
        style: None,
    })
}

/// Manim's `Surface` lambda returns a 3-component point; translate each
/// component. A single-expression body is a height field `z(u, v)` over the
/// default square.
fn surface_components(
    body: &Node<'_>,
    source: &str,
    params: &[String],
) -> Result<(String, String, String), String> {
    if body.kind() == "tuple" || body.kind() == "list" {
        let components: Vec<Node<'_>> = {
            let mut cursor = body.walk();
            body.named_children(&mut cursor).collect()
        };
        if components.len() < 3 {
            return Err(format!(
                "the surface lambda must return three components, found {}",
                components.len()
            ));
        }
        let translate = |node: &Node<'_>| pyexpr::translate(node, source, params, 0);
        return Ok((
            translate(&components[0])?,
            translate(&components[1])?,
            translate(&components[2])?,
        ));
    }
    let z = pyexpr::translate(body, source, params, 0)?;
    Ok(("u".to_owned(), "v".to_owned(), z))
}

/// One to three numeric literals from a list or tuple node.
fn number_list(node: &Node<'_>, source: &str) -> Option<Vec<f64>> {
    if node.kind() != "list" && node.kind() != "tuple" {
        return None;
    }
    let mut numbers = Vec::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match eval::eval(&child, source) {
            Value::Num(n) => numbers.push(n),
            _ => return None,
        }
    }
    (!numbers.is_empty()).then_some(numbers)
}

/// The raw value node of a named argument.
fn kwarg_node<'t>(call: &Node<'t>, name: &str, source: &str) -> Option<Node<'t>> {
    let arguments = call.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    arguments
        .named_children(&mut cursor)
        .filter(|arg| arg.kind() == "keyword_argument")
        .find(|arg| {
            arg.child_by_field_name("name")
                .is_some_and(|n| eval::text_of(&n, source) == name)
        })
        .and_then(|arg| arg.child_by_field_name("value"))
}

/// Whether a named argument is present at all.
fn has_kwarg(call: &Node<'_>, name: &str, source: &str) -> bool {
    kwarg_node(call, name, source).is_some()
}

/// Positional (non-keyword) argument nodes of a call.
fn argument_nodes<'t>(call: &Node<'t>) -> Vec<Node<'t>> {
    let Some(arguments) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let mut cursor = arguments.walk();
    arguments
        .named_children(&mut cursor)
        .filter(|arg| arg.kind() != "keyword_argument")
        .collect()
}

fn polygon_vertices(call: &Node<'_>, source: &str) -> Vec<(f64, f64)> {
    let Some(arguments) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let Some(first) = arguments.named_child(0) else {
        return Vec::new();
    };
    let mut vertices = Vec::new();
    if first.kind() == "list" || first.kind() == "tuple" {
        let mut cursor = first.walk();
        for item in first.named_children(&mut cursor) {
            if let Some(point) = vector_of_node(&item, source) {
                vertices.push(point);
            }
        }
    }
    vertices
}

fn vector_of_node(node: &Node<'_>, source: &str) -> Option<(f64, f64)> {
    if node.kind() == "list" || node.kind() == "tuple" {
        let mut nums = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match eval::eval(&child, source) {
                Value::Num(n) => nums.push(n),
                _ => return None,
            }
        }
        return match nums.as_slice() {
            [] => None,
            [x] => Some((*x, 0.0)),
            [x, y, ..] => Some((*x, *y)),
        };
    }
    eval::as_vector(&eval::eval(node, source))
}

fn parse_call_statement(call: &Node<'_>, source: &str) -> Option<StmtKind> {
    let function = call.child_by_field_name("function")?;
    if function.kind() == "attribute" {
        let object = function.child_by_field_name("object")?;
        let attribute = function
            .child_by_field_name("attribute")
            .map_or_default(|a| eval::text_of(&a, source));
        if object.kind() == "identifier" && eval::text_of(&object, source) == "self" {
            return match attribute.as_str() {
                "play" => parse_play(call, source).map(|(animations, run_time, rate_func)| {
                    StmtKind::Play {
                        animations,
                        run_time,
                        rate_func,
                    }
                }),
                "wait" => Some(StmtKind::Wait {
                    seconds: parse_wait(call, source),
                }),
                "add" => Some(StmtKind::Add {
                    targets: parse_targets(call, source),
                }),
                "remove" => Some(StmtKind::Remove {
                    targets: parse_targets(call, source),
                }),
                "set_camera_orientation" => Some(parse_set_camera_orientation(call, source)),
                "begin_ambient_camera_rotation" => Some(parse_begin_camera_rotation(call, source)),
                "stop_ambient_camera_rotation" => Some(StmtKind::BeginCameraRotation { rate: 0.0 }),
                other => Some(StmtKind::Unsupported {
                    message: format!("unsupported self method: self.{other}"),
                }),
            };
        }
        if let Some((target, method, animated)) = parse_method_chain(call, source) {
            return Some(StmtKind::Mutate {
                target,
                method,
                animated,
            });
        }
        if let Some((expr, animated)) = parse_chain_expr(call, source) {
            return Some(StmtKind::MutateExpr { expr, animated });
        }
    }
    Some(StmtKind::Unsupported {
        message: format!("unsupported call: {}", eval::text_of(call, source)),
    })
}

fn parse_play(call: &Node<'_>, source: &str) -> Option<(Vec<Anim>, Option<f64>, Option<String>)> {
    let arguments = call.child_by_field_name("arguments")?;
    let mut animations = Vec::new();
    let mut run_time = None;
    let mut rate_func = None;
    let mut cursor = arguments.walk();
    for arg in arguments.named_children(&mut cursor) {
        match arg.kind() {
            "keyword_argument" => {
                let name = arg
                    .child_by_field_name("name")
                    .map_or_default(|n| eval::text_of(&n, source));
                let value = arg
                    .child_by_field_name("value")
                    .map(|v| eval::eval(&v, source));
                match name.as_str() {
                    "run_time" => run_time = value.as_ref().and_then(eval::as_number),
                    "rate_func" => {
                        rate_func = value.as_ref().and_then(eval::as_ident).map(str::to_owned);
                    }
                    _ => {}
                }
            }
            _ => {
                if let Some(anim) = parse_anim(&arg, source) {
                    animations.push(anim);
                }
            }
        }
    }
    Some((animations, run_time, rate_func))
}

fn parse_anim(node: &Node<'_>, source: &str) -> Option<Anim> {
    if node.kind() != "call" {
        return Some(Anim::Unsupported {
            text: eval::text_of(node, source),
        });
    }
    let function = node.child_by_field_name("function")?;
    if function.kind() == "identifier" {
        let name = eval::text_of(&function, source);
        let (_, kwargs) = call_arguments(node, source);
        let run_time = kwarg(&kwargs, "run_time").and_then(eval::as_number);
        let kind = match name.as_str() {
            "Write" => AnimKind::Write,
            "Create" => AnimKind::Create,
            "FadeIn" => AnimKind::FadeIn,
            "FadeOut" => AnimKind::FadeOut,
            "GrowFromCenter" => AnimKind::GrowFromCenter,
            "Indicate" => AnimKind::Indicate,
            "Transform" => AnimKind::Transform,
            "ReplacementTransform" => AnimKind::ReplacementTransform,
            _ => {
                return Some(Anim::Unsupported {
                    text: eval::text_of(node, source),
                });
            }
        };
        let args = positional_nodes(node, source);
        if matches!(kind, AnimKind::Transform | AnimKind::ReplacementTransform) {
            let (Some(source_node), Some(target_node)) = (args.first(), args.get(1)) else {
                return Some(Anim::Unsupported {
                    text: eval::text_of(node, source),
                });
            };
            return Some(Anim::Transform {
                source: parse_mobject_target(source_node, source),
                target: parse_mobject_target(target_node, source),
                run_time,
            });
        }
        let Some(target_node) = args.first() else {
            return Some(Anim::Unsupported {
                text: eval::text_of(node, source),
            });
        };
        return Some(Anim::Simple {
            kind,
            target: parse_mobject_target(target_node, source),
            run_time,
        });
    }
    if function.kind() == "attribute"
        && let Some((target, method, animated)) = parse_method_chain(node, source)
        && animated
    {
        return Some(Anim::Animate { target, method });
    }
    Some(Anim::Unsupported {
        text: eval::text_of(node, source),
    })
}

/// Resolve `target.method(args)` or `target.animate.method(args)`.
fn parse_method_chain(call: &Node<'_>, source: &str) -> Option<(String, Method, bool)> {
    let function = call.child_by_field_name("function")?;
    if function.kind() != "attribute" {
        return None;
    }
    let method_name = function
        .child_by_field_name("attribute")
        .map_or_default(|a| eval::text_of(&a, source));
    let mut animated = false;
    let mut object = function.child_by_field_name("object")?;
    while object.kind() == "attribute" {
        let object_attr = object
            .child_by_field_name("attribute")
            .map_or_default(|a| eval::text_of(&a, source));
        if object_attr == "animate" {
            animated = true;
            object = object.child_by_field_name("object")?;
        } else {
            return None;
        }
    }
    if object.kind() != "identifier" {
        return None;
    }
    let target = eval::text_of(&object, source);
    let (positional, _kwargs) = call_arguments(call, source);
    let method = build_method(&method_name, &positional);
    Some((target, method, animated))
}

fn build_method(name: &str, positional: &[Value]) -> Method {
    let vector = positional.first().and_then(eval::as_vector);
    let vector3 = positional.first().and_then(eval::as_vector3);
    match name {
        "shift" => Method::Shift {
            delta: vector3.unwrap_or((0.0, 0.0, 0.0)),
        },
        "move_to" => Method::MoveTo {
            point: vector3.unwrap_or((0.0, 0.0, 0.0)),
        },
        "next_to" => Method::NextTo {
            other: positional
                .first()
                .and_then(eval::as_ident)
                .unwrap_or_default()
                .to_owned(),
            direction: positional
                .get(1)
                .and_then(eval::as_vector)
                .unwrap_or((0.0, 0.0)),
        },
        "to_edge" => Method::ToEdge {
            direction: vector.unwrap_or((0.0, 0.0)),
        },
        "scale" => Method::Scale {
            factor: positional.first().and_then(eval::as_number).unwrap_or(1.0),
        },
        "rotate" => Method::Rotate {
            angle: positional.first().and_then(eval::as_number).unwrap_or(0.0),
        },
        "arrange" => Method::Arrange {
            direction: vector.unwrap_or((0.0, 0.0)),
        },
        other => Method::Unsupported {
            name: other.to_owned(),
        },
    }
}

fn parse_wait(call: &Node<'_>, source: &str) -> f64 {
    let (positional, _) = call_arguments(call, source);
    positional.first().and_then(eval::as_number).unwrap_or(1.0)
}

/// Manim camera angles are radians; the `math-3d` parameters are degrees.
/// The conversion can overflow a finite radian input to infinity, so callers
/// must re-check finiteness after it.
fn radians_to_degrees(radians: f64) -> f64 {
    radians * 180.0 / std::f64::consts::PI
}

/// `self.set_camera_orientation(phi=..., theta=..., zoom=...)`. Angles arrive
/// in radians and are converted to degrees; `gamma` (roll) and the focus
/// kwargs are listed as unsupported so the interpreter warns once.
fn parse_set_camera_orientation(call: &Node<'_>, source: &str) -> StmtKind {
    let mut phi = None;
    let mut theta = None;
    let mut zoom = None;
    let mut unsupported = Vec::new();
    let (positional, kwargs) = call_arguments(call, source);
    if !positional.is_empty() {
        unsupported.push("positional arguments".to_owned());
    }
    for (name, value) in &kwargs {
        match name.as_str() {
            "phi" => match eval::as_number(value)
                .map(radians_to_degrees)
                .filter(|n| n.is_finite())
            {
                Some(v) => phi = Some(v),
                None => unsupported.push(name.clone()),
            },
            "theta" => {
                match eval::as_number(value)
                    .map(radians_to_degrees)
                    .filter(|n| n.is_finite())
                {
                    Some(v) => theta = Some(v),
                    None => unsupported.push(name.clone()),
                }
            }
            "zoom" => match eval::as_number(value).filter(|n| n.is_finite()) {
                Some(v) => zoom = Some(v),
                None => unsupported.push(name.clone()),
            },
            other => unsupported.push(other.to_owned()),
        }
    }
    StmtKind::SetCameraOrientation {
        phi,
        theta,
        zoom,
        unsupported,
    }
}

/// `self.begin_ambient_camera_rotation(rate=r)`: Manim's rate is radians per
/// second, the `math-3d` spin is degrees per second. Without a numeric rate
/// the rotation is reported as unsupported.
fn parse_begin_camera_rotation(call: &Node<'_>, source: &str) -> StmtKind {
    let (_, kwargs) = call_arguments(call, source);
    match kwarg(&kwargs, "rate")
        .and_then(eval::as_number)
        .map(radians_to_degrees)
        .filter(|n| n.is_finite())
    {
        Some(rate) => StmtKind::BeginCameraRotation { rate },
        None => StmtKind::Unsupported {
            message: "begin_ambient_camera_rotation needs a numeric `rate`".to_owned(),
        },
    }
}

/// Parse a mobject expression: a reference, inline constructor, `VGroup` or a
/// chained method call on any of those. Returns `None` when `node` is not a
/// mobject-shaped expression at all.
fn parse_mobject_expr(node: &Node<'_>, source: &str) -> Option<MobjectExpr> {
    let (line, column, snippet) = position(node, source);
    let kind = match node.kind() {
        "identifier" => MobjectExprKind::Ref(eval::text_of(node, source)),
        "call" => {
            let function = node.child_by_field_name("function")?;
            if function.kind() == "identifier" {
                let name = eval::text_of(&function, source);
                if name == "VGroup" {
                    MobjectExprKind::Group(parse_group_members(node, source))
                } else {
                    let decl = parse_factory(node, "", source)?;
                    MobjectExprKind::Factory(decl)
                }
            } else if function.kind() == "attribute" {
                let method_name = function
                    .child_by_field_name("attribute")
                    .map_or_default(|a| eval::text_of(&a, source));
                let object = function.child_by_field_name("object")?;
                let base = parse_mobject_expr(&object, source)?;
                let (positional, _kwargs) = call_arguments(node, source);
                let method = build_method(&method_name, &positional);
                MobjectExprKind::Chain(Box::new(base), method)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(MobjectExpr {
        line,
        column,
        snippet,
        kind,
    })
}

/// Parse a mobject argument, preserving unsupported-looking expressions so the
/// importer can warn about them instead of silently dropping them.
fn parse_mobject_target(node: &Node<'_>, source: &str) -> MobjectExpr {
    let (line, column, snippet) = position(node, source);
    match parse_mobject_expr(node, source) {
        Some(expr) => expr,
        None => MobjectExpr {
            line,
            column,
            snippet,
            kind: MobjectExprKind::Unsupported(eval::text_of(node, source)),
        },
    }
}

fn parse_group_members(call: &Node<'_>, source: &str) -> Vec<MobjectExpr> {
    positional_nodes(call, source)
        .iter()
        .map(|node| parse_mobject_target(node, source))
        .collect()
}

/// Resolve a chained method call whose base is not a plain identifier (e.g.
/// `VGroup(a, b).arrange(DOWN)`). Identifier bases are handled by
/// [`parse_method_chain`].
fn parse_chain_expr(call: &Node<'_>, source: &str) -> Option<(MobjectExpr, bool)> {
    let function = call.child_by_field_name("function")?;
    if function.kind() != "attribute" {
        return None;
    }
    let method_name = function
        .child_by_field_name("attribute")
        .map_or_default(|a| eval::text_of(&a, source));
    let mut object = function.child_by_field_name("object")?;
    let mut animated = false;
    while object.kind() == "attribute" {
        let object_attr = object
            .child_by_field_name("attribute")
            .map_or_default(|a| eval::text_of(&a, source));
        if object_attr == "animate" {
            animated = true;
            object = object.child_by_field_name("object")?;
        } else {
            return None;
        }
    }
    let base = parse_mobject_expr(&object, source)?;
    if matches!(&base.kind, MobjectExprKind::Ref(_)) {
        return None;
    }
    let (positional, _kwargs) = call_arguments(call, source);
    let method = build_method(&method_name, &positional);
    let (line, column, snippet) = position(call, source);
    Some((
        MobjectExpr {
            line,
            column,
            snippet,
            kind: MobjectExprKind::Chain(Box::new(base), method),
        },
        animated,
    ))
}

/// Raw non-keyword argument nodes (values, not evaluated).
fn positional_nodes<'t>(call: &Node<'t>, _source: &str) -> Vec<Node<'t>> {
    let mut nodes = Vec::new();
    let Some(arguments) = call.child_by_field_name("arguments") else {
        return nodes;
    };
    let mut cursor = arguments.walk();
    for arg in arguments.named_children(&mut cursor) {
        if arg.kind() == "keyword_argument" {
            continue;
        }
        nodes.push(arg);
    }
    nodes
}

fn parse_targets(call: &Node<'_>, source: &str) -> Vec<MobjectExpr> {
    positional_nodes(call, source)
        .iter()
        .map(|node| parse_mobject_target(node, source))
        .collect()
}

fn call_arguments(call: &Node<'_>, source: &str) -> (Vec<Value>, Vec<(String, Value)>) {
    let mut positional = Vec::new();
    let mut kwargs = Vec::new();
    let Some(arguments) = call.child_by_field_name("arguments") else {
        return (positional, kwargs);
    };
    let mut cursor = arguments.walk();
    for arg in arguments.named_children(&mut cursor) {
        match arg.kind() {
            "keyword_argument" => {
                let name = arg
                    .child_by_field_name("name")
                    .map_or_default(|n| eval::text_of(&n, source));
                let value = arg
                    .child_by_field_name("value")
                    .map_or(Value::Unknown, |v| eval::eval(&v, source));
                kwargs.push((name, value));
            }
            _ => positional.push(eval::eval(&arg, source)),
        }
    }
    (positional, kwargs)
}

fn kwarg<'a>(kwargs: &'a [(String, Value)], name: &str) -> Option<&'a Value> {
    kwargs.iter().find(|(k, _)| k == name).map(|(_, v)| v)
}

fn position(node: &Node<'_>, source: &str) -> (usize, usize, String) {
    let pos = node.start_position();
    let snippet = source.lines().nth(pos.row).map_or_default(str::trim);
    (pos.row + 1, pos.column + 1, truncate(snippet, 80))
}

fn snippet_at(node: &Node<'_>, source: &str) -> String {
    let pos = node.start_position();
    let snippet = source.lines().nth(pos.row).map_or_default(str::trim);
    truncate(snippet, 80)
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        text.to_owned()
    } else {
        format!("{text}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn parse_ok(source: &str) -> Scene {
        match parse(source, None) {
            Ok((scene, warnings)) => {
                assert!(
                    warnings.is_empty(),
                    "unexpected parse warnings: {warnings:?}"
                );
                scene
            }
            Err(error) => panic!("unexpected parse error: {error:?}"),
        }
    }

    fn plays(scene: &Scene) -> Vec<(Vec<Anim>, Option<f64>, Option<String>)> {
        scene
            .statements
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Play {
                    animations,
                    run_time,
                    rate_func,
                } => Some((animations.clone(), *run_time, rate_func.clone())),
                _ => None,
            })
            .collect()
    }

    fn waits(scene: &Scene) -> Vec<f64> {
        scene
            .statements
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Wait { seconds } => Some(*seconds),
                _ => None,
            })
            .collect()
    }

    fn declares(scene: &Scene) -> BTreeMap<&str, &MobjectDecl> {
        scene
            .statements
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Declare { name, expr } => match &expr.kind {
                    MobjectExprKind::Factory(decl) => Some((name.as_str(), decl)),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[test]
    fn extracts_the_class_name() {
        let scene = parse_ok(
            "from manim import *\n\nclass HelloScene(Scene):\n    def construct(self):\n        pass\n",
        );
        assert_eq!(scene.name, "HelloScene");
    }

    #[test]
    fn parses_text_math_tex_and_colours() {
        let scene = parse_ok(
            r#"
from manim import *

class Scene1(Scene):
    def construct(self):
        title = Text("Hello World", font_size=48, color=WHITE)
        formula = MathTex(r"E = mc^2")
"#,
        );
        let decls = declares(&scene);
        let DeclKind::Text {
            text,
            font_size,
            color,
        } = &decls["title"].kind
        else {
            panic!("expected Text");
        };
        assert_eq!(text, "Hello World");
        assert_eq!(*font_size, 48.0);
        assert_eq!(*color, [255, 255, 255, 255]);

        let DeclKind::Tex { source, mode, .. } = &decls["formula"].kind else {
            panic!("expected Tex");
        };
        assert_eq!(source, "E = mc^2");
        assert_eq!(mode, "mathtex");
    }

    #[test]
    fn strips_raw_string_prefixes() {
        let scene = parse_ok(
            r#"
class RawScene(Scene):
    def construct(self):
        greeting = Text(r"Raw text")
        proof = Tex(r"Q.E.D.")
"#,
        );
        let decls = declares(&scene);
        let DeclKind::Text { text, .. } = &decls["greeting"].kind else {
            panic!("expected Text");
        };
        assert_eq!(text, "Raw text");
        let DeclKind::Tex { source, .. } = &decls["proof"].kind else {
            panic!("expected Tex");
        };
        assert_eq!(source, "Q.E.D.");
    }

    #[test]
    fn parses_play_and_wait_statements() {
        let scene = parse_ok(
            r#"
class S(Scene):
    def construct(self):
        a = Text("a")
        b = MathTex(r"b")
        self.play(Write(a))
        self.wait(1)
        self.play(FadeIn(b))
        self.play(FadeOut(a))
        self.wait(2)
"#,
        );
        assert_eq!(plays(&scene).len(), 3);
        assert_eq!(waits(&scene), vec![1.0, 2.0]);
        let first = &plays(&scene)[0].0[0];
        match first {
            Anim::Simple { kind, target, .. } => {
                assert_eq!(*kind, AnimKind::Write);
                assert!(matches!(
                    &target.kind,
                    MobjectExprKind::Ref(name) if name == "a"
                ));
            }
            other => panic!("expected simple animation, got {other:?}"),
        }
    }

    #[test]
    fn parses_circle_rectangle_and_multiple_animations() {
        let scene = parse_ok(
            r#"
class S(Scene):
    def construct(self):
        c = Circle(radius=2, color=BLUE)
        r = Rectangle(width=4, height=2, color=RED)
        img = ImageMobject("photo.png")
        self.play(Create(c), Create(r))
"#,
        );
        let decls = declares(&scene);
        let DeclKind::Circle { radius, color, .. } = &decls["c"].kind else {
            panic!("expected Circle");
        };
        assert_eq!(*radius, 2.0);
        assert_eq!(*color, [88, 196, 221, 255]); // Manim BLUE

        let DeclKind::Rectangle { width, height, .. } = &decls["r"].kind else {
            panic!("expected Rectangle");
        };
        assert_eq!(*width, 4.0);
        assert_eq!(*height, 2.0);

        let DeclKind::Image { path } = &decls["img"].kind else {
            panic!("expected ImageMobject");
        };
        assert_eq!(path, "photo.png");

        assert_eq!(plays(&scene)[0].0.len(), 2);
    }

    #[test]
    fn parses_animate_chains_and_positioning() {
        let scene = parse_ok(
            r"
class S(Scene):
    def construct(self):
        sq = Square(side_length=2)
        sq.shift(UP * 2)
        self.play(sq.animate.move_to(RIGHT * 2), run_time=2, rate_func=smooth)
",
        );
        let mut shifted = false;
        for stmt in &scene.statements {
            if let StmtKind::Mutate {
                target,
                method: Method::Shift { delta },
                ..
            } = &stmt.kind
            {
                assert_eq!(target, "sq");
                assert_eq!(*delta, (0.0, 2.0, 0.0));
                shifted = true;
            }
        }
        assert!(shifted, "expected a shift mutation");

        let play = &plays(&scene)[0];
        assert_eq!(play.1, Some(2.0));
        assert_eq!(play.2.as_deref(), Some("smooth"));
        match &play.0[0] {
            Anim::Animate {
                target,
                method: Method::MoveTo { point },
            } => {
                assert_eq!(target, "sq");
                assert_eq!(*point, (2.0, 0.0, 0.0));
            }
            other => panic!("expected animate move_to, got {other:?}"),
        }
    }

    #[test]
    fn reports_unsupported_constructs_as_statements_not_errors() {
        let (scene, warnings) = parse(
            r"
class S(Scene):
    def construct(self):
        for i in range(3):
            self.wait(1)
        self.play(ApplyMethod(x.shift, UP))
",
            None,
        )
        .unwrap();
        assert!(warnings.is_empty(), "parse errors are not expected here");
        let unsupported: Vec<&str> = scene
            .statements
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Unsupported { message } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert!(unsupported.iter().any(|m| m.contains("for_statement")));
        let play = &plays(&scene)[0];
        assert!(matches!(&play.0[0], Anim::Unsupported { .. }));
    }

    #[test]
    fn rejects_camera_angles_that_overflow_when_converted_to_degrees() {
        // `1e308` radians is finite, but its degree conversion overflows to
        // infinity, so the kwarg is rejected like a non-numeric one instead of
        // importing an infinite camera angle; the rotation rate takes the
        // same path.
        let scene = parse_ok(
            r"
class S(ThreeDScene):
    def construct(self):
        self.set_camera_orientation(phi=1e308, theta=1e308, zoom=1e308)
        self.begin_ambient_camera_rotation(rate=1e308)
        c = Circle(radius=1)
        self.add(c)
        self.wait(1)
",
        );
        let orientation = scene.statements.iter().find_map(|s| match &s.kind {
            StmtKind::SetCameraOrientation {
                phi,
                theta,
                zoom,
                unsupported,
            } => Some((phi, theta, zoom, unsupported)),
            _ => None,
        });
        let Some((phi, theta, zoom, unsupported)) = orientation else {
            panic!("expected a set_camera_orientation statement");
        };
        assert!(phi.is_none() && theta.is_none());
        // `zoom` is not converted, so a finite huge value still resolves.
        assert_eq!(*zoom, Some(1e308));
        assert_eq!(unsupported, &["phi".to_owned(), "theta".to_owned()]);
        assert!(
            scene.statements.iter().any(|s| matches!(
                &s.kind,
                StmtKind::Unsupported { message }
                    if message.contains("begin_ambient_camera_rotation")
            )),
            "an overflowing rate is rejected"
        );
    }
}

#[cfg(test)]
mod depth_tests {
    #[test]
    fn deeply_nested_constructs_are_skipped() {
        for expression in [
            format!("{}1", "-".repeat(100_000)),
            format!("{}1{}", "(".repeat(10_000), ")".repeat(10_000)),
        ] {
            let source = format!(
                "class S(Scene):\n    def construct(self):\n        c = Circle(radius={expression})\n        self.wait(1)\n"
            );
            let (scene, warnings) = super::parse(&source, None).unwrap();
            assert!(
                warnings
                    .iter()
                    .any(|w| w.message.contains("depth") && w.line == 3 && w.column > 0)
            );
            assert_eq!(scene.statements.len(), 1);
        }
    }
}
