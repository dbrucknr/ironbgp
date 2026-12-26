//! Deliberate defects, for negative controls: a test switches one on for its
//! own thread and shows that the checks it relies on then fail. Only test
//! builds of this crate can switch one on.

/// A defect a negative control can switch on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Mutant {
    /// A collision candidate staged against a connection that has since
    /// failed must still be the reversed pair of that connection, as before
    /// #365 (#197): with the connection gone there is no identity left to
    /// pair with, so the candidate is rejected.
    CandidatePairedWithFailedPrimary,
    /// A validated candidate whose primary has failed is closed instead of
    /// adopted.
    CandidateNotAdoptedAfterPrimaryFails,
    /// A validated candidate whose primary failed to Idle is installed as the
    /// session's connection with the FSM left in Idle, as before #165: Idle
    /// ignores the `TcpConnected` and OPEN that follow, so the candidate is
    /// never answered.
    HalfOpenAdoptionInIdle,
    /// A second connection's valid OPEN waits, unanswered, for as long as the
    /// session's own connection is in `OpenSent`, as before #791.
    SecondConnectionWaitsInOpenSent,
    /// A validated candidate is adopted in Idle even when no automatic
    /// restart is pending, starting a session that was to stay down.
    HeldDownSessionRevived,
    /// The RFC 4724 §5 Established-state collision override applies to a peer
    /// whose OPEN carried any Graceful Restart capability, as before #531:
    /// one with no family, or whose last instance lists none, included.
    CollisionOverrideOnAnyGracefulRestart,
    /// Every event that a `LineBudget` bounds is logged in full, as before
    /// #596 and #651.
    LinesUnbounded,
    /// A connection the session or the listener refuses is not counted.
    RefusalUncounted,
    /// The jitter factor is from 0.5 to 1.0, not RFC 4271 §10's 0.75 to 1.0.
    JitterFactorOutOfRange,
    /// The jitter factor is drawn once for each session, not each time a timer
    /// is set (RFC 4271 §10).
    JitterDrawnOnce,
    /// The `HoldTimer` gets jitter too, so it expires before the negotiated
    /// `HoldTime` (RFC 4271 §6.5).
    JitterOnHoldTimer,
    /// Jitter takes a one-second KEEPALIVE interval below one second (RFC 4271
    /// §4.4).
    KeepaliveJitterHasNoFloor,
}

#[cfg(test)]
thread_local! {
    static ACTIVE: std::cell::Cell<Option<Mutant>> = const { std::cell::Cell::new(None) };
}

/// Whether `mutant` is on for this thread.
#[cfg(test)]
pub(crate) fn active(mutant: Mutant) -> bool {
    ACTIVE.with(|a| a.get() == Some(mutant))
}

/// Whether `mutant` is on: never, outside this crate's tests.
#[cfg(not(test))]
#[inline]
pub(crate) fn active(_: Mutant) -> bool {
    false
}

/// Switches `mutant` on for this thread until the guard is dropped.
#[cfg(test)]
pub(crate) fn activate(mutant: Mutant) -> Guard {
    ACTIVE.with(|a| a.set(Some(mutant)));
    Guard
}

/// See [`activate`].
#[cfg(test)]
pub(crate) struct Guard;

#[cfg(test)]
impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.with(|a| a.set(None));
    }
}
