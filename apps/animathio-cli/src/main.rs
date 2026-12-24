//! Headless project validation and deterministic PNG rendering.
mod autocut;
mod duck;
mod markers;
mod math3d;
mod math_objects;
mod mcp;
mod noise;
mod plugins;
mod reframe;
mod retime;
mod scenes;
mod subtitles;
mod sync_cuts;
mod transcribe;

use animathio_core::AssetMap;
use animathio_core::{Project, Rounding, TICKS_PER_SECOND, Time, evaluate};
use animathio_format::{Bundle, Limits, read_amio, read_json, save_amio};
use animathio_render::{RenderCtx, render, sample};
use clap::{Args, Parser, Subcommand};
use std::{
    collections::BTreeMap,
    error::Error,
    fs::{self, File},
    io::{BufReader, Read},
    path::{Path, PathBuf},
    process::ExitCode,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Parser)]
#[command(version, about = "AniMathIO headless CPU renderer")]
struct Cli {
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Change a clip's speed/reverse/ramp, preserving its source interval and linked audio.
    SetClipSpeed {
        #[command(flatten)]
        args: retime::SpeedArgs,
    },
    /// Insert a frame hold at the playhead and ripple trailing clips.
    FreezeFrame {
        #[command(flatten)]
        args: retime::HoldArgs,
    },
    /// List or add typed objects from the editor Math panel.
    MathObjects {
        #[command(subcommand)]
        action: math_objects::MathAction,
    },
    /// Add a 3D math scene (org.animathio.math-3d) on a free visual layer and save.
    #[command(name = "add-math-3d")]
    AddMath3d {
        #[command(flatten)]
        args: Box<math3d::Math3dArgs>,
    },
    /// List the bundled project templates.
    Templates {
        #[command(subcommand)]
        action: TemplateAction,
    },
    /// Create a project from a bundled template.
    New {
        /// Bundled template id from templates list.
        #[arg(long)]
        template: String,
        /// Destination .amio archive.
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Render one frame to PNG.
    Render {
        /// project.json (assets/<hash> alongside it), or a self-contained .amio.
        project: PathBuf,
        /// Zero-based frame index at the project's rational frame rate.
        #[arg(long, conflicts_with = "time", required_unless_present = "time", value_parser = clap::value_parser!(i64).range(0..))]
        frame: Option<i64>,
        /// Exact nonnegative decimal seconds (e.g. 1.25), or integer ticks (123ticks).
        #[arg(long, value_parser = parse_time)]
        time: Option<Time>,
        #[arg(short, long)]
        output: PathBuf,
        #[command(flatten)]
        size: OutputSize,
    },
    /// Render [from, to) frame indices to `frame_000000.png`, etc.
    RenderSeq {
        project: PathBuf,
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(i64).range(0..))]
        from: i64,
        /// Exclusive final frame index.
        #[arg(long, value_parser = clap::value_parser!(i64).range(0..))]
        to: i64,
        #[arg(short, long)]
        output: PathBuf,
        #[command(flatten)]
        size: OutputSize,
    },
    /// Export an offline video: H.264 + AAC MP4 or VP9 + Opus `WebM`.
    Export {
        project: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        /// Inclusive start in decimal seconds or Nticks.
        #[arg(long, value_parser = parse_time, default_value = "0")]
        from: Time,
        /// Exclusive end in decimal seconds or Nticks; defaults to project duration.
        #[arg(long, value_parser = parse_time)]
        to: Option<Time>,
        /// Output rate, e.g. 30 or 30000/1001.
        #[arg(long, value_parser = parse_rate)]
        fps: Option<animathio_core::FrameRate>,
        /// Delivery preset: `youtube_1080p`, `youtube_4k`, `shorts_vertical`, `square` or `portrait`.
        #[arg(long, value_parser = parse_export_preset)]
        preset: Option<animathio_control::ExportPreset>,
        /// Constant quality, 0..=51; lower is better (defaults to preset quality or 23).
        #[arg(long)]
        crf: Option<f32>,
        /// Output container: `mp4` (H.264 + AAC) or `webm` (VP9 + Opus). Defaults to `webm` for
        /// an output ending in `.webm`, otherwise `mp4`.
        #[arg(long, value_parser = parse_export_format)]
        format: Option<animathio_export::Format>,
        /// Replace an existing output file instead of failing.
        #[arg(long)]
        overwrite: bool,
        /// Also write the project's markers as chapters to this sidecar file (`.txt` `YouTube`
        /// list, `.vtt` `WebVTT`, `.ffmeta` `FFmpeg` metadata).
        #[arg(long)]
        chapters: Option<PathBuf>,
        /// Do not embed a Nero chapter atom (`chpl`) in the MP4. By default chapters are
        /// embedded when the project has markers in the exported range. `WebM` carries none.
        #[arg(long)]
        no_embed_chapters: bool,
        /// Report wall time, fps and opt-in stage timings.
        #[arg(long)]
        bench: bool,
    },
    /// Check model invariants and all asset content hashes.
    Validate { project: PathBuf },
    /// Import media into a new project, including linked companion audio.
    ImportMedia {
        input: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Set one image/video clip's fit and save an edited project archive.
    MediaFit {
        project: PathBuf,
        /// Clip id from the timeline.
        #[arg(long)]
        clip: u64,
        /// fit/contain, fill/cover, stretch, or none/original (1:1 project pixels).
        #[arg(long, value_parser = parse_fit)]
        mode: animathio_core::Fit,
        #[arg(short, long)]
        output: PathBuf,
        /// Replace an existing output file.
        #[arg(long)]
        overwrite: bool,
    },
    /// Convert a v1 `.animathio` project to a `.amio` archive.
    ImportV1 {
        /// v1 `.animathio` project file (deflated JSON).
        input: PathBuf,
        /// Output `.amio` archive.
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Convert a Manim Community scene script to a `.amio` archive.
    ImportManim {
        /// Manim scene script (`.py`).
        input: PathBuf,
        /// Import this scene class; defaults to the first `Scene` subclass.
        #[arg(long)]
        scene: Option<String>,
        /// Output `.amio` archive.
        #[arg(short, long)]
        output: PathBuf,
    },
    /// List or apply animation presets from the loaded animation-preset plugins.
    Animations {
        #[command(subcommand)]
        action: AnimationAction,
    },
    /// Install, enable, disable and remove community plugins, and switch them on or off.
    Plugins {
        #[command(subcommand)]
        action: plugins::PluginsAction,
    },
    /// Transcribe speech locally (no cloud) and write SRT/WebVTT or add subtitle clips.
    Transcribe {
        #[command(flatten)]
        args: transcribe::TranscribeArgs,
    },
    /// Import SRT/WebVTT files, export subtitle tracks or restyle captions.
    Subtitles {
        #[command(flatten)]
        args: subtitles::SubtitlesArgs,
    },
    /// Propose or apply silence and optional filler cuts as one ripple edit.
    Autocut {
        #[command(flatten)]
        args: autocut::AutocutArgs,
    },
    /// Learn a denoise profile from a noise-only timeline interval.
    LearnNoise {
        #[command(flatten)]
        args: noise::NoiseArgs,
    },
    /// Lower music under speech with gain keyframes, as one undoable edit.
    Duck {
        #[command(flatten)]
        args: duck::DuckArgs,
    },
    /// List, add or remove timeline markers.
    Markers {
        #[command(flatten)]
        args: markers::MarkersArgs,
    },
    /// Detect tempo and beats offline; optionally add markers at the beats.
    Beats {
        #[command(flatten)]
        args: markers::BeatsArgs,
    },
    /// Sync the selected clips' cut points to beats or markers as one batch, and save.
    SyncCutsToBeats {
        #[command(flatten)]
        args: sync_cuts::SyncCutsArgs,
    },
    /// Detect hard scene changes, split clips or add markers.
    Scenes {
        #[command(flatten)]
        args: scenes::SceneArgs,
    },
    /// Reframe video to portrait or square with offline subject tracking.
    Reframe {
        #[command(flatten)]
        args: reframe::ReframeArgs,
    },
    /// List or download the local Whisper speech models.
    Models {
        #[command(flatten)]
        args: transcribe::ModelsArgs,
    },
    /// Write a three-second animated image/text/shape demo archive.
    NewSample {
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Run an MCP stdio server: connects to a running editor, or drives a
    /// project file headlessly when `--project` is given.
    Mcp {
        /// Project file to operate on headlessly (a `.amio` archive or `project.json`).
        #[arg(long)]
        project: Option<PathBuf>,
    },
}
#[derive(Subcommand)]
enum AnimationAction {
    /// Print every preset with its role, default duration and options as JSON.
    List,
    /// Apply a preset to one clip as keyframes and write the project to a `.amio` archive.
    Apply {
        /// project.json (assets/<hash> alongside it), or a self-contained .amio.
        project: PathBuf,
        /// Clip id to animate.
        #[arg(long)]
        clip: u64,
        /// Preset id from `animations list`, e.g. fade-in.
        #[arg(long)]
        preset: String,
        /// Providing plugin; defaults to org.animathio.animations.
        #[arg(long)]
        plugin: Option<String>,
        /// Window length in decimal seconds or Nticks; defaults to the preset's.
        #[arg(long, value_parser = parse_time)]
        duration: Option<Time>,
        /// Option override `id=value` (numbers, true/false or a choice); repeatable.
        #[arg(long = "option")]
        options: Vec<String>,
        /// Output `.amio` archive.
        #[arg(short, long)]
        output: PathBuf,
    },
}

#[derive(Subcommand)]
enum TemplateAction {
    /// Print template metadata and placeholder clip ids as JSON.
    List,
}

#[derive(Args)]
struct OutputSize {
    /// Overrides the project's output width.
    #[arg(long)]
    width: Option<u32>,
    /// Overrides the project's output height.
    #[arg(long)]
    height: Option<u32>,
}
impl OutputSize {
    fn tuple(&self, project: &Project) -> (u32, u32) {
        // An unset project resolution (`0`) falls back to the historical CLI
        // defaults so headless renders of imported projects still work.
        let fallback_width = if project.width() == 0 {
            640
        } else {
            project.width()
        };
        let fallback_height = if project.height() == 0 {
            360
        } else {
            project.height()
        };
        (
            self.width.unwrap_or(fallback_width),
            self.height.unwrap_or(fallback_height),
        )
    }
}

fn parse_export_format(value: &str) -> std::result::Result<animathio_export::Format, String> {
    value.parse().map_err(|error: animathio_export::Error| {
        error
            .to_string()
            .trim_start_matches("invalid export: ")
            .to_owned()
    })
}

fn parse_export_preset(
    value: &str,
) -> std::result::Result<animathio_control::ExportPreset, String> {
    animathio_control::ExportPreset::from_name(value)
        .ok_or_else(|| format!("unknown export preset: {value}"))
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

#[allow(clippy::too_many_lines)]
fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Action::Plugins { action } => plugins::run(action)?,
        Action::SetClipSpeed { args } => retime::speed(&args)?,
        Action::FreezeFrame { args } => retime::hold(&args)?,
        Action::Templates {
            action: TemplateAction::List,
        } => {
            let manifests: Vec<_> = animathio_control::project_templates()?
                .into_iter()
                .map(|t| t.manifest)
                .collect();
            println!("{}", serde_json::to_string_pretty(&manifests)?);
        }
        Action::New { template, output } => {
            let template = animathio_control::project_templates()?
                .into_iter()
                .find(|t| t.manifest.id == template)
                .ok_or("unknown template id")?;
            save_amio(output, &template.project, &template.assets)?;
        }
        Action::NewSample { output } => {
            let sample = sample::build()?;
            save_amio(output, &sample.project, &sample.assets)?;
        }
        Action::Validate { project } => {
            let bundle = load(&project)?;
            bundle.project.validate()?;
            println!(
                "valid: {} tracks, {} assets",
                bundle.project.tracks().len(),
                bundle.assets.len()
            );
        }
        Action::ImportMedia { input, output } => import_media(&input, &output)?,
        Action::MediaFit {
            project,
            clip,
            mode,
            output,
            overwrite,
        } => {
            if output.exists() && !overwrite {
                return Err("output exists; pass --overwrite".into());
            }
            let mut bundle = load(&project)?;
            animathio_core::Command::SetClipFit {
                id: animathio_core::ClipId(clip),
                fit: mode,
            }
            .apply(&mut bundle.project)?;
            save_amio(output, &bundle.project, &bundle.assets)?;
        }
        Action::ImportV1 { input, output } => {
            let bytes = read_import_input(&input)?;
            let (project, assets, report) = animathio_import_v1::import_v1_with_report(&bytes)?;
            for warning in report.warnings() {
                eprintln!("warning: {warning}");
            }
            let asset_map: AssetMap = assets
                .into_iter()
                .map(|asset| (asset.id, asset.bytes.into()))
                .collect();
            save_amio(&output, &project, &asset_map)?;
            println!(
                "imported {} tracks, {} assets into {}",
                project.tracks().len(),
                asset_map.len(),
                output.display()
            );
        }
        Action::ImportManim {
            input,
            scene,
            output,
        } => run_import_manim(&input, scene.as_deref(), &output)?,
        Action::Animations { action } => run_animations(action)?,
        Action::MathObjects { action } => math_objects::run(action)?,
        Action::AddMath3d { args } => math3d::run(&args)?,
        Action::Render {
            project,
            frame,
            time,
            output,
            size,
        } => {
            animathio_control::ensure_distinct_from_project(&output, &project)?;
            let bundle = load(&project)?;
            let time = if let Some(frame) = frame {
                bundle
                    .project
                    .frame_rate()
                    .frame_to_time(frame, Rounding::Nearest)?
            } else {
                time.ok_or("--frame or --time is required")?
            };
            let mut plugins = plugin_host()?;
            plugins.set_assets(bundle.assets.clone());
            let mut ctx = context(bundle.assets)?;
            ctx.set_effect_processor(plugins.effect_processor());
            render(
                &plugins.resolve(
                    &evaluate(&bundle.project, time),
                    size.tuple(&bundle.project),
                ),
                &mut ctx,
                size.tuple(&bundle.project),
            )?
            .save_png(output)?;
        }
        Action::Export {
            project,
            output,
            from,
            to,
            fps,
            preset,
            crf,
            format,
            overwrite,
            chapters,
            no_embed_chapters,
            bench,
        } => {
            let format = animathio_export::Format::resolve(format, &output)?;
            let mut bundle = load(&project)?;
            // Refuse to overwrite the project file itself with the export (or
            // the chapters sidecar): that would destroy the project.
            animathio_control::ensure_distinct_from_project(&output, &project)
                .map_err(|error| error.to_string())?;
            if let Some(path) = &chapters {
                animathio_control::ensure_distinct_from_project(path, &project)
                    .map_err(|error| error.to_string())?;
                if animathio_control::validate_output_file(path)?
                    == animathio_control::validate_output_file(&output)?
                {
                    return Err("video and chapters must use different output files".into());
                }
                // Fail before the long render when the sidecar cannot be written.
                let list = animathio_control::chapters(
                    &bundle.project,
                    &animathio_control::ChaptersExportParams::default(),
                );
                if list.is_empty() {
                    return Err("--chapters needs at least one marker".into());
                }
                if path.exists() && !overwrite {
                    return Err("chapters file exists; pass --overwrite".into());
                }
            }
            if let Some(preset) = preset {
                preset
                    .command(&bundle.project)?
                    .apply(&mut bundle.project)?;
            }
            let defaults = preset.map_or_default(animathio_control::ExportPreset::export_settings);
            let range = animathio_core::TimeRange::new(
                from,
                to.unwrap_or_else(|| animathio_export::duration(&bundle.project)),
            )?;
            let destination = animathio_export::Destination {
                path: output,
                overwrite,
            };
            let mut plugins = plugin_host()?;
            plugins.set_assets(bundle.assets.clone());
            let started = std::time::Instant::now();
            let mut frames = 0;
            let prepare = animathio_core::timing::Timer::new("prepare-exporter");
            let mut exporter = animathio_export::Exporter::new(&bundle.project, &bundle.assets)?;
            drop(prepare);
            exporter.set_effect_processor(plugins.effect_processor());
            exporter.set_audio_effect_processor(plugins.audio_effect_processor());
            exporter.export_to_file(
                &bundle.project,
                range,
                animathio_export::Settings {
                    frame_rate: fps,
                    crf: crf.unwrap_or(defaults.crf),
                    embed_chapters: !no_embed_chapters,
                    format,
                },
                &destination,
                |progress| {
                    frames = progress.completed;
                    if progress.completed == progress.total {
                        eprintln!("exported {} frames", progress.total);
                    }
                    true
                },
                |scene| plugins.resolve(&scene, animathio_export::resolution(&bundle.project)),
            )?;
            if let Some(path) = chapters {
                let result = animathio_control::export_chapters(
                    &bundle.project,
                    &animathio_control::ChaptersExportParams {
                        output: Some(path),
                        overwrite,
                        start: range.start,
                        end: Some(range.end),
                        ..animathio_control::ChaptersExportParams::default()
                    },
                )?;
                eprintln!(
                    "wrote {} chapters to {}",
                    result.chapters,
                    result.path.unwrap_or_default()
                );
            }
            if bench {
                let elapsed = started.elapsed().as_secs_f64();
                #[allow(clippy::cast_precision_loss)]
                let fps = frames as f64 / elapsed;
                eprintln!("export bench: {frames} frames in {elapsed:.3}s ({fps:.2} fps)");
                animathio_core::timing::report();
            }
        }
        Action::Transcribe { args } => transcribe::run(&args)?,
        Action::Subtitles { args } => subtitles::run(args)?,
        Action::Autocut { args } => autocut::run(args)?,
        Action::LearnNoise { args } => noise::run(args)?,
        Action::Duck { args } => duck::run(args)?,
        Action::Markers { args } => markers::run_markers(args)?,
        Action::Beats { args } => markers::run_beats(args)?,
        Action::SyncCutsToBeats { args } => sync_cuts::run(&args)?,
        Action::Scenes { args } => scenes::run(args)?,
        Action::Reframe { args } => reframe::run(args)?,
        Action::Models { args } => transcribe::run_models(&args)?,
        Action::Mcp { project } => run_mcp(project)?,
        Action::RenderSeq {
            project,
            from,
            to,
            output,
            size,
        } => {
            if from >= to {
                return Err("--from must be less than exclusive --to".into());
            }
            for frame in from..to {
                animathio_control::ensure_distinct_from_project(
                    &output.join(format!("frame_{frame:06}.png")),
                    &project,
                )?;
            }
            let bundle = load(&project)?;
            // Check both conversion extremes and dimensions before creating any output.
            let rate = bundle.project.frame_rate();
            rate.frame_to_time(to - 1, Rounding::Nearest)?;
            let mut plugins = plugin_host()?;
            plugins.set_assets(bundle.assets.clone());
            let mut ctx = context(bundle.assets)?;
            ctx.set_effect_processor(plugins.effect_processor());
            let first = render(
                &plugins.resolve(
                    &evaluate(
                        &bundle.project,
                        rate.frame_to_time(from, Rounding::Nearest)?,
                    ),
                    size.tuple(&bundle.project),
                ),
                &mut ctx,
                size.tuple(&bundle.project),
            )?;
            fs::create_dir_all(&output)?;
            first.save_png(output.join(format!("frame_{from:06}.png")))?;
            for frame in from + 1..to {
                let time = rate.frame_to_time(frame, Rounding::Nearest)?;
                render(
                    &plugins.resolve(
                        &evaluate(&bundle.project, time),
                        size.tuple(&bundle.project),
                    ),
                    &mut ctx,
                    size.tuple(&bundle.project),
                )?
                .save_png(output.join(format!("frame_{frame:06}.png")))?;
            }
        }
    }
    Ok(())
}

fn run_import_manim(input: &Path, scene: Option<&str>, output: &Path) -> Result<()> {
    let source = fs::read_to_string(input)?;
    let host = plugin_host()?;
    let file_name = input
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let sibling_dir = input
        .parent()
        .map(|dir| {
            if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            }
        })
        .map(Path::to_path_buf);
    let imported = animathio_control::import_manim_with_plugin(
        Some(&host),
        &source,
        &file_name,
        sibling_dir,
        scene,
    )?;
    for warning in imported.warnings() {
        eprintln!("warning: {warning}");
    }
    for info in imported.infos() {
        eprintln!("info: {info}");
    }
    let (project, assets) = (imported.project, imported.assets);
    let asset_map: AssetMap = assets
        .into_iter()
        .map(|asset| (asset.id, asset.bytes.into()))
        .collect();
    save_amio(output, &project, &asset_map)?;
    println!(
        "imported {} tracks, {} assets into {}",
        project.tracks().len(),
        asset_map.len(),
        output.display()
    );
    Ok(())
}

