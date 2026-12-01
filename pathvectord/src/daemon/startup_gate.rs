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

use std::time::Duration;

use tokio::time::Instant;

/// What opened a gate that was holding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleasedBy {
    Controller,
    Timeout,
}

/// What a `CompleteReplay` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplayOutcome {
    /// This call released the sessions.
    Released,
    /// An earlier call had released them.
    AlreadyReleased,
    /// The timeout had released them: the first updates may have gone out
    /// before the replay was complete.
    TimedOut,
    /// This process never holds sessions (`replay_timeout = 0`).
    NotEnabled,
}

/// The gate. It only ever goes from holding to released.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum StartupGate {
    /// `replay_timeout = 0`: sessions start as the daemon does.
    #[default]
    NotEnabled,
    Holding {
        timeout: Duration,
        /// `None` until the daemon is ready to be told the replay is complete.
        deadline: Option<Instant>,
    },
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

    /// Starts the timeout, returning when it ends. `None` if nothing is held.
    pub(crate) fn start_timer(&mut self, now: Instant) -> Option<Instant> {
        match self {
            Self::Holding { timeout, deadline } => Some(*deadline.get_or_insert(now + *timeout)),
            Self::NotEnabled | Self::Released(_) => None,
        }
    }

    /// The controller has replayed. The caller starts the held sessions if
    /// the outcome is [`ReplayOutcome::Released`].
    pub(crate) fn complete(&mut self) -> ReplayOutcome {
        match self {
            Self::Holding { .. } => {
                *self = Self::Released(ReleasedBy::Controller);
                ReplayOutcome::Released
            }
            Self::Released(ReleasedBy::Controller) => ReplayOutcome::AlreadyReleased,
            Self::Released(ReleasedBy::Timeout) => ReplayOutcome::TimedOut,
            Self::NotEnabled => ReplayOutcome::NotEnabled,
        }
    }

    /// The timeout has passed. `true` if that released the sessions, which
    /// the caller then starts.
    pub(crate) fn expire(&mut self) -> bool {
        let held = self.is_holding();
        if held {
            *self = Self::Released(ReleasedBy::Timeout);
        }
        held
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

    #[test]
    fn the_timeout_runs_from_the_first_start_of_the_timer() {
        let start = Instant::now();
        let mut gate = StartupGate::new(30);
        let deadline = gate.start_timer(start);
        assert_eq!(deadline, Some(start + Duration::from_secs(30)));
        assert_eq!(gate.start_timer(start + Duration::from_secs(10)), deadline);
    }
}
