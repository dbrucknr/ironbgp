//! The shutdown sequence, over ports.
//!
//! The order is the policy:
//!
//! 1. **Refuse management changes.** From here on a request that would change
//!    state is answered "unavailable"; reads still work.
//! 2. **Quiesce.** Whatever would change what peers are sent or what the
//!    kernel holds stops: no peer is added or removed, no event is processed.
//!    UPDATEs still queued for peers, and anything received from them, are
//!    discarded (a session about to close has no use for them), so nothing
//!    sent after this can contradict the NOTIFICATION.
//! 3. **Close the sessions** ([`Sessions::close`]) within the sessions' share
//!    of the deadline, and learn which wrote their NOTIFICATION before closing.
//! 4. **Finish the kernel routes** ([`Kernel::finish`]) within what remains.
//!
//! A step that runs out of time is abandoned and the next one still runs: a
//! stuck session does not leave routes in the kernel that could have been
//! removed.

use std::{future::Future, time::Duration};

use tokio::time::Instant;

use super::policy::{ShutdownDeadline, ShutdownMessage, ShutdownMode};

/// Stops the daemon taking requests that change state.
pub trait Management {
    fn refuse_mutations(&self);
}

/// How the sessions ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Closed {
    /// Sessions that wrote their NOTIFICATION to the connection before closing
    /// it, or had no connection to write it to.
    pub clean: usize,
    /// Sessions that ended without writing their NOTIFICATION: the write
    /// failed, the peer did not take it before the close flush timed out, or
    /// the session had ended before it could be asked to write it.
    /// The peer may take the connection's loss for a restart (RFC 4724 §4.2).
    pub undelivered: usize,
    /// Sessions still going when the time was up, or whose end could not be
    /// seen.
    pub outstanding: usize,
    /// Connections that wrote their NOTIFICATION and ended their sending
    /// direction, but whose peer had not ended its own when the time was up
    /// (ADR-058): what the peer still sends may have the connection reset,
    /// and whether the NOTIFICATION reached it is not confirmed. Counts
    /// retirements before the shutdown too, such as a removed peer's. Reported,
    /// and does not make the shutdown incomplete: the NOTIFICATION was written
    /// (`clean`), and waiting longer is what the deadline rules out.
    pub unconfirmed: usize,
}

/// The daemon's sessions.
pub trait Sessions {
    /// Stops everything that changes state the sessions or the kernel depend
    /// on, and discards what was queued for peers. Returns once it has.
    fn quiesce(&self) -> impl Future<Output = ()> + Send;

    /// Closes every session as `mode` says, with `message` as the reason where
    /// a peer has none of its own, and returns when each has written its
    /// NOTIFICATION, or failed to, or `until` has passed.
    fn close(
        &self,
        mode: ShutdownMode,
        message: Option<&ShutdownMessage>,
        until: Instant,
    ) -> impl Future<Output = Closed> + Send;
}

/// What became of the kernel routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelOutcome {
    /// [`ShutdownMode::Retain`]: `routes` routes stay in the kernel.
    /// `unapplied` prefixes are not as the Loc-RIB last chose: a kernel write
    /// for them failed, or could not be made because the route journal cannot
    /// be written (which it still names them as before, for the next start).
    Retained { routes: usize, unapplied: usize },
    /// [`ShutdownMode::Withdraw`]: `removed` were removed and `failed` could
    /// not be. The daemon's route journal still names them, and the next start
    /// removes them.
    Withdrawn { removed: usize, failed: usize },
}

/// The kernel routes the daemon installed.
pub trait Kernel {
    /// Applies `mode` and stops writing for good.
    fn finish(&self, mode: ShutdownMode) -> impl Future<Output = KernelOutcome> + Send;
}

/// What a shutdown did. `None` is a step that ran out of time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub sessions: Option<Closed>,
    pub kernel: Option<KernelOutcome>,
    pub elapsed: Duration,
}

impl Report {
    /// Whether everything was done within the deadline.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.sessions
            .is_some_and(|s| s.outstanding == 0 && s.undelivered == 0)
            && self.kernel.is_some_and(|k| match k {
                KernelOutcome::Retained { unapplied, .. } => unapplied == 0,
                KernelOutcome::Withdrawn { failed, .. } => failed == 0,
            })
    }
}

