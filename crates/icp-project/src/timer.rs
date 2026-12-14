//! Waiting for the clock.
//!
//! Some of the operations layer waits for time to pass rather than for a
//! reply: after a canister is started, for one, its query path is given a
//! moment to catch up before a sync plugin's first query reaches it. A clock is not
//! something every caller of this crate has — on a host it is the async
//! runtime's timer, in a browser it is `setTimeout`, inside a canister it is a
//! management-canister timer — so the waiting is asked for rather than done,
//! for the same reason randomness is.

use std::{future::Future, time::Duration};

use async_trait::async_trait;
use futures::future::{Either, select};
use snafu::Snafu;

/// Somewhere time passes.
#[async_trait]
pub trait Timer: Send + Sync {
    /// Completes once at least `duration` has gone by.
    async fn sleep(&self, duration: Duration);
}

/// A future was given up on before it completed.
#[derive(Debug, Snafu)]
#[snafu(display("gave up after {}s", duration.as_secs()))]
pub struct Elapsed {
    pub duration: Duration,
}

/// `future`'s output, or [`Elapsed`] when `duration` passes first.
///
/// The future is dropped when the wait wins, as `tokio::time::timeout` drops
/// it; whatever it was doing is abandoned rather than finished.
pub async fn timeout<F: Future>(
    timer: &dyn Timer,
    duration: Duration,
    future: F,
) -> Result<F::Output, Elapsed> {
    match select(Box::pin(future), timer.sleep(duration)).await {
        Either::Left((output, _)) => Ok(output),
        Either::Right(((), _)) => Err(Elapsed { duration }),
    }
}

#[cfg(feature = "host")]
/// [`Timer`] on the async runtime's clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct HostTimer;

#[cfg(feature = "host")]
#[async_trait]
impl Timer for HostTimer {
    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

#[cfg(any(test, feature = "test-util"))]
pub use self::virtual_clock::Virtual;

#[cfg(any(test, feature = "test-util"))]
mod virtual_clock {
    use std::{
        collections::BTreeMap,
        future::Future,
        pin::Pin,
        sync::{Arc, Mutex, MutexGuard},
        task::{Context, Poll, Waker},
        time::Duration,
    };

    use async_trait::async_trait;

    use super::Timer;

    /// [`Timer`] on a clock of its own, for a test: no real time passes, but
    /// waits still end in the order and at the moments they would.
    ///
    /// Time moves only to the earliest pending wait, and only once that wait
    /// is polled a second time. Its first poll yields, so every other task
    /// that can run gets to, and to register its own waits, before the clock
    /// moves past them. Nested deadlines keep their meaning: a 2s timeout
    /// inside a 30s budget still fires first, and the budget still fires.
    ///
    /// It does not know about work that is not a wait. A future pending on
    /// something other than this clock (a channel, another task) is not
    /// waited for before time moves on.
    #[derive(Debug, Default, Clone)]
    pub struct Virtual {
        clock: Arc<Mutex<Clock>>,
    }

    #[derive(Debug, Default)]
    struct Clock {
        now: Duration,
        next_id: u64,
        // Keyed by deadline, then by when the wait began, so the earliest wait
        // comes first and two with one deadline end in the order they began.
        waits: BTreeMap<(Duration, u64), Option<Waker>>,
    }

    impl Virtual {
        /// How much time has passed on this clock.
        pub fn elapsed(&self) -> Duration {
            lock(&self.clock).now
        }
    }

    #[async_trait]
    impl Timer for Virtual {
        async fn sleep(&self, duration: Duration) {
            Wait {
                clock: self.clock.clone(),
                duration,
                key: None,
            }
            .await
        }
    }

    fn lock(clock: &Mutex<Clock>) -> MutexGuard<'_, Clock> {
        // A test that panicked while holding it has failed already; the clock
        // itself is still consistent.
        clock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    struct Wait {
        clock: Arc<Mutex<Clock>>,
        duration: Duration,
        /// Set on the first poll, when the wait is registered.
        key: Option<(Duration, u64)>,
    }

    impl Future for Wait {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            let clock = self.clock.clone();
            let mut clock = lock(&clock);

            let Some(key) = self.key else {
                let key = (clock.now + self.duration, clock.next_id);
                clock.next_id += 1;
                clock.waits.insert(key, Some(cx.waker().clone()));
                self.key = Some(key);
                cx.waker().wake_by_ref();
                return Poll::Pending;
            };
            let (deadline, _) = key;

            if clock.now >= deadline {
                return Poll::Ready(());
            }
            let earliest = clock.waits.keys().next().copied();
            if earliest == Some(key) {
                clock.now = deadline;
                // Whatever else is now due finishes when next polled.
                for waker in clock
                    .waits
                    .range(..=(deadline, u64::MAX))
                    .filter_map(|(_, w)| w.as_ref())
                {
                    waker.wake_by_ref();
                }
                return Poll::Ready(());
            }

            clock.waits.insert(key, Some(cx.waker().clone()));
            if let Some(waker) = earliest
                .and_then(|first| clock.waits.get(&first))
                .and_then(Option::as_ref)
            {
                waker.wake_by_ref();
            }
            Poll::Pending
        }
    }

    impl Drop for Wait {
        fn drop(&mut self) {
            if let Some(key) = self.key {
                lock(&self.clock).waits.remove(&key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::executor::block_on;

    use super::*;

    /// A future that never completes.
    async fn never() {
        std::future::pending::<()>().await
    }

    #[test]
    fn a_ready_future_beats_the_clock() {
        let clock = Virtual::default();
        let result = block_on(timeout(&clock, Duration::from_secs(1), async { 7 }));
        assert_eq!(result.unwrap(), 7);
        assert_eq!(clock.elapsed(), Duration::ZERO);
    }

    #[test]
    fn a_pending_future_is_given_up_on() {
        let clock = Virtual::default();
        let result = block_on(timeout(&clock, Duration::from_secs(1), never()));
        assert_eq!(result.unwrap_err().duration, Duration::from_secs(1));
        assert_eq!(clock.elapsed(), Duration::from_secs(1));
    }

    #[test]
    fn an_inner_deadline_ends_before_an_outer_one() {
        let clock = Virtual::default();
        let inner = timeout(&clock, Duration::from_secs(2), never());
        let result = block_on(timeout(&clock, Duration::from_secs(30), inner));
        assert!(result.unwrap().is_err(), "the inner timeout fires first");
        assert_eq!(clock.elapsed(), Duration::from_secs(2));
    }

    #[test]
    fn a_dropped_wait_holds_up_nothing() {
        let clock = Virtual::default();
        // The 1s wait loses the race and is dropped; the 5s one is all that is
        // left, and the clock moves straight to it.
        block_on(async {
            let _ = timeout(&clock, Duration::from_secs(1), async {}).await;
            clock.sleep(Duration::from_secs(5)).await;
        });
        assert_eq!(clock.elapsed(), Duration::from_secs(5));
    }

    #[cfg(feature = "host")]
    #[tokio::test]
    async fn the_host_timer_waits() {
        let started = std::time::Instant::now();
        HostTimer.sleep(Duration::from_millis(20)).await;
        assert!(started.elapsed() >= Duration::from_millis(20));
    }
}