fn run_animations(action: AnimationAction) -> Result<()> {
    let host = plugin_host()?;
    match action {
        AnimationAction::List => {
            let presets = animathio_control::animation_preset_infos(host.animation_presets());
            println!("{}", serde_json::to_string_pretty(&presets)?);
        }
        AnimationAction::Apply {
            project,
            clip,
            preset,
            plugin,
            duration,
            options,
            output,
        } => {
            let mut bundle = load(&project)?;
            let options = options
                .iter()
                .map(|option| {
                    let (id, value) = option
                        .split_once('=')
                        .ok_or_else(|| format!("option {option:?} is not id=value"))?;
                    let value = match value {
                        "true" => serde_json::Value::Bool(true),
                        "false" => serde_json::Value::Bool(false),
                        other => other
                            .parse::<f64>()
                            .ok()
                            .and_then(serde_json::Number::from_f64)
                            .map_or_else(|| other.into(), serde_json::Value::Number),
                    };
                    Ok((id.to_owned(), value))
                })
                .collect::<std::result::Result<BTreeMap<_, _>, String>>()?;
            let params = animathio_control::AnimationApplyParams {
                clip: animathio_core::ClipId(clip),
                preset,
                plugin,
                duration,
                options,
            };
            let (command, applied) =
                animathio_control::animation_preset_command(&bundle.project, Some(&host), &params)?;
            command.apply(&mut bundle.project)?;
            save_amio(&output, &bundle.project, &bundle.assets)?;
            println!(
                "wrote {} keyframes on clip {} into {}",
                applied.keyframes,
                clip,
                output.display()
            );
        }
    }
    Ok(())
}

