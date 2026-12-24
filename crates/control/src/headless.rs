//! A [`ControlHandler`] backed entirely by an in-memory project, so the CLI
//! and tests work without a GUI. Assets are kept as content-addressed bytes
//! and fed to a fresh [`animathio_render::RenderCtx`] per frame render.

use animathio_core::AssetMap;
use std::{
    collections::BTreeMap,
    fs,
    io::BufReader,
    path::{Path, PathBuf},
};

use animathio_core::{AssetId, History, Project, Scene, Time, evaluate};
use animathio_format::{AssetCache, Bundle, Limits, read_amio, read_json, save_amio, save_json};
use animathio_plugin_host::PluginHost;
use animathio_render::{RenderCtx, render};
use base64::Engine as _;
use serde_json::Value;

use crate::{
    Call, ControlError, ControlHandler,
    method::{
        AssetInfo, ImportV1Result, ProjectState, RenderFrameParams, RenderFrameResult, Timeline,
        media_type_of, timeline_of,
    },
    path::{
        ensure_distinct_from_project, project_save_target, read_bounded_canonical,
        validate_existing_file, validate_output_file, validate_png_output,
    },
};

/// A headless [`ControlHandler`] over an in-memory project.
///
/// Plugin clips are resolved through a lazily loaded [`PluginHost`]; LaTeX is
/// validated up front through `animathio_typeset::TypesetEngine`.
#[derive(Default)]
pub struct HeadlessHandler {
    project: Project,
    history: History,
    assets: AssetMap,
    path: Option<PathBuf>,
    playhead: Time,
    playing: bool,
    plugins: Option<PluginHost>,
    limits: crate::SourceLimits,
    /// Where PNG sequences live on disk; without one they are held in memory.
    asset_cache: Option<AssetCache>,
}

impl HeadlessHandler {
    /// Empty project at the default frame rate, with no plugins loaded.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a handler from an already-loaded bundle, with no plugins loaded.
    #[must_use]
    pub fn from_bundle(bundle: Bundle, path: Option<PathBuf>) -> Self {
        Self {
            project: bundle.project,
            history: History::default(),
            assets: bundle.assets,
            path,
            playhead: Time(0),
            playing: false,
            plugins: None,
            limits: crate::SourceLimits::new(),
            asset_cache: None,
        }
    }

    /// Stream PNG sequences to `cache` when loading projects and importing sequences, and
    /// read their frames from there on demand, instead of holding them in memory.
    #[must_use]
    pub fn with_asset_cache(mut self, cache: AssetCache) -> Self {
        self.asset_cache = Some(cache);
        self
    }

    /// Use `host` for plugin clips, effects, presets and importers instead of
    /// discovering plugins lazily (embedders and tests with prebuilt bundles).
    #[must_use]
    pub fn with_plugin_host(mut self, host: PluginHost) -> Self {
        self.plugins = Some(host);
        self
    }

    /// Load a `.amio` archive or a `project.json` with adjacent assets, plus
    /// plugins from the shared trusted discovery locations.
    pub fn load(path: &Path) -> Result<Self, ControlError> {
        Self::load_cached(path, None)
    }

    /// [`Self::load`], streaming PNG sequences to `cache` (see [`Self::with_asset_cache`]).
    pub fn load_cached(path: &Path, cache: Option<AssetCache>) -> Result<Self, ControlError> {
        let (project, assets) = load_project(path, cache.as_ref())?;
        Ok(Self {
            project,
            assets,
            path: Some(path.to_owned()),
            asset_cache: cache,
            ..Self::default()
        })
    }

    /// Read access to the current project.
    #[must_use]
    pub fn project(&self) -> &Project {
        &self.project
    }

    /// Read access to the loaded asset bytes.
    #[must_use]
    pub fn assets(&self) -> &AssetMap {
        &self.assets
    }

    fn state(&self) -> ProjectState {
        ProjectState {
            project: self.project.clone(),
            path: self.path.as_ref().map(|p| p.display().to_string()),
            playhead: self.playhead,
            playing: self.playing,
        }
    }

    fn timeline(&self) -> Timeline {
        timeline_of(&self.project)
    }

    fn import_asset(&mut self, path: &Path) -> Result<AssetInfo, ControlError> {
        let canonical = validate_existing_file(path)?;
        let bytes = read_bounded_canonical(&canonical, Limits::default().asset_bytes)?;
        let id = AssetId::of(&bytes);
        let name = canonical
            .file_name()
            .map_or_else(|| "asset".to_owned(), |n| n.to_string_lossy().into_owned());
        let media_type = media_type_of(&name).to_owned();
        let bytes = bytes.into();
        crate::check_media_room(&self.project, &self.assets, &id, &bytes)?;
        animathio_core::insert_asset(&mut self.assets, id.clone(), bytes);
        Ok(AssetInfo {
            id,
            name,
            media_type,
        })
    }

    fn render_frame_inner(
        &mut self,
        params: &RenderFrameParams,
    ) -> Result<RenderFrameResult, ControlError> {
        params.validate_size()?;
        let target = match &params.output {
            Some(output) => {
                let canonical = validate_png_output(output, params.overwrite)?;
                if let Some(project) = &self.path {
                    ensure_distinct_from_project(&canonical, project)?;
                }
                Some(canonical)
            }
            None => None,
        };
        // Cloning the map clones `Arc`s: the render context shares the handler's bytes.
        let mut ctx = RenderCtx::from_assets(self.assets.clone())?;
        let scene = self.resolve_scene(
            evaluate(&self.project, params.time),
            (params.width, params.height),
        );
        if let Some(host) = &self.plugins {
            ctx.set_effect_processor(host.effect_processor());
        }
        let frame = render(&scene, &mut ctx, (params.width, params.height))?;
        if let Some(canonical) = target {
            frame.save_png(&canonical)?;
            Ok(RenderFrameResult {
                size: frame.size,
                base64: None,
                path: Some(canonical.display().to_string()),
            })
        } else {
            let mut encoded = Vec::new();
            frame.write_png(&mut encoded)?;
            Ok(RenderFrameResult {
                size: frame.size,
                base64: Some(base64::engine::general_purpose::STANDARD.encode(encoded)),
                path: None,
            })
        }
    }

