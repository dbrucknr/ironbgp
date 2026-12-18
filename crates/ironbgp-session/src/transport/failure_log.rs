//! Which failed connections are logged at INFO, and which only at DEBUG
//! (issue #636, ADR-095).
//!
//! A connection that fails before the session is Established is reported with
//! its cause, because nothing else says why the session is down. A peer can
//! stay down for days, and one that connects to us and closes at once fails as
//! often as it likes, so the INFO lines are bounded by time and not by the
//! number of failures.
//!
//! Pure: the caller passes the time in.

use std::time::Duration;

use tokio::time::Instant;

use crate::fsm::State;

/// The period [`MAX_LINES`] is counted over, and how long a peer that keeps
/// failing in the same way goes before it is reported again.
pub(super) const PERIOD: Duration = Duration::from_secs(60 * 60);

/// The most INFO lines in any [`PERIOD`], apart from the first failure after
/// the session was started or was last Established, which is always reported.
///
/// What is left out is at DEBUG, and the next INFO line's count includes it.
/// At any value of at least one, the latest cause is reported within a
/// `PERIOD` for as long as the connection keeps failing.
pub(super) const MAX_LINES: usize = 5;

/// A connection that failed before the session was Established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Failure {
    /// The FSM's state when it failed.
    pub(super) state: State,
    pub(super) cause: String,
}

/// The failures of one session, as reported so far. Its size is fixed,
/// whatever the peer does.
#[derive(Debug, Default)]
pub(super) struct FailureLog {
    /// Failures since the session was started or was last Established.
    failures: u64,
    /// The last failure reported at INFO since then.
    reported: Option<Failure>,
    /// When the latest INFO lines were written, newest first. Kept when the
    /// rest starts over, so that a session that flaps has no new allowance.
    lines: [Option<Instant>; MAX_LINES],
}

impl FailureLog {
    /// The session was started, or reached Established: the next failure is
    /// news, whatever its cause.
    pub(super) fn start_over(&mut self) {
        self.failures = 0;
        self.reported = None;
    }

    /// Counts `failure`, and returns whether it is to be logged at INFO: it is
    /// the first, its cause or state differs from the last one reported, or
    /// the last line is a [`PERIOD`] old; and, unless it is the first,
    /// [`MAX_LINES`] allows it.
    pub(super) fn record(&mut self, now: Instant, failure: Failure) -> bool {
        self.failures += 1;
        let old = |line: Option<Instant>| {
            line.is_none_or(|at| now.saturating_duration_since(at) >= PERIOD)
        };
        let due = match &self.reported {
            None => true,
            Some(last) => {
                (*last != failure || old(self.lines[0])) && old(self.lines[MAX_LINES - 1])
            }
        };
        if due {
            self.reported = Some(failure);
            self.lines.rotate_right(1);
            self.lines[0] = Some(now);
        }
        due
    }

    /// Failures since the session was started or was last Established.
    pub(super) fn failures(&self) -> u64 {
        self.failures
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn failure(cause: &str) -> Failure {
        Failure {
            state: State::Connect,
            cause: cause.to_owned(),
        }
    }

    /// A peer that is down reads the same for days: one line, then one an
    /// hour, each counting the failures so far.
    #[test]
    fn an_unchanged_cause_is_reported_once_and_then_hourly() {
        let mut log = FailureLog::default();
        let start = Instant::now();
        assert!(log.record(start, failure("refused")));
        assert!(!log.record(start + SECOND, failure("refused")));
        assert!(!log.record(start + PERIOD - SECOND, failure("refused")));
        assert!(log.record(start + PERIOD, failure("refused")));
        assert_eq!(log.failures(), 4);
        assert!(!log.record(start + PERIOD + SECOND, failure("refused")));
    }

    /// The same words in another state are another failure: a peer that closes
    /// before its OPEN, and one that closes after ours was accepted.
    #[test]
    fn a_change_of_cause_or_of_state_is_reported() {
        let mut log = FailureLog::default();
        let now = Instant::now();
        assert!(log.record(now, failure("refused")));
        assert!(log.record(now, failure("closed")));
        assert!(log.record(
            now,
            Failure {
                state: State::OpenSent,
                ..failure("closed")
            }
        ));
    }

    /// Starting over makes the next failure news, but gives no new allowance:
    /// a session that flaps adds one line each time it was Established.
    #[test]
    fn starting_over_reports_the_next_failure_and_no_more() {
        let mut log = FailureLog::default();
        let now = Instant::now();
        for cause in ["a", "b", "a", "b", "a"] {
            assert!(log.record(now, failure(cause)));
        }
        assert!(!log.record(now, failure("b")), "the allowance is used up");
        log.start_over();
        assert!(log.record(now, failure("a")));
        assert_eq!(log.failures(), 1);
        assert!(!log.record(now, failure("b")), "no new allowance");
    }

    #[derive(Debug, Clone)]
    enum Step {
        Fail { after_secs: u64, cause: u8 },
        StartOver,
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        let after = prop_oneof![0u64..5, 100u64..140, 3000u64..4000];
        prop::collection::vec(
            prop_oneof![
                20 => (after, 0u8..3).prop_map(|(after_secs, cause)| Step::Fail { after_secs, cause }),
                1 => Just(Step::StartOver),
            ],
            1..200,
        )
    }

    proptest! {
        /// Whatever the peer does, judged from the full history of lines that
        /// the code does not keep: the first failure after a start is always
        /// reported; the others never more than five in any hour; and one is
        /// left out only if it is no news or the hour's lines are used up.
        #[test]
        fn lines_are_bounded_and_nothing_new_is_left_out_without_cause(steps in steps()) {
            const HOUR: Duration = Duration::from_secs(3600);
            let mut log = FailureLog::default();
            let mut now = Instant::now();
            let mut lines: Vec<(Instant, bool)> = vec![];
            let mut last: Option<(Instant, u8)> = None;
            for step in steps {
                let (after_secs, cause) = match step {
                    Step::StartOver => {
                        log.start_over();
                        last = None;
                        continue;
                    }
                    Step::Fail { after_secs, cause } => (after_secs, cause),
                };
                now += Duration::from_secs(after_secs);
                let reported = log.record(now, failure(&cause.to_string()));
                let in_the_last_hour = lines.iter().filter(|(at, _)| now - *at < HOUR).count();
                let news = last.is_none_or(|(at, c)| c != cause || now - at >= HOUR);
                prop_assert_eq!(reported, last.is_none() || (news && in_the_last_hour < 5));
                if reported {
                    lines.push((now, last.is_none()));
                    last = Some((now, cause));
                }
                let repeats = lines
                    .iter()
                    .filter(|(at, first)| !first && now - *at < HOUR)
                    .count();
                prop_assert!(repeats <= 5, "{} lines in an hour", repeats);
            }
        }
    }
}
