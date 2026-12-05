//! Strict typeset checks of formula and graph clips, kept off the UI thread.
//!
//! The inspector asks whether a clip typesets every time it draws. The check runs the plugin,
//! so it runs on one worker thread and the inspector waits for it only briefly: a fast plugin
//! answers within the budget and the inspector looks exactly as if the check were synchronous;
//! a slow one keeps the clip's previous result on screen until the editor's pump collects the
//! new one and redraws. A temporary failure is checked again after a backoff (see
//! [`super::plugin_retry`]).

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use animathio_core::ClipId;

use super::plugin_retry::{Cached, Clock, Outcome};

/// How long drawing the inspector may wait for a typeset check. UI tests wait for the real
/// answer so their assertions do not depend on how fast the plugin runs on the CI machine.
pub(super) const TYPESET_CHECK_BUDGET: Duration = if cfg!(test) {
    Duration::from_secs(30)
} else {
    Duration::from_millis(50)
};

/// A check's answer: the error to show, or `None` when the clip typesets.
pub(super) type Answer = Option<String>;

#[derive(Default)]
pub(super) struct TypesetChecks {
    /// The last finished check per clip: the parameters it ran with and its answer.
    done: BTreeMap<ClipId, (String, Cached<Answer>)>,
    /// The single outstanding check. Checks for other inputs wait for its slot.
    pending: Option<PendingCheck>,
    /// A check finished (or was abandoned) since the last poll.
    redraw: bool,
    clock: Clock,
}

struct PendingCheck {
    id: ClipId,
    key: String,
    receiver: Receiver<Outcome<Answer>>,
    started: Instant,
    /// When the worker counts as wedged, from the host's sandbox limits.
    wedged_after: Duration,
    /// A draw already waited its budget for this check; later draws do not wait again.
    timed_out: bool,
    /// A check for other inputs is waiting for this slot.
    deferred: bool,
}

impl TypesetChecks {
    /// Forget checks of clips that `keep` rejects.
    pub(super) fn retain(&mut self, keep: impl Fn(&ClipId) -> bool) {
        self.done.retain(|id, _| keep(id));
    }

    /// Collect a finished check. Returns whether the inspector should redraw.
    pub(super) fn poll(&mut self) -> bool {
        self.collect();
        std::mem::take(&mut self.redraw)
    }

    fn collect(&mut self) {
        let Some(pending) = &self.pending else {
            return;
        };
        let outcome = match pending.receiver.try_recv() {
            Ok(outcome) => outcome,
            // The worker died without answering.
            Err(TryRecvError::Disconnected) => Outcome::Temporary(None),
            // A wedged worker is abandoned and its slot frees. Its input counts as
            // typesetting until the retry is due, so it is not checked on every draw.
            Err(TryRecvError::Empty)
                if self.clock.now().saturating_duration_since(pending.started)
                    >= pending.wedged_after =>
            {
                Outcome::Temporary(None)
            }
            Err(TryRecvError::Empty) => return,
        };
        self.finish(outcome, true);
    }

    /// Cache the outstanding check's outcome. The inspector redraws if the answer arrived
    /// between draws or another check can start now.
    fn finish(&mut self, outcome: Outcome<Answer>, between_draws: bool) -> Answer {
        let Some(pending) = self.pending.take() else {
            return match outcome {
                Outcome::Final(answer) | Outcome::Temporary(answer) => answer,
            };
        };
        self.redraw |= between_draws || pending.deferred;
        self.store(pending.id, pending.key, outcome)
    }

    /// Cache `outcome` for clip `id` with parameters `key`, continuing the backoff of an
    /// earlier temporary failure of the same parameters.
    fn store(&mut self, id: ClipId, key: String, outcome: Outcome<Answer>) -> Answer {
        let previous = self
            .done
            .get(&id)
            .filter(|(cached, _)| *cached == key)
            .map(|(_, entry)| entry);
        let entry = Cached::new(outcome, previous, self.clock.now());
        let answer = entry.value.clone();
        self.done.insert(id, (key, entry));
        answer
    }