/// Run the MCP stdio server on a dedicated tokio runtime.
#[tokio::main]
async fn run_mcp(project: Option<PathBuf>) -> Result<()> {
    use rmcp::{ServiceExt, transport::stdio};

    let backend = mcp::build_backend(project)?;
    let service = mcp::McpServer::new(backend)
        .serve(stdio())
        .await
        .inspect_err(|error| eprintln!("mcp serve error: {error:?}"))?;
    service.waiting().await?;
    Ok(())
}

fn context(assets: AssetMap) -> Result<RenderCtx> {
    Ok(RenderCtx::from_assets(assets)?)
}

/// Open an input file, with a clear error for a directory (the OS says only "Invalid argument").
fn open_input(path: &Path) -> Result<File> {
    if path.is_dir() {
        return Err(format!(
            "{} is a directory, expected a .amio or project file",
            path.display()
        )
        .into());
    }
    Ok(File::open(path)?)
}

fn read_import_input(path: &Path) -> Result<Vec<u8>> {
    // The raw .animathio payload is deflated; bound it to the inflate budget
    // so an untrusted file cannot force a larger read than the importer allows.
    let limit = animathio_import_v1::ImportLimits::default().inflated_bytes;
    let mut bytes = Vec::new();
    open_input(path)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len())? > limit {
        return Err("v1 project input exceeds the size limit".into());
    }
    Ok(bytes)
}

