//! The [`ControlHandler`] trait: dispatch and deferred completion, plus typed
//! convenience accessors built on top of it.

use crate::{
    ControlError,
    method::{
        AssetInfo, Call, ClipAdded, GraphAddParams, ImportManimParams, ImportManimResult,
        MathAddParams, ProjectState, RenderFrameParams, RenderFrameResult, RenderStatus, Timeline,
    },
};
use serde::de::DeserializeOwned;
use serde_json::Value;

/// A completion wait that owns its state and runs outside the server's handler lock.
pub type ControlReply = Box<dyn FnOnce() -> Result<Value, ControlError> + Send>;

/// Handles one parsed control call, returning its JSON result.
///
/// The editor implements this by routing the call onto the UI thread and
/// returning the serialized result; [`crate::HeadlessHandler`] implements it
/// directly against an in-memory project.
pub trait ControlHandler {
    /// Execute one call and return its result as JSON.
    fn handle(&mut self, call: Call) -> Result<Value, ControlError>;

    /// Start a call, returning its completion wait. The default executes inline;
    /// editor bridges override this to release the shared lock before waiting.
    fn defer(&mut self, call: Call) -> ControlReply {
        let result = self.handle(call);
        Box::new(move || result)
    }

    /// Read the project and session state.
    fn project_get(&mut self) -> Result<ProjectState, ControlError> {
        from_value(self.handle(Call::ProjectGet)?)
    }

    /// Load a project file.
    fn project_open(&mut self, path: std::path::PathBuf) -> Result<(), ControlError> {
        let () = from_value(self.handle(Call::ProjectOpen { path })?)?;
        Ok(())
    }

    /// Save the project, returning the path it was written to. A `path` that names an existing
    /// file other than the project's own needs `overwrite`.
    fn project_save(
        &mut self,
        path: Option<std::path::PathBuf>,
        overwrite: bool,
    ) -> Result<String, ControlError> {
        from_value(self.handle(Call::ProjectSave { path, overwrite })?)
    }

    /// Apply a command through the shared history.
    fn command_apply(&mut self, command: animathio_core::Command) -> Result<(), ControlError> {
        let () = from_value(self.handle(Call::CommandApply { command })?)?;
        Ok(())
    }

    /// Undo the last command, returning whether an edit was undone.
    fn history_undo(&mut self) -> Result<bool, ControlError> {
        from_value(self.handle(Call::HistoryUndo)?)
    }

    /// Redo the last undone command, returning whether an edit was redone.
    fn history_redo(&mut self) -> Result<bool, ControlError> {
        from_value(self.handle(Call::HistoryRedo)?)
    }

    /// Render one frame.
    fn render_frame(
        &mut self,
        params: RenderFrameParams,
    ) -> Result<RenderFrameResult, ControlError> {
        from_value(self.handle(Call::RenderFrame { params })?)
    }

    /// Read preview render/presentation status and latest playback statistics.
    fn render_status(&mut self) -> Result<RenderStatus, ControlError> {
        from_value(self.handle(Call::RenderStatus)?)
    }

    /// Wait until the viewer paints at least `generation` (defaults to current).
    fn render_wait_presented(
        &mut self,
        generation: Option<u64>,
        timeout_ms: Option<u64>,
    ) -> Result<RenderStatus, ControlError> {
        from_value(self.handle(Call::RenderWaitPresented {
            generation,
            timeout_ms,
        })?)
    }

    /// Replace the editor's clip selection.
    fn selection_set(
        &mut self,
        clips: Vec<animathio_core::ClipId>,
        primary: Option<animathio_core::ClipId>,
    ) -> Result<(), ControlError> {
        let () = from_value(self.handle(Call::SelectionSet { clips, primary })?)?;
        Ok(())
    }

    /// Export an offline MP4 and return its destination after completion.
    fn export_video(
        &mut self,
        params: crate::method::ExportParams,
    ) -> Result<String, ControlError> {
        from_value(self.handle(Call::Export { params })?)
    }

    /// Move the playhead.
    fn playback_seek(&mut self, time: animathio_core::Time) -> Result<(), ControlError> {
        let () = from_value(self.handle(Call::PlaybackSeek { time })?)?;
        Ok(())
    }

    /// Start playback.
    fn playback_play(&mut self) -> Result<(), ControlError> {
        let () = from_value(self.handle(Call::PlaybackPlay)?)?;
        Ok(())
    }

    /// Pause playback.
    fn playback_pause(&mut self) -> Result<(), ControlError> {
        let () = from_value(self.handle(Call::PlaybackPause)?)?;
        Ok(())
    }

