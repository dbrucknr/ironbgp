//! Bounds the log lines that a caller outside the daemon can repeat: at most
//! one per [`LogLimit::INTERVAL`] for each limiter, with the number of events
//! since the last one. The metrics count every event.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

/// One limiter, for one kind of line.
#[derive(Debug, Default)]
pub(crate) struct LogLimit(Mutex<Since>);

#[derive(Debug, Default)]
struct Since {
    line: Option<Instant>,
    events: u64,
}

impl LogLimit {
    /// How fresh a line is, and at most 8,640 lines a day. The first event is
    /// logged at once. Events after the last line are not logged until another
    /// comes, so a log can end a few short of the metric.
    pub(crate) const INTERVAL: Duration = Duration::from_secs(10);

    /// Counts an event. `Some`, with the events since the last line, when a
    /// line is due: the caller writes it.
    pub(crate) fn event(&self) -> Option<u64> {
        #[cfg(test)]
        if crate::daemon::mutants::active(crate::daemon::mutants::Mutant::LinesUnbounded) {
            return Some(1);
        }
        let now = Instant::now();
        // Whole before anything can panic.
        let mut since = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        since.events += 1;
        if since
            .line
            .is_some_and(|at| now.saturating_duration_since(at) < Self::INTERVAL)
        {
            return None;
        }
        since.line = Some(now);
        Some(std::mem::take(&mut since.events))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_first_event_is_due_at_once_and_later_ones_once_an_interval() {
        let limit = LogLimit::default();
        assert_eq!(limit.event(), Some(1));
        assert_eq!(limit.event(), None);
        tokio::time::advance(
            LogLimit::INTERVAL
                .checked_sub(Duration::from_millis(1))
                .unwrap(),
        )
        .await;
        assert_eq!(limit.event(), None);
        tokio::time::advance(Duration::from_millis(1)).await;
        // The two that were not logged, and this one.
        assert_eq!(limit.event(), Some(3));
        assert_eq!(limit.event(), None);
    }
}
