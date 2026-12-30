//! Withdrawals a peer that holds our routes stale is owed before End-of-RIB
//! (#703, ADR-103).
//!
//! After a lost session, a peer that keeps our routes for Graceful Restart
//! holds them stale until End-of-RIB: RFC 4724 §4.2, "The Receiving Speaker
//! MUST replace the stale routes by the routing updates received from the
//! peer. Once the End-of-RIB marker for an address family is received from
//! the peer, it MUST immediately remove any routes from the peer that are
//! still marked as stale". The new session's Adj-RIB-Out starts empty, so a
//! prefix that leaves the table before this session has announced it was
//! sent nothing: the peer kept it until End-of-RIB, the whole initial update
//! later.
//!
//! RFC 4271 §9 removes a withdrawn route from the Adj-RIB-In ("the previously
//! advertised routes, whose destinations ... are contained in this field, SHALL
//! be removed"), and a withdrawal of one the receiver does not hold has no
//! effect. So until End-of-RIB, toward such a peer, a change that leaves the
//! table with no route for a prefix the peer may hold stale owes its
//! withdrawal ([`AdjRibOut::owe_stale_withdrawal`]), whether or not this
//! session announced it, and whether or not this process ever knew it (a
//! controller's withdrawal of what it removed while the daemon was down). It
//! is then pending like any other withdrawal: built from the Adj-RIB-Out when
//! it is sent, so an announcement since sends the route instead; and held by
//! ADR-101's rule 1 behind the announcements that take over from it.
//!
//! The window opens with the session when both sides advertise Graceful
//! Restart (the peer keeps routes only from a speaker that advertised it,
//! §4.2) and our OPEN may have set the Forwarding State bit (with it clear,
//! the peer "MUST immediately remove all the stale routes"): every session
//! after this process's first with the peer, and a first one only where
//! configuration lets its OPEN set it (`DaemonState::first_open_may_preserve`).
//! It closes when the family's End-of-RIB is sent.

use std::net::IpAddr;

use ironbgp_rib::{AdjRibOut, StaleWithdrawal};
use ironbgp_types::{IpAddress, Nlri};

use crate::outbound::{DecisionKind, OutboundDecision};

/// The most withdrawals of stale routes one session's family owes at once.
///
/// Each costs an entry in the Adj-RIB-Out's set of them and one in the
/// session's pending prefixes: measured at the bound, about 22 MiB for IPv4
/// and 37 MiB for IPv6, some 60 MiB per peer with both full (ADR-103). Past
/// it, a withdrawal is not owed and the peer keeps the stale route until
/// End-of-RIB removes it, what happened before #703: best-effort acceleration
/// with eventual reconciliation, not a withdrawal deadline. The route goes
/// only if this session's End-of-RIB is sent or the peer's stale timer is
/// finite; a session lost first does not pass the obligation on. Any value is
/// correct under that assumption. Each owed entry is freed when its UPDATE is
/// accepted, so only a peer that reads slower than the controller withdraws
/// reaches it. `ironbgpd_bgp_stale_withdrawals_deferred_total{peer, afi}`
/// counts what it leaves to End-of-RIB, and a WARN says so once per window
/// and again at End-of-RIB.
pub(crate) const STALE_WITHDRAWALS_MOST: usize = 1 << 18;

/// `decision`, made for one prefix toward `peer` by a change outside a walk,
/// or its withdrawal if the peer may hold the prefix stale (module
/// documentation). `in_table`: the Loc-RIB has a route for the prefix, so the
/// verdict decides; `deferred`: the family's selection is deferred (RFC 4724
/// §4.1), and nothing is decided until it opens.
pub(super) fn withdraw_if_stale<D: OutboundDecision>(
    peer: IpAddr,
    adj: &mut AdjRibOut<D::Addr>,
    decision: D,
    in_table: bool,
    deferred: bool,
) -> D {
    if in_table || deferred || decision.kind() == DecisionKind::Announce || suppressed() {
        return decision;
    }
    let nlri = decision.prefix();
    if owe(peer, adj, &nlri) {
        D::withdraw(nlri)
    } else {
        decision
    }
}

/// Owes `peer` the withdrawal of `nlri`, which the table has no route for, if
/// the peer may hold it stale and there is room. Whether it is owed by this.
pub(super) fn owe<A: IpAddress>(peer: IpAddr, adj: &mut AdjRibOut<A>, nlri: &Nlri<A>) -> bool {
    match adj.owe_stale_withdrawal(nlri) {
        StaleWithdrawal::Owed => true,
        StaleWithdrawal::Full(deferred) => {
            let v6 = A::BITS == 128;
            if deferred.counted {
                crate::metrics::on_stale_withdrawal_deferred(peer, v6);
            }
            // Once a window: the rest are counted, and summed at End-of-RIB.
            if deferred.first {
                tracing::warn!(
                    peer = %peer,
                    afi = afi(v6),
                    limit = adj.stale_window_bound().unwrap_or_default(),
                    "withdrawals of routes the peer may hold stale reached their limit: \
                     the rest are left to End-of-RIB, which removes them if it comes, \
                     or to the peer's stale timer (ADR-103)"
                );
            }
            false
        }
        StaleWithdrawal::Unneeded | StaleWithdrawal::Closed => false,
    }
}

/// `Mutant::StaleWithdrawalSuppressed` (test builds only): nothing is owed for
/// a stale route, as before #703.
fn suppressed() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::StaleWithdrawalSuppressed);
    #[cfg(not(test))]
    false
}

/// The bound a session's window opens with: [`STALE_WITHDRAWALS_MOST`], or
/// none under `Mutant::StaleWithdrawalsUnbounded` (test builds only).
pub(super) fn bound(most: usize) -> usize {
    #[cfg(test)]
    if super::mutants::active(super::mutants::Mutant::StaleWithdrawalsUnbounded) {
        return usize::MAX;
    }
    most
}

/// Closes `adj`'s window: `peer`'s End-of-RIB for the family went. Says how
/// many withdrawals the window left to it, if any. Not under
/// `Mutant::StaleWindowNeverCloses` (test builds only).
pub(super) fn close<A: IpAddress>(peer: IpAddr, adj: &mut AdjRibOut<A>) {
    #[cfg(test)]
    if super::mutants::active(super::mutants::Mutant::StaleWindowNeverCloses) {
        return;
    }
    let deferred = adj.close_stale_window();
    if deferred > 0 {
        tracing::warn!(
            peer = %peer,
            afi = afi(A::BITS == 128),
            deferred,
            "End-of-RIB sent: it removes the routes the peer held stale whose \
             withdrawals were over the limit (ADR-103)"
        );
    }
}

fn afi(v6: bool) -> &'static str {
    if v6 { "ipv6" } else { "ipv4" }
}
