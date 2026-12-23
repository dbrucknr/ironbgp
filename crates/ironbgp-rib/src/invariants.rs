//! Consistency checks of the RIB's shared structures, for a running daemon
//! built with the `invariants` feature (off by default; `ironbgpd`'s
//! `invariants` feature turns it on).
//!
//! A check that fails panics with a message starting "invariant violated",
//! which the daemon's panic hook logs at ERROR before the process ends: an
//! invariants build is for labs and soaks, where a wrong state must stop the
//! run at once rather than be carried on. A default build compiles every
//! check out: [`ENABLED`] is `false`, so `if ENABLED { ... }` is dead code.
//!
//! # Cost
//!
//! The checks that walk a whole table run only on [`tick_due`] heartbeats,
//! one in [`EVERY`], and hold the daemon's read lock while they walk: O(table)
//! each time. Checks of a single change, where there are any, are O(1).

use std::sync::atomic::{AtomicU64, Ordering};

/// Whether this build checks its invariants.
pub const ENABLED: bool = cfg!(feature = "invariants");

/// The daemon runs its full-table checks every this many heartbeats.
pub const EVERY: u64 = 64;

static TICKS: AtomicU64 = AtomicU64::new(0);

/// For a periodic caller (the daemon's heartbeat): whether this tick should
/// run the full-table checks. Never in a default build; in an `invariants`
/// build, one tick in [`EVERY`], the first included.
///
/// The checks walk whole tables (every Adj-RIB-In route, every Loc-RIB
/// candidate, every originated route) under the caller's read lock, which
/// holds up writers for as long: tens of milliseconds at a full table from
/// several peers. Run every heartbeat they would distort the latencies a
/// soak or lab measures; one heartbeat in 64 bounds their share of the time.
#[must_use]
pub fn tick_due() -> bool {
    ENABLED && TICKS.fetch_add(1, Ordering::Relaxed).is_multiple_of(EVERY)
}

/// Panics with `what` if `holds` is false. Call only under
/// `if ENABLED`, so the check and the message cost nothing otherwise.
///
/// # Panics
///
/// When `holds` is false: that is the point.
#[track_caller]
pub fn check(holds: bool, what: impl FnOnce() -> String) {
    assert!(holds, "invariant violated: {}", what());
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn a_check_that_holds_passes() {
        check(true, || {
            unreachable!("the message is built only on failure")
        });
    }

    #[test]
    #[should_panic(expected = "invariant violated: the counts differ")]
    fn a_check_that_fails_panics_with_its_message() {
        check(false, || "the counts differ".to_owned());
    }
}

#[cfg(test)]
mod tick_tests {
    use super::{ENABLED, EVERY, tick_due};

    /// The only test of the shared tick counter. Never due in a default
    /// build; one tick in [`EVERY`], the first, in an `invariants` build.
    #[test]
    fn full_checks_are_due_one_tick_in_every() {
        let due: Vec<bool> = (0..2 * EVERY).map(|_| tick_due()).collect();
        let want: Vec<bool> = (0..2 * EVERY)
            .map(|t| ENABLED && t.is_multiple_of(EVERY))
            .collect();
        assert_eq!(due, want);
    }
}