    /// Load the plugin host lazily when the project contains plugin clips.
    fn ensure_plugins(&mut self) {
        let needs_plugins = self.project.tracks().iter().any(|track| {
            !track.audio_effects().is_empty()
                || track.clips().values().any(|clip| {
                    matches!(clip.kind, animathio_core::ClipKind::Plugin { .. })
                        || !clip.effects.is_empty()
                        || !clip.audio_effects.is_empty()
                })
        });
        if self.plugins.is_none() && needs_plugins {
            self.plugins = load_plugins();
        }
    }

    fn effects_list(&mut self) -> Vec<crate::EffectInfo> {
        self.ensure_effect_plugins();
        crate::effect_infos(self.plugins.as_ref().map_or_default(PluginHost::effects))
    }

    fn audio_effects_list(&mut self) -> Vec<crate::EffectInfo> {
        self.ensure_effect_plugins();
        crate::effect_infos(
            self.plugins
                .as_ref()
                .map_or_default(PluginHost::audio_effects),
        )
    }

    fn audio_effects_add(
        &mut self,
        params: &crate::AudioEffectAddParams,
    ) -> Result<crate::AudioEffectAdded, ControlError> {
        self.ensure_effect_plugins();
        let descriptors = self
            .plugins
            .as_ref()
            .map_or_default(PluginHost::audio_effects);
        let (command, added) =
            crate::add_audio_effect_command(&self.project, &descriptors, params)?;
        self.history.execute(&mut self.project, &command)?;
        Ok(added)
    }

    fn effects_add(
        &mut self,
        params: &crate::EffectAddParams,
    ) -> Result<crate::EffectAdded, ControlError> {
        self.ensure_effect_plugins();
        let descriptors = self.plugins.as_ref().map_or_default(PluginHost::effects);
        let (command, added) = crate::add_effect_command(&self.project, &descriptors, params)?;
        self.history.execute(&mut self.project, &command)?;
        Ok(added)
    }

    fn command_apply(&mut self, command: &animathio_core::Command) -> Result<Value, ControlError> {
        if command.is_internal() {
            return Err(ControlError::InvalidParams(
                "Exact and RestoreClips are internal-only commands".into(),
            ));
        }
        self.check_effect_params(command)?;
        self.limits
            .guard(&self.project, &self.assets, command)
            .map_err(ControlError::InvalidParams)?;
        self.history.execute(&mut self.project, command)?;
        Ok(serde_json::to_value(())?)
    }

    /// Reject commands that would store effect parameters outside the plugin's
    /// declared ranges (core only validates names and finiteness).
    fn check_effect_params(
        &mut self,
        command: &animathio_core::Command,
    ) -> Result<(), ControlError> {
        if !animathio_plugin_host::mentions_effect_params(command) {
            return Ok(());
        }
        self.ensure_effect_plugins();
        match &self.plugins {
            Some(host) => host
                .validate_effect_command(&self.project, command)
                .map_err(ControlError::InvalidParams),
            None => Ok(()),
        }
    }

    /// Load the plugin host even when the project has no plugin clips or effects yet, so
    /// effect listing and adding work on an empty project.
    fn ensure_effect_plugins(&mut self) {
        if self.plugins.is_none() {
            self.plugins = load_plugins();
        }
    }

    /// Resolve plugin clips in `scene` at `size`, leaving the scene unchanged
    /// when no plugins are installed (matching headless preview placeholders).
    fn resolve_scene(&mut self, scene: Scene, size: (u32, u32)) -> Scene {
        self.ensure_plugins();
        match &mut self.plugins {
            Some(host) => {
                // Raster plugins with the asset-read capability read project assets.
                host.set_assets(self.assets.clone());
                host.resolve(&scene, size)
            }
            None => scene,
        }
    }

    fn save(&mut self, path: Option<PathBuf>, overwrite: bool) -> Result<String, ControlError> {
        let target = project_save_target(path, self.path.as_deref(), overwrite)?;
        self.project.validate()?;
        if target
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            // Validate the entire asset set before publishing any file.
            for id in self.project.assets().keys() {
                if self.assets.get(id).is_none_or(|bytes| !bytes.has_id(id)) {
                    return Err(ControlError::Unsupported(format!(
                        "missing or mismatched asset bytes: {}",
                        id.as_str()
                    )));
                }
            }
            let assets_dir = target.parent().unwrap_or(Path::new(".")).join("assets");
            fs::create_dir_all(&assets_dir)?;
            // Same manifest rule as the archive writer: only referenced bytes, without cloning payloads.
            for (id, bytes) in self
                .project
                .assets()
                .keys()
                .filter_map(|id| Some((id, self.assets.get(id)?)))
            {
                // Temp file + rename per asset, mirroring the atomic `.amio`
                // save, so a crash mid-loop never leaves a short asset file.
                animathio_format::save_asset(assets_dir.join(id.as_str()), bytes)?;
            }
            // Publish the manifest only after every content-addressed sidecar.
            // A failed save may add unused assets, but preserves the old project.
            save_json(&target, &self.project)?;
        } else {
            save_amio(&target, &self.project, &self.assets)?;
        }
        self.path = Some(target.clone());
        Ok(target.display().to_string())
    }

    fn open(&mut self, path: &Path) -> Result<(), ControlError> {
        let (project, assets) = load_project(path, self.asset_cache.as_ref())?;
        self.project = project;
        self.history = History::default();
        self.assets = assets;
        self.path = Some(path.to_owned());
        self.playhead = Time(0);
        self.playing = false;
        Ok(())
    }

    fn import_v1(&mut self, path: &Path) -> Result<ImportV1Result, ControlError> {
        let canonical = validate_existing_file(path)?;
        let bytes = read_bounded_canonical(&canonical, animathio_import_v1_limits())?;
        let (project, assets, report) = animathio_import_v1::import_v1_with_report(&bytes)?;
        self.assets = assets
            .into_iter()
            .map(|asset| (asset.id, asset.bytes.into()))
            .collect();
        self.project = project;
        self.history = History::default();
        self.path = None;
        self.playhead = Time(0);
        self.playing = false;
        Ok(ImportV1Result::new(report.warnings()))
    }
}

