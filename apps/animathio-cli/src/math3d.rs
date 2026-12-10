//! CLI authoring of `org.animathio.math-3d` scenes.
use super::{BTreeMap, PathBuf, Result, Time, load, parse_time, plugin_host, save_amio};
use animathio_control::{ensure_distinct_from_project, place_visual_clip};
use animathio_core::{Clip, ClipId, ClipKind, Command, History, ParamValue, TimeRange};
use clap::Args;
use serde_json::{Value, json};

#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Math3dArgs {
    /// Input project archive or project.json.
    project: PathBuf,
    /// Output `.amio` archive.
    #[arg(short, long)]
    output: PathBuf,
    /// Replace an existing output archive.
    #[arg(long)]
    overwrite: bool,
    /// Timeline start in seconds or ticks.
    #[arg(long, default_value = "0", value_parser = parse_time)]
    start: Time,
    /// Clip duration in seconds or ticks; defaults to the project duration, or 3s when
    /// the project is empty.
    #[arg(long, value_parser = parse_time)]
    duration: Option<Time>,
    /// Single object kind; ignored when --objects is given.
    #[arg(long, default_value = "sphere")]
    object: String,
    /// JSON array of up to 16 object specs, overriding the single-object fields.
    #[arg(long)]
    objects: Option<String>,
    /// Camera polar angle from +z in degrees (0..=180).
    #[arg(long, default_value = "70")]
    phi: f64,
    /// Camera azimuth angle in degrees (-720..=720).
    #[arg(long, default_value = "-60")]
    theta: f64,
    /// Ambient camera rotation speed in deg/s (-720..=720).
    #[arg(long, default_value = "0")]
    spin: f64,
    /// Camera zoom factor (0.05..=20).
    #[arg(long, default_value = "1")]
    zoom: f64,
    /// Perspective focal distance (2..=1000).
    #[arg(long, default_value = "20")]
    focal_distance: f64,
    /// Object radius or half-size (0.01..=100).
    #[arg(long, default_value = "1")]
    size: f64,
    /// Cylinder or cone height (0.01..=100).
    #[arg(long, default_value = "2")]
    height: f64,
    /// Torus minor radius (0.01..=50).
    #[arg(long, default_value = "0.35")]
    tube_radius: f64,
    /// Object center X (-100..=100).
    #[arg(long, default_value = "0")]
    center_x: f64,
    /// Object center Y (-100..=100).
    #[arg(long, default_value = "0")]
    center_y: f64,
    /// Object center Z (-100..=100).
    #[arg(long, default_value = "0")]
    center_z: f64,
    /// Object opacity (0..=1).
    #[arg(long, default_value = "1")]
    opacity: f64,
    /// Mesh subdivisions per axis (2..=96).
    #[arg(long, default_value = "24")]
    resolution: f64,
    /// Primary object color, `#RRGGBB[AA]` (default `#29abca`).
    #[arg(long)]
    color: Option<String>,
    /// Checkerboard secondary color, `#RRGGBB[AA]` (default `#236b8e`).
    #[arg(long)]
    color2: Option<String>,
    /// Draw one flat surface color instead of alternating cells.
    #[arg(long)]
    no_checkerboard: bool,
    /// Hide the wireframe mesh edges over faces.
    #[arg(long)]
    no_mesh: bool,
    /// Parametric surface X expression in `u`, `v` and `t` (default `u`).
    #[arg(long, default_value = "u")]
    x_expr: String,
    /// Parametric surface Y expression in `u`, `v` and `t` (default `v`).
    #[arg(long, default_value = "v")]
    y_expr: String,
    /// Parametric surface Z expression in `u`, `v` and `t` (default `0.5 sin(u) cos(v)`).
    #[arg(long, default_value = "0.5 sin(u) cos(v)")]
    z_expr: String,
    /// Parametric `u` range `min, max` (default `-3, 3`).
    #[arg(long, default_value = "-3, 3")]
    u_range: String,
    /// Parametric `v` range `min, max` (default `-3, 3`).
    #[arg(long, default_value = "-3, 3")]
    v_range: String,
    /// Hide the 3D coordinate axes.
    #[arg(long)]
    no_axes: bool,
    /// Axis range `min, max, step` (default `-4, 4, 1`).
    #[arg(long, default_value = "-4, 4, 1")]
    x_range: String,
    /// Y axis range `min, max, step` (default `-4, 4, 1`).
    #[arg(long, default_value = "-4, 4, 1")]
    y_range: String,
    /// Z axis range `min, max, step` (default `-3, 3, 1`).
    #[arg(long, default_value = "-3, 3, 1")]
    z_range: String,
    /// Axis line color, `#RRGGBB[AA]` (default `#ffffff`).
    #[arg(long)]
    axis_color: Option<String>,
    /// Draw numeric tick labels along the axes.
    #[arg(long)]
    axis_labels: bool,
    /// Semicolon-separated vectors from the origin, `x, y, z [#rrggbb]; ...`; components
    /// may use `t`.
    #[arg(long)]
    vectors: Option<String>,
    /// Default vector color, `#RRGGBB[AA]` (default `#ffff00`).
    #[arg(long)]
    vector_color: Option<String>,
    /// Vector growth fraction (0..=1).
    #[arg(long, default_value = "1")]
    vector_scale: f64,
    /// Supersampling quality: `draft`, `standard` or `high`.
    #[arg(long, default_value = "standard")]
    quality: String,
}

