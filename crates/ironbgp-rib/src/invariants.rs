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
//! The checks run on the daemon's heartbeat, under its read lock. Each
//! heartbeat checks a rotating [`SLICE`] of a table: a bounded walk (plus
//! the skip to its start, a pointer walk). Checks that need a whole table (recounts) run one heartbeat
//! in [`FULL_EVERY`], and only on tables of at most [`FULL_MAX`] entries,
//! because they are O(table): 0.67 s for a Loc-RIB of 1M prefixes from 4
//! peers. A full-size soak or lab is then not held up for longer than a
//! slice, at the price of the recounts there.

use std::sync::atomic::{AtomicU64, Ordering};

/// Whether this build checks its invariants.
pub const ENABLED: bool = cfg!(feature = "invariants");

/// Entries a bounded check looks at per heartbeat, in each table it checks.
pub const SLICE: usize = 8_192;

/// One heartbeat in this many also runs the full-table checks, on tables of
/// at most [`FULL_MAX`] entries.
pub const FULL_EVERY: u64 = 64;

/// The largest table the full-table checks walk. A larger one is checked a
/// [`SLICE`] at a time only: at 1M prefixes from 4 peers, one full Loc-RIB
/// recount takes 0.67 s (release build), too long to hold the read lock.
pub const FULL_MAX: usize = 100_000;

static TICKS: AtomicU64 = AtomicU64::new(0);

/// For a periodic caller (the daemon's heartbeat): this tick's number, from
/// 0, in an `invariants` build; `None` in a default build.
///
/// Each heartbeat checks a rotating [`SLICE`] of each table, so that over
/// enough heartbeats every entry is checked, and no heartbeat holds the read
/// lock for more than a bounded walk. Checks that need a whole table (a
/// recount) run when [`full_due`] says so.
#[must_use]
pub fn tick() -> Option<u64> {
    ENABLED.then(|| TICKS.fetch_add(1, Ordering::Relaxed))
}

/// Whether tick `tick` runs the full-table checks on a table of `entries`.
#[must_use]
pub fn full_due(tick: u64, entries: usize) -> bool {
    tick.is_multiple_of(FULL_EVERY) && entries <= FULL_MAX
}

/// The `SLICE` of a table of `len` entries that tick `round` checks: its
/// first entry's position, in the table's iteration order.
#[must_use]
pub fn slice_start(round: u64, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let len = len as u64;
    // Below `len`, a `usize`.
    usize::try_from(round.wrapping_mul(SLICE as u64) % len).unwrap_or(0)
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
    use super::{ENABLED, FULL_EVERY, FULL_MAX, SLICE, full_due, slice_start, tick};

    /// The only test of the shared tick counter: none in a default build,
    /// consecutive numbers in an `invariants` build.
    #[test]
    fn ticks_are_numbered_only_in_an_invariants_build() {
        let first = tick();
        assert_eq!(first.is_some(), ENABLED);
        if let Some(first) = first {
            assert_eq!(tick(), Some(first + 1));
        }
    }

    #[test]
    fn full_checks_are_due_one_tick_in_every_on_small_tables() {
        let due: Vec<u64> = (0..3 * FULL_EVERY)
            .filter(|&t| full_due(t, FULL_MAX))
            .collect();
        assert_eq!(due, [0, FULL_EVERY, 2 * FULL_EVERY]);
        assert!(!full_due(0, FULL_MAX + 1));
    }

    /// Successive slices cover the whole table.
    #[test]
    fn slices_cover_the_table() {
        let len = 3 * SLICE + 5;
        let mut seen = vec![false; len];
        for round in 0..4 {
            let start = slice_start(round, len);
            // The caller walks from the start and stops at the table's end.
            for seen in &mut seen[start..(start + SLICE).min(len)] {
                *seen = true;
            }
        }
        assert!(seen.iter().all(|s| *s));
        assert_eq!(slice_start(7, 0), 0);
    }
}