impl ControlHandler for HeadlessHandler {
    #[allow(clippy::too_many_lines)] // One arm per control method.
    fn handle(&mut self, call: Call) -> Result<Value, ControlError> {
        Ok(match call {
            Call::Export { params } => {
                let output = validate_output_file(&params.output)?;
                // Exporting over the open project file would destroy it; any
                // other destination exports normally.
                if let Some(project) = &self.path {
                    ensure_distinct_from_project(&output, project)?;
                }
                let range = animathio_core::TimeRange::new(
                    params.from,
                    params
                        .to
                        .unwrap_or_else(|| animathio_export::duration(&self.project)),
                )?;
                // Resolve plugin clips through the plugin host, mirroring the
                // headless `render.frame` path so MCP `export_video` works with
                // latex/graph clips when their plugins are installed.
                self.ensure_plugins();
                let (width, height) = animathio_export::resolution(&self.project);
                let project = &self.project;
                let assets = &self.assets;
                let plugins = &mut self.plugins;
                let mut exporter = animathio_export::Exporter::new(project, assets)
                    .map_err(|e| ControlError::Other(e.to_string()))?;
                if let Some(host) = plugins.as_mut() {
                    exporter.set_effect_processor(host.effect_processor());
                    exporter.set_audio_effect_processor(host.audio_effect_processor());
                    host.set_assets(assets.clone());
                }
                let destination = animathio_export::Destination {
                    path: output,
                    overwrite: params.overwrite,
                };
                let written = exporter
                    .export_to_file(
                        project,
                        range,
                        params.settings,
                        &destination,
                        |_| true,
                        |scene| match plugins {
                            Some(host) => host.resolve(&scene, (width, height)),
                            None => scene,
                        },
                    )
                    .map_err(ControlError::from)?;
                serde_json::to_value(written.display().to_string())?
            }
            Call::TitlesList => serde_json::to_value(crate::title_presets())?,
            Call::TitlesAdd { params } => {
                let (command, added) = crate::title_preset_command(&self.project, &params)?;
                self.history.execute(&mut self.project, &command)?;
                serde_json::to_value(added)?
            }
            Call::TemplatesSave { params } => serde_json::json!({
                "id": crate::save_project_template(&self.project, &self.assets, params)?,
            }),
            Call::TemplatesDelete { id } => {
                crate::delete_user_template(&id)?;
                serde_json::to_value(())?
            }
            Call::EffectsList => serde_json::to_value(self.effects_list())?,
            Call::AudioEffectsList => serde_json::to_value(self.audio_effects_list())?,
            Call::AudioEffectsAdd { params } => {
                serde_json::to_value(self.audio_effects_add(&params)?)?
            }
            Call::EffectsAdd { params } => serde_json::to_value(self.effects_add(&params)?)?,
            Call::PluginsList => {
                self.ensure_effect_plugins();
                let store = animathio_plugin_host::CommunityStore::at_default_location(None).ok();
                serde_json::to_value(crate::plugins_listing(
                    self.plugins.as_ref(),
                    store.as_ref(),
                ))?
            }
            Call::ElementsList => {
                self.ensure_effect_plugins();
                serde_json::to_value(crate::element_kinds_listing(self.plugins.as_ref()))?
            }
            Call::AnimationsList => {
                self.ensure_effect_plugins();
                serde_json::to_value(crate::animation_preset_infos(
                    self.plugins
                        .as_ref()
                        .map_or_default(PluginHost::animation_presets),
                ))?
            }
            Call::AnimationsApply { params } => {
                self.ensure_effect_plugins();
                let (command, applied) =
                    crate::animation_preset_command(&self.project, self.plugins.as_ref(), &params)?;
                self.history.execute(&mut self.project, &command)?;
                serde_json::to_value(applied)?
            }
            Call::ProjectGet => serde_json::to_value(self.state())?,
            Call::ProjectOpen { path } => {
                self.open(&path)?;
                serde_json::to_value(())?
            }
            Call::ProjectSave { path, overwrite } => {
                serde_json::to_value(self.save(path, overwrite)?)?
            }
            Call::CommandApply { command } => self.command_apply(&command)?,
            Call::HistoryUndo => serde_json::to_value(self.history.undo(&mut self.project)?)?,
            Call::HistoryRedo => serde_json::to_value(self.history.redo(&mut self.project)?)?,
            Call::RenderFrame { params } => {
                serde_json::to_value(self.render_frame_inner(&params)?)?
            }
            Call::RenderStatus | Call::RenderWaitPresented { .. } => {
                return Err(ControlError::Unsupported(
                    "render status is only available in the GUI editor".to_owned(),
                ));
            }
            Call::SelectionSet { .. } => serde_json::to_value(())?,
            Call::PlaybackSeek { time } => {
                self.playhead = time;
                self.playing = false;
                serde_json::to_value(())?
            }
            Call::PlaybackPlay => {
                self.playing = true;
                serde_json::to_value(())?
            }
            Call::PlaybackPause => {
                self.playing = false;
                serde_json::to_value(())?
            }
            Call::MediaAdd {
                path,
                source_script,
                source_hash,
            } => {
                let (id, bytes, command, result) = crate::prepare_media_import_with_source(
                    &self.project,
                    &path,
                    source_script.as_deref(),
                    source_hash.as_deref(),
                )?;
                crate::check_media_room(&self.project, &self.assets, &id, &bytes)?;
                self.history.execute(&mut self.project, &command)?;
                animathio_core::insert_asset(&mut self.assets, id, bytes);
                result
            }
            Call::MediaAddSequence { params } => {
                let (id, bytes, command, result) = crate::prepare_sequence_import_cached(
                    &self.project,
                    &params,
                    self.asset_cache.as_ref(),
                )?;
                crate::check_media_room(&self.project, &self.assets, &id, &bytes)?;
                self.history.execute(&mut self.project, &command)?;
                animathio_core::insert_asset(&mut self.assets, id, bytes);
                result
            }
            Call::AssetsImport { path } => serde_json::to_value(self.import_asset(&path)?)?,
            Call::TimelineList => serde_json::to_value(self.timeline())?,
            Call::ProjectImportV1 { path } => serde_json::to_value(self.import_v1(&path)?)?,
            Call::ProposeAutocuts { params } => serde_json::to_value(crate::propose_autocuts(
                &self.project,
                &self.assets,
                &params,
            )?)?,
            Call::ApplyAutocuts { proposal } => serde_json::to_value(crate::apply_autocuts(
                &mut self.project,
                &mut self.history,
                &proposal,
            )?)?,
            Call::ProposeDuck { params } => {
                serde_json::to_value(crate::propose_duck(&self.project, &self.assets, &params)?)?
            }
            Call::LearnNoise {
                clip,
                effect,
                range,
            } => {
                let command =
                    crate::learn_noise_command(&self.project, &self.assets, clip, effect, range)?;
                self.history.execute(&mut self.project, &command)?;

                serde_json::to_value(())?
            }
            Call::ApplyDuck { proposal } => serde_json::to_value(crate::apply_duck(
                &mut self.project,
                &mut self.history,
                &proposal,
            )?)?,
            Call::TrimSilence { params } => serde_json::to_value(crate::trim_silence(
                &mut self.project,
                &mut self.history,
                &self.assets,
                &params,
            )?)?,
            Call::MarkersList => serde_json::to_value(self.project.markers())?,
            Call::MarkersAdd { params } => {
                let (command, id) = crate::add_marker_command(&self.project, &params)?;
                self.history.execute(&mut self.project, &command)?;
                serde_json::to_value(crate::MarkerAdded { id })?
            }
            Call::MarkersRemove { id } => {
                self.history.execute(
                    &mut self.project,
                    &animathio_core::Command::RemoveMarker { id },
                )?;
                serde_json::to_value(())?
            }
            Call::BeatsDetect { params } => {
                serde_json::to_value(crate::analyze_beats(&self.project, &self.assets, &params)?)?
            }
            Call::BeatsAddMarkers { params } => {
                let detection = crate::analyze_beats(&self.project, &self.assets, &params.detect)?;
                serde_json::to_value(crate::apply_beat_markers(
                    &mut self.project,
                    &mut self.history,
                    &detection,
                    &params.options,
                )?)?
            }
            Call::SyncCutsToBeats { params } => {
                let detection = if params.source.needs_beats() {
                    Some(crate::analyze_beats(
                        &self.project,
                        &self.assets,
                        &params.detect,
                    )?)
                } else {
                    None
                };
                self.limits.probe_missing(&self.project, &self.assets);
                serde_json::to_value(crate::apply_sync_cuts(
                    &mut self.project,
                    &mut self.history,
                    detection.as_ref(),
                    &params,
                    &self.limits,
                )?)?
            }
            Call::DetectScenes { params } => serde_json::to_value(crate::detect_scenes(
                &self.project,
                &self.assets,
                &params,
                &std::sync::atomic::AtomicBool::new(false),
                &|_| {},
            )?)?,
            Call::SplitAtScenes { draft, markers } => {
                let command = crate::scene_command(&self.project, &draft, markers)?;
                self.history.execute(&mut self.project, &command)?;
                serde_json::json!({"applied": true})
            }
            Call::AutoReframe { params } => serde_json::to_value(crate::auto_reframe(
                &mut self.project,
                &mut self.history,
                &self.assets,
                &params,
            )?)?,
            Call::ChaptersExport { params } => {
                serde_json::to_value(crate::export_chapters(&self.project, &params)?)?
            }
            Call::SubtitlesGenerate { params } => serde_json::to_value(crate::generate_subtitles(
                &mut self.project,
                &mut self.history,
                &self.assets,
                &params,
                &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                &(std::sync::Arc::new(|_| {}) as crate::ProgressFn),
            )?)?,
            Call::SubtitlesExport { params } => {
                serde_json::to_value(crate::export_subtitles(&self.project, &params)?)?
            }
            Call::SubtitlesStyle { params } => serde_json::to_value(crate::apply_caption_style(
                &mut self.project,
                &mut self.history,
                &params,
            )?)?,
            Call::SubtitlesImport { params } => serde_json::to_value(crate::import_subtitles(
                &mut self.project,
                &mut self.history,
                &params,
            )?)?,
            call @ (Call::MathAdd { .. } | Call::GraphAdd { .. } | Call::ImportManim { .. }) => {
                let replace = matches!(&call, Call::ImportManim { params } if params.replace);
                if matches!(&call, Call::ImportManim { .. }) {
                    self.ensure_effect_plugins();
                }
                let result = crate::apply_authoring_call(
                    &mut self.project,
                    &mut self.history,
                    &mut self.assets,
                    &call,
                    self.plugins.as_ref(),
                )?;
                if replace {
                    self.path = None;
                    self.playhead = Time(0);
                    self.playing = false;
                }
                result
            }
        })
    }
}

