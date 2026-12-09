//! When cached plugin answers are asked again: the retry policy shared by the viewer's ink
//! queries and the inspector's typeset checks.
//!
//! Both run a plugin on a worker thread and cache its answer by input, so a paint never waits
//! for the same work twice. A success or a failure that describes the input (such as invalid
//! LaTeX) stays cached until the input changes. A temporary failure (a sandbox backstop, a
//! resource limit, a plugin being reloaded, a wedged worker) is cached only until a retry is
//! due: 2 s after the first failure, doubling up to 60 s. That bounds the cost of a failing
//! input without leaving it broken until it is edited.

use std::time::{Duration, Instant};

use animathio_plugin_host::{HostError, SandboxLimits};

/// Delay before the first retry of a temporary failure.
const FIRST_RETRY: Duration = Duration::from_secs(2);
/// Longest delay between retries of an input that keeps failing.
const MAX_RETRY: Duration = Duration::from_secs(60);
/// A worker is never declared wedged sooner than this, however tight the sandbox limits.
const MIN_WEDGED_AFTER: Duration = Duration::from_secs(10);

/// How long a plugin worker may run before it is given up on as wedged: three times the
/// longest time the sandbox lets one source render run (an epoch ticker on a loaded machine
/// can be late), and at least [`MIN_WEDGED_AFTER`]. Only a host bug keeps a worker past it.
pub(super) fn worker_wedged_after(limits: &SandboxLimits) -> Duration {
    limits
        .source_render_backstop()
        .saturating_mul(3)
        .max(MIN_WEDGED_AFTER)
}

/// What one plugin call produced, and whether asking again later could change it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome<T> {
    /// A success, or a failure caused by the input. Kept until the input changes.
    Final(T),
    /// A failure that may go away; `T` is shown until the retry is due.
    Temporary(T),
}

impl<T> Outcome<T> {
    /// Classify a host error with [`HostError::is_temporary`]; `value` is what to show.
    pub(super) fn from_error(error: &HostError, value: T) -> Self {
        if error.is_temporary() {
            Self::Temporary(value)
        } else {
            Self::Final(value)
        }
    }
}

/// A cached answer and, for a temporary failure, when to ask again.
#[derive(Clone, Debug)]
pub(super) struct Cached<T> {
    pub value: T,
    retry: Option<Retry>,
}

#[derive(Clone, Copy, Debug)]
struct Retry {
    /// Temporary failures in a row for this input.
    failures: u32,
    at: Instant,
}

impl<T> Cached<T> {
    /// Cache `outcome` at `now`. `previous` is the entry it replaces for the same input: a
    /// temporary failure after a temporary failure waits twice as long, up to [`MAX_RETRY`].
    /// A final outcome resets the backoff.
    pub(super) fn new(outcome: Outcome<T>, previous: Option<&Self>, now: Instant) -> Self {
        match outcome {
            Outcome::Final(value) => Self { value, retry: None },
            Outcome::Temporary(value) => {
                let failures = previous
                    .and_then(|cached| cached.retry)
                    .map_or(1, |retry| retry.failures.saturating_add(1));
                Self {
                    value,
                    retry: Some(Retry {
                        failures,
                        at: now + retry_delay(failures),
                    }),
                }
            }
        }
    }

    /// Whether the answer still stands at `now`, or a retry is due.
    pub(super) fn is_current(&self, now: Instant) -> bool {
        self.retry.is_none_or(|retry| now < retry.at)
    }
}

/// The wait after `failures` temporary failures in a row: 2 s, 4 s, 8 s, ... up to 60 s.
fn retry_delay(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(31);
    FIRST_RETRY.saturating_mul(1 << doublings).min(MAX_RETRY)
}

/// The time source of the plugin answer caches. In the app it is the real clock. In tests it
/// stands still and only moves when a test calls `advance`, so retry and wedge deadlines are
/// reached exactly, however slow the machine running the tests is.
#[derive(Clone, Debug)]
#[cfg_attr(not(test), derive(Default))]
pub(super) struct Clock {
    #[cfg(test)]
    now: std::sync::Arc<std::sync::Mutex<Instant>>,
}

#[cfg(test)]
impl Default for Clock {
    fn default() -> Self {
        Self {
            now: std::sync::Arc::new(std::sync::Mutex::new(Instant::now())),
        }
    }
}

impl Clock {
    #[cfg_attr(not(test), allow(clippy::unused_self))]
    pub(super) fn now(&self) -> Instant {
        #[cfg(test)]
        {
            *self.now.lock().unwrap()
        }
        #[cfg(not(test))]
        {
            Instant::now()
        }
    }

    #[cfg(test)]
    pub(super) fn advance(&self, by: Duration) {
        *self.now.lock().unwrap() += by;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_failures_back_off_and_final_outcomes_reset_it() {
        let now = Instant::now();
        let first = Cached::new(Outcome::Temporary(()), None, now);
        assert!(first.is_current(now + Duration::from_millis(1_999)));
        assert!(!first.is_current(now + FIRST_RETRY));

        let mut previous = first;
        let mut delays = Vec::new();
        for _ in 0..7 {
            let next = Cached::new(Outcome::Temporary(()), Some(&previous), now);
            delays.push(next.retry.unwrap().at - now);
            previous = next;
        }
        assert_eq!(
            delays,
            [4, 8, 16, 32, 60, 60, 60].map(Duration::from_secs).to_vec()
        );

        let success = Cached::new(Outcome::Final(()), Some(&previous), now);
        assert!(success.is_current(now + Duration::from_secs(1_000)));
        let again = Cached::new(Outcome::Temporary(()), Some(&success), now);
        assert_eq!(again.retry.unwrap().at - now, FIRST_RETRY);
    }

    #[test]
    fn the_wedge_limit_follows_the_sandbox_limits() {
        let defaults = SandboxLimits::default();
        assert_eq!(
            worker_wedged_after(&defaults),
            defaults.source_render_backstop() * 3
        );
        let slow_raster = SandboxLimits {
            raster_epoch_deadline_ticks: defaults.raster_epoch_deadline_ticks * 4,
            ..defaults
        };
        assert_eq!(
            worker_wedged_after(&slow_raster),
            slow_raster.source_render_backstop() * 3
        );
        assert!(worker_wedged_after(&slow_raster) > worker_wedged_after(&defaults));
        let tight = SandboxLimits {
            epoch_deadline_ticks: 1,
            raster_epoch_deadline_ticks: 1,
            ..defaults
        };
        assert_eq!(worker_wedged_after(&tight), MIN_WEDGED_AFTER);
    }
}