    /// The answer of the check of clip `id` with parameters `key`. A cached answer returns at
    /// once, unless it was a temporary failure whose retry is due. Otherwise `start` prepares
    /// the check (`Err` is an immediate outcome, such as a missing host) and the call waits at
    /// most `budget` for it. Until a slower check finishes, the clip's previous answer stands.
    /// A worker still running after `wedged_after` is abandoned.
    pub(super) fn check<J>(
        &mut self,
        id: ClipId,
        key: String,
        budget: Duration,
        wedged_after: Duration,
        start: impl FnOnce() -> Result<J, Outcome<Answer>>,
    ) -> Answer
    where
        J: FnOnce() -> Outcome<Answer> + Send + 'static,
    {
        self.collect();
        let now = self.clock.now();
        let previous = match self.done.get(&id) {
            Some((cached, entry)) if *cached == key && entry.is_current(now) => {
                return entry.value.clone();
            }
            Some((_, entry)) => entry.value.clone(),
            None => None,
        };
        match &mut self.pending {
            Some(pending) if pending.id == id && pending.key == key => {}
            // The pump redraws when the slot frees, and this check starts then.
            Some(pending) => {
                pending.deferred = true;
                return previous;
            }
            None => {
                let job = match start() {
                    Ok(job) => job,
                    Err(outcome) => return self.store(id, key, outcome),
                };
                let (send, receiver) = mpsc::channel();
                let spawned = std::thread::Builder::new()
                    .name("typeset-check".into())
                    .spawn(move || {
                        let _ = send.send(job());
                    });
                if spawned.is_err() {
                    return self.store(id, key, Outcome::Temporary(None));
                }
                self.pending = Some(PendingCheck {
                    id,
                    key,
                    receiver,
                    started: now,
                    wedged_after,
                    timed_out: false,
                    deferred: false,
                });
            }
        }
        self.wait(budget).unwrap_or(previous)
    }

    /// Wait up to `budget` for the outstanding check; `None` if it is still running.
    fn wait(&mut self, budget: Duration) -> Option<Answer> {
        let pending = self.pending.as_mut()?;
        if budget.is_zero() || pending.timed_out {
            return None;
        }
        let outcome = match pending.receiver.recv_timeout(budget) {
            Ok(outcome) => outcome,
            Err(RecvTimeoutError::Disconnected) => Outcome::Temporary(None),
            Err(RecvTimeoutError::Timeout) => {
                pending.timed_out = true;
                return None;
            }
        };
        Some(self.finish(outcome, false))
    }

    #[cfg(test)]
    fn running(&self) -> bool {
        self.pending.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_millis(20);
    const WEDGED: Duration = Duration::from_secs(30);

    type Job = fn() -> Outcome<Answer>;

    fn slow(answer: &str, delay: Duration) -> impl FnOnce() -> Outcome<Answer> + Send + 'static {
        let answer = answer.to_owned();
        move || {
            std::thread::sleep(delay);
            Outcome::Final(Some(answer))
        }
    }

