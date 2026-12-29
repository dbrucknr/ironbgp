//! The order of changes to overlapping routes (ADR-101), for each session and
//! family: a removal waits for the announcements that take over from it.
//!
//! Times are steps of [`FamilyQueue::clock`]. A step is everything one call of
//! [`FamilyQueue::apply`] marks: all that the coalescing buffers held for the
//! session. Each announcement owed is in [`FamilyQueue::unsent`] with the step
//! it has been owed since; a withdrawal's time is the last step that took the
//! route away ([`Entry::time`](super::outbound_queue::Entry::time)).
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
//! # Rule 2: a replacement inherits
//!
//! When a route is withdrawn while unsent, what overlaps it takes over from it,
//! and takes its time, if that is earlier ([`FamilyQueue::lose`]): the routes
//! inside it as a whole, the nearest one around it for that part only
//! (`UnsentIndex::inherit`). Losses take effect once everything announced in the
//! same step is in the index, so that a replacement made with the loss inherits
//! too. A route that is found to have no business at the peer, when a walk or a
//! waiting withdrawal visits it, is lost in the same way.
//!
//! # End-of-RIB
//!
//! It removes every route the peer still holds from before the session, so it is
//! a removal that overlaps everything, and rule 1 applies to it, with the time
//! [`FamilyQueue::end_of_rib_at`]. It waits for a pass as old as that instead of
//! visiting what the pass has yet to reach: that is all part of the initial
//! update.
//!
//! # What a walk has yet to visit
//!
//! That is unsent too, since the walk was asked for, but is not in the index. A
//! withdrawal does not wait for the walk to come by: in its turn it visits the
//! routes that overlap it, that a walk as old as it has yet to reach, and that
//! the peer does not hold ([`FamilyQueue::look`]). Found owed, they are in the
//! index. A walk takes the time of a route that is lost, as an unsent route does,
//! if it has yet to visit something that takes over.
//!
//! A withdrawal looks at each route once, for each walk: a route too large for an
//! UPDATE leaves the Adj-RIB-Out again, and a withdrawal that kept going back to
//! it would do so for ever. And one made before the export policy last changed is
//! evaluated again, once, before it goes: the change may have put the route back.
//!
//! # What a walk has marked and not yet sent
//!
//! That is in the index too, but only once something asks ([`Unsent`], #706). A
//! walk's visit that finds an announcement owed only notes the prefix's place in
//! `walked`; most go to the peer before anything reads the index, and so never
//! enter it. Every read or change of the index, other than a removal for an
//! UPDATE sent, first puts in all that are noted and still pending, with the
//! time the walk gave them. So whatever reads the index finds exactly what it
//! would have found had each gone in at its visit.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ops::Bound;
use std::time::Instant;

use ironbgp_rib::growing::GrowingMap;
use ironbgp_rib::{AdjRibOut, LocRib, Owes, UnsentIndex};
use ironbgp_types::{IpAddress, Nlri};

use super::outbound_queue::{
    DirtySet, EndOfRib, FamilyQueue, HoldBudget, HoldUnit, TableWalk, hold_work,
};
use crate::outbound::{DecisionKind, OutboundDecision};

/// How many withdrawals that still have to wait one turn looks at. For the
/// work per turn only: the next turn goes on with the next one.
pub(crate) const WAITING_CHECKS: usize = 64;

/// How many routes of the table a loss looks at to see whether a walk has yet to
/// visit one that takes over ([`FamilyQueue::lose`]). If there are more, it is
/// taken that there is one: the walk is then treated as older than it has to be,
/// which can only make a withdrawal wait longer.
pub(super) const LOSS_LOOKS: usize = 64;

/// The deliberate defects read here, each a part of ADR-101's mechanism left
/// out. See `daemon/mutants.rs` for what each does.
#[derive(Clone, Copy)]
pub(super) enum Fault {
    ChangeAheadTimedNow,
    EndOfRibDoesNotWait,
    EndOfRibTimeNotMoved,
    InheritedMidStep,
    LossNotInherited,
    NeededHeldByEndOfRib,
    NoChangeIgnored,
    OldWithdrawalNotRenewed,
    PartNotHandedOn,
    RejectedVisitNoLoss,
    RemovalsDoNotWait,
    RestoredStaysAside,
    WaitingDroppedInPlace,
    WaitingRebuiltOnRemoval,
    WaitingServedSearches,
    WalkDoesNotInherit,
    WalkNotConsulted,
    WalkedIndexedAtOnce,
    WalkedLeftOut,
    WalkedNotBounded,
    WithdrawalLooksAgain,
    WithdrawalTimedFirst,
}

