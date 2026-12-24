//! Project io.

use super::*;
use animathio_core::AssetMap;
use animathio_media::MediaBackend;
use std::sync::{Mutex, PoisonError, atomic::AtomicBool};

impl Editor {
    /// Drop every piece of view state tied to the project that was just replaced:
    /// pending gestures and drags, inline renames, inspector inputs (whose blur
    /// would otherwise commit into the new project), the selection, autocut
    /// review and cached waveforms. Bumps the session so background results
    /// started on the old project are discarded.
    pub(super) fn reset_project_session(&mut self) {
        self.project_session = self.project_session.wrapping_add(1);
        // A read still running belongs to the project being replaced.
        self.cancel_open();
        self.autosave_skip_noticed = false;
        // The file stays unless the user discarded its changes or saved them.
        self.autosave = None;
        self.color_edit = None;
        self.last_live_audio_sync = None;
        self.marks = InOut::default();
        self.shuttle = Shuttle::default();
        self.autocut_review = None;
        // A take belongs to the project it started in: close the device and drop the audio.
        self.record_panel = None;
        self.duck_review = None;
        self.marker_panel = None;
        self.reframe_panel = None;
        self.retire_scene_panel(None);
        self.track_rename = None;
        self.gesture = None;
        self.keyframe_drag = None;
        self.gain_drag = None;
        self.context_menu = None;
        self.pool_drag = None;
        self.hovered_clip = None;
        self.snap_line = None;
        self.failed_effect_clips.clear();
        self.end_gizmo();
        self.viewer_state.clear_caches();
        self.fields = fields::FieldPool::default();
        self.waveforms.borrow_mut().clear();
        self.audio_inspector_track = None;
        self.audio_advanced.clear();
        self.selected = None;
        self.selection.clear();
        self.selected_field = None;
        self.selected_keyframe = None;
    }

    pub(super) fn new_project(&mut self, cx: &mut Context<Self>) {
        self.new_project_inner(true, cx);
    }

    /// Reset to an empty project without a track, so the launcher's canvas chooser
    /// shows. The menu's "New project" and the shortcut use it, so every entry point
    /// picks the canvas the same way (the launcher's default tile is 1080p 16:9).
    pub(super) fn new_project_with_chooser(&mut self, cx: &mut Context<Self>) {
        self.new_project_inner(false, cx);
    }

    /// A fresh project. With `with_track` it starts with the usual "Video 1" track;
    /// without one it stays empty, which is the launcher's canvas chooser.
    fn new_project_inner(&mut self, with_track: bool, cx: &mut Context<Self>) {
        self.finish_color_edit(cx);
        let _ = self.clock.pause();
        self.reset_project_session();
        self.canvas_chosen = with_track;
        self.project = Project::new(self.project.frame_rate());
        animathio_control::ExportPreset::Youtube1080p
            .command(&self.project)
            .and_then(|command| command.apply(&mut self.project).map_err(Into::into))
            .expect("default 1080p canvas");
        if with_track {
            Command::AddTrack {
                track: Track::new(TrackId(1), "Video 1"),
                index: 0,
            }
            .apply(&mut self.project)
            .expect("new project's first track");
        }
        self.history = History::default();
        Arc::make_mut(&mut self.assets).clear();
        self.audio_generation = self.audio_generation.wrapping_add(1);
        self.pool = AudioPool::default();
        self.audio_ids.clear();
        self.clock = self.make_clock();
        self.path = None;
        self.dirty = false;
        self.position = Time(0);
        self.playing = false;
        self.next_id = next_id(&self.project);
        self.worker.load(self.assets.clone());
        self.request_render(Time(0));
        cx.notify();
    }

