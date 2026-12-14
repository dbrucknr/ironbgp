//! Deliberate wire defects for the lab judge's negative controls (#287,
//! `lab/frr-judge`). Compiled only with the `lab-mutants` feature, which no
//! default or published build enables, and active only when the
//! `IRONBGP_LAB_MUTANT` environment variable names one.
//!
//! `IRONBGP_LAB_MUTANT=duplicate-updates:N` writes every Nth UPDATE message
//! twice, back to back: the duplicate advertisement RFC 4271 §9.2 says a
//! speaker SHOULD NOT send ("A BGP speaker SHOULD NOT advertise a given
//! feasible BGP route from its Adj-RIB-Out if it would produce an UPDATE
//! message containing the same BGP route as was previously advertised").
//! The judge's churn verdict must fail on it.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

static EVERY: OnceLock<Option<u64>> = OnceLock::new();
static COUNT: AtomicU64 = AtomicU64::new(0);

/// Parses `duplicate-updates:N` (N at least 1). Anything else is no mutant.
#[must_use]
pub fn parse(spec: &str) -> Option<u64> {
    let n = spec
        .strip_prefix("duplicate-updates:")?
        .parse::<u64>()
        .ok()?;
    (n >= 1).then_some(n)
}

/// The active period, read from the environment once. Logs loudly when on.
pub fn every() -> Option<u64> {
    *EVERY.get_or_init(|| {
        let spec = std::env::var("IRONBGP_LAB_MUTANT")
            .ok()
            .filter(|s| !s.is_empty())?;
        let n = parse(&spec);
        if let Some(n) = n {
            tracing::warn!(
                every = n,
                "LAB MUTANT ACTIVE: every {n}th UPDATE is sent twice (negative control only)"
            );
        } else {
            tracing::warn!(spec, "IRONBGP_LAB_MUTANT not understood; no mutant active");
        }
        n
    })
}

/// Whether the UPDATE about to be queued is one to send twice.
pub(crate) fn duplicate_this_update() -> bool {
    let Some(n) = every() else {
        return false;
    };
    COUNT.fetch_add(1, Ordering::Relaxed) % n == n - 1
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn only_a_positive_period_is_a_mutant() {
        assert_eq!(parse("duplicate-updates:5"), Some(5));
        assert_eq!(parse("duplicate-updates:1"), Some(1));
        assert_eq!(parse("duplicate-updates:0"), None);
        assert_eq!(parse("duplicate-updates:"), None);
        assert_eq!(parse("drop:5"), None);
        assert_eq!(parse(""), None);
    }
}
