//! Control bridge.

use super::*;

impl Editor {
    pub(super) fn drain_control(&mut self, cx: &mut Context<Self>) {
        loop {
            let next = {
                let Some(control) = self.control.as_mut() else {
                    return;
                };
                control.rx.try_recv()
            };
            let Ok(request) = next else {
                return;
            };
            let Some((call, reply)) = request.accept() else {
                continue;
            };
            self.finish_color_edit(cx);
            if let Call::DetectScenes { params } = &call {
                let project = self.project.clone();
                let assets = self.assets.clone();
                let params = params.clone();
                cx.spawn(async move |_, cx| {
                    let result = cx
                        .background_spawn(async move {
                            Ok::<_, ControlError>(serde_json::to_value(
                                animathio_control::detect_scenes(
                                    &project,
                                    &assets,
                                    &params,
                                    &std::sync::atomic::AtomicBool::new(false),
                                    &|_| {},
                                )?,
                            )?)
                        })
                        .await;
                    let _ = reply.send(result);
                })
                .detach();
                continue;
            }
            if let Call::AutoReframe { params } = &call {
                self.start_reframe(params.clone(), Some(reply), cx);
                continue;
            }
            if let Call::ProposeAutocuts { params } = &call {
                let project = self.project.clone();
                let assets = self.assets.clone();
                let params = params.clone();
                cx.spawn(async move |_, cx| {
                    let result = cx
                        .background_spawn(async move {
                            Ok::<_, ControlError>(serde_json::to_value(
                                animathio_control::propose_autocuts(&project, &assets, &params)?,
                            )?)
                        })
                        .await;
                    let _ = reply.send(result);
                })
                .detach();
                continue;
            }
            if let Call::ProjectOpen { path } = &call {
                // The same coordinator as a menu open: reads off the interface thread, and a
                // later open, a new project or an edit while loading wins.
                self.error = None;
                match self.begin_open(path) {
                    Ok(request) => self.spawn_open(request, true, Some(reply), cx),
                    Err(error) => {
                        let _ = reply.send(Err(ControlError::Other(error)));
                    }
                }
                continue;
            }
            if let Call::ProposeDuck { params } = &call {
                let project = self.project.clone();
                let assets = self.assets.clone();
                let params = params.clone();
                cx.spawn(async move |_, cx| {
                    let result = cx
                        .background_spawn(async move {
                            Ok::<_, ControlError>(serde_json::to_value(
                                animathio_control::propose_duck(&project, &assets, &params)?,
                            )?)
                        })
                        .await;
                    let _ = reply.send(result);
                })
                .detach();
                continue;
            }
            if let Call::BeatsDetect { params } = &call {
                let project = self.project.clone();
                let assets = self.assets.clone();
                let params = params.clone();
                cx.spawn(async move |_, cx| {
                    let result = cx
                        .background_spawn(async move {
                            Ok::<_, ControlError>(serde_json::to_value(
                                animathio_control::analyze_beats(&project, &assets, &params)?,
                            )?)
                        })
                        .await;
                    let _ = reply.send(result);
                })
                .detach();
                continue;
            }
            if let Some(detect) = super::markers::beat_analysis_params(&call) {
                let expected = self.project.clone();
                let snapshot = expected.clone();
                let assets = self.assets.clone();
                cx.spawn(async move |this, cx| {
                    let analysed = cx
                        .background_spawn(async move {
                            animathio_control::analyze_beats(&snapshot, &assets, &detect)
                        })
                        .await;
                    let _ = this.update(cx, |editor, cx| {
                        let result = analysed.and_then(|detection| {
                            if editor.project != expected {
                                return Err(ControlError::Other(
                                    "project changed during beat analysis; retry".into(),
                                ));
                            }
                            editor.apply_beat_call(&call, Some(&detection), cx)
                        });
                        let _ = reply.send(result);
                    });
                })
                .detach();
                continue;
            }
            if let Call::MediaAdd {
                path,
                source_script,
                source_hash,
            } = &call
            {
                let path = path.clone();
                let source_script = source_script.clone();
                let source_hash = source_hash.clone();
                let expected = self.project.clone();
                let snapshot = expected.clone();
                cx.spawn(async move |this, cx| {
                    let prepared = cx
                        .background_spawn(async move {
                            animathio_control::prepare_media_import_with_source(
                                &snapshot,
                                &path,
                                source_script.as_deref(),
                                source_hash.as_deref(),
                            )
                        })
                        .await;
                    let _ = this.update(cx, |editor, cx| {
                        let result = prepared.and_then(|(id, bytes, command, result)| {
                            if editor.project != expected {
                                return Err(ControlError::Other(
                                    "project changed during import; retry".into(),
                                ));
                            }
                            animathio_control::check_media_room(
                                &editor.project,
                                &editor.assets,
                                &id,
                                &bytes,
                            )?;
                            editor.history.execute(&mut editor.project, &command)?;
                            animathio_core::insert_asset(
                                Arc::make_mut(&mut editor.assets),
                                id,
                                bytes,
                            );
                            editor.worker.load(editor.assets.clone());
                            editor.after_edit(cx);
                            Ok(result)
                        });
                        let _ = reply.send(result);
                    });
                })
                .detach();
                continue;
            }
            if let Call::MediaAddSequence { params } = &call {
                let params = params.clone();
                let expected = self.project.clone();
                let snapshot = expected.clone();
                cx.spawn(async move |this, cx| {
                    let prepared = cx
                        .background_spawn(async move {
                            animathio_control::prepare_sequence_import_cached(
                                &snapshot,
                                &params,
                                crate::editor_env::asset_cache().as_ref(),
                            )
                        })
                        .await;
                    let _ = this.update(cx, |editor, cx| {
                        let result = prepared.and_then(|(id, bytes, command, result)| {
                            if editor.project != expected {
                                return Err(ControlError::Other(
                                    "project changed during import; retry".into(),
                                ));
                            }
                            animathio_control::check_media_room(
                                &editor.project,
                                &editor.assets,
                                &id,
                                &bytes,
                            )?;
                            editor.history.execute(&mut editor.project, &command)?;
                            animathio_core::insert_asset(
                                Arc::make_mut(&mut editor.assets),
                                id,
                                bytes,
                            );
                            editor.worker.load(editor.assets.clone());
                            editor.after_edit(cx);
                            Ok(result)
                        });
                        let _ = reply.send(result);
                    });
                })
                .detach();
                continue;
            }
            if let Call::AssetsImport { path } = &call {
                let path = path.clone();
                let expected_assets = self.assets.clone();
                let mut imported_assets = expected_assets.clone();
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move {
                            let canonical = validate_existing_file(&path)?;
                            let bytes = read_bounded_canonical(
                                &canonical,
                                animathio_format::Limits::default().asset_bytes,
                            )?;
                            let info = AssetInfo {
                                id: AssetId::of(&bytes),
                                name: canonical.file_name().map_or_else(
                                    || "asset".to_owned(),
                                    |n| n.to_string_lossy().into_owned(),
                                ),
                                media_type: media_type_of(&canonical.to_string_lossy()).to_owned(),
                            };
                            animathio_core::insert_asset(
                                Arc::make_mut(&mut imported_assets),
                                info.id.clone(),
                                bytes,
                            );
                            Ok::<_, ControlError>((info, imported_assets))
                        })
                        .await;
                    let _ = this.update(cx, |editor, cx| {
                        let result = result.and_then(|(info, assets)| {
                            if !Arc::ptr_eq(&editor.assets, &expected_assets) {
                                return Err(ControlError::Other(
                                    "assets changed during import; retry the import".into(),
                                ));
                            }
                            animathio_control::check_media_room(
                                &editor.project,
                                &editor.assets,
                                &info.id,
                                &assets[&info.id],
                            )?;
                            editor.assets = assets;
                            editor.worker.load(editor.assets.clone());
                            Ok(serde_json::to_value(info)?)
                        });
                        let _ = reply.send(result);
                        cx.notify();
                    });
                })
                .detach();
                continue;
            }
            if let Call::ProjectSave { path, overwrite } = &call {
                // The same coordinator as a menu save: refused while another save runs or
                // while the target is being opened, and finished by session.
                let request = self
                    .control_save_target(path.clone(), *overwrite)
                    .and_then(|target| self.begin_save(target, false).map_err(ControlError::Other));
                match request {
                    Ok(request) => Self::spawn_save(request, Some(reply), cx),
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
                continue;
            }
            if let Call::RenderFrame { .. } = &call {
                let project = self.project.clone();
                let assets = self.assets.clone();
                let path = self.path.clone();
                std::thread::spawn(move || {
                    use animathio_control::ControlHandler;
                    let mut handler = animathio_control::HeadlessHandler::from_bundle(
                        animathio_format::Bundle {
                            project,
                            assets: (*assets).clone(),
                        },
                        path,
                    );
                    let _ = reply.send(handler.handle(call));
                });
                continue;
            }
            if let Call::SubtitlesGenerate { params } = &call {
                // Long job: transcribe on a worker and answer when it has finished.
                let label = format!("{} model (control request)", params.model);
                if let Err(error) =
                    self.start_subtitle_job(params.clone(), label, Some(reply.clone()), cx)
                {
                    let _ = reply.send(Err(ControlError::Other(error)));
                }
                continue;
            }
            if let Call::Export { params } = call {
                if self.export_queue.is_busy() {
                    let _ = reply.send(Err(ControlError::Other(
                        "an export is already running".into(),
                    )));
                } else {
                    // Exporting over the open project file would destroy it;
                    // any other destination exports normally.
                    if let Err(error) = self.control_export_allowed(&params.output) {
                        let _ = reply.send(Err(error));
                        cx.notify();
                        continue;
                    }
                    // Control exports show up in the queue like any other job.
                    let spec = crate::export_queue::JobSpec {
                        project: self.project.clone(),
                        assets: self.assets.clone(),
                        summary: "control request".into(),
                        params: params.clone(),
                    };
                    match crate::export_worker::ExportTask::spawn(
                        spec.project.clone(),
                        spec.assets.clone(),
                        params,
                        self.plugin_host.as_ref().map(PluginHost::clone_shared),
                        Some(reply.clone()),
                    ) {
                        Ok(task) => {
                            self.export_queue.adopt_running(&spec, task);
                        }
                        Err(error) => {
                            let _ = reply.send(Err(ControlError::Other(error)));
                        }
                    }
                }
                cx.notify();
                continue;
            }
            if let Call::RenderWaitPresented {
                generation,
                timeout_ms,
            } = &call
            {
                if self.is_start_screen() {
                    let _ = reply.send(Err(ControlError::Unsupported(
                        "no viewer mounted on start screen".into(),
                    )));
                    continue;
                }
                let target = generation.unwrap_or(self.request_generation);
                if self.presented_generation >= target {
                    let _ = reply.send(
                        serde_json::to_value(self.render_status()).map_err(ControlError::from),
                    );
                } else {
                    let timeout = Duration::from_millis(timeout_ms.unwrap_or(30_000).max(1));
                    self.presented_waiters.push(playback_glue::PresentedWaiter {
                        target_generation: target,
                        deadline: Instant::now() + timeout,
                        reply,
                    });
                }
                continue;
            }
            let result = self.handle_control_call(call, cx);
            let _ = reply.send(result);
        }
    }

    /// The control surface must never write an export over the open project
    /// file; every other destination is fine, project open or not.
    pub(super) fn control_export_allowed(&self, output: &Path) -> Result<(), ControlError> {
        match &self.path {
            Some(project) => animathio_control::ensure_distinct_from_project(output, project),
            None => Ok(()),
        }
    }

    /// Where a control `project.save` writes: `path`, else the project's own file. The editor
    /// writes `.amio` archives only, so a new `.json` file is refused: it would hold an
    /// archive that `animathio-cli` cannot read as JSON.
    pub(super) fn control_save_target(
        &self,
        path: Option<PathBuf>,
        overwrite: bool,
    ) -> Result<PathBuf, ControlError> {
        let own = self.path.as_deref();
        let target = animathio_control::project_save_target(path, own, overwrite)?;
        if target
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
            && !own.is_some_and(|own| animathio_control::same_file(&target, own))
        {
            return Err(ControlError::InvalidPath(format!(
                "the open editor saves projects as .amio: {}",
                target.display()
            )));
        }
        Ok(target)
    }

    pub(super) fn handle_control_call(
        &mut self,
        call: Call,
        cx: &mut Context<Self>,
    ) -> Result<Value, ControlError> {
        self.finish_color_edit(cx);
        Ok(match call {
            Call::Export { .. } => {
                return Err(ControlError::Other("export must run on its worker".into()));
            }
            Call::ProjectGet => serde_json::to_value(ProjectState {
                project: self.project.clone(),
                path: self.path.as_ref().map(|p| p.display().to_string()),
                playhead: self.position,
                playing: self.playing,
            })?,
            Call::ProjectOpen { path } => {
                self.error = None;
                if !self.try_open_path(&path, cx) {
                    return Err(ControlError::Other(
                        self.error
                            .take()
                            .unwrap_or_else(|| "open failed".to_owned()),
                    ));
                }
                serde_json::to_value(())?
            }
            Call::ProjectSave { path, overwrite } => {
                let target = self.control_save_target(path, overwrite)?;
                let request = self
                    .begin_save(target, false)
                    .map_err(ControlError::Other)?;
                let written = write_project(&request.path, &self.project, &self.assets);
                self.finish_save(&request, written)
                    .map_err(ControlError::Other)?;
                serde_json::to_value(request.path.display().to_string())?
            }
            Call::CommandApply { command } => {
                if command.is_internal() {
                    return Err(ControlError::InvalidParams(
                        "Exact and RestoreClips are internal-only commands".into(),
                    ));
                }

                self.check_effect_params(&command)
                    .map_err(ControlError::InvalidParams)?;
                self.source_limits
                    .guard(&self.project, &self.assets, &command)
                    .map_err(ControlError::InvalidParams)?;
                self.history
                    .execute(&mut self.project, &command)
                    .map_err(|error| ControlError::Other(error.0))?;
                self.after_edit(cx);
                serde_json::to_value(())?
            }
            Call::TitlesList => serde_json::to_value(animathio_control::title_presets())?,
            Call::TitlesAdd { params } => {
                let (command, added) =
                    animathio_control::title_preset_command(&self.project, &params)?;
                self.finish_color_edit(cx);
                self.history.execute(&mut self.project, &command)?;
                self.after_edit(cx);
                serde_json::to_value(added)?
            }
            Call::TemplatesSave { params } => {
                let id =
                    animathio_control::save_project_template(&self.project, &self.assets, params)?;
                // Refresh the launcher/library cards like the Save as template dialog.
                self.title_library.templates_started = false;
                cx.notify();
                serde_json::json!({ "id": id })
            }
            Call::TemplatesDelete { id } => {
                animathio_control::delete_user_template(&id)?;
                self.title_library.templates_started = false;
                cx.notify();
                serde_json::to_value(())?
            }
            Call::EffectsList => {
                serde_json::to_value(animathio_control::effect_infos(self.available_effects()))?
            }
            Call::PluginsList => serde_json::to_value(animathio_control::plugins_listing(
                self.plugin_host.as_ref(),
                crate::editor_env::community_store().as_ref(),
            ))?,
            Call::ElementsList => serde_json::to_value(animathio_control::element_kinds_listing(
                self.plugin_host.as_ref(),
            ))?,
            Call::AnimationsList => serde_json::to_value(
                animathio_control::animation_preset_infos(self.available_animation_presets()),
            )?,
            Call::AnimationsApply { params } => {
                let (command, applied) = animathio_control::animation_preset_command(
                    &self.project,
                    self.plugin_host.as_ref(),
                    &params,
                )?;
                self.finish_color_edit(cx);
                self.history
                    .execute(&mut self.project, &command)
                    .map_err(|error| ControlError::Other(error.0))?;
                self.after_edit(cx);
                serde_json::to_value(applied)?
            }
            Call::EffectsAdd { params } => {
                let (command, added) = animathio_control::add_effect_command(
                    &self.project,
                    &self.available_effects(),
                    &params,
                )?;
                self.history
                    .execute(&mut self.project, &command)
                    .map_err(|error| ControlError::Other(error.0))?;
                self.after_edit(cx);
                serde_json::to_value(added)?
            }
            Call::AudioEffectsList => serde_json::to_value(animathio_control::effect_infos(
                self.available_audio_effects(),
            ))?,
            Call::AudioEffectsAdd { params } => {
                let (command, added) = animathio_control::add_audio_effect_command(
                    &self.project,
                    &self.available_audio_effects(),
                    &params,
                )?;
                self.history
                    .execute(&mut self.project, &command)
                    .map_err(|error| ControlError::Other(error.0))?;
                self.after_edit(cx);
                serde_json::to_value(added)?
            }
            Call::HistoryUndo => {
                let undone = self
                    .history
                    .undo(&mut self.project)
                    .map_err(|error| ControlError::Other(error.0))?;
                if undone {
                    self.after_edit(cx);
                }
                serde_json::to_value(undone)?
            }
            Call::HistoryRedo => {
                let redone = self
                    .history
                    .redo(&mut self.project)
                    .map_err(|error| ControlError::Other(error.0))?;
                if redone {
                    self.after_edit(cx);
                }
                serde_json::to_value(redone)?
            }
            // `drain_control` answers frame renders on a worker with a headless handler, so
            // plugins never run on the interface thread for them.
            Call::RenderFrame { .. } => {
                return Err(ControlError::Other(
                    "render.frame is rendered off the interface thread".into(),
                ));
            }
            Call::RenderStatus => serde_json::to_value(self.render_status())?,
            Call::RenderWaitPresented { .. } => {
                return Err(ControlError::Other(
                    "render.wait_presented is handled asynchronously".into(),
                ));
            }
            Call::SelectionSet { clips, primary } => {
                let ids: BTreeSet<ClipId> = clips.into_iter().collect();
                self.set_selection(ids, primary, cx);
                cx.notify();
                serde_json::to_value(())?
            }
            Call::PlaybackSeek { time } => {
                self.seek_to(time, cx);
                serde_json::to_value(())?
            }
            Call::PlaybackPlay => {
                let was_playing = self.playing;
                let _ = self.clock.set_rate(Speed::NORMAL);
                self.shuttle = Shuttle(1, false);
                self.play_limit = editing::play_limit(
                    self.clock.now(),
                    animathio_export::duration(&self.project),
                );
                self.playing = true;
                if !was_playing {
                    self.start_playback_stats();
                }
                if let Err(error) = self.clock.play() {
                    self.error = Some(error);
                }
                cx.notify();
                serde_json::to_value(())?
            }
            Call::PlaybackPause => {
                self.shuttle = Shuttle::default();
                self.playing = false;
                self.stop_playback_stats();
                self.play_limit = Time(0);
                if let Err(error) = self.clock.pause() {
                    self.error = Some(error);
                }
                cx.notify();
                serde_json::to_value(())?
            }
            Call::MediaAdd {
                path,
                source_script,
                source_hash,
            } => {
                let (id, bytes, command, result) =
                    animathio_control::prepare_media_import_with_source(
                        &self.project,
                        &path,
                        source_script.as_deref(),
                        source_hash.as_deref(),
                    )?;
                animathio_control::check_media_room(&self.project, &self.assets, &id, &bytes)?;
                self.history.execute(&mut self.project, &command)?;
                animathio_core::insert_asset(Arc::make_mut(&mut self.assets), id, bytes);
                self.worker.load(self.assets.clone());
                self.after_edit(cx);
                result
            }
            Call::MediaAddSequence { params } => {
                let (id, bytes, command, result) =
                    animathio_control::prepare_sequence_import_cached(
                        &self.project,
                        &params,
                        crate::editor_env::asset_cache().as_ref(),
                    )?;
                animathio_control::check_media_room(&self.project, &self.assets, &id, &bytes)?;
                self.history.execute(&mut self.project, &command)?;
                animathio_core::insert_asset(Arc::make_mut(&mut self.assets), id, bytes);
                self.worker.load(self.assets.clone());
                self.after_edit(cx);
                result
            }
            Call::AssetsImport { path } => serde_json::to_value(self.import_control_asset(&path)?)?,
            Call::TimelineList => serde_json::to_value(timeline_of(&self.project))?,
            Call::ProjectImportV1 { path } => {
                let result = self.import_control_v1(&path)?;
                self.after_edit(cx);
                serde_json::to_value(result)?
            }
            Call::ProposeAutocuts { .. } => {
                return Err(ControlError::Other(
                    "autocut analysis is handled asynchronously".into(),
                ));
            }
            Call::ApplyAutocuts { proposal } => {
                let result = animathio_control::apply_autocuts(
                    &mut self.project,
                    &mut self.history,
                    &proposal,
                )?;
                self.after_edit(cx);
                serde_json::to_value(result)?
            }
            Call::ProposeDuck { .. } => {
                return Err(ControlError::Other(
                    "duck analysis is handled asynchronously".into(),
                ));
            }
            Call::LearnNoise {
                clip,
                effect,
                range,
            } => {
                let command = animathio_control::learn_noise_command(
                    &self.project,
                    &self.assets,
                    clip,
                    effect,
                    range,
                )?;
                self.history.execute(&mut self.project, &command)?;
                self.after_edit(cx);
                serde_json::to_value(())?
            }
            Call::ApplyDuck { proposal } => {
                let result =
                    animathio_control::apply_duck(&mut self.project, &mut self.history, &proposal)?;
                self.after_edit(cx);
                serde_json::to_value(result)?
            }
            Call::MarkersList => serde_json::to_value(self.project.markers())?,
            Call::MarkersAdd { params } => {
                let (command, id) = animathio_control::add_marker_command(&self.project, &params)?;
                self.history.execute(&mut self.project, &command)?;
                self.after_edit(cx);
                serde_json::to_value(animathio_control::MarkerAdded { id })?
            }
            Call::MarkersRemove { id } => {
                self.history
                    .execute(&mut self.project, &Command::RemoveMarker { id })?;
                self.after_edit(cx);
                serde_json::to_value(())?
            }
            Call::BeatsDetect { .. } => {
                return Err(ControlError::Other(
                    "beat analysis is handled asynchronously".into(),
                ));
            }
            call @ (Call::BeatsAddMarkers { .. } | Call::SyncCutsToBeats { .. }) => {
                self.apply_beat_call(&call, None, cx)?
            }
            Call::TrimSilence { params } => {
                let result = animathio_control::trim_silence(
                    &mut self.project,
                    &mut self.history,
                    &self.assets,
                    &params,
                )?;
                self.after_edit(cx);
                serde_json::to_value(result)?
            }
            Call::DetectScenes { .. } => {
                return Err(ControlError::Other(
                    "scene detection is handled asynchronously".into(),
                ));
            }
            Call::SplitAtScenes { draft, markers } => {
                let command = animathio_control::scene_command(&self.project, &draft, markers)?;
                self.history.execute(&mut self.project, &command)?;
                self.after_edit(cx);
                serde_json::json!({"applied": true})
            }
            Call::AutoReframe { .. } => {
                return Err(ControlError::Other(
                    "auto reframe is handled asynchronously".into(),
                ));
            }
            Call::SubtitlesGenerate { .. } => {
                return Err(ControlError::Other(
                    "subtitle generation is handled asynchronously".into(),
                ));
            }
            Call::ChaptersExport { params } => {
                serde_json::to_value(animathio_control::export_chapters(&self.project, &params)?)?
            }
            Call::SubtitlesExport { params } => {
                serde_json::to_value(animathio_control::export_subtitles(&self.project, &params)?)?
            }
            Call::SubtitlesStyle { params } => {
                let result = animathio_control::apply_caption_style(
                    &mut self.project,
                    &mut self.history,
                    &params,
                )?;
                self.after_edit(cx);
                serde_json::to_value(result)?
            }
            Call::SubtitlesImport { params } => {
                let result = animathio_control::import_subtitles(
                    &mut self.project,
                    &mut self.history,
                    &params,
                )?;
                self.after_edit(cx);
                serde_json::to_value(result)?
            }
            call @ (Call::MathAdd { .. } | Call::GraphAdd { .. } | Call::ImportManim { .. }) => {
                let replace = matches!(&call, Call::ImportManim { params } if params.replace);
                let importing = matches!(&call, Call::ImportManim { .. });
                let result = animathio_control::apply_authoring_call(
                    &mut self.project,
                    &mut self.history,
                    Arc::make_mut(&mut self.assets),
                    &call,
                    self.plugin_host.as_ref(),
                )?;
                if importing {
                    self.canvas_chosen = true;
                }
                if replace {
                    self.reset_project_session();
                    self.path = None;
                    self.seek_to(Time(0), cx);
                }
                self.next_id = next_id(&self.project);
                if importing {
                    self.worker.load(self.assets.clone());
                }
                self.after_edit(cx);
                result
            }
        })
    }

    pub(super) fn import_control_asset(&mut self, path: &Path) -> Result<AssetInfo, ControlError> {
        let canonical = validate_existing_file(path)?;
        let bytes =
            read_bounded_canonical(&canonical, animathio_format::Limits::default().asset_bytes)?;
        let id = AssetId::of(&bytes);
        let name = canonical
            .file_name()
            .map_or_else(|| "asset".to_owned(), |n| n.to_string_lossy().into_owned());
        let bytes = bytes.into();
        animathio_control::check_media_room(&self.project, &self.assets, &id, &bytes)?;
        animathio_core::insert_asset(Arc::make_mut(&mut self.assets), id.clone(), bytes);
        self.worker.load(self.assets.clone());
        Ok(AssetInfo {
            id,
            media_type: media_type_of(&name).to_owned(),
            name,
        })
    }

    pub(super) fn import_control_v1(
        &mut self,
        path: &Path,
    ) -> Result<animathio_control::ImportV1Result, ControlError> {
        let canonical = validate_existing_file(path)?;
        let bytes = read_bounded_canonical(
            &canonical,
            animathio_import_v1::ImportLimits::default().inflated_bytes,
        )?;
        let (project, assets, report) =
            animathio_import_v1::import_v1_with_report(&bytes).map_err(ControlError::Import)?;
        let _ = self.clock.pause();
        self.audio_generation = self.audio_generation.wrapping_add(1);
        self.reset_project_session();
        self.canvas_chosen = true;
        self.project = project;
        self.history = History::default();
        self.assets = Arc::new(assets.into_iter().map(|a| (a.id, a.bytes.into())).collect());
        self.path = None;
        self.position = Time(0);
        self.playing = false;
        self.pool = AudioPool::default();
        if let Err(error) = load_audio(&mut self.pool, &self.project, &self.assets) {
            self.error = Some(error);
        }
        self.audio_ids = audio_asset_ids(&self.project);
        self.clock = self.make_clock();
        self.next_id = next_id(&self.project);
        self.dirty = true;
        self.worker.load(self.assets.clone());
        self.request_render(Time(0));
        Ok(animathio_control::ImportV1Result::new(report.warnings()))
    }
}
