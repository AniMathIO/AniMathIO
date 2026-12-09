//! Playback glue.

use super::*;
use animathio_control::{PlaybackStats, RenderStatus};
use std::sync::mpsc::SyncSender;

const MAX_PLAYBACK_SAMPLES: usize = 4096;

pub(super) struct PresentedWaiter {
    pub(super) target_generation: u64,
    pub(super) deadline: Instant,
    pub(super) reply: SyncSender<Result<Value, ControlError>>,
}

pub(super) struct PlaybackCollector {
    pub(super) active: bool,
    pub(super) started_at: Instant,
    pub(super) stopped_at: Option<Instant>,
    pub(super) requested_frames: u64,
    pub(super) worker_completed_frames: u64,
    pub(super) presented_frames: u64,
    pub(super) last_presented_at: Option<Instant>,
    pub(super) last_ui_render_at: Option<Instant>,
    pub(super) frame_intervals_ms: Vec<f64>,
    pub(super) render_times_ms: Vec<f64>,
    pub(super) ui_frame_times_ms: Vec<f64>,
}

impl PlaybackCollector {
    pub(super) fn start(now: Instant) -> Self {
        Self {
            active: true,
            started_at: now,
            stopped_at: None,
            requested_frames: 0,
            worker_completed_frames: 0,
            presented_frames: 0,
            last_presented_at: None,
            last_ui_render_at: None,
            frame_intervals_ms: Vec::new(),
            render_times_ms: Vec::new(),
            ui_frame_times_ms: Vec::new(),
        }
    }

    pub(super) fn snapshot(&self, now: Instant) -> PlaybackStats {
        let end = self.stopped_at.unwrap_or(now);
        PlaybackStats {
            active: self.active,
            elapsed_ms: end.saturating_duration_since(self.started_at).as_secs_f64() * 1000.0,
            requested_frames: self.requested_frames,
            worker_completed_frames: self.worker_completed_frames,
            presented_frames: self.presented_frames,
            dropped_frames: self.requested_frames.saturating_sub(self.presented_frames),
            frame_intervals_ms: self.frame_intervals_ms.clone(),
            render_times_ms: self.render_times_ms.clone(),
            ui_frame_times_ms: self.ui_frame_times_ms.clone(),
        }
    }
}

impl Editor {
    pub(super) fn start_playback_stats(&mut self) {
        self.playback_stats = Some(PlaybackCollector::start(Instant::now()));
    }

    pub(super) fn stop_playback_stats(&mut self) {
        if let Some(stats) = &mut self.playback_stats
            && stats.active
        {
            stats.active = false;
            stats.stopped_at = Some(Instant::now());
        }
    }

    pub(super) fn record_playback_ui_render(&mut self) {
        let now = Instant::now();
        if let Some(stats) = &mut self.playback_stats
            && stats.active
            && let Some(prev) = stats.last_ui_render_at.replace(now)
            && stats.ui_frame_times_ms.len() < MAX_PLAYBACK_SAMPLES
        {
            stats
                .ui_frame_times_ms
                .push(now.saturating_duration_since(prev).as_secs_f64() * 1000.0);
        }
    }

    pub(super) fn render_status(&self) -> RenderStatus {
        let now = Instant::now();
        RenderStatus {
            backend: self.worker.active_backend().as_str().to_owned(),
            request_generation: self.request_generation,
            delivered_generation: self.delivered_generation,
            presented_generation: self.presented_generation,
            presented_frames: self.presented_frames,
            ui_renders: self.ui_renders,
            last_render_ms: self.last_render_ms,
            last_e2e_ms: self.last_e2e_ms,
            last_present_ms: self.last_present_ms,
            playback: self.playback_stats.as_ref().map(|s| s.snapshot(now)),
        }
    }

    pub(super) fn mark_image_presented(&mut self, generation: u64) {
        let now = Instant::now();
        if generation > self.presented_generation {
            self.presented_generation = generation;
            self.presented_frames = self.presented_frames.saturating_add(1);
            self.last_present_ms = self
                .image_requested_at
                .map(|requested| now.saturating_duration_since(requested).as_secs_f64() * 1000.0);
            if let Some(stats) = &mut self.playback_stats
                && stats.active
            {
                stats.presented_frames = stats.presented_frames.saturating_add(1);
                if let Some(prev) = stats.last_presented_at.replace(now)
                    && stats.frame_intervals_ms.len() < MAX_PLAYBACK_SAMPLES
                {
                    stats
                        .frame_intervals_ms
                        .push(now.saturating_duration_since(prev).as_secs_f64() * 1000.0);
                }
            }
        }
        self.flush_presented_waiters(now);
    }

