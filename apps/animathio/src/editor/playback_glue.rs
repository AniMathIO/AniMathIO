//! Playback glue.

use super::*;

impl Editor {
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
        self.request_generation = self.request_generation.wrapping_add(1);
        if invalidate_older {
            self.min_valid_generation = self.request_generation;
        }
        self.last_requested = Some(time);
        let scene = evaluate(&self.project, time);
        self.worker.request(RenderRequest {
            generation: self.request_generation,
            scene,
            size,
        });
    }

    pub(super) fn pump_results(&mut self, window: &mut Window) -> bool {
        let mut changed = false;
        for evicted in self.thumbnails.borrow_mut().drain_evicted() {
            let _ = window.drop_image(evicted);
        }
        for retired in self.retired_images.drain(..) {
            let _ = window.drop_image(retired);
        }
        for warning in self.playback_effects.take_warnings() {
            self.notices.push(crate::style::Toast::warning(format!(
                "Audio effect unavailable: {warning}"
            )));
            changed = true;
        }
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
            if let Some(bench) = &mut self.bench {
                let now = Instant::now();
                if let Some(last) = bench.last_delivery.replace(now) {
                    bench.cadence_ms.push((now - last).as_secs_f64() * 1000.0);
                }
            }
            self.failed_effect_clips = result.failed_effect_clips;
            // A failing effect is passed through in the frame, but the warning badge
            // and a one-time toast stay.
            if let Some(error) = result.effect_error {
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
                    self.image_generation = result.generation;
                    if let Some(old) = self.image.replace(image) {
                        let _ = window.drop_image(old);
                    }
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

#[cfg(test)]
mod tests {
    use super::should_accept_result;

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
}