#[cfg(test)]
impl From<Fault> for super::mutants::Mutant {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::ChangeAheadTimedNow => Self::ChangeAheadTimedNow,
            Fault::EndOfRibDoesNotWait => Self::EndOfRibDoesNotWait,
            Fault::EndOfRibTimeNotMoved => Self::EndOfRibTimeNotMoved,
            Fault::InheritedMidStep => Self::InheritedMidStep,
            Fault::LossNotInherited => Self::LossNotInherited,
            Fault::NeededHeldByEndOfRib => Self::NeededHeldByEndOfRib,
            Fault::NoChangeIgnored => Self::NoChangeIgnored,
            Fault::OldWithdrawalNotRenewed => Self::OldWithdrawalNotRenewed,
            Fault::PartNotHandedOn => Self::PartNotHandedOn,
            Fault::RejectedVisitNoLoss => Self::RejectedVisitNoLoss,
            Fault::RemovalsDoNotWait => Self::RemovalsDoNotWait,
            Fault::RestoredStaysAside => Self::RestoredStaysAside,
            Fault::WaitingDroppedInPlace => Self::WaitingDroppedInPlace,
            Fault::WaitingRebuiltOnRemoval => Self::WaitingRebuiltOnRemoval,
            Fault::WaitingServedSearches => Self::WaitingServedSearches,
            Fault::WalkDoesNotInherit => Self::WalkDoesNotInherit,
            Fault::WalkNotConsulted => Self::WalkNotConsulted,
            Fault::WalkedIndexedAtOnce => Self::WalkedIndexedAtOnce,
            Fault::WalkedLeftOut => Self::WalkedLeftOut,
            Fault::WalkedNotBounded => Self::WalkedNotBounded,
            Fault::WithdrawalLooksAgain => Self::WithdrawalLooksAgain,
            Fault::WithdrawalTimedFirst => Self::WithdrawalTimedFirst,
        }
    }
}

/// Whether `fault` is on (test builds only; always `false` in the daemon).
#[cfg_attr(not(test), allow(unused_variables))]
pub(super) fn fault(fault: Fault) -> bool {
    #[cfg(test)]
    return super::mutants::active(fault.into());
    #[cfg(not(test))]
    false
}

/// How many walked announcements [`Unsent`] notes before it puts them in the
/// index anyway. For memory only: a noted prefix is as good as one in the
/// index, so any value of at least one gives the same answers; one that is
/// too small puts more in the index than need be. Twice what one hold may
/// visit (`HOLD_PREFIXES`), so that the walk's own marks never reach it while
/// the peer reads.
pub(crate) const NOTED_MOST: usize = 2 * super::outbound_queue::HOLD_PREFIXES;

/// The announcements one session and family is owed, and since when
/// (ADR-101): the index, and the walked prefixes it has yet to take in.
///
/// A walk's visit notes a prefix it found owed ([`note`](Self::note)) instead
/// of putting it in the index, which costs a trie path to put in and another
/// to take out; the pump sends most before anything asks. Each is noted with
/// its `seq` in `walked`, so that it counts only while that entry is pending:
/// an UPDATE that sends it removes the entry, and the note with it. All the
/// noted ones have one time, that of the walk ([`Unsent::noted_since`]); a
/// note of another time puts the earlier ones in first.
///
/// [`index`](Self::index) puts every noted prefix still pending in the index
/// before it hands it out. Every reader and every change goes through it but
/// two: [`sent`](Self::sent), for which a noted prefix is removed with its
/// entry, and [`oldest`](Self::oldest), which counts the noted ones itself.
/// So the index each of them sees is the one that putting each prefix in at
/// its visit would have made: the same insertions, in the same order relative
/// to every other change of it.
#[derive(Debug)]
pub(crate) struct Unsent<A: IpAddress> {
    index: UnsentIndex<A>,
    /// Walked prefixes found owed, with their `seq` in `walked`, in the order
    /// they were noted. The first, if any, is always still pending
    /// ([`left`](Self::left)); later ones may not be.
    noted: VecDeque<(Nlri<A>, u64)>,
    /// Since when every noted prefix has been unsent. Meaningless while none
    /// is.
    noted_since: u64,
}

impl<A: IpAddress> Default for Unsent<A> {
    fn default() -> Self {
        Self {
            index: UnsentIndex::new(),
            noted: VecDeque::new(),
            noted_since: 0,
        }
    }
}

impl<A: IpAddress> Unsent<A> {
    /// The index, with every noted prefix that is still pending put in it.
    pub(crate) fn index(&mut self, walked: &DirtySet<A>) -> &mut UnsentIndex<A> {
        if !self.noted.is_empty() {
            self.take_in(walked);
        }
        &mut self.index
    }

    fn take_in(&mut self, walked: &DirtySet<A>) {
        let since = self.noted_since;
        for (nlri, seq) in self.noted.drain(..) {
            if walked.seq_of(&nlri) == Some(seq) && !fault(Fault::WalkedLeftOut) {
                index_trace::inserted(1);
                self.index.insert(nlri, since);
            }
        }
    }

    /// A walk found an announcement of `nlri` owed since `since`; `nlri` is
    /// pending in `walked` with `seq`.
    pub(super) fn note(&mut self, walked: &DirtySet<A>, nlri: Nlri<A>, seq: u64, since: u64) {
        let full = self.noted.len() >= NOTED_MOST && !fault(Fault::WalkedNotBounded);
        if !self.noted.is_empty() && (since != self.noted_since || full) {
            self.take_in(walked);
        }
        self.noted_since = since;
        self.noted.push_back((nlri, seq));
    }

    /// `nlri`'s announcement is in the index since `since`, if not earlier.
    fn insert(&mut self, walked: &DirtySet<A>, nlri: Nlri<A>, since: u64) {
        index_trace::inserted(1);
        self.index(walked).insert(nlri, since);
    }

