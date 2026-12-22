//! Consistency checks of the RIB's shared structures, for a running daemon
//! built with the `invariants` feature (off by default; `ironbgpd`'s
//! `invariants` feature turns it on).
//!
//! A check that fails panics with a message starting "invariant violated",
//! which the daemon's panic hook logs at ERROR before the process ends: an
//! invariants build is for labs and soaks, where a wrong state must stop the
//! run at once rather than be carried on. A default build compiles every
//! check out: [`ENABLED`] is `false`, so `if ENABLED { ... }` is dead code.

/// Whether this build checks its invariants.
pub const ENABLED: bool = cfg!(feature = "invariants");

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