fn parse_color(name: &str, value: Option<&str>, default: [u8; 4]) -> Result<[u8; 4]> {
    let Some(hex) = value else {
        return Ok(default);
    };
    let hex = hex.trim().strip_prefix('#').unwrap_or(hex);
    let bad = || format!("{name} must be #RRGGBB or #RRGGBBAA");
    if !(hex.len() == 6 || hex.len() == 8) || !hex.is_ascii() {
        return Err(bad().into());
    }
    let byte = |at: usize| -> std::result::Result<u8, String> {
        u8::from_str_radix(&hex[at..at + 2], 16).map_err(|_| bad())
    };
    Ok([
        byte(0)?,
        byte(2)?,
        byte(4)?,
        if hex.len() == 8 { byte(6)? } else { 255 },
    ])
}

#[allow(clippy::needless_pass_by_value)]
fn bounded(name: &str, value: f64, min: f64, max: f64) -> Result<f64> {
    if !value.is_finite() || !(min..=max).contains(&value) {
        return Err(format!("{name} must be finite and within {min}..={max}").into());
    }
    Ok(value)
}

fn next_id(project: &animathio_core::Project) -> u64 {
    let mut max = 0_u64;
    for track in project.tracks() {
        max = max.max(track.id().0);
        for clip in track.clips().keys() {
            max = max.max(clip.0);
        }
    }
    max.saturating_add(1)
}

const OBJECT_KINDS: [&str; 7] = [
    "none",
    "sphere",
    "cube",
    "torus",
    "cylinder",
    "cone",
    "parametric",
];
const QUALITIES: [&str; 3] = ["draft", "standard", "high"];