    /// An entry of `walked` was removed: drops the notes at the front that no
    /// longer count, so that the first counts, if there is one.
    pub(crate) fn left(&mut self, walked: &DirtySet<A>) {
        while let Some(&(nlri, seq)) = self.noted.front()
            && walked.seq_of(&nlri) != Some(seq)
        {
            self.noted.pop_front();
        }
    }

    /// An UPDATE carrying `nlri` was accepted: it is not unsent any more. A
    /// note of it went with its entry in `walked`.
    pub(crate) fn sent(&mut self, nlri: Nlri<A>) {
        if !self.index.is_empty() {
            self.index.remove(nlri);
        }
    }

    /// The earliest time anything here has been unsent since. The first note
    /// counts (`left`), so the notes' time counts while there is one.
    pub(crate) fn oldest(&self) -> Option<u64> {
        let noted = (!self.noted.is_empty()).then_some(self.noted_since);
        self.index.oldest().into_iter().chain(noted).min()
    }

    /// See [`UnsentIndex::take_spare`].
    pub(crate) fn take_spare(&mut self) -> Option<UnsentIndex<A>> {
        self.index.take_spare()
    }

    /// How many prefixes are noted, pending or not.
    #[cfg(test)]
    pub(crate) fn noted(&self) -> usize {
        self.noted.len()
    }

    /// Whether `nlri` is noted and still pending.
    #[cfg(test)]
    pub(crate) fn is_noted(&self, walked: &DirtySet<A>, nlri: Nlri<A>) -> bool {
        self.noted
            .iter()
            .any(|&(n, seq)| n == nlri && walked.seq_of(&n) == Some(seq))
    }
}

/// What reads the index while a set of pending prefixes is read too: the
/// index, put up to date only if it is asked ([`Unsent::index`]).
pub(crate) struct UnsentView<'a, A: IpAddress> {
    pub(super) walked: &'a DirtySet<A>,
    pub(super) unsent: &'a mut Unsent<A>,
}

impl<A: IpAddress> UnsentView<'_, A> {
    pub(crate) fn index(&mut self) -> &UnsentIndex<A> {
        self.unsent.index(self.walked)
    }
}

/// Notes `n` insertions into an [`UnsentIndex`]. Nothing outside test builds,
/// where `index_trace` counts them.
pub(super) mod index_trace {
    #[cfg(test)]
    use std::cell::Cell;

    #[cfg(test)]
    thread_local! {
        static INSERTED: Cell<usize> = const { Cell::new(0) };
    }

    #[inline]
    pub(super) fn inserted(n: usize) {
        #[cfg(test)]
        INSERTED.set(INSERTED.get() + n);
        #[cfg(not(test))]
        let _ = n;
    }

    /// The insertions since the last call, on this thread; starts again.
    #[cfg(test)]
    pub(crate) fn take() -> usize {
        INSERTED.replace(0)
    }
}

/// A family's table, and what export policy makes of a prefix of it now:
/// `evaluate` puts that in the Adj-RIB-Out and says what changed.
pub(super) struct Table<'a, A: IpAddress> {
    pub(super) loc_rib: &'a LocRib<A>,
    pub(super) evaluate: &'a mut super::walk::Evaluate<'a, A>,
    /// The peer's MRAI, which a visit decides under (#180).
    pub(super) mrai: &'a mut super::mrai::MraiTracker<A>,
}

/// The passes over the table that have yet to visit a part of it, and so what
/// is unsent there.
#[derive(Debug, Clone, Copy)]
pub(super) struct Passes<A: IpAddress> {
    walk: Option<TableWalk<A>>,
    /// When the pass to follow was asked for.
    follow_up: Option<u64>,
    /// When the export policy last changed.
    policy_at: u64,
}

/// A route withdrawn while unsent, and since when it was.
type Loss<A> = (Nlri<A>, u64);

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
        if fault(Fault::WalkNotConsulted) {
            return false;
        }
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
    fault(Fault::RemovalsDoNotWait)
        || (time >= passes.policy_at || fault(Fault::OldWithdrawalNotRenewed))
            && !passes.may_overlap(nlri, time)
            && unsent.blocking(nlri, time).next().is_none()
}

/// Notes `n` records of [`Waiting`]'s turns looked at. Nothing outside test
/// builds, where `turn_trace` counts them.
#[inline]
fn examined(n: usize) {
    #[cfg(test)]
    turn_trace::examined(n);
    #[cfg(not(test))]
    let _ = n;
}

/// Test builds' count of the records of [`Waiting`]'s turns looked at, on this
/// thread: the work under the state lock that grows with how many wait.
#[cfg(test)]
pub(super) mod turn_trace {
    use std::cell::Cell;

