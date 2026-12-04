//! How long the client waits on a cache that has stopped moving.
//!
//! RFC 8210 sets no response timeout: its §6 timers say when to *ask*, not how
//! long to wait for an answer. These deadlines are this client's, so that a
//! cache which accepts TCP and then goes quiet is left, and retried, instead
//! of being waited on until its data expires. See `DECISIONS.md` ADR-029.

use std::{future::Future, time::Duration};

use tokio::time::Instant;

/// A deadline that moves each time the thing being waited for makes progress.
/// It bounds inactivity, not the total: a long transfer that keeps going is
/// never cut off.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Watchdog {
    allowance: Duration,
    due: Instant,
}

impl Watchdog {
    /// Due `allowance` from now.
    pub(crate) fn new(allowance: Duration) -> Self {
        Self {
            allowance,
            due: Instant::now() + allowance,
        }
    }

    /// Something happened: due `allowance` from now.
    pub(crate) fn progress(&mut self) {
        self.due = Instant::now() + self.allowance;
    }

    /// `future`'s output, or `None` if the deadline passes first — in which
    /// case `future` has been dropped. A future that is ready wins over a
    /// deadline that has already passed, so work already received is never
    /// discarded.
    pub(crate) async fn guard<F: Future>(&self, future: F) -> Option<F::Output> {
        tokio::time::timeout_at(self.due, future).await.ok()
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use super::*;

    const ALLOWANCE: Duration = Duration::from_secs(10);

    #[tokio::test(start_paused = true)]
    async fn gives_up_one_allowance_after_the_last_progress() {
        let start = Instant::now();
        let mut watchdog = Watchdog::new(ALLOWANCE);
        tokio::time::sleep(Duration::from_secs(7)).await;
        watchdog.progress();
        assert_eq!(watchdog.guard(pending::<()>()).await, None);
        assert_eq!(start.elapsed().as_secs(), 17);
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_future_beats_an_expired_deadline() {
        let watchdog = Watchdog::new(ALLOWANCE);
        tokio::time::sleep(ALLOWANCE * 2).await;
        assert_eq!(watchdog.guard(ready(1)).await, Some(1));
    }
}
