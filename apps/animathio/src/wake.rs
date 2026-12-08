//! Lightweight zero-dependency async wakeup signal for worker/control threads -> GPUI UI loop.

use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

#[derive(Default)]
struct WakeState {
    notified: bool,
    closed: bool,
    waker: Option<Waker>,
}

/// Coalescing async notification shared between OS worker threads and a single GPUI task.
#[derive(Clone, Default)]
pub(crate) struct WakeSignal(Arc<Mutex<WakeState>>);

impl WakeSignal {
    /// Wake any awaiting task (or remember the notification if none is awaiting yet).
    pub(crate) fn notify(&self) {
        let waker = {
            let Ok(mut state) = self.0.lock() else {
                return;
            };
            if state.closed {
                return;
            }
            state.notified = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Permanently close the signal so any awaiting task terminates.
    pub(crate) fn close(&self) {
        let waker = {
            let Ok(mut state) = self.0.lock() else {
                return;
            };
            state.closed = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Wait until [`Self::notify`] is called; returns `false` once [`Self::close`] has been called.
    pub(crate) async fn wait(&self) -> bool {
        poll_fn(|cx| {
            let Ok(mut state) = self.0.lock() else {
                return Poll::Ready(false);
            };
            if state.closed {
                return Poll::Ready(false);
            }
            if state.notified {
                state.notified = false;
                return Poll::Ready(true);
            }
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Wake};

    struct FlagWaker(std::sync::atomic::AtomicBool);
    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn notify_before_wait_resolves_immediately() {
        let signal = WakeSignal::default();
        signal.notify();
        let flag = Arc::new(FlagWaker(std::sync::atomic::AtomicBool::new(false)));
        let waker = Waker::from(flag);
        let mut cx = Context::from_waker(&waker);
        let mut fut = pin!(signal.wait());
        assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(true));
        assert_eq!(pin!(signal.wait()).as_mut().poll(&mut cx), Poll::Pending);
    }

    #[test]
    fn notify_wakes_pending_waiter_and_close_stops_it() {
        let signal = WakeSignal::default();
        let flag = Arc::new(FlagWaker(std::sync::atomic::AtomicBool::new(false)));
        let waker = Waker::from(flag.clone());
        let mut cx = Context::from_waker(&waker);
        let mut fut = pin!(signal.wait());
        assert_eq!(fut.as_mut().poll(&mut cx), Poll::Pending);
        signal.notify();
        assert!(flag.0.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(true));

        let mut fut2 = pin!(signal.wait());
        assert_eq!(fut2.as_mut().poll(&mut cx), Poll::Pending);
        signal.close();
        assert_eq!(fut2.as_mut().poll(&mut cx), Poll::Ready(false));
    }
}
