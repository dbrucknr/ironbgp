//! Walk steps: a session's pass over the table, a few prefixes at a time
//! (#281). See `outbound_queue`'s state contract for what a walk is and owes;
//! the pump (`pump.rs`) decides when a step runs.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use ironbgp_policy::Policy;
use ironbgp_rib::{AdjRibOut, LocRib, Route};
use ironbgp_types::{IpAddress, Nlri, PeerType};

use super::mrai::{self, MraiInstant, MraiTracker};
use super::outbound_queue::{FamilyQueue, HoldBudget, WalkMode};
use super::{DaemonState, RibSnapshot};
use crate::outbound::{
    DecisionKind, OutboundDecision, propagate_prefix_replacing, propagate_prefix_v6_replacing,
};

/// What a visit runs: applies export policy to one prefix, updating the
/// Adj-RIB-Out under the peer's MRAI, and says what changed.
pub(super) type Evaluate<'a, A> =
    dyn FnMut(Nlri<A>, &mut AdjRibOut<A>, &mut MraiTracker<A>) -> DecisionKind + 'a;

/// What one family's walk step did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Stepped {
    /// Prefixes visited.
    pub(super) visited: usize,
    /// The walk visited the last prefix of the table and ended (a follow-up,
    /// if any, has started).
    pub(super) finished: bool,
}

impl DaemonState {
    /// Whether `peer_ip`'s session can be walked for IPv4: it is Established,
    /// has negotiated IPv4 unicast (RFC 4760 §8, ADR-055), and has an export
    /// policy, an Adj-RIB-Out and a queue.
    pub(super) fn walkable_v4(&mut self, peer_ip: IpAddr) -> bool {
        self.ipv4_capable_peers.contains(&peer_ip)
            && self.rib.peer_types.contains_key(&peer_ip)
            && self.negotiated_max_len.contains_key(&peer_ip)
            && self.export_policies.contains_key(&peer_ip)
            && self.adj_ribs_out.contains_key(&peer_ip)
            && self.peer_queue(peer_ip).is_some()
    }

    /// [`walkable_v4`](Self::walkable_v4) for IPv6, which the peer must also
    /// have negotiated.
    pub(super) fn walkable_v6(&mut self, peer_ip: IpAddr) -> bool {
        self.ipv6_capable_peers.contains(&peer_ip)
            && self.rib.peer_types.contains_key(&peer_ip)
            && self.negotiated_max_len.contains_key(&peer_ip)
            && self.export_policies_v6.contains_key(&peer_ip)
            && self.adj_ribs_out_v6.contains_key(&peer_ip)
            && self.peer_queue(peer_ip).is_some()
    }

    /// Steps `peer_ip`'s IPv4 walk until the walk has `want` prefixes pending,
    /// it ends, or `budget` is spent.
    pub(super) fn walk_step_v4(
        &mut self,
        peer_ip: IpAddr,
        want: usize,
        budget: &mut HoldBudget,
    ) -> Stepped {
        let Some(&peer_type) = self.rib.peer_types.get(&peer_ip) else {
            return Stepped::default();
        };
        let interval = self.mrai_interval(peer_ip);
        let (Some(queue), Some(export_policy), Some(adj)) = (
            self.outbound.get_mut(&peer_ip),
            self.export_policies.get(&peer_ip),
            self.adj_ribs_out.get_mut(&peer_ip),
        ) else {
            return Stepped::default();
        };
        step(
            &mut queue.v4,
            &self.rib.loc_rib,
            adj,
            &mut self.mrai,
            evaluator_v4(&self.rib, export_policy, peer_ip, peer_type, interval),
            want,
            budget,
        )
    }

    /// IPv6 counterpart of [`walk_step_v4`](Self::walk_step_v4).
    pub(super) fn walk_step_v6(
        &mut self,
        peer_ip: IpAddr,
        want: usize,
        budget: &mut HoldBudget,
    ) -> Stepped {
        let Some(&peer_type) = self.rib.peer_types.get(&peer_ip) else {
            return Stepped::default();
        };
        let interval = self.mrai_interval(peer_ip);
        let (Some(queue), Some(export_policy), Some(adj)) = (
            self.outbound.get_mut(&peer_ip),
            self.export_policies_v6.get(&peer_ip),
            self.adj_ribs_out_v6.get_mut(&peer_ip),
        ) else {
            return Stepped::default();
        };
        step(
            &mut queue.v6,
            &self.rib.loc_rib_v6,
            adj,
            &mut self.mrai_v6,
            evaluator_v6(&self.rib, export_policy, peer_ip, peer_type, interval),
            want,
            budget,
        )
    }