/// The shared on-disk asset cache for PNG sequences. Without one (the directory cannot be
/// created), sequences are held in memory up to the in-memory limit.
pub(crate) fn asset_cache() -> Option<animathio_format::AssetCache> {
    match animathio_control::open_default_asset_cache() {
        Ok(cache) => Some(cache),
        Err(error) => {
            eprintln!("warning: asset cache unavailable ({error}); image sequences stay in memory");
            None
        }
    }
}

fn load(path: &Path) -> Result<Bundle> {
    let reader = BufReader::new(open_input(path)?);
    let cache = asset_cache();
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("amio"))
    {
        return Ok(match &cache {
            Some(cache) => animathio_format::read_amio_cached(reader, Limits::default(), cache)?,
            None => read_amio(reader, Limits::default())?,
        });
    }
    let project: Project = read_json(reader)?;
    let mut created = Vec::new();
    let result = load_folder_assets(path, &project, cache.as_ref(), &mut created);
    if result.is_err()
        && let Some(cache) = &cache
    {
        // A failed load leaves no new cache entries behind.
        cache.discard(&created);
    }
    Ok(Bundle {
        assets: result?,
        project,
    })
}

fn load_folder_assets(
    path: &Path,
    project: &Project,
    cache: Option<&animathio_format::AssetCache>,
    created: &mut Vec<animathio_core::AssetId>,
) -> Result<AssetMap> {
    let limits = Limits::default();
    let mut total = 0_u64;
    let mut assets = BTreeMap::new();
    for id in project.assets().keys() {
        let path = path
            .parent()
            .unwrap_or(Path::new("."))
            .join("assets")
            .join(id.as_str());
        let remaining = Limits {
            asset_bytes: limits.asset_bytes.min(limits.total_bytes - total),
            ..limits
        };
        let file = open_input(&path)?;
        let len = file.metadata().ok().map(|metadata| metadata.len());
        let bytes =
            animathio_format::read_asset(BufReader::new(file), id, len, remaining, cache, created)
                .map_err(|e| format!("{e}: {}", path.display()))?;
        // Disk-backed sequences do not count against the in-memory budget.
        if bytes.in_memory().is_some() {
            total += bytes.len();
        }
        assets.insert(id.clone(), bytes);
    }
    Ok(assets)
}

