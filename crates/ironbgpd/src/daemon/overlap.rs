//! The order of changes to overlapping routes (ADR-101), for each session and
//! family: a removal waits for the announcements that take over from it.
//!
//! Times are steps of [`FamilyQueue::clock`]. A step is everything one call of
//! [`FamilyQueue::apply`] marks: all that the coalescing buffers held for the
//! session. Each announcement owed is in [`FamilyQueue::unsent`] with the step
//! it has been owed since; a withdrawal's time is the last step that took the
//! route away ([`Entry::withdrawn`](super::outbound_queue::Entry::withdrawn)).
//!
//! # Rule 1: a removal waits
//!
//! A withdrawal goes only when nothing that overlaps it is unsent since the same
//! time or earlier ([`may_go`]). One that has to wait is set aside from the
//! pending prefixes ([`DirtySet::set_aside`](super::outbound_queue::DirtySet::set_aside)),
//! so that it holds up nothing behind it, and joins [`Waiting`]. There the
//! waiting withdrawals take turns ([`FamilyQueue::waiting_turn`]): those that
//! need not wait any more go together, or else what the first one waits for
//! goes, ahead of its place in the queue. Announcements never wait, so no two
//! routes can wait for each other.
//!
//! # What a walk has yet to visit
//!
//! That is unsent too, since the walk was asked for, but is not in the index. A
//! withdrawal does not wait for the walk to come by: in its turn it visits the
//! routes that overlap it, that a walk as old as it has yet to reach, and that
//! the peer does not hold ([`FamilyQueue::look`]). Found owed, they are in the
//! index. It looks at each route once, for each walk: a route too large for an
//! UPDATE leaves the Adj-RIB-Out again, and a withdrawal that kept going back to
//! it would do so for ever.

use std::collections::{HashSet, VecDeque};
use std::time::Instant;

use ironbgp_rib::growing::GrowingMap;
use ironbgp_rib::{AdjRibOut, LocRib, Owes, UnsentIndex};
use ironbgp_types::{IpAddress, Nlri};

use super::outbound_queue::{FamilyQueue, HoldBudget, HoldUnit, TableWalk, hold_work};
use crate::outbound::{DecisionKind, OutboundDecision};

/// How many withdrawals that still have to wait one turn looks at. For the
/// work per turn only: the next turn goes on with the next one.
pub(crate) const WAITING_CHECKS: usize = 64;

/// A family's table, and what export policy makes of a prefix of it now:
/// `evaluate` puts that in the Adj-RIB-Out and says what changed.
pub(super) struct Table<'a, A: IpAddress> {
    pub(super) loc_rib: &'a LocRib<A>,
    pub(super) evaluate: &'a mut dyn FnMut(Nlri<A>, &mut AdjRibOut<A>) -> DecisionKind,
}

/// The passes over the table that have yet to visit a part of it, and so what
/// is unsent there.
#[derive(Debug, Clone, Copy)]
pub(super) struct Passes<A: IpAddress> {
    walk: Option<TableWalk<A>>,
    /// When the pass to follow was asked for.
    follow_up: Option<u64>,
}

impl<A: IpAddress> Passes<A> {
    /// Since when `nlri` has been unsent because a pass has yet to visit it:
    /// the time of the oldest such pass, `None` if there is none.
    fn unvisited_since(&self, nlri: Nlri<A>) -> Option<u64> {
        let walk = self.walk.filter(|walk| walk.is_ahead(nlri));
        walk.map(|walk| walk.since)
            .into_iter()
            .chain(self.follow_up)
            .min()
    }

    /// Whether a pass as old as `time` may have yet to visit something that
    /// overlaps `nlri`.
    fn may_overlap(&self, nlri: Nlri<A>, time: u64) -> bool {
        self.follow_up.is_some_and(|since| since <= time)
            || self
                .walk
                .is_some_and(|walk| walk.since <= time && walk.cursor < Some(last_inside(nlri)))
    }
}