#[allow(clippy::too_many_lines)]
pub(crate) fn run(args: &Math3dArgs) -> Result<()> {
    if args.output.exists() && !args.overwrite {
        return Err("output exists; pass --overwrite".into());
    }
    ensure_distinct_from_project(&args.output, &args.project)?;
    if !OBJECT_KINDS.contains(&args.object.as_str()) {
        return Err(
            "object must be none, sphere, cube, torus, cylinder, cone or parametric".into(),
        );
    }
    if !QUALITIES.contains(&args.quality.as_str()) {
        return Err("quality must be draft, standard or high".into());
    }
    let objects_json = match args.objects.as_deref() {
        None | Some("") => String::new(),
        Some(text) => {
            let parsed: Vec<serde_json::Map<String, Value>> = serde_json::from_str(text.trim())
                .map_err(|e| format!("objects must be a JSON array of objects: {e}"))?;
            if parsed.len() > 16 {
                return Err("objects supports at most 16 items".into());
            }
            text.to_owned()
        }
    };
    let color = parse_color("color", args.color.as_deref(), [0x29, 0xab, 0xca, 255])?;
    let color2 = parse_color("color2", args.color2.as_deref(), [0x23, 0x6b, 0x8e, 255])?;
    let axis_color = parse_color(
        "axis_color",
        args.axis_color.as_deref(),
        [255, 255, 255, 255],
    )?;
    let vector_color = parse_color(
        "vector_color",
        args.vector_color.as_deref(),
        [255, 255, 0, 255],
    )?;
    let mut numeric = BTreeMap::new();
    for (name, value, min, max) in [
        ("phi", args.phi, 0.0, 180.0),
        ("theta", args.theta, -720.0, 720.0),
        ("spin", args.spin, -720.0, 720.0),
        ("zoom", args.zoom, 0.05, 20.0),
        ("focal_distance", args.focal_distance, 2.0, 1000.0),
        ("size", args.size, 0.01, 100.0),
        ("height", args.height, 0.01, 100.0),
        ("tube_radius", args.tube_radius, 0.01, 50.0),
        ("center_x", args.center_x, -100.0, 100.0),
        ("center_y", args.center_y, -100.0, 100.0),
        ("center_z", args.center_z, -100.0, 100.0),
        ("opacity", args.opacity, 0.0, 1.0),
        ("resolution", args.resolution, 2.0, 96.0),
        ("vector_scale", args.vector_scale, 0.0, 1.0),
    ] {
        numeric.insert(
            name.to_owned(),
            ParamValue::Number(bounded(name, value, min, max)?),
        );
    }

    let host = plugin_host()?;
    if !host
        .loaded_plugin_ids()
        .iter()
        .any(|id| id == "org.animathio.math-3d")
    {
        return Err(
            "the org.animathio.math-3d plugin is required (bundled with AniMathIO; \
             set ANIMATHIO_PLUGIN_DIR to the built .amplugin files)"
                .into(),
        );
    }

    let mut bundle = load(&args.project)?;
    let duration = args.duration.unwrap_or_else(|| {
        let total = bundle.project.duration();
        if total.0 > 0 {
            total
        } else {
            Time(animathio_core::TICKS_PER_SECOND * 3)
        }
    });
    let end = args
        .start
        .0
        .checked_add(duration.0)
        .ok_or("time overflow")?;
    let range = TimeRange::new(args.start, Time(end))?;
    let clip_id = ClipId(next_id(&bundle.project));
    let mut clip = Clip::new(
        clip_id,
        ClipKind::Plugin {
            plugin_id: "org.animathio.math-3d".to_owned(),
            params: json!({
                "object": args.object,
                "color": color,
                "color2": color2,
                "checkerboard": !args.no_checkerboard,
                "mesh": !args.no_mesh,
                "objects": objects_json,
                "x_expr": args.x_expr,
                "y_expr": args.y_expr,
                "z_expr": args.z_expr,
                "u_range": args.u_range,
                "v_range": args.v_range,
                "axes": !args.no_axes,
                "x_range": args.x_range,
                "y_range": args.y_range,
                "z_range": args.z_range,
                "axis_color": axis_color,
                "axis_labels": args.axis_labels,
                "vectors": args.vectors.as_deref().unwrap_or(""),
                "vector_color": vector_color,
                "quality": args.quality,
            }),
        },
        range,
    );
    clip.params = numeric;
    let (commands, track_id) = place_visual_clip(&bundle.project, clip, "Math 3D", None);
    History::default().execute(&mut bundle.project, &Command::Batch { commands })?;
    save_amio(&args.output, &bundle.project, &bundle.assets)?;
    println!("{}", json!({"track": track_id.0, "clip": clip_id.0}));
    Ok(())
}