fn parse_rate(value: &str) -> std::result::Result<animathio_core::FrameRate, String> {
    let (num, den) = value.split_once('/').unwrap_or((value, "1"));
    let num = num.parse().map_err(|_| "invalid frame rate".to_owned())?;
    let den = den.parse().map_err(|_| "invalid frame rate".to_owned())?;
    animathio_core::FrameRate::new(num, den).map_err(|e| e.to_string())
}

// Decimal arithmetic stays in integer ticks; reject sub-tick values instead of rounding.
fn parse_time(value: &str) -> std::result::Result<Time, String> {
    let invalid = || {
        "time must be nonnegative decimal seconds exactly representable in ticks, or Nticks"
            .to_owned()
    };
    if let Some(ticks) = value.strip_suffix("ticks") {
        return ticks
            .parse::<i64>()
            .ok()
            .filter(|v| *v >= 0)
            .map(Time)
            .ok_or_else(invalid);
    }
    let (seconds, fraction) = value.split_once('.').unwrap_or((value, ""));
    if seconds.is_empty()
        || !seconds.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || fraction.len() > 18
    {
        return Err(invalid());
    }
    let seconds: i128 = seconds.parse().map_err(|_| invalid())?;
    let fraction_value: i128 = if fraction.is_empty() {
        0
    } else {
        fraction.parse().map_err(|_| invalid())?
    };
    let divisor = 10_i128.pow(u32::try_from(fraction.len()).map_err(|_| invalid())?);
    let fractional_ticks = fraction_value * i128::from(TICKS_PER_SECOND);
    if fractional_ticks % divisor != 0 {
        return Err(invalid());
    }
    let ticks = seconds
        .checked_mul(i128::from(TICKS_PER_SECOND))
        .and_then(|s| s.checked_add(fractional_ticks / divisor))
        .and_then(|t| i64::try_from(t).ok())
        .ok_or_else(invalid)?;
    Ok(Time(ticks))
}