/// How long past its own `until` a step is given before it is abandoned
/// regardless: for the part of closing sessions that does not watch the clock.
const GRACE: Duration = Duration::from_millis(250);

/// Runs the sequence.
pub async fn shut_down<M, S, K>(
    deadline: ShutdownDeadline,
    mode: ShutdownMode,
    message: Option<&ShutdownMessage>,
    management: &M,
    sessions: &S,
    kernel: &K,
) -> Report
where
    M: Management,
    S: Sessions,
    K: Kernel,
{
    let start = Instant::now();
    let end = start + deadline.total();
    let sessions_until = start + deadline.sessions_budget();

    management.refuse_mutations();

    let closed = tokio::time::timeout_at(sessions_until + GRACE, async {
        sessions.quiesce().await;
        sessions.close(mode, message, sessions_until).await
    })
    .await
    .ok();
    if closed.is_none() {
        tracing::error!("the shutdown deadline passed while closing sessions");
    }

    let finished = tokio::time::timeout_at(end, kernel.finish(mode)).await.ok();
    if finished.is_none() {
        tracing::error!("the shutdown deadline passed while finishing the kernel routes");
    }

    Report {
        sessions: closed,
        kernel: finished,
        elapsed: start.elapsed(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// What each port was asked, in order.
    type Log = Arc<Mutex<Vec<String>>>;

    struct Fake {
        log: Log,
        /// How long closing takes, if it is not instant.
        close_takes: Option<Duration>,
        /// How long finishing the kernel takes.
        finish_takes: Duration,
        closed: Closed,
        kernel: KernelOutcome,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                log: Log::default(),
                close_takes: None,
                finish_takes: Duration::ZERO,
                closed: Closed {
                    clean: 2,
                    undelivered: 0,
                    outstanding: 0,
                    unconfirmed: 0,
                },
                kernel: KernelOutcome::Withdrawn {
                    removed: 7,
                    failed: 0,
                },
            }
        }

        fn note(&self, what: impl Into<String>) {
            self.log.lock().unwrap().push(what.into());
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    impl Management for Fake {
        fn refuse_mutations(&self) {
            self.note("refuse");
        }
    }

    impl Sessions for Fake {
        async fn quiesce(&self) {
            self.note("quiesce");
        }

        async fn close(
            &self,
            mode: ShutdownMode,
            message: Option<&ShutdownMessage>,
            _until: Instant,
        ) -> Closed {
            self.note(format!(
                "close {mode} {:?}",
                message.map(ShutdownMessage::as_str)
            ));
            if let Some(takes) = self.close_takes {
                tokio::time::sleep(takes).await;
            }
            self.closed
        }
    }

    impl Kernel for Fake {
        async fn finish(&self, mode: ShutdownMode) -> KernelOutcome {
            self.note(format!("finish {mode}"));
            tokio::time::sleep(self.finish_takes).await;
            self.kernel
        }
    }

    async fn run(fake: &Fake, mode: ShutdownMode, seconds: u16) -> Report {
        let deadline = ShutdownDeadline::try_from(seconds).unwrap();
        let message = ShutdownMessage::try_from("upgrade".to_string()).unwrap();
        shut_down(deadline, mode, Some(&message), fake, fake, fake).await
    }

    /// The order is the contract: nothing is closed while a management change
    /// could still land, and no route is touched before the peers are told.
    #[tokio::test(start_paused = true)]
    async fn the_steps_run_in_order() {
        let fake = Fake::new();
        let report = run(&fake, ShutdownMode::Withdraw, 10).await;
        assert_eq!(
            fake.log(),
            [
                "refuse",
                "quiesce",
                "close withdraw Some(\"upgrade\")",
                "finish withdraw"
            ]
        );
        assert!(report.complete());
        assert_eq!(report.sessions, Some(fake.closed));
        assert_eq!(report.kernel, Some(fake.kernel));
    }

    #[tokio::test(start_paused = true)]
    async fn the_mode_reaches_both_the_sessions_and_the_kernel() {
        let fake = Fake::new();
        run(&fake, ShutdownMode::Retain, 10).await;
        let log = fake.log();
        assert!(log.contains(&"close retain Some(\"upgrade\")".to_string()));
        assert!(log.contains(&"finish retain".to_string()));
    }

    /// A session that never finishes costs the sessions' half of the deadline,
    /// and the kernel routes are still removed in the other half.
    #[tokio::test(start_paused = true)]
    async fn a_stuck_session_does_not_keep_the_routes_in_the_kernel() {
        let mut fake = Fake::new();
        fake.close_takes = Some(Duration::from_secs(3600));
        let report = run(&fake, ShutdownMode::Withdraw, 10).await;

        assert_eq!(report.sessions, None);
        assert_eq!(report.kernel, Some(fake.kernel));
        assert!(!report.complete());
        assert!(fake.log().contains(&"finish withdraw".to_string()));
        // The sessions' five seconds plus the grace, not the hour.
        assert!(report.elapsed <= Duration::from_secs(5) + GRACE + Duration::from_millis(10));
    }

    /// The deadline bounds the whole sequence however long the kernel takes.
    #[tokio::test(start_paused = true)]
    async fn the_deadline_bounds_the_whole_sequence() {
        let mut fake = Fake::new();
        fake.finish_takes = Duration::from_secs(3600);
        let report = run(&fake, ShutdownMode::Withdraw, 10).await;

        assert_eq!(report.kernel, None);
        assert!(!report.complete());
        assert_eq!(report.elapsed, Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn routes_that_could_not_be_removed_make_it_incomplete() {
        let mut fake = Fake::new();
        fake.kernel = KernelOutcome::Withdrawn {
            removed: 5,
            failed: 2,
        };
        assert!(!run(&fake, ShutdownMode::Withdraw, 10).await.complete());
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_left_outstanding_makes_it_incomplete() {
        let mut fake = Fake::new();
        fake.closed = Closed {
            clean: 1,
            undelivered: 0,
            outstanding: 1,
            unconfirmed: 0,
        };
        assert!(!run(&fake, ShutdownMode::Withdraw, 10).await.complete());
    }

    /// A NOTIFICATION that could not be written leaves the peer to take the
    /// lost connection for a restart (RFC 4724 §4.2): not a clean stop.
    #[tokio::test(start_paused = true)]
    async fn a_notification_not_written_makes_it_incomplete() {
        let mut fake = Fake::new();
        fake.closed = Closed {
            clean: 1,
            undelivered: 1,
            outstanding: 0,
            unconfirmed: 0,
        };
        assert!(!run(&fake, ShutdownMode::Withdraw, 10).await.complete());
    }

    /// ADR-058: a close drain that expired is reported (`unconfirmed`) but
    /// does not fail the shutdown: the NOTIFICATION was written, and waiting
    /// past the deadline is what the deadline rules out. Control: the same
    /// report with the session outstanding instead is incomplete (above).
    #[tokio::test(start_paused = true)]
    async fn an_expired_close_drain_is_reported_and_does_not_make_it_incomplete() {
        let mut fake = Fake::new();
        fake.closed = Closed {
            clean: 2,
            undelivered: 0,
            outstanding: 0,
            unconfirmed: 2,
        };
        let report = run(&fake, ShutdownMode::Withdraw, 10).await;
        assert_eq!(report.sessions.map(|s| s.unconfirmed), Some(2));
        assert!(report.complete(), "{report:?}");
    }

    /// Kernel changes that could not be applied leave forwarding that is not
    /// what the daemon last chose: retaining it is not a clean stop.
    #[tokio::test(start_paused = true)]
    async fn retained_routes_with_changes_not_applied_are_incomplete() {
        let mut fake = Fake::new();
        fake.kernel = KernelOutcome::Retained {
            routes: 100,
            unapplied: 1,
        };
        assert!(!run(&fake, ShutdownMode::Retain, 10).await.complete());
    }

    #[tokio::test(start_paused = true)]
    async fn retained_routes_are_complete() {
        let mut fake = Fake::new();
        fake.kernel = KernelOutcome::Retained {
            routes: 100,
            unapplied: 0,
        };
        assert!(run(&fake, ShutdownMode::Retain, 10).await.complete());
    }
}