    /// Import asset bytes from a filesystem path.
    fn assets_import(&mut self, path: std::path::PathBuf) -> Result<AssetInfo, ControlError> {
        from_value(self.handle(Call::AssetsImport { path })?)
    }

    /// Read the timeline summary.
    fn timeline_list(&mut self) -> Result<Timeline, ControlError> {
        from_value(self.handle(Call::TimelineList)?)
    }

    /// Import a v1 `.animathio` project, replacing the current one.
    fn project_import_v1(
        &mut self,
        path: std::path::PathBuf,
    ) -> Result<crate::ImportV1Result, ControlError> {
        from_value(self.handle(Call::ProjectImportV1 { path })?)
    }

    /// List bundled title compositions and fields.
    fn titles_list(&mut self) -> Result<Vec<crate::TitlePreset>, ControlError> {
        from_value(self.handle(Call::TitlesList)?)
    }

    /// Add an animated linked title composition as one undo step.
    fn titles_add(&mut self, params: crate::TitleAddParams) -> Result<ClipAdded, ControlError> {
        from_value(self.handle(Call::TitlesAdd { params })?)
    }

    /// List the loaded bundled plugins and the installed community plugins.
    fn plugins_list(&mut self) -> Result<crate::PluginsListing, ControlError> {
        from_value(self.handle(Call::PluginsList)?)
    }

    /// List available library element kinds (math objects and element plugins) with parameter schemas.
    fn elements_list(&mut self) -> Result<crate::ElementKindsListing, ControlError> {
        from_value(self.handle(Call::ElementsList)?)
    }

    /// List the presets provided by loaded animation-preset plugins.
    fn animations_list(&mut self) -> Result<Vec<crate::AnimationPresetInfo>, ControlError> {
        from_value(self.handle(Call::AnimationsList)?)
    }

    /// Apply an animation preset to a clip as one undo step.
    fn animations_apply(
        &mut self,
        params: crate::AnimationApplyParams,
    ) -> Result<crate::AnimationApplied, ControlError> {
        from_value(self.handle(Call::AnimationsApply { params })?)
    }

    /// List the filters provided by loaded effect plugins.
    fn effects_list(&mut self) -> Result<Vec<crate::EffectInfo>, ControlError> {
        from_value(self.handle(Call::EffectsList)?)
    }

    /// Add a plugin effect to a clip.
    fn effects_add(
        &mut self,
        params: crate::EffectAddParams,
    ) -> Result<crate::EffectAdded, ControlError> {
        from_value(self.handle(Call::EffectsAdd { params })?)
    }

    /// List the filters provided by loaded audio-effect plugins.
    fn audio_effects_list(&mut self) -> Result<Vec<crate::EffectInfo>, ControlError> {
        from_value(self.handle(Call::AudioEffectsList)?)
    }

    /// Add an audio effect to a clip or track.
    fn audio_effects_add(
        &mut self,
        params: crate::AudioEffectAddParams,
    ) -> Result<crate::AudioEffectAdded, ControlError> {
        from_value(self.handle(Call::AudioEffectsAdd { params })?)
    }

    /// Add a LaTeX plugin clip.
    fn math_add(&mut self, params: MathAddParams) -> Result<ClipAdded, ControlError> {
        from_value(self.handle(Call::MathAdd { params })?)
    }

    /// Add a graph plugin clip.
    fn graph_add(&mut self, params: GraphAddParams) -> Result<ClipAdded, ControlError> {
        from_value(self.handle(Call::GraphAdd { params })?)
    }

    /// Import a Manim scene, appending to or replacing the current project.
    fn import_manim(
        &mut self,
        params: ImportManimParams,
    ) -> Result<ImportManimResult, ControlError> {
        from_value(self.handle(Call::ImportManim { params })?)
    }