/// The last prefix inside `nlri`, in the order of the table.
fn last_inside<A: IpAddress>(nlri: Nlri<A>) -> Nlri<A> {
    let nlri = nlri.masked();
    let host = u32::from(A::BITS - nlri.prefix_len());
    let inside = u128::MAX.checked_shr(128 - host).unwrap_or(0);
    let last = A::from_u128(nlri.prefix().ip().to_u128() | inside);
    Nlri::new(last, A::BITS).expect("the family's longest length")
}

/// Rule 1: whether a withdrawal of `nlri` made at `time` may go now. `false` if
/// anything that overlaps it has to go first, or may have to: then it waits,
/// and [`FamilyQueue::waiting_turn`] finds out.
pub(super) fn may_go<A: IpAddress>(
    unsent: &UnsentIndex<A>,
    passes: &Passes<A>,
    nlri: Nlri<A>,
    time: u64,
) -> bool {
    !passes.may_overlap(nlri, time) && unsent.blocking(nlri, time).next().is_none()
}

/// The withdrawals of one family that wait, in the order of their turns.
#[derive(Debug)]
pub(crate) struct Waiting<A: IpAddress> {
    /// An item whose ticket is not the withdrawal's is stale and skipped.
    turns: VecDeque<(u64, Nlri<A>)>,
    entries: GrowingMap<Nlri<A>, Look<A>>,
    next_ticket: u64,
    /// The next turn is for what the first one waits for, not for those that
    /// are free: while there are both, they alternate.
    needed_next: bool,
}

/// How far a waiting withdrawal has looked for what walks have yet to visit.
#[derive(Debug, Clone, Copy)]
struct Look<A: IpAddress> {
    /// Its place in [`Waiting::turns`].
    ticket: u64,
    /// What it looked for: routes unsent since this time, its own, or earlier;
    /// and with which passes ([`FamilyQueue::passes_seen`]). If either has
    /// changed it starts again.
    time: u64,
    passes: u64,
    /// It has looked at every route around it, and at those inside up to this
    /// one.
    after: Option<Nlri<A>>,
    done: bool,
}

impl<A: IpAddress> Default for Waiting<A> {
    fn default() -> Self {
        Self {
            turns: VecDeque::new(),
            entries: GrowingMap::new(),
            next_ticket: 0,
            needed_next: false,
        }
    }
}

impl<A: IpAddress> Waiting<A> {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn contains(&self, nlri: &Nlri<A>) -> bool {
        self.entries.contains_key(nlri)
    }

    /// `nlri` waits, behind the others.
    fn push(&mut self, nlri: Nlri<A>) {
        if self.contains(&nlri) {
            return;
        }
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        let look = Look {
            ticket,
            time: 0,
            passes: 0,
            after: None,
            done: false,
        };
        self.entries.insert(nlri, look);
        self.turns.push_back((ticket, nlri));
    }

    /// `nlri` does not wait any more, if it did.
    pub(crate) fn remove(&mut self, nlri: &Nlri<A>) {
        if self.entries.is_empty() || self.entries.remove(nlri).is_none() {
            return;
        }
        if self.entries.is_empty() {
            // As `DirtySet::release`: what a burst took is given back.
            *self = Self {
                next_ticket: self.next_ticket,
                needed_next: self.needed_next,
                ..Self::default()
            };
        } else if self.turns.len() > 2 * self.entries.len() + 64 {
            let entries = &self.entries;
            self.turns
                .retain(|(ticket, nlri)| entries.get(nlri).is_some_and(|e| e.ticket == *ticket));
        }
    }

    /// The withdrawal whose turn comes after `at` others, dropping stale items
    /// on the way.
    fn at(&mut self, at: usize) -> Option<Nlri<A>> {
        loop {
            let &(ticket, nlri) = self.turns.get(at)?;
            if self.entries.get(&nlri).is_some_and(|e| e.ticket == ticket) {
                return Some(nlri);
            }
            self.turns.remove(at);
        }
    }