    /// A fresh project whose canvas is `preset`. The preset is part of the new
    /// project, not an edit: it is not on the undo stack and leaves it clean.
    pub(super) fn new_project_with_preset(
        &mut self,
        preset: animathio_control::ExportPreset,
        cx: &mut Context<Self>,
    ) {
        self.new_project(cx);
        match preset
            .command(&self.project)
            .map_err(|error| error.to_string())
            .and_then(|command| command.apply(&mut self.project).map_err(|error| error.0))
        {
            Ok(_) => {
                self.sync_audio(cx);
                self.request_render(Time(0));
            }
            Err(error) => self.error = Some(format!("Could not create the project: {error}")),
        }
        cx.notify();
    }

    pub(super) fn save(&mut self, cx: &mut Context<Self>) {
        let path = if let Some(path) = &self.path {
            path.clone()
        } else {
            let Some(path) = rfd::FileDialog::new()
                .add_filter("AniMathIO project", &["amio"])
                .set_file_name("project.amio")
                .save_file()
            else {
                return;
            };
            path
        };
        self.save_background(path, false, cx);
    }

    pub(super) fn save_background(
        &mut self,
        path: PathBuf,
        autosave: bool,
        cx: &mut Context<Self>,
    ) {
        match self.begin_save(path, autosave) {
            Ok(request) => Self::spawn_save(request, None, cx),
            // An autosave that cannot run now simply waits for the next tick.
            Err(error) if !autosave => {
                self.error = Some(error);
                cx.notify();
            }
            Err(_) => {}
        }
    }

    /// Start saving the current project to `path`, the one entry point for every save
    /// (menu, autosave, control): refuses while another save runs or while `path` is being
    /// opened, and marks `path` as being written so it is not opened meanwhile.
    pub(super) fn begin_save(
        &mut self,
        path: PathBuf,
        autosave: bool,
    ) -> Result<SaveRequest, String> {
        if self.save_pending {
            return Err("A save is already running. Save again when it has finished.".into());
        }
        if self
            .opening
            .as_ref()
            .is_some_and(|opening| same_path(&opening.path, &path))
        {
            return Err(format!(
                "{} is still being opened. Save again when it has opened.",
                file_name(&path)
            ));
        }
        self.save_pending = true;
        self.save_target = Some(path.clone());
        self.last_autosave = Instant::now();
        self.autosave_discarded = false;
        Ok(SaveRequest {
            path,
            autosave,
            session: self.project_session,
            generation: self.audio_generation,
            original_path: self.path.clone(),
            project: self.project.clone(),
            assets: self.assets.clone(),
        })
    }

    /// Finish a save started by [`Editor::begin_save`]. A project opened or created meanwhile
    /// (even from this same file) is not the one that was saved: its path and unsaved state
    /// stay as they are.
    pub(super) fn finish_save(
        &mut self,
        request: &SaveRequest,
        result: Result<(), String>,
    ) -> Result<(), String> {
        self.save_pending = false;
        self.save_target = None;
        let name = file_name(&request.path);
        result.map_err(|error| format!("Could not save {name}: {error}"))?;
        let same_project = self.project_session == request.session;
        if request.autosave {
            let written = AutosaveFile::read(&request.path);
            if self.autosave_discarded {
                if let Some(written) = written {
                    written.remove();
                }
            } else if same_project {
                self.autosave = written;
            }
        } else {
            // The file on disk now holds everything the autosave did.
            if same_project && let Some(autosave) = self.autosave.take() {
                autosave.remove();
            }
            if same_project && self.path == request.original_path {
                self.path = Some(request.path.clone());
            }
            if same_project && self.audio_generation == request.generation {
                self.dirty = false;
            }
            self.recent.add(&request.path);
        }
        Ok(())
    }

    /// The user gave up the unsaved changes: delete their autosave, so that they do not come
    /// back at the next open. If the project stays open after all (a cancelled file picker, a
    /// file that does not load), the next autosave tick writes them again.
    pub(super) fn discard_autosave(&mut self) {
        if !self.dirty {
            return;
        }
        self.autosave_discarded = true;
        if let Some(autosave) = self.autosave.take() {
            autosave.remove();
        }
        let interval = Duration::from_secs(self.preferences.autosave_seconds);
        self.last_autosave = Instant::now()
            .checked_sub(interval)
            .unwrap_or(self.last_autosave);
    }

