//! The order of changes to overlapping routes (ADR-101): what each session's
//! queue ([`FamilyQueue`]) knows of the announcements it still owes, and since
//! when.
//!
//! Times are steps of [`FamilyQueue::clock`]. A step is everything one call of
//! [`FamilyQueue::apply`] marks: all that the coalescing buffers held for the
//! session.

use std::time::Instant;

use ironbgp_rib::{AdjRibOut, Owes};
use ironbgp_types::{IpAddress, Nlri};

use super::outbound_queue::FamilyQueue;
use crate::outbound::{DecisionKind, OutboundDecision};

impl<A: IpAddress> FamilyQueue<A> {
    /// Begins a step, and returns its time.
    pub(crate) fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// Since when `nlri` has been unsent because a pass has yet to visit it:
    /// the time of the oldest such pass, `None` if there is none.
    fn to_come(&self, nlri: Nlri<A>) -> Option<u64> {
        let walk = self.walk.filter(|walk| walk.is_ahead(nlri));
        let follow_up = self.follow_up.map(|_| self.follow_up_since);
        walk.map(|walk| walk.since)
            .into_iter()
            .chain(follow_up)
            .min()
    }

    /// Marks `decisions`, made outside a walk and already applied to `adj`, as
    /// owed: one step. `at` is now, for the age of what is pending.
    ///
    /// A decision that changes nothing can still concern a prefix that is
    /// pending: the change took it back to the route the peer holds, so the
    /// announcement is not owed any more.
    pub(crate) fn apply<D>(&mut self, adj: &AdjRibOut<A>, decisions: &[D], at: Instant)
    where
        D: OutboundDecision<Addr = A>,
    {
        if decisions.is_empty() {
            return;
        }
        let time = self.tick();
        self.changes.begin_batch(at);
        for decision in decisions {
            let nlri = decision.prefix().masked();
            let kind = decision.kind();
            if kind != DecisionKind::NoChange {
                self.mark_change(nlri);
            } else if !self.is_pending(&nlri) {
                continue;
            }
            let since = self.to_come(nlri).map_or(time, |come| come.min(time));
            self.track(adj, nlri, since);
            if kind == DecisionKind::Withdraw {
                self.set_withdrawn(&nlri, time);
            }
        }
    }

    /// A walk asked for at `since` has visited `nlri`, with the result `kind`,
    /// and marked what that owes.
    pub(crate) fn visited(
        &mut self,
        adj: &AdjRibOut<A>,
        nlri: Nlri<A>,
        kind: DecisionKind,
        since: u64,
    ) {
        if kind == DecisionKind::NoChange && !self.is_pending(&nlri) {
            return;
        }
        self.track(adj, nlri, since);
        if kind == DecisionKind::Withdraw {
            let now = self.tick();
            self.set_withdrawn(&nlri, now);
        }
    }

    /// Brings the index up to date with what the peer is owed for `nlri`: an
    /// announcement, if so since `since` or whatever it was owed since before.
    fn track(&mut self, adj: &AdjRibOut<A>, nlri: Nlri<A>, since: u64) {
        if adj.owes(&nlri) == Owes::Announcement {
            self.unsent.insert(nlri, since);
        } else {
            self.unsent.remove(nlri);
        }
    }

    /// Whether `nlri`, in canonical form, is pending.
    fn is_pending(&self, nlri: &Nlri<A>) -> bool {
        self.walked.contains(nlri) || self.changes.contains(nlri)
    }

    fn set_withdrawn(&mut self, nlri: &Nlri<A>, time: u64) {
        self.walked.set_withdrawn(nlri, time);
        self.changes.set_withdrawn(nlri, time);
    }
}

#[cfg(test)]
impl super::DaemonState {
    /// Checks that each family's index holds exactly the announcements that
    /// `peer_ip`'s Adj-RIB-Out says are owed, and that each is pending. Runs at
    /// the end of every pump of every test, so after every step of the models;
    /// not over a large table, where it would take most of the test's time, nor
    /// under a mutant, whose own test is to find it.
    pub(super) fn check_unsent(&self, peer_ip: std::net::IpAddr) {
        fn check<A: IpAddress>(queue: &FamilyQueue<A>, adj: &AdjRibOut<A>) {
            if adj.len() > 4_096 {
                return;
            }
            let owed: Vec<Nlri<A>> = adj
                .routes()
                .map(|(nlri, _)| nlri.masked())
                .filter(|nlri| adj.owes(nlri) == Owes::Announcement)
                .collect();
            for nlri in &owed {
                assert!(
                    queue.unsent.get(*nlri).is_some(),
                    "an announcement of {nlri} is owed and not in the index"
                );
                assert!(queue.is_pending(nlri), "{nlri} is owed and not pending");
            }
            assert_eq!(
                queue.unsent.len(),
                owed.len(),
                "the index has announcements that are not owed"
            );
        }
        if super::mutants::any() {
            return;
        }
        let Some(queue) = self.outbound.get(&peer_ip).filter(|q| !q.closed) else {
            return;
        };
        if let Some(adj) = self.adj_ribs_out.get(&peer_ip) {
            check(&queue.v4, adj);
        }
        if let Some(adj) = self.adj_ribs_out_v6.get(&peer_ip) {
            check(&queue.v6, adj);
        }
    }
}