    thread_local! {
        static EXAMINED: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn examined(n: usize) {
        EXAMINED.set(EXAMINED.get() + n);
    }

    /// The records looked at since the last call; starts counting again.
    pub(crate) fn take() -> usize {
        EXAMINED.replace(0)
    }
}

/// The withdrawals of one family that wait, in the order of their turns.
#[derive(Debug)]
pub(crate) struct Waiting<A: IpAddress> {
    /// Each withdrawal that waits, by its ticket: the order of their turns.
    /// Exactly one item for each entry, so that a withdrawal leaves it, or
    /// goes to the back, without a search; and nothing is left to compact.
    turns: BTreeMap<u64, Nlri<A>>,
    entries: GrowingMap<Nlri<A>, Look<A>>,
    next_ticket: u64,
    /// The next turn is for what the first one waits for, not for those that
    /// are free: while there are both, they alternate.
    needed_next: bool,
    /// What bursts that are over took, for the pump to drop off the state lock
    /// ([`take_spare`](Self::take_spare)).
    spare: WaitingStorage<A>,
}

/// The storage of waiting withdrawals that do not wait any more: tables sized
/// to the most that waited at once, so that freeing them takes time in
/// proportion (`GrowingMap::remove` keeps its segments). Nothing reads them.
#[derive(Debug)]
pub(crate) struct WaitingStorage<A: IpAddress>(Vec<GrowingMap<Nlri<A>, Look<A>>>);

impl<A: IpAddress> Default for WaitingStorage<A> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<A: IpAddress> WaitingStorage<A> {
    /// How many segments the storage has: each holds at most
    /// `SEGMENT_ENTRIES` waiting withdrawals.
    #[cfg(test)]
    pub(super) fn segments(&self) -> usize {
        self.0.iter().map(GrowingMap::segments).sum()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn append(&mut self, other: Self) {
        self.0.extend(other.0);
    }
}

/// See [`PeerQueue::take_waiting_spare`](super::outbound_queue::PeerQueue::take_waiting_spare).
pub(crate) type WaitingSpare = (
    WaitingStorage<std::net::Ipv4Addr>,
    WaitingStorage<std::net::Ipv6Addr>,
);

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
            turns: BTreeMap::new(),
            entries: GrowingMap::new(),
            next_ticket: 0,
            needed_next: false,
            spare: WaitingStorage::default(),
        }
    }
}

impl<A: IpAddress> Waiting<A> {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The withdrawals that wait, in the order of their turns.
    #[cfg(test)]
    pub(super) fn order(&self) -> Vec<Nlri<A>> {
        self.turns.values().copied().collect()
    }

    pub(super) fn contains(&self, nlri: &Nlri<A>) -> bool {
        self.entries.contains_key(nlri)
    }

    /// `nlri` waits, behind the others.
    pub(super) fn push(&mut self, nlri: Nlri<A>) {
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
        self.turns.insert(ticket, nlri);
    }

    /// `nlri` does not wait any more, if it did.
    pub(crate) fn remove(&mut self, nlri: &Nlri<A>) {
        if self.entries.is_empty() {
            return;
        }
        let Some(look) = self.entries.remove(nlri) else {
            return;
        };
        examined(1);
        self.turns.remove(&look.ticket);
        if fault(Fault::WaitingRebuiltOnRemoval) && self.entries.len().is_power_of_two() {
            examined(self.turns.len());
        }
        if self.entries.is_empty() {
            // As `DirtySet::release`: what a burst took is given back, but not
            // here, under the state lock. A table of one segment is freed in
            // bounded time; a larger one goes to the pump, which drops it off
            // the lock. `turns` gave back its nodes one by one as its items
            // left, so it is empty and costs nothing to drop.
            let entries = std::mem::take(&mut self.entries);
            let mut spare = std::mem::take(&mut self.spare);
            // Not `capacity`, which counts only the room deleted slots left.
            if entries.segments() > 1 && !fault(Fault::WaitingDroppedInPlace) {
                spare.0.push(entries);
            }
            *self = Self {
                next_ticket: self.next_ticket,
                needed_next: self.needed_next,
                spare,
                ..Self::default()
            };
        }
    }

    /// What bursts that are over took, to be dropped outside any lock.
    pub(crate) fn take_spare(&mut self) -> WaitingStorage<A> {
        std::mem::take(&mut self.spare)
    }

    /// The withdrawal whose turn comes next after the one with ticket `after`,
    /// or first; and its ticket.
    fn next_after(&self, after: Option<u64>) -> Option<(u64, Nlri<A>)> {
        let from = after.map_or(Bound::Unbounded, Bound::Excluded);
        let (&ticket, &nlri) = self.turns.range((from, Bound::Unbounded)).next()?;
        examined(1);
        Some((ticket, nlri))
    }

    /// `nlri` has had its turn, with `ticket`: it goes behind the others. Once:
    /// if it has gone already, or has stopped waiting since, or waits again
    /// with a newer ticket, nothing changes.
    fn rotate(&mut self, nlri: &Nlri<A>, ticket: u64) {
        let searched = fault(Fault::WaitingServedSearches);
        if searched {
            let at = self.turns.values().position(|n| n == nlri);
            examined(at.map_or(self.turns.len(), |at| at + 1));
        }
        let Some(look) = self
            .entries
            .get_mut(nlri)
            .filter(|e| e.ticket == ticket || searched)
        else {
            return;
        };
        if !searched {
            examined(1);
        }
        self.turns.remove(&look.ticket);
        look.ticket = self.next_ticket;
        self.next_ticket += 1;
        self.turns.insert(look.ticket, *nlri);
    }
}

/// What a turn of the waiting withdrawals sends.
#[derive(Debug)]
pub(super) struct WaitingTurn<A: IpAddress> {
    /// Either withdrawals that are free to go, or announcements.
    pub(super) prefixes: Vec<Nlri<A>>,
    /// They are announcements, the first of which this withdrawal, with this
    /// ticket, waits for.
    needed_by: Option<(Nlri<A>, u64)>,
}