fn plugin_host() -> Result<animathio_plugin_host::PluginHost> {
    let cache = directories::BaseDirs::new().map_or_else(
        || std::env::temp_dir().join("animathio-plugin-cache"),
        |base| base.cache_dir().join("animathio/plugins"),
    );
    let mut host = animathio_plugin_host::PluginHost::new(cache)?;
    // Rendering keeps placeholder boxes for unresolved plugins, so say why; export
    // fails outright for such clips (see `animathio_export::Error::Plugin`).
    for problem in host.load_discovered_plugins() {
        eprintln!("warning: {problem}");
    }
    Ok(host)
}

fn import_media(input: &Path, output: &Path) -> Result<()> {
    use animathio_core::{Asset, Clip, ClipId, ClipKind, Command, TimeRange, Track, TrackId};
    use animathio_media::MediaBackend;
    let mut bytes = Vec::new();
    File::open(input)?
        .take(Limits::default().asset_bytes + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > Limits::default().asset_bytes {
        return Err("media too large".into());
    }
    let name = input
        .file_name()
        .ok_or("missing filename")?
        .to_string_lossy()
        .into_owned();
    // One shared allocation for the probe and the saved asset.
    let bytes: animathio_core::AssetBytes = bytes.into();
    let info = animathio_media::FilmCraftBackend::new().probe_asset(&name, &bytes)?;
    let id = bytes.id();
    let mut project = Project::default();
    let range = TimeRange::new(Time(0), info.duration)?;
    let has_video = info.video.is_some();
    let mut media_type = animathio_control::media_type_of(&name);
    if !has_video && media_type.starts_with("video/") {
        media_type = animathio_control::audio_only_media_type(media_type);
    }
    let mut clip = Clip::new(
        ClipId(1),
        if has_video {
            ClipKind::Video(id.clone())
        } else {
            ClipKind::Audio(id.clone())
        },
        range,
    );
    if has_video && !info.audio.is_empty() {
        clip.link_group = Some(ClipId(1));
    }
    if !has_video {
        clip.params.insert("gain".into(), 1.0.into());
        clip.params.insert("muted".into(), 0.0.into());
    }
    let mut commands = vec![
        Command::AddAsset {
            id: id.clone(),
            asset: Asset {
                name,
                media_type: media_type.into(),
            },
        },
        Command::AddTrack {
            track: Track::new(TrackId(1), "Media"),
            index: 0,
        },
        Command::AddClip {
            track: TrackId(1),
            clip,
        },
    ];
    if has_video && !info.audio.is_empty() {
        let mut audio = Clip::new(ClipId(2), ClipKind::Audio(id.clone()), range);
        audio.link_group = Some(ClipId(1));
        audio.params.insert("gain".into(), 1.0.into());
        audio.params.insert("muted".into(), 0.0.into());
        commands.push(Command::AddTrack {
            track: Track::new(TrackId(2), "Audio"),
            index: 1,
        });
        commands.push(Command::AddClip {
            track: TrackId(2),
            clip: audio,
        });
    }
    Command::Batch { commands }.apply(&mut project)?;
    save_amio(output, &project, &AssetMap::from([(id, bytes)]))?;
    Ok(())
}

fn parse_fit(value: &str) -> std::result::Result<animathio_core::Fit, String> {
    animathio_core::Fit::parse(value)
        .ok_or_else(|| "mode must be fit, fill, stretch or none".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decimal_time_is_exact_and_checks_bounds() {
        assert_eq!(parse_time("1.25").unwrap(), Time(TICKS_PER_SECOND * 5 / 4));
        assert_eq!(parse_time("3ticks").unwrap(), Time(3));
        assert_eq!(parse_time("0.000000625").unwrap(), Time(441));
        for invalid in [
            "-1",
            "NaN",
            "1e2",
            "0.000000001",
            "1.2.3",
            "",
            "9223372036854775808ticks",
            "999999999999999999999999999999999999999",
        ] {
            assert!(parse_time(invalid).is_err(), "accepted {invalid}");
        }
    }
}