    pub(super) fn flush_presented_waiters(&mut self, now: Instant) {
        if self.presented_waiters.is_empty() {
            return;
        }
        let status = self.render_status();
        let waiters = std::mem::take(&mut self.presented_waiters);
        for waiter in waiters {
            if self.presented_generation >= waiter.target_generation {
                let _ = waiter
                    .reply
                    .send(serde_json::to_value(&status).map_err(ControlError::from));
            } else if now >= waiter.deadline {
                let _ = waiter.reply.send(Err(ControlError::Other(
                    "timed out waiting for frame presentation".into(),
                )));
            } else {
                self.presented_waiters.push(waiter);
            }
        }
    }

    pub(super) fn expire_presented_waiters(&mut self) {
        if !self.presented_waiters.is_empty() {
            self.flush_presented_waiters(Instant::now());
        }
    }

    pub(super) fn make_clock(&self) -> Box<dyn Clock> {
        self.env
            .make_clock(&self.project, &self.pool, &self.playback_effects)
    }

    pub(super) fn refresh_playback_effects(&mut self) {
        if let Some((rate, channels)) = self.clock.mixer_format() {
            // The handle already sees additions/removals. Replace the cached effect output
            // and state so the next mixer chunk cannot reuse blocks made by the old plugins.
            match self.playback_effects.prepare(&self.pool, rate, channels) {
                Ok(mixer) => self.clock.set_mixer(Arc::new(mixer)),
                Err(error) => self.error = Some(format!("Audio preparation failed: {error}")),
            }
        }
    }

    pub(super) fn request_render(&mut self, time: Time) {
        let size = if self.bench.is_some() {
            BENCH_SIZE
        } else {
            project_size(&self.project)
        };
        self.request_render_at(time, size);
    }

    pub(super) fn request_playback_render(&mut self, time: Time) {
        let size = if self.bench.is_some() {
            BENCH_SIZE
        } else {
            project_size(&self.project)
        };
        self.request_render_inner(time, size, false);
    }

    pub(super) fn request_render_at(&mut self, time: Time, size: (u32, u32)) {
        self.request_render_inner(time, size, true);
    }

    fn request_render_inner(&mut self, time: Time, size: (u32, u32), invalidate_older: bool) {
        let now = Instant::now();
        self.request_generation = self.request_generation.wrapping_add(1);
        if invalidate_older {
            self.min_valid_generation = self.request_generation;
        }
        self.last_requested = Some(time);
        if self.playing
            && let Some(stats) = &mut self.playback_stats
            && stats.active
        {
            stats.requested_frames = stats.requested_frames.saturating_add(1);
        }
        let scene = evaluate(&self.project, time);
        let epoch = self.worker.epoch();
        let evicted = self.preview_cache.sync_epoch(epoch);
        self.retire_cache_evictions(evicted, None);
        // Skip the cache entirely in benchmark mode so `--bench-viewport`
        // measures real renders rather than cache hits.
        let cache_key = if self.bench.is_some() {
            None
        } else {
            preview_cache::scene_key(&scene, size)
        };
        if let Some(cached) = cache_key.and_then(|key| self.preview_cache.get(&key)) {
            // The key covers the current request's scene and size, so the hit is
            // at least as new as `min_valid_generation` by construction.
            self.pending_cached_frame = Some((self.request_generation, cached));
            // No worker frame will arrive for this request; wake the UI so the
            // cached frame presents on the next pump instead of up to one poll
            // interval later.
            self.image_requested_at = Some(now);
            self.wake.notify();
            return;
        }
        self.pending_cached_frame = None;
        self.worker.request(RenderRequest {
            generation: self.request_generation,
            cache_key,
            cache_epoch: epoch,
            requested_at: now,
            scene,
            size,
        });
    }