    /// Write `request` in the background and finish it with [`Editor::finish_save`],
    /// answering `reply` (a control `project.save`) with the saved path, or else telling the
    /// user.
    pub(super) fn spawn_save(
        request: SaveRequest,
        reply: Option<std::sync::mpsc::SyncSender<Result<serde_json::Value, ControlError>>>,
        cx: &mut Context<Self>,
    ) {
        let destination = request.path.clone();
        let original = request.original_path.clone().filter(|_| request.autosave);
        let project = request.project.clone();
        let assets = request.assets.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    match original {
                        Some(original) => {
                            write_autosave(&destination, &original, &project, &assets)
                        }
                        None => write_project(&destination, &project, &assets),
                    }
                })
                .await;
            let _ = this.update(cx, |editor, cx| {
                let result = editor.finish_save(&request, result);
                if let Some(reply) = reply {
                    let _ = reply.send(
                        result
                            .map(|()| serde_json::Value::String(request.path.display().to_string()))
                            .map_err(ControlError::Other),
                    );
                } else {
                    match result {
                        Ok(()) if !request.autosave => {
                            editor.notices.push(crate::style::Toast::success(format!(
                                "Saved {}",
                                file_name(&request.path)
                            )));
                        }
                        Ok(()) => {}
                        Err(error) => editor.error = Some(error),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("AniMathIO project", &["amio"])
            .pick_file()
        else {
            return;
        };
        self.open_path(&path, window, cx);
    }

    /// Open a project without blocking the interface: reading verifies every asset and may
    /// copy gigabytes of image sequences into the asset cache, so it runs in the background
    /// (see [`Editor::begin_open`] for which results still apply). A newer autosave holds
    /// changes that were never saved: ask whether to recover them.
    pub(crate) fn open_path(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if path.exists() && newer_autosave(path) {
            Self::ask_recovery(path.to_path_buf(), window, cx);
        } else {
            self.open_version(path, true, cx);
        }
    }

    /// Open `path`, from its newer autosave when there is one and `recover` is set.
    pub(super) fn open_version(&mut self, path: &Path, recover: bool, cx: &mut Context<Self>) {
        match self.begin_open(path) {
            Ok(request) => self.spawn_open(request, recover, None, cx),
            Err(error) => {
                self.error = Some(error);
                cx.notify();
            }
        }
    }

    /// Open a project on the calling thread, recovering a newer autosave, and report whether
    /// it was opened (control calls and tests, which nobody can answer a question for).
    pub(super) fn try_open_path(&mut self, path: &Path, cx: &mut Context<Self>) -> bool {
        let request = match self.begin_open(path) {
            Ok(request) => request,
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                return false;
            }
        };
        let loaded = read_project_with_recovery_cancellable(path, Some(&request.cancel), |_, _| {});
        self.finish_open(&request, loaded, cx) == OpenOutcome::Opened
    }

    /// Start opening `path`, the one entry point for every open (menu, recent list, control):
    /// cancels any read still running, which then neither applies nor keeps copying into the
    /// asset cache, and refuses a file that a save is still writing.
    pub(super) fn begin_open(&mut self, path: &Path) -> Result<OpenRequest, String> {
        if self
            .save_target
            .as_deref()
            .is_some_and(|target| same_path(target, path))
        {
            return Err(format!(
                "{} is still being saved. Open it again when the save has finished.",
                file_name(path)
            ));
        }
        self.cancel_open();
        self.open_generation = self.open_generation.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(None));
        self.opening = Some(Opening {
            path: path.to_path_buf(),
            cancel: Arc::clone(&cancel),
            progress: Arc::clone(&progress),
        });
        Ok(OpenRequest {
            id: self.open_generation,
            session: self.project_session,
            project: self.project.clone(),
            path: path.to_path_buf(),
            cancel,
            progress,
        })
    }

    /// Cancel the open still reading, if any.
    pub(super) fn cancel_open(&mut self) {
        if let Some(opening) = self.opening.take() {
            opening
                .cancel
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Bytes verified in the current sequence, once it starts reading.
    pub(super) fn open_progress(&self) -> Option<(u64, u64)> {
        *self
            .opening
            .as_ref()?
            .progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Apply a finished read if it is still wanted: the latest open, not cancelled, and the
    /// project unchanged since it began (same session, no edits). A load error, or an edit made
    /// while loading, is shown as the editor error.
    pub(super) fn finish_open(
        &mut self,
        request: &OpenRequest,
        loaded: Result<LoadedProject, String>,
        cx: &mut Context<Self>,
    ) -> OpenOutcome {
        if self.open_generation != request.id
            || request.cancel.load(std::sync::atomic::Ordering::Relaxed)
        {
            return OpenOutcome::Superseded;
        }
        self.opening = None;
        if self.project_session != request.session || self.project != request.project {
            self.error = Some(format!(
                "{} was not opened: the project changed while it was loading. Open it again.",
                file_name(&request.path)
            ));
            cx.notify();
            return OpenOutcome::Changed;
        }
        if self.apply_opened(&request.path, loaded, cx) {
            OpenOutcome::Opened
        } else {
            OpenOutcome::Failed
        }
    }

    /// Read `request` in the background and apply it with [`Editor::finish_open`], answering
    /// `reply` (a control `project.open`) with the outcome.
    pub(super) fn spawn_open(
        &mut self,
        request: OpenRequest,
        recover: bool,
        reply: Option<std::sync::mpsc::SyncSender<Result<serde_json::Value, ControlError>>>,
        cx: &mut Context<Self>,
    ) {
        self.notices.push(crate::style::Toast::info(format!(
            "Opening {}…",
            file_name(&request.path)
        )));
        cx.notify();
        let path = request.path.clone();
        let cancel = Arc::clone(&request.cancel);
        let progress = Arc::clone(&request.progress);
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let mut last_update = 0;
                    let update = |done, total| {
                        // Only the latest snapshot matters to the 4 Hz status bar.
                        if done == 0 || done == total || done - last_update >= 1 << 20 {
                            *progress.lock().unwrap_or_else(PoisonError::into_inner) =
                                Some((done, total));
                            last_update = done;
                        }
                    };
                    if recover {
                        read_project_with_recovery_cancellable(&path, Some(&cancel), update)
                    } else {
                        read_project(&path, Some(&cancel), update)
                            .map(|(project, assets)| (project, assets, Recovery::None))
                    }
                })
                .await;
            let _ = this.update(cx, |editor, cx| {
                let outcome = editor.finish_open(&request, loaded, cx);
                if let Some(reply) = reply {
                    let result = match outcome {
                        OpenOutcome::Opened => Ok(serde_json::Value::Null),
                        OpenOutcome::Superseded => Err(ControlError::Other(
                            "superseded by a later open or a new project".to_owned(),
                        )),
                        OpenOutcome::Changed | OpenOutcome::Failed => Err(ControlError::Other(
                            editor
                                .error
                                .take()
                                .unwrap_or_else(|| "open failed".to_owned()),
                        )),
                    };
                    let _ = reply.send(result);
                }
            });
        })
        .detach();
    }

    /// Replace the open project with one read by [`read_project_with_recovery`].
    pub(super) fn apply_opened(
        &mut self,
        path: &Path,
        loaded: Result<LoadedProject, String>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.finish_color_edit(cx);
        let opened = match loaded {
            Ok((project, assets, recovery)) => {
                let _ = self.clock.pause();
                self.audio_generation = self.audio_generation.wrapping_add(1);
                self.reset_project_session();
                self.canvas_chosen = true;
                self.project = project;
                self.history = History::default();
                self.assets = Arc::new(assets.clone());
                self.path = Some(path.to_path_buf());
                self.dirty = recovery == Recovery::Recovered;
                // An unreadable autosave is not ours to delete (it is set aside below).
                self.autosave = if matches!(recovery, Recovery::Unreadable(_)) {
                    None
                } else {
                    AutosaveFile::read(&autosave_path(path))
                };
                self.last_autosave = Instant::now();
                self.pool = AudioPool::default();
                if let Err(error) = load_audio(&mut self.pool, &self.project, &self.assets) {
                    self.error = Some(format!("Could not prepare the project audio: {error}"));
                }
                self.audio_ids = audio_asset_ids(&self.project);
                self.clock = self.make_clock();
                self.position = Time(0);
                self.playing = false;
                self.next_id = next_id(&self.project);
                self.worker.load(Arc::new(assets));
                self.request_render(Time(0));
                self.recent.add(path);
                if !self.cache_notice_shown
                    && let Some(reason) = crate::editor_env::asset_cache_error()
                {
                    self.cache_notice_shown = true;
                    self.notices.push(crate::style::Toast::info(format!(
                        "Image sequences stay in memory (up to 1 GiB each): {reason}"
                    )));
                }
                match recovery {
                    Recovery::None => {}
                    Recovery::Recovered => {
                        self.notices.push(crate::style::Toast::info(format!(
                            "Recovered {} from its autosave",
                            file_name(path)
                        )));
                    }
                    Recovery::Unreadable(reason) => {
                        let kept = set_autosave_aside(path).map_or_else(String::new, |kept| {
                            format!(". It was kept as {}", file_name(&kept))
                        });
                        self.notices.push(
                            crate::style::Toast::warning(format!(
                                "Opened the saved version of {}: its autosave could not be read ({reason}){kept}",
                                file_name(path)
                            ))
                            .autohide(false),
                        );
                    }
                }
                true
            }
            Err(error) => {
                self.error = Some(format!("Could not open {}: {error}", file_name(path)));
                false
            }
        };
        cx.notify();
        opened
    }

    pub(super) fn import_media(&mut self, cx: &mut Context<Self>) {
        let Some(paths) = rfd::FileDialog::new()
            .add_filter(
                "Media",
                &[
                    "png", "jpg", "jpeg", "webp", "bmp", "mp3", "wav", "flac", "aac", "m4a", "ogg",
                    "mp4", "mov", "mkv", "webm",
                ],
            )
            .pick_files()
        else {
            return;
        };
        // Import builds the library. Timeline placement is a separate click or
        // drag, so an occupied playhead cannot prevent importing another file.
        self.import_paths(&paths, None, cx);
    }

    pub(super) fn import_paths(
        &mut self,
        paths: &[PathBuf],
        placement: Option<(TrackId, Time)>,
        cx: &mut Context<Self>,
    ) {
        self.commit_pending_inspector_inputs(cx);
        let (command, imported, errors) = Self::prepare_import(
            &self.project,
            &self.assets,
            &mut self.pool,
            &mut self.next_id,
            paths,
            placement,
        );
        if imported.is_empty() && !errors.is_empty() {
            // The decoder of a refused file must not keep its bytes.
            self.pool.collect(&self.project);
        }
        if let Some(summary) = import_error_summary(&errors) {
            self.error = Some(summary);
        }
        if !imported.is_empty() {
            let imported_count = imported.len();
            let result = if matches!(&command, Command::Batch { commands } if commands.is_empty()) {
                Ok(())
            } else {
                self.history.execute(&mut self.project, &command)
            };
            match result {
                Ok(()) => {
                    animathio_core::extend_assets(Arc::make_mut(&mut self.assets), imported);
                    self.worker.load(self.assets.clone());
                    self.after_edit(cx);
                    if placement.is_none() {
                        self.notices.push(crate::style::Toast::info(format!(
                            "Imported {} to the library. Click it or drag it to the timeline.",
                            count_label(imported_count, "media file")
                        )));
                    }
                }
                Err(error) => self.error = Some(format!("Could not import the media: {}", error.0)),
            }
        }
        cx.notify();
    }

    /// Plan every successful file against a scratch project, then commit once.
    #[allow(clippy::type_complexity)]
    fn prepare_import(
        project: &Project,
        assets: &AssetMap,
        pool: &mut AudioPool,
        next: &mut u64,
        paths: &[PathBuf],
        placement: Option<(TrackId, Time)>,
    ) -> (Command, AssetMap, Vec<String>) {
        let mut draft = project.clone();
        let mut commands = Vec::new();
        let mut imported = BTreeMap::new();
        let mut errors = Vec::new();
        let initial_track = placement
            .map(|(track, _)| track)
            .or_else(|| draft.tracks().is_empty().then_some(TrackId(*next)));
        if let Some(track) = initial_track
            && !draft.tracks().iter().any(|t| t.id() == track)
        {
            let command = Command::AddTrack {
                track: Track::new(track, "Video 1"),
                index: draft.tracks().len(),
            };
            if let Err(error) = command.apply(&mut draft) {
                return (Command::Batch { commands: vec![] }, imported, vec![error.0]);
            }
            *next = (*next).max(track.0.saturating_add(1));
            commands.push(command);
        }
        let mut placement = placement;
        for path in paths {
            match Self::prepare_media_file(&draft, pool, next, path, placement) {
                Ok((end, command, id, bytes)) => {
                    if let Err(error) = animathio_format::check_media_room(
                        project,
                        assets,
                        imported.iter().chain([(&id, &bytes)]),
                        animathio_format::Limits::default(),
                    ) {
                        errors.push(format!(
                            "{} could not be imported: {error}",
                            file_name(path)
                        ));
                        continue;
                    }
                    if let Err(error) = command.apply(&mut draft) {
                        errors.push(error.0);
                        continue;
                    }
                    if !matches!(&command, Command::Batch { commands } if commands.is_empty()) {
                        commands.push(command);
                    }
                    *next = (*next).max(next_id(&draft));
                    animathio_core::insert_asset(&mut imported, id, bytes);
                    if let Some((track, _)) = placement {
                        placement = Some((track, end));
                    }
                }
                Err(error) => errors.push(error),
            }
        }
        if imported.is_empty() {
            commands.clear();
        }
        (Command::Batch { commands }, imported, errors)
    }

    /// Import an asset, optionally placing a clip, as one undoable transaction. Audio and
    /// video are probed up front: a file that cannot be decoded is refused with the reason,
    /// because a project with it could not be exported.
    #[allow(clippy::type_complexity)]
    fn prepare_media_file(
        project: &Project,
        pool: &mut AudioPool,
        next: &mut u64,
        path: &Path,
        placement: Option<(TrackId, Time)>,
    ) -> Result<(Time, Command, AssetId, animathio_core::AssetBytes), String> {
        if media_type_for(path) == "application/octet-stream" {
            return Err(unsupported_media_message(path));
        }
        // Shared once, right after the read: the audio pool's source and the project's
        // asset map hold this one allocation.
        let shared: std::sync::Arc<[u8]> =
            read_bounded(path, animathio_format::Limits::default().asset_bytes)
                .map_err(|e| e.to_string())?
                .into();
        let bytes = animathio_core::AssetBytes::from(std::sync::Arc::clone(&shared));
        let id = bytes.id();
        let mut media_type = media_type_for(path);
        let name = path
            .file_name()
            .map_or_else(|| "media".into(), |s| s.to_string_lossy().into_owned());
        let refused = |e: &dyn std::fmt::Display| format!("{name} could not be imported: {e}");
        let mut media_info = None;
        if media_type.starts_with("video/") {
            let info = animathio_media::FilmCraftBackend::new()
                .probe_bytes("media", std::sync::Arc::clone(&shared))
                .map_err(|e| refused(&e))?;
            if info.video.is_some() {
                media_info = Some(info);
            } else {
                // A video container without a picture is an audio file: as a video clip it
                // would have nothing to show and stop the export.
                media_type = animathio_control::audio_only_media_type(media_type);
            }
        }
        let mut commands = Vec::new();
        if !project.assets().contains_key(&id) {
            commands.push(Command::AddAsset {
                id: id.clone(),
                asset: Asset {
                    name: name.clone(),
                    media_type: media_type.to_owned(),
                },
            });
        }
        let (kind, duration) = if media_type.starts_with("audio/") {
            let source = SymphoniaSource::from_bytes(std::sync::Arc::clone(&shared))
                .map_err(|e| refused(&e))?;
            let duration = frames_to_ticks(
                usize::try_from(source.info().frames).unwrap_or(usize::MAX),
                source.info().rate,
            )
            .max(TICKS_PER_SECOND);
            pool.insert(id.clone(), &source)
                .map_err(|e| e.to_string())?;
            (ClipKind::Audio(id.clone()), duration)
        } else if media_type.starts_with("image/") {
            (ClipKind::Image(id.clone()), DEFAULT_MEDIA_TICKS)
        } else {
            (ClipKind::Video(id.clone()), DEFAULT_MEDIA_TICKS)
        };
        let duration = media_info.as_ref().map_or(duration, |info| info.duration.0);
        let mut end = Time(0);
        if let Some((track, start)) = placement {
            end = Time(start.0.checked_add(duration).ok_or("clip end overflow")?);
            let mut clip = Clip::new(
                {
                    let id = ClipId(*next);
                    *next = next.saturating_add(1);
                    id
                },
                kind,
                TimeRange::new(start, end).map_err(|e| e.0)?,
            );
            if matches!(clip.kind, ClipKind::Audio(_)) {
                clip.params.insert("gain".into(), 1.0.into());
                clip.params.insert("muted".into(), 0.0.into());
            }
            let companion = media_info
                .as_ref()
                .is_some_and(|info| !info.audio.is_empty());
            let clip_id = clip.id;
            let range = clip.range;
            commands.push(Command::AddClip { track, clip });
            if companion {
                let audio_track = TrackId(
                    project
                        .tracks()
                        .iter()
                        .map(|t| t.id().0)
                        .max()
                        .unwrap_or(0)
                        .checked_add(1)
                        .ok_or("track id space exhausted")?,
                );
                // Reserved from the counter so a later file in the same import cannot
                // be handed the same id.
                let audio_id = {
                    let id = ClipId(*next);
                    *next = next.saturating_add(1);
                    id
                };
                let mut audio = Clip::new(audio_id, ClipKind::Audio(id.clone()), range);
                audio.link_group = Some(clip_id);
                audio.params.insert("gain".into(), 1.0.into());
                audio.params.insert("muted".into(), 0.0.into());
                commands.push(Command::SetClipLink {
                    id: clip_id,
                    group: Some(clip_id),
                });
                commands.push(Command::AddTrack {
                    track: Track::new(audio_track, "Audio"),
                    index: project.tracks().len(),
                });
                commands.push(Command::AddClip {
                    track: audio_track,
                    clip: audio,
                });
                if let Ok(source) = SymphoniaSource::from_bytes(std::sync::Arc::clone(&shared)) {
                    pool.insert(id.clone(), &source)
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        Ok((end, Command::Batch { commands }, id, bytes))
    }

    pub(super) fn import_legacy(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("AniMathIO v1", &["animathio"])
            .pick_file()
        {
            self.import_legacy_file(&path, cx);
        }
    }

    pub(super) fn import_legacy_file(&mut self, path: &Path, cx: &mut Context<Self>) {
        match self.import_control_v1(path) {
            Ok(result) => {
                self.report_import_warnings(path, &result.warnings);
                self.marks = InOut::default();
                self.shuttle = Shuttle::default();
                self.after_edit(cx);
            }
            Err(error) => {
                self.error = Some(format!("Could not import {}: {error}", file_name(path)));
                cx.notify();
            }
        }
    }

    /// Tell the user what an import left out or changed; the notice stays until it is closed.
    pub(super) fn report_import_warnings(&mut self, path: &Path, warnings: &[String]) {
        const LISTED: usize = 6;
        if warnings.is_empty() {
            return;
        }
        let mut lines = vec![format!("{} was imported with warnings:", file_name(path))];
        lines.extend(warnings.iter().take(LISTED).cloned());
        if warnings.len() > LISTED {
            lines.push(format!("and {} more", warnings.len() - LISTED));
        }
        self.notices
            .push(crate::style::Toast::warning(lines.join("\n")).autohide(false));
    }
}

/// Whether two paths name the same file. An existing file is compared by identity, so a
/// symlink (or hard link) to it matches its real path; a file that does not exist yet
/// matches when the paths are equal once their parent directories are resolved (a control
/// call may spell the same path differently).
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || animathio_control::same_file(a, b)
        || resolved(a).is_some_and(|a| resolved(b) == Some(a))
}

fn resolved(path: &Path) -> Option<PathBuf> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Some(parent.canonicalize().ok()?.join(path.file_name()?))
}