/// Load a `.amio` archive or a `project.json` with `assets/<hash>` beside it. With a
/// cache, PNG sequences are streamed there and read on demand instead of held in memory.
fn load_project(
    path: &Path,
    cache: Option<&AssetCache>,
) -> Result<(Project, AssetMap), ControlError> {
    let canonical = validate_existing_file(path)?;
    let reader = BufReader::new(fs::File::open(&canonical)?);
    if canonical
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("amio"))
    {
        let bundle = match cache {
            Some(cache) => animathio_format::read_amio_cached(reader, Limits::default(), cache)?,
            None => read_amio(reader, Limits::default())?,
        };
        return Ok((bundle.project, bundle.assets));
    }
    let project: Project = read_json(reader)?;
    let mut created = Vec::new();
    let result = load_folder_assets(&canonical, &project, cache, &mut created);
    if result.is_err()
        && let Some(cache) = cache
    {
        // Like a failed archive load, a failed folder load leaves no new cache entries.
        cache.discard(&created);
    }
    Ok((project, result?))
}

fn load_folder_assets(
    project_path: &Path,
    project: &Project,
    cache: Option<&AssetCache>,
    created: &mut Vec<AssetId>,
) -> Result<AssetMap, ControlError> {
    let limits = Limits::default();
    let mut total = 0_u64;
    let mut assets = BTreeMap::new();
    for id in project.assets().keys() {
        let asset_path = project_path
            .parent()
            .unwrap_or(Path::new("."))
            .join("assets")
            .join(id.as_str());
        let file = crate::path::open_regular_file(&asset_path)?;
        let len = file.metadata().ok().map(|metadata| metadata.len());
        let remaining = Limits {
            asset_bytes: limits.asset_bytes.min(limits.total_bytes - total),
            ..limits
        };
        let bytes =
            animathio_format::read_asset(BufReader::new(file), id, len, remaining, cache, created)
                .map_err(|e| ControlError::InvalidPath(format!("{e}: {}", asset_path.display())))?;
        // Disk-backed sequences do not count against the in-memory budget.
        if bytes.in_memory().is_some() {
            total += bytes.len();
        }
        assets.insert(id.clone(), bytes);
    }
    Ok(assets)
}

fn animathio_import_v1_limits() -> u64 {
    animathio_import_v1::ImportLimits::default().inflated_bytes
}

/// Environment variable that overrides [`default_asset_cache_dir`].
pub const ASSET_CACHE_ENV: &str = "ANIMATHIO_ASSET_CACHE";