    /// `peer_ip`'s MinRouteAdvertisementIntervalTimer: the one it set, else
    /// none (ADR-091).
    pub(super) fn mrai_interval(&self, peer_ip: IpAddr) -> Duration {
        mrai::effective_interval(self.advertisement_intervals.get(&peer_ip).copied())
    }
}

/// What a visit to an IPv4 prefix does first: applies `export_policy` and the
/// other rules of the send path to what the table holds for it, updates
/// `peer_ip`'s Adj-RIB-Out, and says what changed.
///
/// Under `peer_ip`'s MRAI, `interval` (RFC 4271 §9.2.1.1, #180), as a change
/// is: what a visit announces is recorded, so a change after it waits for the
/// interval; and a change it finds to a route the peer holds, announced less
/// than the interval ago, is held and released when the interval ends. A
/// withdrawal is never held (ADR-091's recorded deviation).
pub(super) fn evaluator_v4<'a>(
    rib: &'a RibSnapshot,
    export_policy: &'a Policy<Route<Ipv4Addr>>,
    peer_ip: IpAddr,
    peer_type: PeerType,
    interval: Duration,
) -> impl FnMut(Nlri<Ipv4Addr>, &mut AdjRibOut<Ipv4Addr>, &mut MraiTracker<Ipv4Addr>) -> DecisionKind + 'a
{
    let local_as = rib.local_as;
    let public_as = rib.confederation_id.unwrap_or(local_as);
    let local_next_hop = rib.own_next_hop_v4(&peer_ip);
    let treatment = rib.next_hop_treatment_v4(&peer_ip);
    let now = MraiInstant::now();
    move |nlri, adj, mrai| {
        let propagate = |adj: &mut AdjRibOut<Ipv4Addr>| {
            propagate_prefix_replacing(
                nlri,
                &rib.loc_rib,
                adj,
                &rib.rr_clients,
                export_policy,
                peer_type,
                local_as,
                public_as,
                &rib.confederation_members,
                local_next_hop,
                treatment,
                // Walks start only once the family's selection-deferral gate is
                // open (RFC 4724 §4.1), and it never closes again.
                false,
            )
        };
        mrai.decide(peer_ip, interval, nlri, now, adj, propagate)
            .kind()
    }
}

/// IPv6 counterpart of [`evaluator_v4`].
pub(super) fn evaluator_v6<'a>(
    rib: &'a RibSnapshot,
    export_policy: &'a Policy<Route<Ipv6Addr>>,
    peer_ip: IpAddr,
    peer_type: PeerType,
    interval: Duration,
) -> impl FnMut(Nlri<Ipv6Addr>, &mut AdjRibOut<Ipv6Addr>, &mut MraiTracker<Ipv6Addr>) -> DecisionKind + 'a
{
    let local_as = rib.local_as;
    let public_as = rib.confederation_id.unwrap_or(local_as);
    let local_ipv6 = rib.own_next_hop_v6(&peer_ip);
    let treatment = rib.next_hop_treatment_v6(&peer_ip);
    let now = MraiInstant::now();
    move |nlri, adj, mrai| {
        let propagate = |adj: &mut AdjRibOut<Ipv6Addr>| {
            propagate_prefix_v6_replacing(
                nlri,
                &rib.loc_rib_v6,
                adj,
                &rib.rr_clients,
                export_policy,
                peer_type,
                local_as,
                public_as,
                &rib.confederation_members,
                local_ipv6,
                treatment,
                false,
            )
        };
        mrai.decide(peer_ip, interval, nlri, now, adj, propagate)
            .kind()
    }
}

/// Whether the peer held `nlri` before a walk's visit, as [`visit_owes`] asks
/// it. After the initial walk the Adj-RIB-Out is what the peer holds or has
/// pending. During it, only what was sent counts.
pub(super) fn held_before<A: IpAddress>(
    mode: WalkMode,
    adj: &AdjRibOut<A>,
    nlri: &Nlri<A>,
) -> bool {
    if mode == WalkMode::Initial {
        adj.peer_holds(nlri)
    } else {
        adj.contains(nlri)
    }
}

/// Whether a walk's visit to a prefix owes the peer an UPDATE: `held`
/// ([`held_before`]); `kind`, what the visit changed in the Adj-RIB-Out;
/// `holds`, whether the Adj-RIB-Out holds it after. The walk's rule, and the export readback's, for a prefix
/// a pass has yet to visit (`export_status.rs`).
///
/// Initial: the route, if there is one to hold; or only what changed, if a
/// withdrawal that waited for the prefix has visited it already
/// (`overlap.rs`), and export policy may have changed since. Refresh: what the
/// Adj-RIB-Out holds, changed or not, or a withdrawal of what the peer
/// held (RFC 2918 §4). Re-evaluate: what changed.
pub(super) fn visit_owes(mode: WalkMode, held: bool, kind: DecisionKind, holds: bool) -> bool {
    #[cfg(test)]
    if mode == WalkMode::Reevaluate
        && kind == DecisionKind::Withdraw
        && super::mutants::active(super::mutants::Mutant::ReevaluationDropsWithdrawals)
    {
        return false;
    }
    match mode {
        WalkMode::Reevaluate => kind != DecisionKind::NoChange,
        WalkMode::Initial if held => kind != DecisionKind::NoChange,
        WalkMode::Initial => holds,
        WalkMode::Refresh => held || holds,
    }
}