    /// `nlri`, which is near the front, has had its turn.
    fn rotate(&mut self, nlri: &Nlri<A>) {
        if let Some(at) = self.turns.iter().position(|(_, n)| n == nlri)
            && let Some(item) = self.turns.remove(at)
        {
            self.turns.push_back(item);
        }
    }
}

/// What a turn of the waiting withdrawals sends.
#[derive(Debug)]
pub(super) struct WaitingTurn<A: IpAddress> {
    /// Either withdrawals that are free to go, or announcements.
    pub(super) prefixes: Vec<Nlri<A>>,
    /// They are announcements, the first of which this withdrawal waits for.
    needed_by: Option<Nlri<A>>,
}

impl<A: IpAddress> FamilyQueue<A> {
    /// Begins a step, and returns its time.
    pub(crate) fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// The passes under way and to come.
    pub(super) fn passes(&self) -> Passes<A> {
        Passes {
            walk: self.walk,
            follow_up: self.follow_up.map(|_| self.follow_up_since),
        }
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
        let passes = self.passes();
        self.changes.begin_batch(at);
        for decision in decisions {
            let nlri = decision.prefix().masked();
            let kind = decision.kind();
            if kind != DecisionKind::NoChange {
                self.mark_change(nlri);
            } else if !self.is_pending(&nlri) {
                continue;
            }
            let come = passes.unvisited_since(nlri);
            let since = come.map_or(time, |come| come.min(time));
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
    /// A withdrawal that waits and is not owed any more is offered again, as
    /// whatever is owed in its place.
    fn track(&mut self, adj: &AdjRibOut<A>, nlri: Nlri<A>, since: u64) {
        let owes = adj.owes(&nlri);
        if owes == Owes::Announcement {
            self.unsent.insert(nlri, since);
        } else {
            self.unsent.remove(nlri);
        }
        if owes != Owes::Withdrawal && self.waiting.contains(&nlri) {
            self.waiting.remove(&nlri);
            self.walked.offer_again(&nlri);
            self.changes.offer_again(&nlri);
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

    /// When the pending withdrawal of `nlri` was made.
    fn withdrawn(&self, nlri: &Nlri<A>) -> u64 {
        self.pending_entry(nlri).map_or(0, |(_, e)| e.withdrawn)
    }

    /// The withdrawal of `nlri`, which is pending, waits.
    pub(super) fn wait(&mut self, nlri: Nlri<A>) {
        self.walked.set_aside(&nlri);
        self.changes.set_aside(&nlri);
        self.waiting.push(nlri);
    }

    /// A turn of the withdrawals that wait: up to `most` prefixes to send now.
    /// Either withdrawals, of those that need not wait any more; or
    /// announcements, those that the first in turn waits for before any
    /// others'. While there are both, turns alternate.
    ///
    /// The caller sends them, and then says so ([`waiting_served`](Self::waiting_served)).
    pub(super) fn waiting_turn(
        &mut self,
        adj: &mut AdjRibOut<A>,
        table: &mut Table<'_, A>,
        most: usize,
        budget: &mut HoldBudget,
    ) -> WaitingTurn<A> {
        let mut free = Vec::new();
        let mut needed = Vec::new();
        let mut seen = HashSet::new();
        let mut needed_by = None;
        let (mut at, mut blocked) = (0, 0);
        while free.len() < most && blocked < WAITING_CHECKS {
            let Some(nlri) = self.waiting.at(at) else {
                break;
            };
            at += 1;
            let time = self.withdrawn(&nlri);
            let looked = self.look(adj, table, nlri, time, most, budget);
            let mut waits = false;
            for unsent in self.unsent.blocking(nlri, time) {
                waits = true;
                if needed.len() == most {
                    break;
                }
                if seen.insert(unsent) {
                    needed.push(unsent);
                }
                if budget.pace(1) {
                    break;
                }
            }
            if waits {
                blocked += 1;
                needed_by.get_or_insert(nlri);
            } else if looked {
                free.push(nlri);
            }
            if budget.pace(1) {
                break;
            }
        }
        if free.is_empty() || (self.waiting.needed_next && !needed.is_empty()) {
            WaitingTurn {
                prefixes: needed,
                needed_by,
            }
        } else {
            WaitingTurn {
                prefixes: free,
                needed_by: None,
            }
        }
    }

    /// Some of `turn`'s prefixes were sent.
    pub(super) fn waiting_served(&mut self, turn: &WaitingTurn<A>) {
        self.waiting.needed_next = turn.needed_by.is_none();
        if let Some(nlri) = turn.needed_by {
            self.waiting.rotate(&nlri);
        }
    }

    /// The waiting withdrawal of `nlri`, made at `time`, visits the routes that
    /// overlap it, that a pass as old as it has yet to reach, and that the peer
    /// does not hold: from where it last looked, until `most` are found owed,
    /// `budget` is spent, or something it has to wait for is known. Returns
    /// whether it has looked at them all.
    fn look(
        &mut self,
        adj: &mut AdjRibOut<A>,
        table: &mut Table<'_, A>,
        nlri: Nlri<A>,
        time: u64,
        most: usize,
        budget: &mut HoldBudget,
    ) -> bool {
        let passes = self.passes();
        if !passes.may_overlap(nlri, time) {
            return true;
        }
        let Some(&(mut look)) = self.waiting.entries.get(&nlri) else {
            return true;
        };
        if (look.time, look.passes) != (time, self.passes_seen) {
            (look.time, look.passes) = (time, self.passes_seen);
            (look.after, look.done) = (None, false);
        }
        if look.done || self.unsent.blocking(nlri, time).next().is_some() {
            return look.done;
        }
        self.walked.begin_batch(Instant::now());
        let due = |nlri| passes.unvisited_since(nlri).filter(|&come| come <= time);
        let loc_rib = table.loc_rib;
        let mut found = 0;
        if look.after.is_none() {
            for len in 0..nlri.prefix_len() {
                let around = Nlri::new(nlri.prefix().ip(), len)
                    .expect("shorter than a valid length")
                    .masked();
                if let Some(come) = due(around)
                    && loc_rib.best(&around).is_some()
                {
                    found += self.visit_early(adj, table, around, come, budget);
                }
            }
            look.after = Some(nlri);
        }
        // What the walk has passed, it has visited. A pass to follow visits
        // everything.
        let walk_only = passes.follow_up.is_none_or(|since| since > time);
        let cursor = passes.walk.and_then(|walk| walk.cursor);
        let from = look.after.max(cursor.filter(|_| walk_only));
        let mut inside = loc_rib
            .best_prefixes_after(from)
            .take_while(|next| nlri.prefix().covers(&next.prefix()));
        while found < most && !budget.spent() {
            let Some(next) = inside.next() else {
                look.done = true;
                break;
            };
            if let Some(come) = due(next) {
                found += self.visit_early(adj, table, next, come, budget);
            }
            look.after = Some(next);
            budget.pace(1);
        }
        if let Some(entry) = self.waiting.entries.get_mut(&nlri) {
            *entry = look;
        }
        look.done
    }

    /// Visits `nlri`, which is in the table, ahead of a pass asked for at `come`
    /// that has yet to reach it, unless the peer holds a route for it or is
    /// owed one already. Returns how many announcements that found owed.
    fn visit_early(
        &mut self,
        adj: &mut AdjRibOut<A>,
        table: &mut Table<'_, A>,
        nlri: Nlri<A>,
        come: u64,
        budget: &mut HoldBudget,
    ) -> usize {
        if adj.contains(&nlri) || adj.owes(&nlri) != Owes::Nothing {
            return 0;
        }
        hold_work(HoldUnit::Visited, 1);
        budget.spend(1);
        if (table.evaluate)(nlri, adj) != DecisionKind::Announce {
            return 0;
        }
        self.mark_walked(nlri, false);
        self.track(adj, nlri, come);
        1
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