/// Where disk-backed PNG sequences live: `$ANIMATHIO_ASSET_CACHE` when set, else the
/// per-user cache directory (`~/.cache/animathio/assets` on Linux). `None` when there is no
/// per-user directory: a shared location such as the system temp directory is never used,
/// and sequences then stay in memory.
#[must_use]
pub fn default_asset_cache_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(ASSET_CACHE_ENV).filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    directories::BaseDirs::new().map(|base| base.cache_dir().join("animathio").join("assets"))
}

/// Open (creating and pruning) the asset cache at [`default_asset_cache_dir`].
pub fn open_default_asset_cache() -> Result<AssetCache, animathio_format::Error> {
    let dir = default_asset_cache_dir().ok_or_else(|| {
        animathio_format::Error::Invalid("no per-user cache directory".to_owned())
    })?;
    AssetCache::open(dir)
}

fn plugin_cache_dir() -> PathBuf {
    directories::BaseDirs::new().map_or_else(
        || std::env::temp_dir().join("animathio-plugin-cache"),
        |base| base.cache_dir().join("animathio").join("plugins"),
    )
}

/// Load bundles from explicit, executable-relative and per-user locations.
fn load_plugins() -> Option<PluginHost> {
    let community = animathio_plugin_host::CommunityStore::at_default_location(None).ok();
    let community_on = community
        .as_ref()
        .is_some_and(|store| store.settings().enabled);
    let dirs = animathio_plugin_host::plugin_search_dirs();
    // The per-user folder only counts while the community switch is on.
    let has_plugins = dirs
        .iter()
        .filter(|dir| !dir.community || community_on)
        .any(|dir| {
            fs::read_dir(&dir.path).is_ok_and(|entries| {
                entries.filter_map(Result::ok).any(|entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext == "amplugin")
                })
            })
        });
    if !has_plugins {
        eprintln!(
            "no plugin bundles found; plugin clips render as placeholders and fail to export \
             (run scripts/build-plugins.sh or set ANIMATHIO_PLUGIN_DIR)"
        );
        return None;
    }
    let mut host = match PluginHost::new(plugin_cache_dir()) {
        Ok(host) => host,
        Err(error) => {
            eprintln!("plugin host unavailable: {error}");
            return None;
        }
    };
    for problem in host.load_discovered_plugins() {
        eprintln!("plugin load problem: {problem}");
    }
    Some(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use animathio_core::{
        Asset, Clip, ClipId, Command, TICKS_PER_SECOND, TimeRange, Track, TrackId,
    };

    /// A handler whose project references one asset, so plain-JSON saves
    /// write it to `assets/`.
    fn json_project_with_asset(bytes: &[u8]) -> HeadlessHandler {
        let id = AssetId::of(bytes);
        let mut handler = HeadlessHandler::new();
        handler
            .assets
            .insert(id.clone(), animathio_core::AssetBytes::from(bytes));
        handler
            .handle(Call::CommandApply {
                command: Command::AddAsset {
                    id,
                    asset: Asset {
                        name: "media.bin".to_owned(),
                        media_type: "application/octet-stream".to_owned(),
                    },
                },
            })
            .unwrap();
        handler
    }

    #[test]
    fn json_save_writes_assets_atomically() {
        let bytes = b"media-bytes";
        let id = AssetId::of(bytes);
        let mut handler = json_project_with_asset(bytes);
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("project.json");
        handler
            .handle(Call::ProjectSave {
                path: Some(json.clone()),
                overwrite: false,
            })
            .unwrap();
        let assets_dir = dir.path().join("assets");
        assert_eq!(
            fs::read(assets_dir.join(id.as_str())).unwrap(),
            bytes,
            "the asset is written next to the JSON project"
        );
        let entries: Vec<_> = fs::read_dir(&assets_dir).unwrap().collect();
        assert_eq!(entries.len(), 1, "no temp file survives the save");

        handler
            .handle(Call::ProjectSave {
                path: None,
                overwrite: false,
            })
            .unwrap();
        assert_eq!(fs::read(assets_dir.join(id.as_str())).unwrap(), bytes);

        // Re-saving with new bytes replaces the asset set in place, still
        // leaving only complete, hash-named files.
        let next = b"replacement";
        let next_id = AssetId::of(next);
        handler.assets.remove(&id);
        handler
            .handle(Call::CommandApply {
                command: Command::RemoveAsset { id: id.clone() },
            })
            .unwrap();
        handler
            .assets
            .insert(next_id.clone(), animathio_core::AssetBytes::from(&next[..]));
        handler
            .handle(Call::CommandApply {
                command: Command::AddAsset {
                    id: next_id.clone(),
                    asset: Asset {
                        name: "media2.bin".to_owned(),
                        media_type: "application/octet-stream".to_owned(),
                    },
                },
            })
            .unwrap();
        handler
            .handle(Call::ProjectSave {
                path: None,
                overwrite: false,
            })
            .unwrap();
        assert_eq!(fs::read(assets_dir.join(next_id.as_str())).unwrap(), next);
        let entries: Vec<_> = fs::read_dir(&assets_dir).unwrap().collect();
        assert_eq!(entries.len(), 2, "old asset kept, new one added, no temps");
        for entry in entries {
            assert_eq!(
                entry.unwrap().file_name().len(),
                64,
                "only hash-named files"
            );
        }
    }

    #[test]
    fn a_v1_import_returns_its_warnings() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../import-v1/tests/fixtures");
        let mut handler = HeadlessHandler::new();
        let clean = handler
            .project_import_v1(fixtures.join("empty.animathio"))
            .unwrap();
        assert_eq!(clean, ImportV1Result::default());
        let lossy = handler
            .project_import_v1(fixtures.join("missing-media.animathio"))
            .unwrap();
        assert!(
            lossy.warnings.iter().any(|w| w.contains("missing")),
            "{lossy:?}"
        );

        let many = ImportV1Result::new(&vec!["x".to_owned(); 250]);
        assert_eq!(many.warnings.len(), 201);
        assert_eq!(many.warnings[200], "and 50 more");
    }

    #[test]
    fn saving_never_replaces_another_file_unasked() {
        let mut handler = json_project_with_asset(b"media-bytes");
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("own.amio");
        let other = dir.path().join("other.amio");
        let notes = dir.path().join("notes.txt");
        fs::write(&other, b"another project").unwrap();
        fs::write(&notes, b"notes").unwrap();
        handler.project_save(Some(own.clone()), false).unwrap();

        let error = handler.project_save(Some(other.clone()), false);
        assert!(
            matches!(error, Err(ControlError::AlreadyExists(_))),
            "{error:?}"
        );
        assert_eq!(fs::read(&other).unwrap(), b"another project");
        // Not a project file name: refused with and without the flag.
        for overwrite in [false, true] {
            assert!(
                handler
                    .project_save(Some(notes.clone()), overwrite)
                    .is_err()
            );
        }
        assert_eq!(fs::read(&notes).unwrap(), b"notes");

        // The project's own file needs no flag, named or not, and is still the save target.
        let saved = handler.project_save(None, false).unwrap();
        assert_eq!(Path::new(&saved), own.canonicalize().unwrap());
        handler.project_save(Some(own), false).unwrap();
        handler.project_save(Some(other.clone()), true).unwrap();
        assert!(load_project(&other, None).is_ok());
    }

    #[test]
    fn failed_asset_write_leaves_previous_files_intact() {
        let bytes = b"original-media";
        let id = AssetId::of(bytes);
        let mut handler = json_project_with_asset(bytes);
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("project.json");
        handler
            .handle(Call::ProjectSave {
                path: Some(json.clone()),
                overwrite: false,
            })
            .unwrap();
        let assets_dir = dir.path().join("assets");
        assert_eq!(fs::read(assets_dir.join(id.as_str())).unwrap(), bytes);

        let previous_json = fs::read(&json).unwrap();

        let replacement = b"replacement-media";
        let replacement_id = AssetId::of(replacement);
        handler.assets.remove(&id);
        handler
            .handle(Call::CommandApply {
                command: Command::RemoveAsset { id },
            })
            .unwrap();
        handler.assets.insert(
            replacement_id.clone(),
            animathio_core::AssetBytes::from(&replacement[..]),
        );
        handler
            .handle(Call::CommandApply {
                command: Command::AddAsset {
                    id: replacement_id.clone(),
                    asset: Asset {
                        name: "media2.bin".to_owned(),
                        media_type: "application/octet-stream".to_owned(),
                    },
                },
            })
            .unwrap();
        // An existing directory at the destination makes persist fail on
        // every platform, including privileged test runners.
        let blocked = assets_dir.join(replacement_id.as_str());
        fs::create_dir(&blocked).unwrap();
        assert!(
            handler
                .handle(Call::ProjectSave {
                    path: None,
                    overwrite: false,
                })
                .is_err()
        );
        assert_eq!(fs::read(&json).unwrap(), previous_json);
        fs::remove_dir(blocked).unwrap();
        let entries: Vec<_> = fs::read_dir(&assets_dir).unwrap().collect();
        assert_eq!(entries.len(), 1, "the failed save added no temp files");
        assert_eq!(
            entries[0].as_ref().unwrap().file_name(),
            std::ffi::OsStr::new(AssetId::of(b"original-media").as_str())
        );
        assert_eq!(
            fs::read(assets_dir.join(AssetId::of(b"original-media").as_str())).unwrap(),
            b"original-media",
            "the previous asset is intact"
        );
        assert!(json.is_file(), "the previous project file is intact");
    }

    #[test]
    fn json_save_partial_asset_failure_preserves_old_manifest() {
        let mut handler = json_project_with_asset(b"original");
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("project.json");
        handler
            .handle(Call::ProjectSave {
                path: Some(json.clone()),
                overwrite: false,
            })
            .unwrap();
        let previous = fs::read(&json).unwrap();
        let mut ids = Vec::new();
        for bytes in [b"first".as_slice(), b"second".as_slice()] {
            let id = AssetId::of(bytes);
            handler
                .assets
                .insert(id.clone(), animathio_core::AssetBytes::from(bytes));
            handler
                .handle(Call::CommandApply {
                    command: Command::AddAsset {
                        id: id.clone(),
                        asset: Asset {
                            name: "new".into(),
                            media_type: "image/png".into(),
                        },
                    },
                })
                .unwrap();
            ids.push(id);
        }
        ids.sort();
        fs::create_dir(dir.path().join("assets").join(ids[1].as_str())).unwrap();
        assert!(
            handler
                .handle(Call::ProjectSave {
                    path: None,
                    overwrite: false,
                })
                .is_err()
        );
        assert!(dir.path().join("assets").join(ids[0].as_str()).is_file());
        assert_eq!(fs::read(&json).unwrap(), previous);
        let (project, _) = load_project(&json, None).unwrap();
        assert_eq!(project.assets().len(), 1);
    }

    #[test]
    fn json_save_rejects_missing_bytes_before_publishing_manifest() {
        let mut handler = json_project_with_asset(b"asset");
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("project.json");
        handler
            .handle(Call::ProjectSave {
                path: Some(json.clone()),
                overwrite: false,
            })
            .unwrap();
        let previous = fs::read(&json).unwrap();
        handler.assets.clear();
        assert!(
            handler
                .handle(Call::ProjectSave {
                    path: None,
                    overwrite: false,
                })
                .is_err()
        );
        assert_eq!(fs::read(json).unwrap(), previous);
    }

    #[test]
    fn command_apply_and_history_round_trip() {
        let mut handler = HeadlessHandler::new();
        let track = Track::new(TrackId(1), "Text");
        handler
            .handle(Call::CommandApply {
                command: Command::AddTrack { track, index: 0 },
            })
            .unwrap();
        let clip = Clip::new(
            ClipId(1),
            animathio_plugin_api::sources::text("hi".to_owned(), 0.08, [255, 255, 255, 255]),
            TimeRange::new(Time(0), Time(TICKS_PER_SECOND)).unwrap(),
        );
        handler
            .handle(Call::CommandApply {
                command: Command::AddClip {
                    track: TrackId(1),
                    clip,
                },
            })
            .unwrap();
        assert_eq!(handler.project().tracks().len(), 1);

        let undone: bool =
            serde_json::from_value(handler.handle(Call::HistoryUndo).unwrap()).unwrap();
        assert!(undone);
        assert!(handler.project().tracks()[0].clips().is_empty());

        let redone: bool =
            serde_json::from_value(handler.handle(Call::HistoryRedo).unwrap()).unwrap();
        assert!(redone);
        assert_eq!(handler.project().tracks()[0].clips().len(), 1);
    }

    #[test]
    fn timeline_lists_clips_with_kind_labels() {
        let mut handler = HeadlessHandler::new();
        let track = Track::new(TrackId(1), "Text");
        handler
            .handle(Call::CommandApply {
                command: Command::AddTrack { track, index: 0 },
            })
            .unwrap();
        let timeline: Timeline =
            serde_json::from_value(handler.handle(Call::TimelineList).unwrap()).unwrap();
        assert_eq!(timeline.tracks.len(), 1);
        assert_eq!(timeline.tracks[0].name, "Text");
    }

    #[test]
    fn render_frame_returns_png_bytes() {
        let mut handler = HeadlessHandler::new();
        handler
            .handle(Call::CommandApply {
                command: Command::AddTrack {
                    track: Track::new(TrackId(1), "Text"),
                    index: 0,
                },
            })
            .unwrap();
        let result: RenderFrameResult = serde_json::from_value(
            handler
                .handle(Call::RenderFrame {
                    params: RenderFrameParams {
                        time: Time(0),
                        width: 32,
                        height: 32,
                        output: None,
                        overwrite: false,
                    },
                })
                .unwrap(),
        )
        .unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(result.base64.unwrap())
            .unwrap();
        assert_eq!(&decoded[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(result.size, (32, 32));
    }

    #[test]
    fn import_asset_registers_bytes_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("image.png");
        // A minimal 1x1 transparent PNG.
        let png: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
            0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0a, b'I',
            b'D', b'A', b'T', 0x08, 0xd7, 0x63, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0a, b'I',
            b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
        ];
        std::fs::write(&file, png).unwrap();
        let info: AssetInfo =
            serde_json::from_value(handler_import(&mut HeadlessHandler::new(), &file).unwrap())
                .unwrap();
        assert_eq!(info.media_type, "image/png");
        assert_eq!(info.name, "image.png");
    }

    fn handler_import(handler: &mut HeadlessHandler, path: &Path) -> Result<Value, ControlError> {
        handler.handle(Call::AssetsImport {
            path: path.to_owned(),
        })
    }

    fn text_project() -> HeadlessHandler {
        let mut handler = HeadlessHandler::new();
        handler.plugins = Some(animathio_plugin_host::test_support::host());
        let range = TimeRange::new(Time(0), Time(TICKS_PER_SECOND / 5)).unwrap();
        for command in [
            Command::SetSettings {
                width: 64,
                height: 36,
                frame_rate: animathio_core::FrameRate::new(30, 1).unwrap(),
                background: [0, 0, 0, 255],
                duration: Time(TICKS_PER_SECOND / 5),
            },
            Command::AddTrack {
                track: Track::new(TrackId(1), "Text"),
                index: 0,
            },
            Command::AddClip {
                track: TrackId(1),
                clip: Clip::new(
                    ClipId(1),
                    animathio_plugin_api::sources::text(
                        "export".to_owned(),
                        0.2,
                        [255, 255, 255, 255],
                    ),
                    range,
                ),
            },
        ] {
            handler.handle(Call::CommandApply { command }).unwrap();
        }
        handler
    }

    #[test]
    fn export_fails_when_a_plugin_clip_cannot_be_resolved() {
        let mut handler = text_project();
        // A host that loaded no plugins, as when the bundles were not built.
        let cache = tempfile::tempdir().unwrap();
        handler.plugins = Some(PluginHost::new(cache.path()).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("clip.mp4");
        let error = handler
            .handle(Call::Export {
                params: export_params(output.clone(), false),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("clip 1"), "{error}");
        assert!(error.contains("org.animathio.text"), "{error}");
        assert!(!output.exists(), "a failed export leaves no file behind");
    }

    #[test]
    fn effect_parameters_are_range_checked_on_apply() {
        let mut handler = text_project();
        let add = |handler: &mut HeadlessHandler, amount: f64| {
            handler.handle(Call::EffectsAdd {
                params: crate::EffectAddParams {
                    clip: ClipId(1),
                    plugin: "org.animathio.effects-basic".into(),
                    effect: "grayscale".into(),
                    params: BTreeMap::from([("amount".to_owned(), amount)]),
                    index: None,
                },
            })
        };
        assert!(add(&mut handler, 5.0).is_err(), "override above max");
        assert!(add(&mut handler, 0.5).is_ok());
        let set = |handler: &mut HeadlessHandler, value: f64| {
            handler.handle(Call::CommandApply {
                command: Command::SetEffectParam {
                    id: ClipId(1),
                    effect: animathio_core::EffectId(0),
                    name: "amount".into(),
                    value: Some(value),
                },
            })
        };
        assert!(set(&mut handler, 5.0).is_err());
        assert!(set(&mut handler, 1.0).is_ok());
        let keyframe = |value: f64| Command::AddKeyframe {
            id: ClipId(1),
            target: animathio_core::Target::Effect {
                effect: animathio_core::EffectId(0),
                param: "amount".into(),
            },
            time: Time(0),
            keyframe: animathio_core::Keyframe {
                value: value.into(),
                interpolation: animathio_core::Interpolation::default(),
            },
        };
        assert!(
            handler
                .handle(Call::CommandApply {
                    command: keyframe(5.0)
                })
                .is_err()
        );
        assert!(
            handler
                .handle(Call::CommandApply {
                    command: keyframe(0.25)
                })
                .is_ok()
        );
    }

    fn export_params(output: PathBuf, overwrite: bool) -> crate::method::ExportParams {
        crate::method::ExportParams {
            output,
            from: Time(0),
            to: None,
            settings: animathio_export::Settings::default(),
            overwrite,
        }
    }

    #[test]
    fn export_creates_missing_parents_and_requires_overwrite() {
        let mut handler = text_project();
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("missing/sub/clip.mp4");

        let written: String = serde_json::from_value(
            handler
                .handle(Call::Export {
                    params: export_params(output.clone(), false),
                })
                .unwrap(),
        )
        .unwrap();
        // The control surface returns the canonicalized parent with the
        // requested tail, which equals the file's canonical path.
        assert_eq!(Path::new(&written), output.canonicalize().unwrap());
        assert!(output.is_file());
        let entries: Vec<_> = fs::read_dir(output.parent().unwrap()).unwrap().collect();
        assert_eq!(
            entries.len(),
            1,
            "no temporary file survives a successful export"
        );

        let rejected = handler
            .handle(Call::Export {
                params: export_params(output.clone(), false),
            })
            .unwrap_err();
        assert!(
            // Compare canonical forms: Windows reports `\\?\` or 8.3 short paths.
            matches!(
                rejected,
                ControlError::AlreadyExists(ref path)
                    if path.canonicalize().ok() == output.canonicalize().ok()
            ),
            "{rejected:?}"
        );

        handler
            .handle(Call::Export {
                params: export_params(output.clone(), true),
            })
            .unwrap();
        assert!(output.is_file());
    }

    #[test]
    fn export_selects_webm_through_settings_and_rejects_a_clashing_name() {
        let mut handler = text_project();
        let dir = tempfile::tempdir().unwrap();
        let webm = |output: PathBuf| {
            let mut params = export_params(output, false);
            params.settings.format = animathio_export::Format::Webm;
            params
        };
        let output = dir.path().join("clip.webm");
        handler
            .handle(Call::Export {
                params: webm(output.clone()),
            })
            .unwrap();
        let bytes = fs::read(&output).unwrap();
        assert!(bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]), "EBML header");

        // The default format is MP4, so a `.webm` name without `settings.format` is refused
        // (and so is the reverse), leaving nothing behind.
        let clash = dir.path().join("other.webm");
        let error = handler
            .handle(Call::Export {
                params: export_params(clash.clone(), false),
            })
            .unwrap_err();
        assert!(error.to_string().contains("ends in .webm"), "{error}");
        let error = handler
            .handle(Call::Export {
                params: webm(dir.path().join("other.mp4")),
            })
            .unwrap_err();
        assert!(error.to_string().contains("ends in .mp4"), "{error}");
        assert!(!clash.exists() && !dir.path().join("other.mp4").exists());

        // Settings JSON from before the format field still means MP4.
        let params: crate::method::ExportParams =
            serde_json::from_value(serde_json::json!({"output": "x.mp4"})).unwrap();
        assert_eq!(params.settings.format, animathio_export::Format::Mp4);
    }

    #[test]
    fn export_refuses_the_open_project_file_and_leaves_it_untouched() {
        let mut handler = text_project();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project.amio");
        std::fs::write(&project, b"x").unwrap();
        handler.path = Some(project.clone());
        let error = handler
            .handle(Call::Export {
                params: export_params(project.clone(), true),
            })
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("the output path is the open project file"),
            "{error}"
        );
        assert_eq!(std::fs::read(&project).unwrap(), b"x", "project untouched");
    }

    #[test]
    fn render_frame_refuses_project_alias() {
        let mut handler = text_project();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project.amio");
        std::fs::write(&project, b"x").unwrap();
        let alias = dir.path().join("alias.png");
        std::fs::hard_link(&project, &alias).unwrap();
        handler.path = Some(project.clone());
        let error = handler
            .handle(Call::RenderFrame {
                params: RenderFrameParams {
                    time: Time(0),
                    width: 16,
                    height: 16,
                    output: Some(alias),
                    overwrite: true,
                },
            })
            .unwrap_err();
        assert!(error.to_string().contains("open project file"));
        assert_eq!(std::fs::read(project).unwrap(), b"x");
    }

    fn frame_params(output: Option<PathBuf>, overwrite: bool) -> RenderFrameParams {
        RenderFrameParams {
            time: Time(0),
            width: 16,
            height: 16,
            output,
            overwrite,
        }
    }

    #[test]
    fn render_frame_requires_png_extension() {
        let mut handler = text_project();
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join(".bashrc");
        std::fs::write(&victim, b"keep").unwrap();
        for name in [".bashrc", "frame.txt", "frame"] {
            let error = handler
                .handle(Call::RenderFrame {
                    params: frame_params(Some(dir.path().join(name)), true),
                })
                .unwrap_err();
            assert!(error.to_string().contains(".png"), "{error}");
        }
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        // The extension check is case-insensitive.
        handler
            .handle(Call::RenderFrame {
                params: frame_params(Some(dir.path().join("UPPER.PNG")), false),
            })
            .unwrap();
        assert!(dir.path().join("UPPER.PNG").is_file());
    }

    #[test]
    fn render_frame_refuses_existing_output_without_overwrite() {
        let mut handler = text_project();
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("frame.png");
        std::fs::write(&output, b"old").unwrap();
        let error = handler
            .handle(Call::RenderFrame {
                params: frame_params(Some(output.clone()), false),
            })
            .unwrap_err();
        assert!(matches!(error, ControlError::AlreadyExists(_)), "{error}");
        assert_eq!(std::fs::read(&output).unwrap(), b"old");
        handler
            .handle(Call::RenderFrame {
                params: frame_params(Some(output.clone()), true),
            })
            .unwrap();
        assert_eq!(&std::fs::read(&output).unwrap()[..4], b"\x89PNG");
    }

    #[test]
    fn render_frame_caps_frame_size() {
        let mut handler = text_project();
        let dir = tempfile::tempdir().unwrap();
        let oversized = |width, height, output| RenderFrameParams {
            time: Time(0),
            width,
            height,
            output,
            overwrite: false,
        };
        // Inline frames: long side and pixel count are capped, with a hint to use `output`.
        let error = handler
            .handle(Call::RenderFrame {
                params: oversized(4096, 16, None),
            })
            .unwrap_err();
        assert!(error.to_string().contains("pass `output`"), "{error}");
        assert_eq!(error.code(), -32_602);
        assert!(
            handler
                .handle(Call::RenderFrame {
                    params: oversized(2048, 2048, None),
                })
                .is_err()
        );
        // File frames have a larger cap, enforced before any allocation.
        let png = dir.path().join("big.png");
        for (width, height) in [(16_000, 16_000), (8193, 1), (8192, 8192)] {
            let error = handler
                .handle(Call::RenderFrame {
                    params: oversized(width, height, Some(png.clone())),
                })
                .unwrap_err();
            assert!(error.to_string().contains("too large"), "{error}");
        }
        assert!(!png.exists());
    }

    #[test]
    fn export_to_another_file_still_works_while_a_project_is_open() {
        // Regression: the guard must refuse only the project file itself,
        // never every export that runs while a project is open.
        let mut handler = text_project();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project.amio");
        std::fs::write(&project, b"x").unwrap();
        handler.path = Some(project.clone());
        let output = dir.path().join("out.mp4");
        handler
            .handle(Call::Export {
                params: export_params(output.clone(), false),
            })
            .unwrap();
        assert!(output.is_file());
        assert_eq!(std::fs::read(&project).unwrap(), b"x", "project untouched");
    }
}
