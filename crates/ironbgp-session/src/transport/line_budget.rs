//! Bounding the WARN lines a peer can cause (ADR-097).
//!
//! The first [`FULL_LINES`] events in any [`PERIOD`] are logged in full. The
//! rest are counted, and told of in one summary, [`SUMMARY_INTERVAL`] after
//! the first of them. So the first event is logged at once, every event is in
//! exactly one full line or one summary, and one budget writes at most 11
//! lines in any hour, whatever the peer does.
//!
//! Pure: the caller passes the time in, writes the lines, and calls
//! [`LineBudget::take_summary`] when [`LineBudget::summary_due`] says so and
//! when it ends.

use std::time::Duration;

use tokio::time::Instant;

/// The period [`FULL_LINES`] is counted over.
const PERIOD: Duration = Duration::from_secs(60 * 60);

/// The most events logged in full in any [`PERIOD`]. At any value of at least
/// one, the first event is logged in full, and none goes unreported: the
/// others are in a summary.
const FULL_LINES: usize = 5;

/// How long events that were not logged in full wait for their summary. It
/// decides only how soon the log tells of them; a metric has them at once.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Events of one kind from one peer, as logged so far. Its size is fixed,
/// whatever the peer sends.
#[derive(Debug)]
pub(super) struct LineBudget<T> {
    /// When the latest events were logged in full, newest first.
    full: [Option<Instant>; FULL_LINES],
    unlogged: Option<Unlogged<T>>,
}

/// Events that no WARN line has told of yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Unlogged<T> {
    pub(super) count: u64,
    /// When the first of them happened.
    pub(super) since: Instant,
    pub(super) latest: T,
}

impl<T> Unlogged<T> {
    /// Whole seconds from the first of them to `now`.
    pub(super) fn seconds(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.since).as_secs()
    }
}

impl<T> Default for LineBudget<T> {
    fn default() -> Self {
        Self {
            full: [None; FULL_LINES],
            unlogged: None,
        }
    }
}

impl<T> LineBudget<T> {
    /// Whether an event at `now` would be logged in full.
    pub(super) fn has_room(&self, now: Instant) -> bool {
        let oldest = self.full[FULL_LINES - 1];
        oldest.is_none_or(|at| now.saturating_duration_since(at) >= PERIOD)
            || crate::mutants::active(crate::mutants::Mutant::LinesUnbounded)
    }

    /// Whether `event`, which happened at `now`, is logged in full. If not, it
    /// is kept for the summary.
    #[must_use]
    pub(super) fn record(&mut self, now: Instant, event: T) -> bool {
        if self.has_room(now) {
            self.full.rotate_right(1);
            self.full[0] = Some(now);
            return true;
        }
        match &mut self.unlogged {
            Some(unlogged) => {
                unlogged.count += 1;
                unlogged.latest = event;
            }
            None => {
                self.unlogged = Some(Unlogged {
                    count: 1,
                    since: now,
                    latest: event,
                });
            }
        }
        false
    }

    /// When [`Self::take_summary`] is to be called, if there is anything to
    /// summarise. It does not move while events go on arriving.
    pub(super) fn summary_due(&self) -> Option<Instant> {
        self.unlogged.as_ref().map(|u| u.since + SUMMARY_INTERVAL)
    }

    /// The events not logged in full since the last summary, if there are any:
    /// the caller logs them.
    #[must_use]
    pub(super) fn take_summary(&mut self) -> Option<Unlogged<T>> {
        self.unlogged.take()
    }

    /// Whether this is as good as a new one at `now`: nothing waits for a
    /// summary, and no full line counts against [`FULL_LINES`] any more.
    pub(super) fn is_spent(&self, now: Instant) -> bool {
        self.unlogged.is_none()
            && self.full[0].is_none_or(|at| now.saturating_duration_since(at) >= PERIOD)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);
    const TEN_MINUTES: Duration = Duration::from_secs(600);

    #[test]
    fn nothing_left_out_is_no_summary() {
        let mut log = LineBudget::default();
        let now = Instant::now();
        assert!(log.is_spent(now));
        assert_eq!(log.summary_due(), None);
        assert!(log.record(now, 1));
        assert_eq!(log.summary_due(), None);
        assert_eq!(log.take_summary(), None);
        assert!(!log.is_spent(now + HOUR - Duration::from_secs(1)));
        assert!(log.is_spent(now + HOUR));
    }

    proptest! {
        /// Whatever arrives and whenever, judged from the full history that
        /// the code does not keep: an event is logged in full unless five
        /// were in the hour before it; the rest are in the next summary,
        /// which is due ten minutes after the first of them, and no event is
        /// in two lines or in none.
        #[test]
        fn full_lines_are_bounded_and_the_rest_is_summarised(
            gaps in prop::collection::vec(prop_oneof![0u64..5, 500u64..700, 3000u64..4000], 1..200),
        ) {
            let mut log = LineBudget::default();
            let mut now = Instant::now();
            let mut full: Vec<Instant> = vec![];
            let mut left_out: Option<(Instant, u64)> = None;
            let mut latest_left_out = 0;
            for (n, gap) in gaps.into_iter().enumerate() {
                now += Duration::from_secs(gap);
                // The caller's timer, which fires when the summary is due.
                prop_assert_eq!(log.summary_due(), left_out.map(|(since, _)| since + TEN_MINUTES));
                if let Some((since, count)) = left_out && since + TEN_MINUTES <= now {
                    let summary = log.take_summary().unwrap();
                    prop_assert_eq!((summary.since, summary.count, summary.latest), (since, count, latest_left_out));
                    prop_assert_eq!(log.take_summary(), None);
                    left_out = None;
                }
                let in_full = log.record(now, n);
                prop_assert_eq!(in_full, full.iter().filter(|at| now - **at < HOUR).count() < 5);
                if in_full {
                    full.push(now);
                } else {
                    left_out.get_or_insert((now, 0)).1 += 1;
                    latest_left_out = n;
                }
            }
        }
    }
}
