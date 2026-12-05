//! Strict typeset checks of formula and graph clips, kept off the UI thread.
//!
//! The inspector asks whether a clip typesets every time it draws. The check runs the plugin,
//! so it runs on one worker thread and the inspector waits for it only briefly: a fast plugin
//! answers within the budget and the inspector looks exactly as if the check were synchronous;
//! a slow one keeps the clip's previous result on screen until the editor's pump collects the
//! new one and redraws.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use animathio_core::ClipId;

use super::viewer::WORKER_WEDGED_AFTER;

/// How long drawing the inspector may wait for a typeset check. UI tests wait for the real
/// answer so their assertions do not depend on how fast the plugin runs on the CI machine.
pub(super) const TYPESET_CHECK_BUDGET: Duration = if cfg!(test) {
    Duration::from_secs(30)
} else {
    Duration::from_millis(50)
};

/// A check's answer: the error to show, or `None` when the clip typesets.
type Answer = Option<String>;

#[derive(Default)]
pub(super) struct TypesetChecks {
    /// The last finished check per clip: the parameters it ran with and its error.
    done: BTreeMap<ClipId, (String, Answer)>,
    /// The single outstanding check. Checks for other inputs wait for its slot.
    pending: Option<PendingCheck>,
    /// A check finished (or was abandoned) since the last poll.
    redraw: bool,
}

