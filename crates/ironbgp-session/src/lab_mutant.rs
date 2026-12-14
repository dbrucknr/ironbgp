//! Deliberate wire defects for the lab judge's negative controls (#287,
//! `lab/frr-judge`). Compiled only with the `lab-mutants` feature, which no
//! default or published build enables, and active only when the
//! `IRONBGP_LAB_MUTANT` environment variable names one.
//!
//! - `duplicate-updates:N` writes every Nth UPDATE message twice, back to
//!   back: the duplicate advertisement RFC 4271 §9.2 says a speaker SHOULD
//!   NOT send ("A BGP speaker SHOULD NOT advertise a given feasible BGP
//!   route from its Adj-RIB-Out if it would produce an UPDATE message
//!   containing the same BGP route as was previously advertised"). The
//!   judge's churn verdict must fail on it.
//! - `drop-withdrawals:K` sends a KEEPALIVE in place of each of the first K
//!   UPDATEs that only withdraw routes: withdrawals lost on the wire. Placed
//!   before a session reset, the reset would hide them from every end-state
//!   verdict; the judge's latency verdict must still fail. (A KEEPALIVE,
//!   not nothing, so the writer's one-message-per-queue accounting holds.)

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::message::{BgpMessage, PathAttribute};

/// An active mutant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutant {
    /// Every Nth UPDATE twice.
    DuplicateUpdates(u64),
    /// The first K withdrawal-only UPDATEs replaced by a KEEPALIVE.
    DropWithdrawals(u64),
}

static ACTIVE: OnceLock<Option<Mutant>> = OnceLock::new();
static COUNT: AtomicU64 = AtomicU64::new(0);

/// Parses `duplicate-updates:N` or `drop-withdrawals:K` (at least 1).
/// Anything else is no mutant.
#[must_use]
pub fn parse(spec: &str) -> Option<Mutant> {
    let (kind, n) = spec.split_once(':')?;
    let n = n.parse::<u64>().ok().filter(|n| *n >= 1)?;
    match kind {
        "duplicate-updates" => Some(Mutant::DuplicateUpdates(n)),
        "drop-withdrawals" => Some(Mutant::DropWithdrawals(n)),
        _ => None,
    }
}

/// The active mutant, read from the environment once. Logs loudly when on.
pub fn active() -> Option<Mutant> {
    *ACTIVE.get_or_init(|| {
        let spec = std::env::var("IRONBGP_LAB_MUTANT")
            .ok()
            .filter(|s| !s.is_empty())?;
        let m = parse(&spec);
        if let Some(m) = m {
            tracing::warn!(?m, "LAB MUTANT ACTIVE: {m:?} (negative control only)");
        } else {
            tracing::warn!(spec, "IRONBGP_LAB_MUTANT not understood; no mutant active");
        }
        m
    })
}

/// An UPDATE that withdraws routes and announces none.
fn withdraw_only(msg: &BgpMessage) -> bool {
    let BgpMessage::Update(u) = msg else {
        return false;
    };
    let reach = u
        .attributes
        .iter()
        .any(|a| matches!(a, PathAttribute::MpReachNlri(_)));
    let unreach = u
        .attributes
        .iter()
        .any(|a| matches!(a, PathAttribute::MpUnreachNlri(mp) if !mp.prefixes.is_empty()));
    u.announced.is_empty() && !reach && (!u.withdrawn.is_empty() || unreach)
}

/// What to queue in place of `msg`: it twice, a KEEPALIVE, or it.
pub(crate) fn apply(msg: BgpMessage) -> Vec<BgpMessage> {
    match active() {
        Some(Mutant::DuplicateUpdates(n)) if matches!(msg, BgpMessage::Update(_)) => {
            if COUNT.fetch_add(1, Ordering::Relaxed) % n == n - 1 {
                vec![msg.clone(), msg]
            } else {
                vec![msg]
            }
        }
        Some(Mutant::DropWithdrawals(k)) if withdraw_only(&msg) => {
            if COUNT.fetch_add(1, Ordering::Relaxed) < k {
                vec![BgpMessage::Keepalive]
            } else {
                vec![msg]
            }
        }
        _ => vec![msg],
    }
}

#[cfg(test)]
mod tests {
    use super::{Mutant, parse, withdraw_only};
    use crate::message::{BgpMessage, UpdateMessage};

    #[test]
    fn only_a_known_kind_with_a_positive_count_is_a_mutant() {
        assert_eq!(
            parse("duplicate-updates:5"),
            Some(Mutant::DuplicateUpdates(5))
        );
        assert_eq!(
            parse("duplicate-updates:1"),
            Some(Mutant::DuplicateUpdates(1))
        );
        assert_eq!(
            parse("drop-withdrawals:2"),
            Some(Mutant::DropWithdrawals(2))
        );
        assert_eq!(parse("duplicate-updates:0"), None);
        assert_eq!(parse("drop-withdrawals:"), None);
        assert_eq!(parse("drop:5"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn an_end_of_rib_or_an_announcement_is_not_a_withdrawal() {
        let empty = UpdateMessage {
            withdrawn: vec![],
            attributes: vec![],
            announced: vec![],
        };
        assert!(!withdraw_only(&BgpMessage::Update(empty.clone())));
        assert!(!withdraw_only(&BgpMessage::Keepalive));
        let w = UpdateMessage {
            withdrawn: vec!["198.18.0.1/32".parse().unwrap()],
            ..empty
        };
        assert!(withdraw_only(&BgpMessage::Update(w)));
    }
}
