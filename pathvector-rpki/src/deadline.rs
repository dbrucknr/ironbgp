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
///
/// A full load is hundreds of thousands of PDUs, so [`progress`](Self::progress)
/// does not read the clock: the allowance runs from the first
/// [`guard`](Self::guard) or [`overdue`](Self::overdue) after it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Watchdog {
    allowance: Duration,
    /// `None` until first needed after the last progress.
    due: Option<Instant>,
}

impl Watchdog {
    /// Gives up after `allowance` without progress.
    pub(crate) fn new(allowance: Duration) -> Self {
        Self {
            allowance,
            due: None,
        }
    }

    /// Something happened: the allowance starts over.
    pub(crate) fn progress(&mut self) {
        self.due = None;
    }

    /// For something that arrived and was not progress: whether the allowance
    /// is used up all the same. A peer that sends such things without a pause
    /// never leaves anything to wait for, so [`guard`](Self::guard) alone
    /// would not stop it.
    pub(crate) fn overdue(&mut self) -> bool {
        Instant::now() >= self.due()
    }

    /// When to give up, starting the countdown if it is not running.
    fn due(&mut self) -> Instant {
        let allowance = self.allowance;
        *self.due.get_or_insert_with(|| Instant::now() + allowance)
    }

    /// `future`'s output, or `None` if the deadline passes first — in which
    /// case `future` has been dropped. A future that is ready wins over a
    /// deadline that has already passed, so work already received is never
    /// discarded.
    pub(crate) async fn guard<F: Future>(&mut self, future: F) -> Option<F::Output> {
        tokio::time::timeout_at(self.due(), future).await.ok()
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
        let seven = tokio::time::sleep(Duration::from_secs(7));
        assert_eq!(watchdog.guard(seven).await, Some(()));
        watchdog.progress();
        assert_eq!(watchdog.guard(pending::<()>()).await, None);
        assert_eq!(start.elapsed().as_secs(), 17);
    }

    /// Without progress, successive waits share one allowance.
    #[tokio::test(start_paused = true)]
    async fn waiting_without_progress_does_not_extend_the_deadline() {
        let start = Instant::now();
        let mut watchdog = Watchdog::new(ALLOWANCE);
        for _ in 0..3 {
            let step = tokio::time::sleep(Duration::from_secs(3));
            assert_eq!(watchdog.guard(step).await, Some(()));
        }
        assert_eq!(watchdog.guard(pending::<()>()).await, None);
        assert_eq!(start.elapsed().as_secs(), 10);
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_future_beats_an_expired_deadline() {
        let mut watchdog = Watchdog::new(ALLOWANCE);
        assert_eq!(watchdog.guard(pending::<()>()).await, None);
        assert_eq!(watchdog.guard(ready(1)).await, Some(1));
    }

    /// Non-progress that never makes anything wait is still counted: the
    /// countdown starts with the first of it.
    #[tokio::test(start_paused = true)]
    async fn non_progress_alone_uses_up_the_allowance() {
        let mut watchdog = Watchdog::new(ALLOWANCE);
        assert!(!watchdog.overdue());
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(!watchdog.overdue());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(watchdog.overdue());
        watchdog.progress();
        assert!(!watchdog.overdue());
    }
}