    fn retire_cache_evictions(
        &mut self,
        evicted: Vec<Arc<RenderImage>>,
        mut window: Option<&mut Window>,
    ) {
        for image in evicted {
            if self
                .image
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &image))
                || self.preview_cache.contains_image(&image)
            {
                continue;
            }
            if let Some(w) = window.as_deref_mut() {
                let _ = w.drop_image(image);
            } else {
                self.retired_images.push(image);
            }
        }
    }

    fn apply_presented_frame(
        &mut self,
        window: &mut Window,
        generation: u64,
        image: Arc<RenderImage>,
        failed_effect_clips: BTreeSet<ClipId>,
        effect_error: Option<String>,
        changed: &mut bool,
    ) {
        *changed = true;
        self.failed_effect_clips = failed_effect_clips;
        // A failing effect is passed through in the frame, but the warning badge
        // and a one-time toast stay.
        if let Some(error) = effect_error {
            if self.effect_warning.as_ref() != Some(&error) {
                self.notices.push(crate::style::Toast::warning(format!(
                    "Clip effect unavailable: {error}"
                )));
            }
            self.effect_warning = Some(error);
        } else if self.failed_effect_clips.is_empty() {
            self.effect_warning = None;
        }
        // Track the presented generation exactly as a worker frame does, so cache
        // hits keep acceptance and metrics (`image_generation`) correct.
        self.image_generation = generation;
        if let Some(old) = self.image.replace(image)
            && !self.preview_cache.contains_image(&old)
        {
            let _ = window.drop_image(old);
        }
    }

    pub(super) fn pump_results(&mut self, window: &mut Window) -> bool {
        let mut changed = false;
        for evicted in self.thumbnails.borrow_mut().drain_evicted() {
            let _ = window.drop_image(evicted);
        }
        for retired in self.retired_images.drain(..) {
            if self
                .image
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &retired))
                || self.preview_cache.contains_image(&retired)
            {
                continue;
            }
            let _ = window.drop_image(retired);
        }
        for warning in self.playback_effects.take_warnings() {
            self.notices.push(crate::style::Toast::warning(format!(
                "Audio effect unavailable: {warning}"
            )));
            changed = true;
        }
        if let Some((generation, cached)) = self.pending_cached_frame.take()
            && generation == self.request_generation
        {
            // A cache hit is keyed to the current request's scene and size, so its
            // generation is at least `min_valid_generation` by construction.
            self.apply_presented_frame(
                window,
                generation,
                cached.image,
                cached.failed_effect_clips,
                cached.effect_error,
                &mut changed,
            );
        }
        // Keep only the newest worker result that is still valid and newer than
        // what is on screen; every result presented below passed this gate.
        let mut newest = None;
        let mut best_gen = self.image_generation;
        while let Some(result) = self.worker.try_result() {
            if should_accept_result(result.generation, self.min_valid_generation, best_gen) {
                best_gen = result.generation;
                newest = Some(result);
            }
        }
        if let Some(result) = newest {
            changed = true;
            let now = Instant::now();
            self.delivered_generation = self.delivered_generation.max(result.generation);
            self.last_render_ms = Some(result.render_ms);
            self.last_e2e_ms = Some(
                now.saturating_duration_since(result.requested_at)
                    .as_secs_f64()
                    * 1000.0,
            );
            if self.playing
                && let Some(stats) = &mut self.playback_stats
                && stats.active
            {
                stats.worker_completed_frames = stats.worker_completed_frames.saturating_add(1);
                if stats.render_times_ms.len() < MAX_PLAYBACK_SAMPLES {
                    stats.render_times_ms.push(result.render_ms);
                }
            }
            if let Some(bench) = &mut self.bench
                && let Some(last) = bench.last_delivery.replace(now)
            {
                bench.cadence_ms.push((now - last).as_secs_f64() * 1000.0);
            }
            let epoch = self.worker.epoch();
            let stale_evicted = self.preview_cache.sync_epoch(epoch);
            self.retire_cache_evictions(stale_evicted, Some(window));
            self.failed_effect_clips
                .clone_from(&result.failed_effect_clips);
            // A failing effect is passed through in the frame, but the warning badge
            // and a one-time toast stay.
            if let Some(error) = result.effect_error.clone() {
                if self.effect_warning.as_ref() != Some(&error) {
                    self.notices.push(crate::style::Toast::warning(format!(
                        "Clip effect unavailable: {error}"
                    )));
                }
                self.effect_warning = Some(error);
            }
            match result.image {
                Ok(image) => {
                    if self.failed_effect_clips.is_empty() {
                        self.effect_warning = None;
                    }
                    // Every result here already passed `should_accept_result`; the
                    // epoch guard additionally keeps frames rendered before an
                    // asset/backend/plugin change out of the cache.
                    if result.cache_epoch == epoch
                        && let Some(key) = result.cache_key
                    {
                        let evicted = self.preview_cache.insert(
                            key,
                            preview_cache::CachedFrame {
                                image: Arc::clone(&image),
                                failed_effect_clips: result.failed_effect_clips.clone(),
                                effect_error: result.effect_error.clone(),
                                bytes: preview_cache::frame_bytes(result.size),
                            },
                        );
                        self.retire_cache_evictions(evicted, Some(window));
                    }
                    // The frame is about to be presented; remember when its request
                    // started so `last_present_ms` covers worker frames too.
                    self.image_requested_at = Some(result.requested_at);
                    self.apply_presented_frame(
                        window,
                        result.generation,
                        image,
                        result.failed_effect_clips,
                        result.effect_error,
                        &mut changed,
                    );
                }
                Err(error) => {
                    if self.effect_warning.as_ref() != Some(&error) {
                        self.notices.push(crate::style::Toast::warning(format!(
                            "Preview failed: {error}"
                        )));
                    }
                    self.effect_warning = Some(error);
                }
            }
        }
        changed
    }

    /// Drive the viewport benchmark when `--bench-viewport` is set: warm up,
    /// then scrub at 60 Hz for ten seconds and report the delivered-frame
    /// cadence before quitting.
    pub(super) fn bench_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let bench = self
            .bench
            .as_mut()
            .expect("bench tick only runs with a bench");
        if bench.done {
            return;
        }
        let now = Instant::now();
        if bench.active_start.is_none() {
            if now.duration_since(bench.warmup_started) < BENCH_WARMUP {
                window.request_animation_frame();
                return;
            }
            bench.active_start = Some(now);
            bench.last_delivery = Some(now);
            bench.next_request = Some(now);
        }
        let elapsed = now.duration_since(bench.active_start.expect("active start set"));
        if elapsed >= BENCH_DURATION {
            bench.done = true;
            let mut samples = std::mem::take(&mut bench.cadence_ms);
            samples.sort_by(f64::total_cmp);
            let p50 = percentile(&samples, 0.50);
            let p95 = percentile(&samples, 0.95);
            eprintln!(
                "viewport bench: samples={} p50={:.3}ms p95={:.3}ms ({:.2} fps p50)",
                samples.len(),
                p50,
                p95,
                if p50 > 0.0 { 1000.0 / p50 } else { 0.0 }
            );
            cx.quit();
            return;
        }
        // Request a new deterministic random frame at a 60 Hz cadence so the
        // worker (latest-request-wins) is neither starved nor flooded.
        let due = {
            let bench = self
                .bench
                .as_mut()
                .expect("bench tick only runs with a bench");
            if bench.next_request.is_some_and(|next| now >= next) {
                let duration = timeline::project_duration(&self.project).max(1);
                let tick = bench.next_tick(duration);
                bench.next_request = Some(now + Duration::from_micros(16_667));
                Some(tick)
            } else {
                None
            }
        };
        if let Some(tick) = due {
            self.request_render_at(Time(tick), BENCH_SIZE);
        }
        window.request_animation_frame();
    }
}

