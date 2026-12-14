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
/// [`Timer`] for which no time ever has to pass: every wait is over at once,
/// for a test that exercises what happens around a wait rather than the wait.
#[derive(Debug, Default, Clone, Copy)]
pub struct Immediate;

#[cfg(any(test, feature = "test-util"))]
#[async_trait]
impl Timer for Immediate {
    async fn sleep(&self, _duration: Duration) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A future that never completes.
    async fn never() {
        std::future::pending::<()>().await
    }

    #[tokio::test]
    async fn a_ready_future_beats_the_clock() {
        let result = timeout(&Immediate, Duration::from_secs(1), async { 7 }).await;
        assert_eq!(result.unwrap(), 7);
    }

    #[tokio::test]
    async fn a_pending_future_is_given_up_on() {
        let result = timeout(&Immediate, Duration::from_secs(1), never()).await;
        assert_eq!(result.unwrap_err().duration, Duration::from_secs(1));
    }

    #[cfg(feature = "host")]
    #[tokio::test]
    async fn the_host_timer_waits() {
        let started = std::time::Instant::now();
        HostTimer.sleep(Duration::from_millis(20)).await;
        assert!(started.elapsed() >= Duration::from_millis(20));
    }
}