    /// Propose automatic cuts for review without mutation.
    fn propose_autocuts(
        &mut self,
        params: crate::AutocutParams,
    ) -> Result<crate::AutocutProposal, ControlError> {
        from_value(self.handle(Call::ProposeAutocuts { params })?)
    }
    /// Apply enabled cuts as one undo step.
    fn apply_autocuts(
        &mut self,
        proposal: crate::AutocutProposal,
    ) -> Result<crate::TrimSilenceResult, ControlError> {
        from_value(self.handle(Call::ApplyAutocuts { proposal })?)
    }
    /// Propose auto-ducking of music under speech without mutation.
    fn propose_duck(
        &mut self,
        params: crate::DuckParams,
    ) -> Result<crate::DuckProposal, ControlError> {
        from_value(self.handle(Call::ProposeDuck { params })?)
    }
    /// Apply a reviewed duck proposal as one undo step.
    fn apply_duck(
        &mut self,
        proposal: crate::DuckProposal,
    ) -> Result<crate::DuckResult, ControlError> {
        from_value(self.handle(Call::ApplyDuck { proposal })?)
    }
    /// List the project's timeline markers.
    fn markers_list(&mut self) -> Result<Vec<animathio_core::Marker>, ControlError> {
        from_value(self.handle(Call::MarkersList)?)
    }
    /// Add a timeline marker.
    fn markers_add(
        &mut self,
        params: crate::MarkerAddParams,
    ) -> Result<crate::MarkerAdded, ControlError> {
        from_value(self.handle(Call::MarkersAdd { params })?)
    }
    /// Remove a timeline marker.
    fn markers_remove(&mut self, id: animathio_core::MarkerId) -> Result<(), ControlError> {
        let () = from_value(self.handle(Call::MarkersRemove { id })?)?;
        Ok(())
    }
    /// Analyse tempo and beats without mutation.
    fn beats_detect(
        &mut self,
        params: crate::BeatDetectParams,
    ) -> Result<crate::BeatDetection, ControlError> {
        from_value(self.handle(Call::BeatsDetect { params })?)
    }
    /// Add markers at detected beats as one undo step.
    fn beats_add_markers(
        &mut self,
        params: crate::BeatMarkersParams,
    ) -> Result<crate::BeatMarkersResult, ControlError> {
        from_value(self.handle(Call::BeatsAddMarkers { params })?)
    }
    /// Snap or split the selected clips at beats/markers as one undo step.
    fn sync_cuts_to_beats(
        &mut self,
        params: crate::SyncCutsParams,
    ) -> Result<crate::SyncCutsResult, ControlError> {
        from_value(self.handle(Call::SyncCutsToBeats { params })?)
    }
    /// Export the markers as a chapter list.
    fn chapters_export(
        &mut self,
        params: crate::ChaptersExportParams,
    ) -> Result<crate::ChaptersExportResult, ControlError> {
        from_value(self.handle(Call::ChaptersExport { params })?)
    }
    /// Detect silent audio and ripple-remove it, returning the removed ranges.
    fn trim_silence(
        &mut self,
        params: crate::TrimSilenceParams,
    ) -> Result<crate::TrimSilenceResult, ControlError> {
        from_value(self.handle(Call::TrimSilence { params })?)
    }

    /// Analyse scene changes without mutating the project.
    fn detect_scenes(
        &mut self,
        params: crate::SceneParams,
    ) -> Result<crate::SceneDraft, ControlError> {
        from_value(self.handle(Call::DetectScenes { params })?)
    }
    /// Apply a reviewed scene proposal atomically.
    fn split_at_scenes(
        &mut self,
        draft: crate::SceneDraft,
        markers: bool,
    ) -> Result<Value, ControlError> {
        self.handle(Call::SplitAtScenes { draft, markers })
    }
    /// Reframe video clips as one undo step.
    fn auto_reframe(&mut self, params: crate::ReframeParams) -> Result<usize, ControlError> {
        from_value(self.handle(Call::AutoReframe { params })?)
    }
    /// Transcribe audio and add subtitle clips as one undo step.
    fn subtitles_generate(
        &mut self,
        params: crate::SubtitleGenerateParams,
    ) -> Result<crate::SubtitleResult, ControlError> {
        from_value(self.handle(Call::SubtitlesGenerate { params })?)
    }

    /// Export a subtitle track as SRT or `WebVTT`.
    fn subtitles_export(
        &mut self,
        params: crate::SubtitleExportParams,
    ) -> Result<crate::SubtitleExportResult, ControlError> {
        from_value(self.handle(Call::SubtitlesExport { params })?)
    }

    /// Restyle the existing caption clips.
    fn subtitles_style(
        &mut self,
        params: crate::SubtitleStyleParams,
    ) -> Result<crate::SubtitleStyleResult, ControlError> {
        from_value(self.handle(Call::SubtitlesStyle { params })?)
    }

    /// Import an SRT or `WebVTT` file as subtitle clips.
    fn subtitles_import(
        &mut self,
        params: crate::SubtitleImportParams,
    ) -> Result<crate::SubtitleResult, ControlError> {
        from_value(self.handle(Call::SubtitlesImport { params })?)
    }
}

/// Deserialize a JSON result value into a typed value.
pub fn from_value<T: DeserializeOwned>(value: Value) -> Result<T, ControlError> {
    serde_json::from_value(value).map_err(ControlError::from)
}

/// Dispatch one call synchronously. The socket server uses
/// [`ControlHandler::defer`] to release its lock before waiting for completion.
pub fn dispatch<H: ControlHandler + ?Sized>(
    handler: &mut H,
    call: Call,
) -> Result<Value, ControlError> {
    handler.handle(call)
}