struct PendingCheck {
    id: ClipId,
    key: String,
    receiver: Receiver<Answer>,
    started: Instant,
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
        let answer = match pending.receiver.try_recv() {
            Ok(answer) => answer,
            Err(TryRecvError::Disconnected) => None,
            // A wedged worker is abandoned. Its inputs count as typesetting, so the same
            // input is not retried on every draw, and the slot frees for other checks.
            Err(TryRecvError::Empty) if pending.started.elapsed() >= WORKER_WEDGED_AFTER => None,
            Err(TryRecvError::Empty) => return,
        };
        self.finish(answer, true);
    }

    /// Cache the outstanding check's answer. The inspector redraws if the answer arrived
    /// between draws or another check can start now.
    fn finish(&mut self, answer: Answer, between_draws: bool) -> Answer {
        let Some(pending) = self.pending.take() else {
            return answer;
        };
        self.redraw |= between_draws || pending.deferred;
        self.done.insert(pending.id, (pending.key, answer.clone()));
        answer
    }

    /// The answer of the check of clip `id` with parameters `key`. A cached answer returns at
    /// once. Otherwise `start` prepares the check (`Err` is an immediate answer, such as a
    /// missing host) and the call waits at most `budget` for it. Until a slower check
    /// finishes, the clip's previous answer stands.
    pub(super) fn check<J>(
        &mut self,
        id: ClipId,
        key: String,
        budget: Duration,
        start: impl FnOnce() -> Result<J, Answer>,
    ) -> Answer
    where
        J: FnOnce() -> Answer + Send + 'static,
    {
        self.collect();
        let previous = match self.done.get(&id) {
            Some((cached, answer)) if *cached == key => return answer.clone(),
            Some((_, answer)) => answer.clone(),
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
                    Err(answer) => {
                        self.done.insert(id, (key, answer.clone()));
                        return answer;
                    }
                };
                let (send, receiver) = mpsc::channel();
                let spawned = std::thread::Builder::new()
                    .name("typeset-check".into())
                    .spawn(move || {
                        let _ = send.send(job());
                    });
                if spawned.is_err() {
                    self.done.insert(id, (key, None));
                    return None;
                }
                self.pending = Some(PendingCheck {
                    id,
                    key,
                    receiver,
                    started: Instant::now(),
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
        let answer = match pending.receiver.recv_timeout(budget) {
            Ok(answer) => answer,
            Err(RecvTimeoutError::Disconnected) => None,
            Err(RecvTimeoutError::Timeout) => {
                pending.timed_out = true;
                return None;
            }
        };
        Some(self.finish(answer, false))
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

    fn slow(answer: &str, delay: Duration) -> impl FnOnce() -> Answer + Send + 'static {
        let answer = answer.to_owned();
        move || {
            std::thread::sleep(delay);
            Some(answer)
        }
    }

    fn poll_until_done(checks: &mut TypesetChecks) {
        let until = Instant::now() + Duration::from_secs(10);
        while !checks.poll() {
            assert!(Instant::now() < until, "the check never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_fast_check_answers_within_the_budget() {
        let mut checks = TypesetChecks::default();
        let answer = checks.check(ClipId(1), "a".into(), Duration::from_secs(10), || {
            Ok(slow("bad", Duration::ZERO))
        });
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
            || -> Result<fn() -> Answer, Answer> { panic!("a cached check must not start again") },
        );
        assert_eq!(answer.as_deref(), Some("bad"));
    }

    #[test]
    fn a_slow_check_does_not_block_and_keeps_the_previous_answer() {
        let mut checks = TypesetChecks::default();
        checks.check(ClipId(1), "old".into(), Duration::from_secs(10), || {
            Ok(slow("old error", Duration::ZERO))
        });

        let start = Instant::now();
        let answer = checks.check(ClipId(1), "new".into(), SHORT, || {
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
        let answer = checks.check(ClipId(1), "new".into(), Duration::from_secs(10), || {
            Ok(slow("duplicate", Duration::ZERO))
        });
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(answer.as_deref(), Some("old error"));

        poll_until_done(&mut checks);
        let answer = checks.check(ClipId(1), "new".into(), Duration::ZERO, || {
            Ok(slow("duplicate", Duration::ZERO))
        });
        assert_eq!(answer.as_deref(), Some("new error"));
    }

    #[test]
    fn other_inputs_wait_for_the_slot_and_start_after_it_frees() {
        let mut checks = TypesetChecks::default();
        checks.check(ClipId(1), "a".into(), Duration::ZERO, || {
            Ok(slow("one", Duration::from_millis(100)))
        });
        let answer = checks.check(ClipId(2), "b".into(), Duration::from_secs(10), || {
            Ok(slow("two", Duration::ZERO))
        });
        assert_eq!(answer, None, "no answer yet and no second worker");
        poll_until_done(&mut checks);
        let answer = checks.check(ClipId(2), "b".into(), Duration::from_secs(10), || {
            Ok(slow("two", Duration::ZERO))
        });
        assert_eq!(answer.as_deref(), Some("two"));
    }

    #[test]
    fn an_immediate_answer_is_cached_without_a_worker() {
        let mut checks = TypesetChecks::default();
        let answer = checks.check(
            ClipId(1),
            "a".into(),
            Duration::ZERO,
            || -> Result<fn() -> Answer, Answer> { Err(Some("plugin not found".into())) },
        );
        assert_eq!(answer.as_deref(), Some("plugin not found"));
        assert!(!checks.running());
    }

    #[test]
    fn a_wedged_worker_is_abandoned_and_not_retried() {
        let mut checks = TypesetChecks::default();
        // A worker that never answers: the sender stays alive in the test.
        let (_send, receiver) = mpsc::channel();
        checks.pending = Some(PendingCheck {
            id: ClipId(1),
            key: "a".into(),
            receiver,
            started: Instant::now()
                .checked_sub(WORKER_WEDGED_AFTER)
                .expect("the clock is past the wedge limit"),
            timed_out: true,
            deferred: false,
        });
        assert!(checks.poll(), "abandoning the worker redraws");
        assert!(!checks.running(), "the slot is free again");
        let answer = checks.check(
            ClipId(1),
            "a".into(),
            Duration::ZERO,
            || -> Result<fn() -> Answer, Answer> { panic!("the wedged input must not be retried") },
        );
        assert_eq!(answer, None);
        // Other inputs get a fresh worker.
        let answer = checks.check(ClipId(1), "b".into(), Duration::from_secs(10), || {
            Ok(slow("fresh", Duration::ZERO))
        });
        assert_eq!(answer.as_deref(), Some("fresh"));
    }
}