/// Visits the prefixes after `queue`'s walk cursor, in the Loc-RIB's order,
/// until `want` are offered in `queue.walked` (what waits there, or is urgent,
/// is not the walk's to send), the table runs out, or
/// `budget` is spent. `evaluate` applies export policy to one prefix,
/// updating the Adj-RIB-Out, and says what changed.
fn step<A: IpAddress>(
    queue: &mut FamilyQueue<A>,
    loc_rib: &LocRib<A>,
    adj: &mut AdjRibOut<A>,
    mrai: &mut MraiTracker<A>,
    mut evaluate: impl FnMut(Nlri<A>, &mut AdjRibOut<A>, &mut MraiTracker<A>) -> DecisionKind,
    want: usize,
    budget: &mut HoldBudget,
) -> Stepped {
    let Some(mut walk) = queue.walk else {
        return Stepped::default();
    };
    let mut stepped = Stepped::default();
    queue.walked.begin_batch(Instant::now());
    let mut prefixes = loc_rib.best_prefixes_after(walk.cursor);
    #[cfg(test)]
    let one_pass = super::mutants::active(super::mutants::Mutant::WholeTableInOneStep);
    #[cfg(not(test))]
    let one_pass = false;
    while one_pass || (queue.walked.offered() < want && !budget.spent()) {
        // The walk's range ends at the last prefix the table had when it
        // began; one added after it since is a later change.
        let Some(nlri) = prefixes.next().filter(|&p| walk.covers(p)) else {
            stepped.finished = true;
            break;
        };
        // The peer holds nothing the initial walk has yet to visit but what
        // changes sent (dealt with here) and what a withdrawal visited ahead
        // of the walk (`FamilyQueue::visit_early`).
        if walk.mode == WalkMode::Initial && queue.reach_changed_ahead(nlri) {
            // Its change has sent it, or will before End-of-RIB; the
            // Adj-RIB-Out has been up to date since.
            walk.cursor = Some(nlri);
            walk.walked += 1;
            stepped.visited += 1;
            super::outbound_queue::hold_work(super::outbound_queue::HoldUnit::Visited, 1);
            budget.spend(1);
            continue;
        }
        let held = held_before(walk.mode, adj, &nlri);
        #[cfg(test)]
        let held = held
            && !(walk.mode == WalkMode::Initial
                && super::mutants::active(super::mutants::Mutant::EarlyVisitForgotten));
        let kind = evaluate(nlri, adj, mrai);
        if visit_owes(walk.mode, held, kind, adj.contains(&nlri)) {
            if walk.mode == WalkMode::Refresh {
                // RFC 2918 §4: the route again, although the peer holds it.
                adj.resend(&nlri);
            }
            queue.mark_walked(nlri, held);
            if kind != DecisionKind::NoChange {
                queue.released(nlri);
            }
        }
        walk.cursor = Some(nlri);
        walk.walked += 1;
        queue.walk = Some(walk);
        queue.visited(adj, loc_rib, nlri, kind, walk.since);
        // The visit can have made the walk older (`FamilyQueue::lose`).
        walk = queue.walk.unwrap_or(walk);
        stepped.visited += 1;
        super::outbound_queue::hold_work(super::outbound_queue::HoldUnit::Visited, 1);
        budget.spend(1);
    }
    // A step that stopped at the last prefix of the range has ended the walk:
    // known now, not on the next step, so that what it marked is the end of
    // the pass, and goes at once (the pump's flush rule holds back an open
    // UPDATE only while the walk has more to mark).
    if !stepped.finished && !one_pass {
        stepped.finished = prefixes.next().is_none_or(|p| !walk.covers(p));
    }
    queue.walk = Some(walk);
    if stepped.finished {
        queue.finish_walk(loc_rib.last_best_prefix());
        // Answered, unless another ROUTE-REFRESH came during the pass: its own
        // starts now.
        if walk.mode == WalkMode::Refresh
            && queue.walk.is_none_or(|next| next.mode != WalkMode::Refresh)
        {
            adj.end_refresh();
        }
    }
    stepped
}
