// daemon/startup_gate.rs — Whether a starting daemon holds its BGP sessions
// back until its controller has replayed the routes it originates.
//
// Pure: no I/O and no daemon state. `replay.rs` applies it.
//
// RFC 4271 §8.2.2 Idle: "In this state, BGP FSM refuses all incoming BGP
// connections for this peer." A held session has simply not been given its
// start event, so it neither dials nor accepts.
//
// Nothing here touches the Graceful Restart capability. RFC 4724 §4.1 allows
// the Forwarding State bit only "if the forwarding state has indeed been
// preserved" (unless configured otherwise), and holding sessions preserves
// none.
//
// The gate also says whether End-of-RIB may be sent (ADR-062). RFC 4724 §4:
// "The End-of-RIB marker MUST be sent by a BGP speaker to its peer once it
// completes the initial routing update". For an originated table, the
// controller is the only one that knows when that update is complete: it says
// so with `CompleteReplay`. So End-of-RIB is withheld from the start until
// that call, whatever the timeout does. The timeout only starts the sessions.

use std::time::Duration;

use tokio::time::Instant;

/// What started the sessions of a gate that was holding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleasedBy {
    Controller,
    /// The timeout started them; a later `CompleteReplay` let End-of-RIB go.
    Timeout,
}

/// What a `CompleteReplay` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplayOutcome {
    /// This call released the sessions.
    Released,
    /// An earlier call had released them.
    AlreadyReleased,
    /// The timeout had started them: the first updates may have gone out
    /// before the replay was complete, without End-of-RIB. The first such
    /// call lets End-of-RIB go.
    TimedOut,
    /// This process never holds sessions (`replay_timeout = 0`).
    NotEnabled,
}

/// The gate. It only ever goes forward: holding, then (if the timeout comes
/// first) timed out, then released.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum StartupGate {
    /// `replay_timeout = 0`: sessions start as the daemon does, and nothing
    /// waits for `CompleteReplay`.
    #[default]
    NotEnabled,
    /// Sessions are held, and End-of-RIB with them.
    Holding {
        timeout: Duration,
        /// `None` until the daemon is ready to be told the replay is complete.
        deadline: Option<Instant>,
    },
    /// The timeout has started the sessions, but the controller has not said
    /// that the replay is complete: End-of-RIB is still withheld, for as long
    /// as that takes (ADR-062).
    TimedOut {
        /// When the wait for `CompleteReplay` began.
        since: Instant,
    },
    /// The replay is complete: sessions run and End-of-RIB goes.
    Released(ReleasedBy),
}

impl StartupGate {
    /// The gate for `[daemon] replay_timeout`, in seconds.
    pub(crate) fn new(replay_timeout: u16) -> Self {
        if replay_timeout == 0 {
            return Self::NotEnabled;
        }
        Self::Holding {
            timeout: Duration::from_secs(u64::from(replay_timeout)),
            deadline: None,
        }
    }

    pub(crate) fn is_holding(self) -> bool {
        matches!(self, Self::Holding { .. })
    }

    /// Whether End-of-RIB must wait: the controller has yet to say that the
    /// originated table is complete.
    pub(crate) fn withholds_end_of_rib(self) -> bool {
        matches!(self, Self::Holding { .. } | Self::TimedOut { .. })
    }

    /// When the wait for `CompleteReplay` began, while it lasts: the start
    /// of the timer. `None` before the timer starts, and once it is over.
    pub(crate) fn waiting_since(self) -> Option<Instant> {
        match self {
            Self::Holding {
                timeout,
                deadline: Some(deadline),
            } => Some(deadline - timeout),
            Self::TimedOut { since } => Some(since),
            Self::NotEnabled | Self::Holding { deadline: None, .. } | Self::Released(_) => None,
        }
    }

    /// Starts the timeout, returning when it ends. `None` if nothing is held.
    pub(crate) fn start_timer(&mut self, now: Instant) -> Option<Instant> {
        match self {
            Self::Holding { timeout, deadline } => Some(*deadline.get_or_insert(now + *timeout)),
            Self::NotEnabled | Self::TimedOut { .. } | Self::Released(_) => None,
        }
    }