/// The file name of a path for messages, or the whole path when it has none.
fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// A project write started by [`Editor::begin_save`].
pub(super) struct SaveRequest {
    pub(super) path: PathBuf,
    autosave: bool,
    session: u64,
    generation: u64,
    original_path: Option<PathBuf>,
    project: Project,
    assets: Arc<AssetMap>,
}

/// Shared state for the pending open, kept separate from the project it may replace.
pub(super) struct Opening {
    path: PathBuf,
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<Option<(u64, u64)>>>,
}

/// A project read started by [`Editor::begin_open`].
pub(super) struct OpenRequest {
    pub(super) id: u64,
    pub(super) session: u64,
    /// The project when the open began: an edit made while loading cancels the open.
    pub(super) project: Project,
    pub(super) path: PathBuf,
    pub(super) cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<Option<(u64, u64)>>>,
}

/// What [`Editor::finish_open`] did with a read.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum OpenOutcome {
    /// The project was replaced.
    Opened,
    /// A later open, or a new project, replaced this one; nothing changed.
    Superseded,
    /// The project was edited while loading; nothing changed.
    Changed,
    /// The file could not be read; nothing changed.
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn media_import_including_the_first_track_and_linked_audio_is_one_undo_step() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let image = root.join("../../crates/render/tests/fixtures/effects.png");
        let video = root.join("../../crates/media/tests/fixtures/sample.mp4");
        let bad = root.join("missing-import-file.png");
        let original = Project::default();
        let mut next = 1;
        let (command, assets, errors) = Editor::prepare_import(
            &original,
            &AssetMap::new(),
            &mut AudioPool::default(),
            &mut next,
            &[image.clone(), video, image, bad],
            Some((TrackId(1), Time(0))),
        );
        assert_eq!(errors.len(), 1);
        assert_eq!(assets.len(), 2, "repeated media reuses its asset");
        let mut project = original.clone();
        let mut history = History::default();
        history.execute(&mut project, &command).unwrap();
        assert_eq!(project.tracks()[0].clips().len(), 3);
        assert!(
            project
                .tracks()
                .iter()
                .flat_map(|t| t.clips().values())
                .any(|c| matches!(c.kind, ClipKind::Audio(_)) && c.link_group.is_some())
        );
        let imported = project.clone();
        assert!(history.undo(&mut project).unwrap());
        assert_eq!(project, original);
        assert!(!history.undo(&mut project).unwrap());
        assert!(history.redo(&mut project).unwrap());
        assert_eq!(project, imported);
    }

    #[test]
    fn failed_import_does_not_create_a_track() {
        let original = Project::default();
        let mut next = 1;
        let (command, assets, errors) = Editor::prepare_import(
            &original,
            &AssetMap::new(),
            &mut AudioPool::default(),
            &mut next,
            &[PathBuf::from("/nonexistent/animathio-missing.png")],
            Some((TrackId(1), Time(0))),
        );
        assert!(assets.is_empty());
        assert_eq!(errors.len(), 1);
        let mut project = original.clone();
        command.apply(&mut project).unwrap();
        assert_eq!(project, original);
    }
}