/// Whether a prefix nothing is owed for is dropped. Not under
/// `Mutant::OwedIgnoresPeer` (test builds): without what the peer holds,
/// nothing says that nothing is owed.
fn settles() -> bool {
    #[cfg(test)]
    return !super::mutants::active(super::mutants::Mutant::OwedIgnoresPeer);
    #[cfg(not(test))]
    true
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
            policy_at: self.policy_at,
        }
    }

    /// Marks `decisions`, made outside a walk and already applied to `adj`, as
    /// owed: one step. `at` is now, for the age of what is pending.
    ///
    /// A decision that changes nothing matters too, if the prefix is pending:
    /// the change took it back to the route the peer holds, so the announcement
    /// is not owed any more. Or if a walk has yet to visit it: a route that was
    /// to be sent then is gone.
    pub(crate) fn apply<D>(
        &mut self,
        adj: &AdjRibOut<A>,
        loc_rib: &LocRib<A>,
        decisions: &[D],
        at: Instant,
    ) where
        D: OutboundDecision<Addr = A>,
    {
        if decisions.is_empty() {
            return;
        }
        let time = self.tick();
        let passes = self.passes();
        let mut lost = Vec::new();
        let mut settled = Vec::new();
        self.changes.begin_batch(at);
        for decision in decisions {
            let nlri = decision.prefix().masked();
            let kind = decision.kind();
            let come = passes.unvisited_since(nlri);
            if kind == DecisionKind::NoChange && fault(Fault::NoChangeIgnored) {
                continue;
            }
            if kind != DecisionKind::NoChange {
                self.mark_change(nlri);
                self.released(nlri);
            } else if come.is_none() && !self.is_pending(&nlri) {
                continue;
            }
            let since = come
                .filter(|_| !fault(Fault::ChangeAheadTimedNow))
                .map_or(time, |come| come.min(time));
            if self.track(adj, nlri, since, &mut lost, false) == Owes::Nothing && settles() {
                settled.push(nlri);
            }
            if let Some(come) = come
                && !adj.contains(&nlri)
            {
                lost.push((nlri, come));
            }
            if kind == DecisionKind::Withdraw {
                self.set_withdrawn(&nlri, time);
            }
            if fault(Fault::InheritedMidStep) {
                for loss in lost.drain(..) {
                    self.lose(adj, loc_rib, loss);
                }
            }
        }
        for loss in lost {
            self.lose(adj, loc_rib, loss);
        }
        // What came and went while the session had no room is owed to nobody. Left
        // pending it would take memory until there is room, whatever the peer does
        // (#834). After the losses, which look at what is pending.
        for nlri in settled {
            self.remove(&nlri);
        }
    }

    /// A walk asked for at `since` has visited `nlri`, with the result `kind`,
    /// and marked what that owes.
    pub(crate) fn visited(
        &mut self,
        adj: &AdjRibOut<A>,
        loc_rib: &LocRib<A>,
        nlri: Nlri<A>,
        kind: DecisionKind,
        since: u64,
    ) {
        if kind == DecisionKind::NoChange && !adj.contains(&nlri) {
            // It was to be sent, as far as anything knew, since `since`.
            if !fault(Fault::RejectedVisitNoLoss) {
                self.lose(adj, loc_rib, (nlri, since));
            }
            return;
        }
        if kind == DecisionKind::NoChange && !self.is_pending(&nlri) {
            return;
        }
        let mut lost = Vec::new();
        self.track(adj, nlri, since, &mut lost, true);
        for loss in lost {
            self.lose(adj, loc_rib, loss);
        }
        if kind == DecisionKind::Withdraw {
            let now = self.tick();
            self.set_withdrawn(&nlri, now);
        }
    }

    /// Brings the index up to date with what the peer is owed for `nlri`: an
    /// announcement, if so since `since` or whatever it was owed since before.
    /// A withdrawal that waits and is not owed any more is offered again, as
    /// whatever is owed in its place.
    ///
    /// If an announcement was owed and the route is gone, adds it to `lost`, and
    /// the part of it that had been unsent for longer, if there was one.
    ///
    /// `walk`: a walk's visit, which only notes an announcement pending in
    /// `walked` ([`Unsent`]).
    ///
    /// Returns what is owed.
    fn track(
        &mut self,
        adj: &AdjRibOut<A>,
        nlri: Nlri<A>,
        since: u64,
        lost: &mut Vec<Loss<A>>,
        walk: bool,
    ) -> Owes {
        let owes = adj.owes(&nlri);
        let walked = &self.walked;
        let noted = walk && !fault(Fault::WalkedIndexedAtOnce);
        if owes == Owes::Announcement {
            match walked.seq_of(&nlri).filter(|_| noted) {
                Some(seq) => self.unsent.note(walked, nlri, seq, since),
                None => self.unsent.insert(walked, nlri, since),
            }
        } else if let Some(was) = self.unsent.index(walked).remove(nlri)
            && !adj.contains(&nlri)
        {
            lost.push((nlri, was.since));
            if !fault(Fault::PartNotHandedOn) {
                lost.extend(was.part.map(|part| (part.prefix, part.since)));
            }
        }
        if owes != Owes::Withdrawal && self.waits(&nlri) {
            self.waiting.remove(&nlri);
            self.urgent_waiting.remove(&nlri);
            if fault(Fault::RestoredStaysAside) {
                return owes;
            }
            self.walked.offer_again(&nlri);
            self.changes.offer_again(&nlri);
        }
        owes
    }

    /// The route of `nlri` is too large for an UPDATE, and `adj` does not hold it
    /// any more: a withdrawal made now. It is owed if the peer holds an older
    /// version, and otherwise the route is lost unsent.
    pub(super) fn too_large(&mut self, adj: &AdjRibOut<A>, loc_rib: &LocRib<A>, nlri: Nlri<A>) {
        let time = self.tick();
        let mut lost = Vec::new();
        self.track(adj, nlri, time, &mut lost, false);
        if let Some(come) = self.passes().unvisited_since(nlri) {
            lost.push((nlri, come));
        }
        if adj.owes(&nlri) == Owes::Nothing {
            self.remove(&nlri);
        } else {
            self.set_withdrawn(&nlri, time);
        }
        for loss in lost {
            self.lose(adj, loc_rib, loss);
        }
    }

    /// Rule 2: `loss` was withdrawn while unsent, and what overlaps it, and is
    /// unsent, takes over. That may be a route a pass has yet to visit: then the
    /// pass takes its time.
    fn lose(&mut self, adj: &AdjRibOut<A>, loc_rib: &LocRib<A>, loss: Loss<A>) {
        let (gone, since) = loss;
        if fault(Fault::LossNotInherited) {
            return;
        }
        self.unsent.index(&self.walked).inherit(gone, since);
        if fault(Fault::WalkDoesNotInherit) {
            return;
        }
        if let Some(walk) = self.walk.filter(|walk| walk.since > since)
            && takes_over(adj, loc_rib, gone, Some(&walk))
        {
            self.walk = Some(TableWalk { since, ..walk });
            self.passes_seen += 1;
        }
        if self.follow_up.is_some()
            && self.follow_up_since > since
            && takes_over(adj, loc_rib, gone, None)
        {
            self.follow_up_since = since;
            self.passes_seen += 1;
        }
    }

    /// What End-of-RIB, if it is owed, waits for (rule 1): announcements unsent
    /// since its time or earlier.
    pub(super) fn end_of_rib_needs(&mut self) -> impl Iterator<Item = Nlri<A>> + '_ {
        let owed = matches!(self.end_of_rib, EndOfRib::Due { .. })
            && !self.awaiting_replay
            && !fault(Fault::NeededHeldByEndOfRib);
        let everything = Nlri::new(A::from_u128(0), 0).expect("a valid length");
        let at = self.end_of_rib_at;
        owed.then(|| &*self.unsent.index(&self.walked))
            .map(|index| index.blocking(everything, at))
            .into_iter()
            .flatten()
    }

    /// Whether a pass under way or to come is part of the initial update: it is
    /// as old as End-of-RIB's time.
    pub(super) fn initial_pass(&self) -> bool {
        let passes = self.passes();
        passes
            .walk
            .map(|walk| walk.since)
            .into_iter()
            .chain(passes.follow_up)
            .any(|since| since <= self.end_of_rib_at)
    }

    /// Whether rule 1 holds End-of-RIB back.
    pub(super) fn end_of_rib_waits(&self) -> bool {
        !fault(Fault::EndOfRibDoesNotWait)
            && (self.initial_pass()
                || self
                    .unsent
                    .oldest()
                    .is_some_and(|since| since <= self.end_of_rib_at))
    }

    /// Whether `nlri`, in canonical form, is pending.
    fn is_pending(&self, nlri: &Nlri<A>) -> bool {
        self.walked.contains(nlri) || self.changes.contains(nlri)
    }

    fn set_withdrawn(&mut self, nlri: &Nlri<A>, time: u64) {
        if fault(Fault::WithdrawalTimedFirst) && self.withdrawn(nlri) > 0 {
            return;
        }
        self.walked.set_time(nlri, time);
        self.changes.set_time(nlri, time);
    }

    /// When the pending withdrawal of `nlri` was made.
    fn withdrawn(&self, nlri: &Nlri<A>) -> u64 {
        self.pending_entry(nlri).map_or(0, |(_, e)| e.time)
    }

    /// The withdrawal of `nlri`, which is pending, waits.
    pub(super) fn wait(&mut self, nlri: Nlri<A>) {
        self.walked.set_aside(&nlri);
        self.changes.set_aside(&nlri);
        let urgent = self
            .pending_entry(&nlri)
            .is_some_and(|(_, e)| e.is_urgent());
        #[cfg(test)]
        let urgent =
            urgent && !super::mutants::active(super::mutants::Mutant::UrgentWaitsWithTheRest);
        self.lane(urgent).push(nlri);
    }

    /// The withdrawals that wait, the urgent ones or the others.
    fn lane(&mut self, urgent: bool) -> &mut Waiting<A> {
        if urgent {
            &mut self.urgent_waiting
        } else {
            &mut self.waiting
        }
    }

    /// Whether `nlri` is a withdrawal that waits, urgent or not.
    fn waits(&self, nlri: &Nlri<A>) -> bool {
        self.waiting.contains(nlri) || self.urgent_waiting.contains(nlri)
    }

    /// A turn of the withdrawals that wait, of the urgent ones if `urgent` and
    /// else of the others: up to `most` prefixes to send now.
    /// Either withdrawals, of those that need not wait any more; or
    /// announcements, those that the first in turn waits for before any
    /// others'. While there are both, turns alternate.
    ///
    /// The caller sends them, and then says so ([`waiting_served`](Self::waiting_served)).
    pub(super) fn waiting_turn(
        &mut self,
        urgent: bool,
        adj: &mut AdjRibOut<A>,
        table: &mut Table<'_, A>,
        most: usize,
        budget: &mut HoldBudget,
    ) -> WaitingTurn<A> {
        let mut free = Vec::new();
        let mut needed = Vec::new();
        let mut seen = HashSet::new();
        let mut needed_by = None;
        let (mut after, mut blocked) = (None, 0);
        while free.len() < most && blocked < WAITING_CHECKS {
            let Some((ticket, nlri)) = self.lane(urgent).next_after(after) else {
                break;
            };
            if self.withdrawn(&nlri) < self.policy_at
                && !fault(Fault::OldWithdrawalNotRenewed)
                && self.renew(adj, table, nlri)
            {
                if budget.pace(1) {
                    break;
                }
                continue;
            }
            after = Some(ticket);
            let time = self.withdrawn(&nlri);
            let looked = self.look(urgent, adj, table, nlri, time, most, budget);
            let mut waits = false;
            for unsent in self.unsent.index(&self.walked).blocking(nlri, time) {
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
                needed_by.get_or_insert((nlri, ticket));
            } else if looked {
                free.push(nlri);
            }
            if budget.pace(1) {
                break;
            }
        }
        if free.is_empty() || (self.lane(urgent).needed_next && !needed.is_empty()) {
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

    /// The withdrawal of `nlri`, which waits, was made before the export policy
    /// last changed: whether the change put the route back is asked now, as the
    /// walk that the change began may not have come by. Returns whether the
    /// withdrawal is not owed any more; if it is, it was made now.
    fn renew(&mut self, adj: &mut AdjRibOut<A>, table: &mut Table<'_, A>, nlri: Nlri<A>) -> bool {
        let now = self.tick();
        self.set_withdrawn(&nlri, now);
        if table.loc_rib.best(&nlri).is_none() {
            return false;
        }
        (table.evaluate)(nlri, adj, table.mrai);
        let come = self.passes().unvisited_since(nlri);
        let since = come.map_or(self.policy_at, |come| come.min(self.policy_at));
        self.track(adj, nlri, since, &mut Vec::new(), false);
        !self.waits(&nlri)
    }

    /// Some of the prefixes of `turn`, an `urgent` one or not, were sent. The pump says so after each UPDATE;
    /// the withdrawal whose turn it was goes to the back after the first only.
    pub(super) fn waiting_served(&mut self, urgent: bool, turn: &WaitingTurn<A>) {
        let lane = self.lane(urgent);
        lane.needed_next = turn.needed_by.is_none();
        if let Some((nlri, ticket)) = turn.needed_by {
            lane.rotate(&nlri, ticket);
        }
    }

    /// The waiting withdrawal of `nlri`, made at `time`, visits the routes that
    /// overlap it, that a pass as old as it has yet to reach, and that the peer
    /// does not hold: from where it last looked, until `most` are found owed,
    /// `budget` is spent, or something it has to wait for is known. Returns
    /// whether it has looked at them all.
    #[allow(clippy::too_many_arguments)]
    fn look(
        &mut self,
        urgent: bool,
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
        let Some(&(mut look)) = self.lane(urgent).entries.get(&nlri) else {
            return true;
        };
        if (look.time, look.passes) != (time, self.passes_seen)
            || fault(Fault::WithdrawalLooksAgain)
        {
            (look.time, look.passes) = (time, self.passes_seen);
            (look.after, look.done) = (None, false);
        }
        if look.done
            || self
                .unsent
                .index(&self.walked)
                .blocking(nlri, time)
                .next()
                .is_some()
        {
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
        if let Some(entry) = self.lane(urgent).entries.get_mut(&nlri) {
            *entry = look;
        }
        look.done
    }

    /// Visits the prefixes last originated as urgent, before the initial walk
    /// comes to their place in the table (#789): once fewer than `per_update` of
    /// them are pending, `want` more, unless the list ends or `budget` is spent.
    /// Changes made urgent in the session do not count, or they would keep the
    /// list from being visited.
    ///
    /// The walk itself does not move. Coming to a prefix visited here, it finds
    /// that the peer holds the route, or that it is pending, and does not send
    /// it again; and End-of-RIB waits for it as for any prefix of the walk.
    pub(super) fn visit_recent(
        &mut self,
        recent: &super::recent_urgent::RecentUrgent<A>,
        adj: &mut AdjRibOut<A>,
        table: &mut Table<'_, A>,
        (want, per_update): (usize, usize),
        budget: &mut HoldBudget,
    ) {
        if self.recent.is_empty() || self.recent_offers(per_update) {
            return;
        }
        for _ in 0..want {
            if budget.spent() {
                return;
            }
            let Some(walk) = self
                .walk
                .filter(|walk| walk.mode == super::outbound_queue::WalkMode::Initial)
            else {
                return;
            };
            let Some(nlri) = recent.visit(&mut self.recent) else {
                return;
            };
            #[cfg(test)]
            let evaluated = !super::mutants::active(super::mutants::Mutant::RecentNotEvaluated);
            #[cfg(not(test))]
            let evaluated = true;
            // A change made in this session has dealt with it already.
            if walk.is_ahead(nlri) && !self.changed_ahead.contains_key(&nlri) && evaluated {
                self.visit_early(adj, table, nlri, walk.since, budget);
            }
            #[cfg(test)]
            if super::mutants::active(super::mutants::Mutant::RecentMovesTheWalk)
                && let Some(walk) = self.walk.as_mut()
            {
                walk.cursor = walk.cursor.max(Some(nlri));
            }
            self.make_recent_urgent(nlri);
            budget.pace(1);
        }
    }

    /// Visits the prefixes last withdrawn as urgent, which `peer` may hold stale
    /// from the last session (RFC 4724 §4.2), after those last originated as
    /// urgent: an UPDATE's worth, once fewer than that are pending. One that the
    /// table has a route for is the walk's. Each of the others is owed its
    /// withdrawal as if it were withdrawn now ([`stale_window`]), and so waits
    /// for the routes that replace it (ADR-101).
    ///
    /// [`stale_window`]: super::stale_window
    pub(super) fn visit_recent_withdrawn<D: OutboundDecision<Addr = A>>(
        &mut self,
        peer: std::net::IpAddr,
        withdrawn: &super::recent_urgent::RecentUrgent<A>,
        adj: &mut AdjRibOut<A>,
        loc_rib: &LocRib<A>,
        budget: &mut HoldBudget,
    ) {
        let per_update = self.urgent_per_update.max(1);
        if self.recent_withdrawn.is_empty()
            || !self.recent.is_empty()
            || self.recent_offers(per_update)
        {
            return;
        }
        let mut owed = Vec::new();
        for _ in 0..per_update {
            if budget.spent() {
                break;
            }
            let Some(nlri) = withdrawn.visit(&mut self.recent_withdrawn) else {
                break;
            };
            hold_work(HoldUnit::Visited, 1);
            budget.spend(1);
            let in_table = loc_rib.best(&nlri).is_some();
            #[cfg(test)]
            let in_table = in_table
                && !super::mutants::active(super::mutants::Mutant::WithdrawnThoughInTheTable);
            if !in_table && super::stale_window::owe(peer, adj, &nlri) {
                owed.push(D::withdraw(nlri));
            }
        }
        self.apply(adj, loc_rib, &owed, Instant::now());
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::WithdrawnNotUrgent) {
            return;
        }
        for decision in &owed {
            self.make_recent_urgent(decision.prefix());
        }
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
        if (table.evaluate)(nlri, adj, table.mrai) != DecisionKind::Announce {
            if !fault(Fault::RejectedVisitNoLoss) {
                self.lose(adj, table.loc_rib, (nlri, come));
            }
            return 0;
        }
        self.mark_walked(nlri, false);
        self.track(adj, nlri, come, &mut Vec::new(), false);
        1
    }
}

/// Whether a pass has yet to visit a route that overlaps `gone` and that the
/// peer does not hold: `walk`, or the pass to follow, which visits everything.
/// `true` also if that takes more than [`LOSS_LOOKS`] looks to find out.
pub(super) fn takes_over<A: IpAddress>(
    adj: &AdjRibOut<A>,
    loc_rib: &LocRib<A>,
    gone: Nlri<A>,
    walk: Option<&TableWalk<A>>,
) -> bool {
    let ahead = |nlri| walk.is_none_or(|walk| walk.is_ahead(nlri));
    let around = (0..=gone.prefix_len()).any(|len| {
        let nlri = Nlri::new(gone.prefix().ip(), len)
            .expect("no longer than a valid length")
            .masked();
        ahead(nlri) && loc_rib.best(&nlri).is_some() && !adj.peer_holds(&nlri)
    });
    if around {
        return true;
    }
    let from = walk.and_then(|walk| walk.cursor).max(Some(gone.masked()));
    let mut looks = 0;
    for nlri in loc_rib
        .best_prefixes_after(from)
        .take_while(|nlri| gone.prefix().covers(&nlri.prefix()) && ahead(*nlri))
    {
        looks += 1;
        if looks > LOSS_LOOKS || !adj.peer_holds(&nlri) {
            return true;
        }
    }
    false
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
            let unsent = &queue.unsent;
            let noted = |nlri| unsent.is_noted(&queue.walked, nlri);
            for nlri in &owed {
                assert!(
                    unsent.index.get(*nlri).is_some() || noted(*nlri),
                    "an announcement of {nlri} is owed and not in the index"
                );
                assert!(queue.is_pending(nlri), "{nlri} is owed and not pending");
            }
            let indexed = owed
                .iter()
                .filter(|nlri| unsent.index.get(**nlri).is_some())
                .count();
            assert_eq!(
                unsent.index.len(),
                indexed,
                "the index has announcements that are not owed"
            );
            for &(nlri, seq) in &unsent.noted {
                assert!(
                    queue.walked.seq_of(&nlri) != Some(seq)
                        || adj.owes(&nlri) == Owes::Announcement,
                    "{nlri} is noted as owed and is not"
                );
            }
            if let Some(&(first, seq)) = unsent.noted.front() {
                assert_eq!(
                    queue.walked.seq_of(&first),
                    Some(seq),
                    "the first note of {first} does not count"
                );
            }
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