    /// The controller has replayed. The caller starts the held sessions if
    /// the outcome is [`ReplayOutcome::Released`], and lets End-of-RIB go if
    /// [`withholds_end_of_rib`](Self::withholds_end_of_rib) was true before
    /// the call.
    pub(crate) fn complete(&mut self) -> ReplayOutcome {
        match self {
            Self::Holding { .. } => {
                *self = Self::Released(ReleasedBy::Controller);
                ReplayOutcome::Released
            }
            Self::TimedOut { .. } => {
                *self = Self::Released(ReleasedBy::Timeout);
                ReplayOutcome::TimedOut
            }
            Self::Released(ReleasedBy::Controller) => ReplayOutcome::AlreadyReleased,
            Self::Released(ReleasedBy::Timeout) => ReplayOutcome::TimedOut,
            Self::NotEnabled => ReplayOutcome::NotEnabled,
        }
    }

    /// The timeout has passed. `true` if that started the sessions, which the
    /// caller then does. End-of-RIB stays withheld.
    pub(crate) fn expire(&mut self) -> bool {
        match *self {
            Self::Holding { timeout, deadline } => {
                let since = deadline.map_or_else(Instant::now, |d| d - timeout);
                *self = Self::TimedOut { since };
                true
            }
            Self::NotEnabled | Self::TimedOut { .. } | Self::Released(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_never_holds() {
        let mut gate = StartupGate::new(0);
        assert!(!gate.is_holding());
        assert_eq!(gate.start_timer(Instant::now()), None);
        assert!(!gate.expire());
        assert_eq!(gate.complete(), ReplayOutcome::NotEnabled);
        assert_eq!(gate, StartupGate::NotEnabled);
    }

    #[test]
    fn the_controller_releases_once() {
        let mut gate = StartupGate::new(30);
        assert!(gate.is_holding());
        assert_eq!(gate.complete(), ReplayOutcome::Released);
        assert!(!gate.is_holding());
        assert_eq!(gate.complete(), ReplayOutcome::AlreadyReleased);
        assert!(!gate.expire(), "a late timeout releases nothing");
        assert_eq!(gate, StartupGate::Released(ReleasedBy::Controller));
    }

    #[test]
    fn a_call_after_the_timeout_says_it_was_late() {
        let mut gate = StartupGate::new(30);
        assert!(gate.expire());
        assert!(!gate.expire());
        assert_eq!(gate.complete(), ReplayOutcome::TimedOut);
        assert_eq!(gate.complete(), ReplayOutcome::TimedOut);
    }

    /// ADR-062: the timeout starts the sessions but is not the controller
    /// saying the table is complete, so End-of-RIB waits for `CompleteReplay`
    /// however late it is, and only for it.
    #[test]
    fn end_of_rib_waits_for_the_controller_not_the_timeout() {
        let start = Instant::now();
        let mut gate = StartupGate::new(30);
        assert!(gate.withholds_end_of_rib(), "while holding");
        gate.start_timer(start);
        assert_eq!(gate.waiting_since(), Some(start));

        assert!(gate.expire());
        assert!(!gate.is_holding(), "the timeout starts the sessions");
        assert!(gate.withholds_end_of_rib(), "but End-of-RIB still waits");
        assert_eq!(gate, StartupGate::TimedOut { since: start });
        assert_eq!(gate.waiting_since(), Some(start), "the wait goes on");
        assert_eq!(gate.start_timer(start), None, "no second timeout");

        assert_eq!(gate.complete(), ReplayOutcome::TimedOut);
        assert!(!gate.withholds_end_of_rib());
        assert_eq!(gate, StartupGate::Released(ReleasedBy::Timeout));
        assert_eq!(gate.waiting_since(), None);
    }

    #[test]
    fn only_a_gate_that_holds_withholds_end_of_rib() {
        let mut gate = StartupGate::new(0);
        assert!(!gate.withholds_end_of_rib(), "no replay is awaited");
        let mut held = StartupGate::new(30);
        held.complete();
        assert!(!held.withholds_end_of_rib());
        assert_eq!(held.waiting_since(), None);
        gate.complete();
        assert!(!gate.withholds_end_of_rib());
    }

    #[test]
    fn the_timeout_runs_from_the_first_start_of_the_timer() {
        let start = Instant::now();
        let mut gate = StartupGate::new(30);
        let deadline = gate.start_timer(start);
        assert_eq!(deadline, Some(start + Duration::from_secs(30)));
        assert_eq!(gate.start_timer(start + Duration::from_secs(10)), deadline);
    }
}