fn should_accept_result(
    result_generation: u64,
    min_valid_generation: u64,
    presented_generation: u64,
) -> bool {
    result_generation >= min_valid_generation && result_generation > presented_generation
}

/// Whether the newest requested frame has not been presented yet. Edits use this
/// to defer their UI refresh to the presenting frame (see `Editor::defer_refresh`).
pub(super) fn presentation_pending(presented_generation: u64, request_generation: u64) -> bool {
    presented_generation < request_generation
}

#[cfg(test)]
mod tests {
    use super::{presentation_pending, should_accept_result};

    #[test]
    fn accepts_completed_playback_frame_even_when_newer_due_frame_was_requested() {
        // Playback started at generation 10 (min_valid=10); frame 11 finished after 12 was requested.
        assert!(should_accept_result(11, 10, 10));
        // Older or duplicate frames are still ignored.
        assert!(!should_accept_result(11, 10, 11));
        assert!(!should_accept_result(9, 10, 8));
        // Seek/edit bumps min_valid to 15, rejecting pre-seek generation 14.
        assert!(!should_accept_result(14, 15, 11));
        assert!(should_accept_result(15, 15, 11));
    }

    #[test]
    fn presentation_pending_tracks_whether_the_newest_request_was_presented() {
        // An edit bumped the request past what is on screen: its presenting frame
        // has not painted yet, so the edit must not trigger a second redraw.
        assert!(presentation_pending(11, 12));
        // Once the presenting frame marked the generation, nothing is pending.
        assert!(!presentation_pending(12, 12));
        // Generations compare directly, matching `mark_image_presented`.
        assert!(presentation_pending(0, 1));
        assert!(!presentation_pending(13, 12));
    }
}
