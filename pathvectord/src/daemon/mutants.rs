//! Deliberate defects, for negative controls (#281): a test switches one on
//! for its own thread and shows that the checks it relies on then fail.
//! Compiled into test builds only; a daemon never has one on.

use std::cell::Cell;

/// A defect a negative control can switch on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mutant {
    /// Every change during the initial walk is treated as ahead of its
    /// cursor, so a change to a prefix the walk has already sent is never
    /// marked.
    NothingBehindTheCursor,
    /// A ROUTE-REFRESH during a walk joins it at its cursor instead of being
    /// a follow-up pass from the start: the rest of the walk answers it (a
    /// re-evaluation becomes a refresh from there on).
    RefreshJoinsTheWalk,
    /// A walk step visits the whole table in one hold, as the one-pass mark
    /// before #281 part 3 did.
    WholeTableInOneStep,
}

thread_local! {
    static ACTIVE: Cell<Option<Mutant>> = const { Cell::new(None) };
}

/// Whether `mutant` is on for this thread.
pub(crate) fn active(mutant: Mutant) -> bool {
    ACTIVE.with(|a| a.get() == Some(mutant))
}

/// Switches `mutant` on for this thread until the guard is dropped.
pub(crate) fn activate(mutant: Mutant) -> Guard {
    ACTIVE.with(|a| a.set(Some(mutant)));
    Guard
}

/// See [`activate`].
pub(crate) struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.with(|a| a.set(None));
    }
}