    fn poll_until_done(checks: &mut TypesetChecks) {
        let until = Instant::now() + Duration::from_secs(10);
        while !checks.poll() {
            assert!(Instant::now() < until, "the check never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Run one check of clip 1 with parameters `key` that finishes with `outcome`, waiting for
    /// it. Returns the answer, or `None` if no check started because the cached one stands.
    fn run(checks: &mut TypesetChecks, key: &str, outcome: Outcome<Answer>) -> Option<Answer> {
        let mut started = false;
        let answer = checks.check(
            ClipId(1),
            key.into(),
            Duration::from_secs(10),
            WEDGED,
            || {
                started = true;
                Ok(move || outcome)
            },
        );
        started.then_some(answer)
    }

    fn temporary(message: &str) -> Outcome<Answer> {
        Outcome::Temporary(Some(message.into()))
    }

    #[test]
    fn a_fast_check_answers_within_the_budget() {
        let mut checks = TypesetChecks::default();
        let answer = checks.check(
            ClipId(1),
            "a".into(),
            Duration::from_secs(10),
            WEDGED,
            || Ok(slow("bad", Duration::ZERO)),
        );
        assert_eq!(answer.as_deref(), Some("bad"));
        assert!(!checks.running());
        assert!(
            !checks.poll(),
            "an answer within the draw needs no extra redraw"
        );
        // Cached: no new job starts.
        let answer = checks.check(
            ClipId(1),
            "a".into(),
            Duration::ZERO,
            WEDGED,
            || -> Result<Job, Outcome<Answer>> { panic!("a cached check must not start again") },
        );
        assert_eq!(answer.as_deref(), Some("bad"));
    }

    #[test]
    fn a_slow_check_does_not_block_and_keeps_the_previous_answer() {
        let mut checks = TypesetChecks::default();
        checks.check(
            ClipId(1),
            "old".into(),
            Duration::from_secs(10),
            WEDGED,
            || Ok(slow("old error", Duration::ZERO)),
        );

        let start = Instant::now();
        let answer = checks.check(ClipId(1), "new".into(), SHORT, WEDGED, || {
            Ok(slow("new error", Duration::from_millis(300)))
        });
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(
            answer.as_deref(),
            Some("old error"),
            "previous answer stands"
        );

        // A later draw does not spend another budget on the same running check.
        let start = Instant::now();
        let answer = checks.check(
            ClipId(1),
            "new".into(),
            Duration::from_secs(10),
            WEDGED,
            || Ok(slow("duplicate", Duration::ZERO)),
        );
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(answer.as_deref(), Some("old error"));

        poll_until_done(&mut checks);
        let answer = checks.check(ClipId(1), "new".into(), Duration::ZERO, WEDGED, || {
            Ok(slow("duplicate", Duration::ZERO))
        });
        assert_eq!(answer.as_deref(), Some("new error"));
    }

    #[test]
    fn other_inputs_wait_for_the_slot_and_start_after_it_frees() {
        let mut checks = TypesetChecks::default();
        checks.check(ClipId(1), "a".into(), Duration::ZERO, WEDGED, || {
            Ok(slow("one", Duration::from_millis(100)))
        });
        let answer = checks.check(
            ClipId(2),
            "b".into(),
            Duration::from_secs(10),
            WEDGED,
            || Ok(slow("two", Duration::ZERO)),
        );
        assert_eq!(answer, None, "no answer yet and no second worker");
        poll_until_done(&mut checks);
        let answer = checks.check(
            ClipId(2),
            "b".into(),
            Duration::from_secs(10),
            WEDGED,
            || Ok(slow("two", Duration::ZERO)),
        );
        assert_eq!(answer.as_deref(), Some("two"));
    }

    #[test]
    fn an_immediate_answer_is_cached_without_a_worker() {
        let mut checks = TypesetChecks::default();
        let answer = checks.check(
            ClipId(1),
            "a".into(),
            Duration::ZERO,
            WEDGED,
            || -> Result<Job, Outcome<Answer>> {
                Err(Outcome::Final(Some("plugin not found".into())))
            },
        );
        assert_eq!(answer.as_deref(), Some("plugin not found"));
        assert!(!checks.running());
    }

    #[test]
    fn a_temporary_failure_is_retried_after_the_backoff_and_not_before() {
        let mut checks = TypesetChecks::default();
        assert_eq!(
            run(&mut checks, "a", temporary("timed out")),
            Some(Some("timed out".into()))
        );
        checks.clock.advance(Duration::from_millis(1_999));
        assert_eq!(
            run(&mut checks, "a", Outcome::Final(None)),
            None,
            "the retry is not due yet"
        );
        checks.clock.advance(Duration::from_millis(1));
        // The retry fails again: the next one waits twice as long.
        assert_eq!(
            run(&mut checks, "a", temporary("timed out")),
            Some(Some("timed out".into()))
        );
        checks.clock.advance(Duration::from_millis(3_999));
        assert_eq!(run(&mut checks, "a", Outcome::Final(None)), None);
        checks.clock.advance(Duration::from_millis(1));
        assert_eq!(run(&mut checks, "a", Outcome::Final(None)), Some(None));
        // A success stays cached.
        checks.clock.advance(Duration::from_secs(1_000));
        assert_eq!(run(&mut checks, "a", temporary("unused")), None);
    }

    #[test]
    fn a_permanent_failure_is_not_retried() {
        let mut checks = TypesetChecks::default();
        assert_eq!(
            run(
                &mut checks,
                "a",
                Outcome::Final(Some("invalid LaTeX".into()))
            ),
            Some(Some("invalid LaTeX".into()))
        );
        checks.clock.advance(Duration::from_secs(1_000));
        assert_eq!(run(&mut checks, "a", Outcome::Final(None)), None);
        let answer = checks.check(ClipId(1), "a".into(), Duration::ZERO, WEDGED, || {
            Ok(slow("unused", Duration::ZERO))
        });
        assert_eq!(answer.as_deref(), Some("invalid LaTeX"));
    }

    #[test]
    fn a_success_or_new_input_resets_the_backoff() {
        let mut checks = TypesetChecks::default();
        // Two failures in a row: the next retry would wait 4 s.
        run(&mut checks, "a", temporary("busy"));
        checks.clock.advance(Duration::from_secs(2));
        run(&mut checks, "a", temporary("busy"));
        checks.clock.advance(Duration::from_secs(4));
        // A success ends the backoff and stays cached.
        assert_eq!(run(&mut checks, "a", Outcome::Final(None)), Some(None));
        // Changing the input and coming back starts a new backoff at the first delay.
        run(&mut checks, "b", temporary("busy"));
        checks.clock.advance(Duration::from_secs(2));
        run(&mut checks, "b", temporary("busy"));
        assert_eq!(
            run(&mut checks, "a", temporary("busy")),
            Some(Some("busy".into()))
        );
        checks.clock.advance(Duration::from_secs(2));
        assert_eq!(
            run(&mut checks, "a", Outcome::Final(None)),
            Some(None),
            "the retry after a reset is due after the first delay"
        );
    }

    #[test]
    fn a_wedged_worker_is_abandoned_and_retried_after_the_backoff() {
        let mut checks = TypesetChecks::default();
        // A worker that never answers: the sender stays alive in the test.
        let (_send, receiver) = mpsc::channel();
        checks.pending = Some(PendingCheck {
            id: ClipId(1),
            key: "a".into(),
            receiver,
            started: checks.clock.now(),
            wedged_after: WEDGED,
            timed_out: true,
            deferred: false,
        });
        checks
            .clock
            .advance(WEDGED.saturating_sub(Duration::from_millis(1)));
        assert!(!checks.poll(), "not wedged yet");
        assert!(checks.running());
        checks.clock.advance(Duration::from_millis(1));
        assert!(checks.poll(), "abandoning the worker redraws");
        assert!(!checks.running(), "the slot is free again");
        let answer = checks.check(
            ClipId(1),
            "a".into(),
            Duration::ZERO,
            WEDGED,
            || -> Result<Job, Outcome<Answer>> {
                panic!("the wedged input must not be retried before the backoff")
            },
        );
        assert_eq!(answer, None);
        // Other inputs get a fresh worker.
        let answer = checks.check(
            ClipId(2),
            "b".into(),
            Duration::from_secs(10),
            WEDGED,
            || Ok(slow("fresh", Duration::ZERO)),
        );
        assert_eq!(answer.as_deref(), Some("fresh"));
        // Once the backoff passes, the wedged input is checked again.
        checks.clock.advance(Duration::from_secs(2));
        assert_eq!(
            run(&mut checks, "a", Outcome::Final(Some("late".into()))),
            Some(Some("late".into()))
        );
    }
}
