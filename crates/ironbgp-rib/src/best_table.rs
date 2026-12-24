//! The Loc-RIB's best-path bookkeeping: winner per prefix, per-peer win
//! counts, and the prefixes with a winner in ascending order.
//!
//! A prefix's winner is stored beside its candidates, as an index into them
//! ([`Candidates`]), so it costs no key of its own and is found by the same
//! hash lookup that finds the candidates. [`BestTable`] holds what is not per
//! prefix: a `peer → number of prefixes it wins` counter, and the prefixes
//! with a winner in ascending order.
//!
//! The *only* way to change a winner is [`BestTable::set`], which updates the
//! winner, the counter and the order in the same call. They cannot drift
//! apart, so a reader asking "how many of the best paths came from this peer"
//! gets an O(1) answer instead of scanning the table (issue #106: the
//! management API used to do that scan once per peer per call).
//!
//! The ordered prefixes let a walk over the table stop, release the daemon's
//! state lock, and resume where it left off however the table changes in
//! between (#281), in O(log n) ([`BestTable::after`]).
//!
//! The winner used to live in a stride-4 prefix tree without path
//! compression. A /128 with its own interface ID cost a chain of about 16–20
//! single-child nodes there: about 2.9 KB a prefix for a host-route-heavy
//! IPv6 table, 5 KB for random /128s, against 144 bytes for IPv4. Its one
//! extra capability, longest-prefix match, had no production caller;
//! [`LocRib::longest_match`](crate::LocRib::longest_match) now probes each
//! prefix length instead (ADR-050).
//!
//! The invariant — `wins[p] == |{ prefix : winner(prefix) == p }|`, with no
//! zero entries, and `order` holding exactly the prefixes with a winner — is
//! checked against a full recount by [`BestTable::consistent_with`] in the
//! tests and property tests of [`LocRib`](crate::LocRib).

use std::collections::BTreeSet;
use std::ops::Bound;

use ahash::AHashMap;
use ipnetx::interfaces::IpAddress;
use ironbgp_types::NextHop;

use smallvec::SmallVec;

use crate::{
    canonical::CanonicalNlri,
    peer_slots::PeerIdx,
    records::AttrRecord,
    route::Staleness,
    route_ref::{RouteRef, SharedRoute},
};

/// One peer's candidate for a prefix, which the table holds as the key.
#[derive(Clone)]
struct Candidate {
    peer: PeerIdx,
    /// Whether the route it was made from was stale. Not in the record, which
    /// routes that are not stale may share (ADR-113).
    staleness: Staleness,
    record: AttrRecord,
}

impl Candidate {
    fn new<A: IpAddress>(peer: PeerIdx, route: SharedRoute<A>) -> Self {
        // Destructured so that a new field must be placed here.
        let SharedRoute {
            nlri: _,
            staleness,
            record,
        } = route;
        #[cfg(test)]
        let staleness = if crate::mutants::active(crate::mutants::Mutant::CandidateNotStale) {
            Staleness::Fresh
        } else {
            staleness
        };
        Self {
            peer,
            staleness,
            record,
        }
    }

    fn view<A: IpAddress>(&self, key: CanonicalNlri<A>) -> RouteRef<'_, A> {
        #[cfg(test)]
        if self.record.defects().is_stale() {
            return RouteRef::new(key.nlri(), Staleness::GrStale, self.record.attrs());
        }
        RouteRef::new(key.nlri(), self.staleness, self.record.attrs())
    }
}

/// One prefix's candidate routes, one per peer, and which of them is
/// selected.
///
/// They are held without the prefix, which the table has as its key: a method
/// that hands out a route is given it. Each candidate names its peer by its [`PeerIdx`] in the Loc-RIB's
/// [`PeerSlots`](crate::peer_slots::PeerSlots): 4 bytes, so a candidate is
/// 16 bytes, not the 32 a [`PeerId`](crate::PeerId) made it (ADR-105). The
/// first candidate is stored inline, so a prefix with one candidate, as most
/// have, needs no allocation of its own.
///
/// The winner is an index into the routes rather than a peer, in what would
/// otherwise be padding; [`NO_WINNER`] when there is none. Removing a
/// candidate moves the last one into its place, and [`remove`](Self::remove)
/// moves the index with it.
#[derive(Clone)]
pub(crate) struct Candidates {
    routes: SmallVec<[Candidate; 1]>,
    /// Index into `routes` of the selected candidate, or [`NO_WINNER`].
    /// Written only by [`BestTable::set`] and kept pointing at the same
    /// route by [`remove`](Self::remove).
    winner: u32,
}

/// No candidate is selected.
const NO_WINNER: u32 = u32::MAX;

impl Candidates {
    /// The candidates, in no particular order.
    pub(crate) fn routes<A: IpAddress>(
        &self,
        key: CanonicalNlri<A>,
    ) -> impl ExactSizeIterator<Item = (PeerIdx, RouteRef<'_, A>)> + Clone {
        self.routes.iter().map(move |c| (c.peer, c.view(key)))
    }

    /// The peers of [`routes`](Self::routes).
    pub(crate) fn peers(&self) -> impl Iterator<Item = PeerIdx> + '_ {
        self.routes.iter().map(|c| c.peer)
    }

    /// The peer of the `i`th of [`routes`](Self::routes). Test builds select
    /// over stand-ins (see `select` in `loc_rib.rs`) and do not call it.
    #[cfg(not(test))]
    pub(crate) fn peer_at(&self, i: usize) -> PeerIdx {
        self.routes[i].peer
    }

    /// Whether any candidate's `NEXT_HOP` is `next_hop`.
    pub(crate) fn uses(&self, next_hop: NextHop) -> bool {
        self.routes
            .iter()
            .any(|c| c.record.attrs().next_hop == Some(next_hop))
    }

    fn winner_index(&self) -> Option<usize> {
        (self.winner != NO_WINNER).then_some(self.winner as usize)
    }

    /// The peer whose candidate is selected.
    pub(crate) fn winner(&self) -> Option<PeerIdx> {
        self.winner_index().map(|i| self.routes[i].peer)
    }

    /// The selected candidate.
    pub(crate) fn selected<A: IpAddress>(&self, key: CanonicalNlri<A>) -> Option<RouteRef<'_, A>> {
        self.winner_index().map(|i| self.routes[i].view(key))
    }

    /// `peer`'s candidate, if it has one.
    pub(crate) fn get<A: IpAddress>(
        &self,
        key: CanonicalNlri<A>,
        peer: PeerIdx,
    ) -> Option<RouteRef<'_, A>> {
        self.routes
            .iter()
            .find(|c| c.peer == peer)
            .map(|c| c.view(key))
    }

    /// Whether `peer` has a candidate.
    pub(crate) fn has(&self, peer: PeerIdx) -> bool {
        self.peers().any(|p| p == peer)
    }

    /// Stores `route` as `peer`'s candidate and returns the attributes of the
    /// one it replaces. Leaves the winner's index on the same peer.
    pub(crate) fn upsert<A: IpAddress>(
        &mut self,
        peer: PeerIdx,
        route: SharedRoute<A>,
    ) -> Option<AttrRecord> {
        let candidate = Candidate::new(peer, route);
        if let Some(slot) = self.routes.iter_mut().find(|c| c.peer == peer) {
            Some(std::mem::replace(slot, candidate).record)
        } else {
            // Growing would reserve room for twice as many; most prefixes
            // have one or two candidates.
            self.routes.reserve_exact(1);
            self.routes.push(candidate);
            None
        }
    }

    /// Removes `peer`'s candidate, if it has one, and returns its attributes.
    /// If it was the winner, the prefix is left with none until the caller
    /// re-runs selection and calls [`BestTable::set`] with the winner it read
    /// before.
    pub(crate) fn remove(&mut self, peer: PeerIdx) -> Option<AttrRecord> {
        let i = self.routes.iter().position(|c| c.peer == peer)?;
        let removed = self.routes.swap_remove(i);
        let last = self.routes.len();
        self.winner = match self.winner_index() {
            Some(w) if w == i => NO_WINNER,
            // `swap_remove` moved the last candidate into `i`.
            Some(w) if w == last => index(i),
            Some(w) => index(w),
            None => NO_WINNER,
        };
        // Back inline once one candidate is left.
        self.routes.shrink_to_fit();
        Some(removed.record)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// Whether the routes are held inline, with no allocation of their own.
    #[cfg(test)]
    pub(crate) fn inline(&self) -> bool {
        !self.routes.spilled()
    }
}

impl Default for Candidates {
    fn default() -> Self {
        Self {
            routes: SmallVec::new(),
            winner: NO_WINNER,
        }
    }
}

/// A candidate index as stored. A prefix has at most one candidate per peer,
/// so it fits, below [`NO_WINNER`].
fn index(i: usize) -> u32 {
    u32::try_from(i)
        .ok()
        .filter(|&i| i != NO_WINNER)
        .expect("fewer than 2^32 - 1 candidates for one prefix")
}

/// Per-peer win counts and the prefixes with a winner, in order.
#[derive(Clone)]
pub(crate) struct BestTable<A: IpAddress> {
    /// Number of prefixes each peer currently wins. A peer that wins nothing
    /// has no entry (counts never sit at zero), so the map is bounded by the
    /// number of peers, not by table size.
    wins: AHashMap<PeerIdx, usize>,
    /// The prefixes with a winner, in ascending order: what a resumable walk
    /// steps through ([`after`](Self::after)).
    order: BTreeSet<CanonicalNlri<A>>,
}

impl<A: IpAddress> BestTable<A> {
    pub(crate) fn new() -> Self {
        Self {
            wins: AHashMap::new(),
            order: BTreeSet::new(),
        }
    }

    /// Makes the candidate at index `winner` the winner of `key` (`None`
    /// clears it), keeping the per-peer counts and the order in step. The
    /// single mutation point of a winner.
    ///
    /// `previous` is the winner the caller read from `entry` before changing
    /// its candidates (every `LocRib` mutation already reads it, to classify
    /// the transition): it may have been removed since.
    pub(crate) fn set(
        &mut self,
        key: CanonicalNlri<A>,
        entry: &mut Candidates,
        previous: Option<PeerIdx>,
        winner: Option<usize>,
    ) {
        entry.winner = winner.map_or(NO_WINNER, index);
        let next = entry.winner();
        if previous == next {
            return;
        }
        if let Some(old) = previous {
            self.decrement(old);
        }
        if let Some(new) = next {
            *self.wins.entry(new).or_insert(0) += 1;
            if previous.is_none() {
                self.order.insert(key);
            }
        } else {
            self.order.remove(&key);
        }
    }

    fn decrement(&mut self, peer: PeerIdx) {
        if let Some(count) = self.wins.get_mut(&peer) {
            *count -= 1;
            if *count == 0 {
                self.wins.remove(&peer);
            }
        }
    }

    /// Number of prefixes for which `peer` is the winner. O(1).
    pub(crate) fn win_count(&self, peer: PeerIdx) -> usize {
        self.wins.get(&peer).copied().unwrap_or(0)
    }

    /// The number of prefixes with a winner. O(1).
    pub(crate) fn len(&self) -> usize {
        self.order.len()
    }

    /// The prefixes with a winner that sort after `after` (all of them if
    /// `None`), in ascending order. O(log n) to start.
    pub(crate) fn after(
        &self,
        after: Option<CanonicalNlri<A>>,
    ) -> impl Iterator<Item = CanonicalNlri<A>> + '_ {
        let start = after.map_or(Bound::Unbounded, Bound::Excluded);
        self.order.range((start, Bound::Unbounded)).copied()
    }

    /// The prefix with a winner that sorts last.
    pub(crate) fn last(&self) -> Option<CanonicalNlri<A>> {
        self.order.last().copied()
    }

    /// `true` when the incremental counts equal a full recount of the
    /// winners in `candidates`, and the ordered prefixes are exactly those
    /// with a winner. O(table).
    ///
    /// Exists to prove the incremental state correct; production code reads
    /// [`win_count`](Self::win_count).
    pub(crate) fn consistent_with(
        &self,
        candidates: &crate::growing::GrowingMap<CanonicalNlri<A>, Candidates>,
    ) -> bool {
        let mut counts = AHashMap::new();
        let mut with_winner = 0;
        for (key, entry) in candidates.iter() {
            if let Some(peer) = entry.winner() {
                *counts.entry(peer).or_insert(0) += 1;
                with_winner += 1;
                if !self.order.contains(key) {
                    return false;
                }
            }
        }
        counts == self.wins && with_winner == self.order.len()
    }
}

// ADR-105: the inline candidate keeps the map bucket the size it was with a
// `Vec` and an `Option<u32>` winner. The sizes are those of 64-bit pointers;
// with 32-bit ones both are smaller.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<Candidates>() == 32);
    assert!(std::mem::size_of::<Candidate>() == 16);
};

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use ironbgp_types::{AsPath, Nlri, Origin};

    use super::*;
    use crate::RouteBuilder;

    fn peer(n: u8) -> PeerIdx {
        PeerIdx::from_raw(u32::from(n))
    }

    fn route() -> SharedRoute<Ipv4Addr> {
        let nlri: Nlri<Ipv4Addr> = "192.0.2.0/24".parse().unwrap();
        SharedRoute::from(RouteBuilder::new(nlri, Origin::Igp, AsPath::new()).build())
    }

    fn key() -> CanonicalNlri<Ipv4Addr> {
        CanonicalNlri::new("192.0.2.0/24".parse().unwrap())
    }

    fn entry(peers: &[u8]) -> Candidates {
        let mut entry = Candidates::default();
        for &p in peers {
            assert!(entry.upsert(peer(p), route()).is_none());
        }
        entry
    }

    /// Removing a candidate moves the last one into its slot: a winner that
    /// was last must still name the same peer afterwards.
    #[test]
    fn removing_another_candidate_keeps_the_winner_when_it_moves() {
        let mut table = BestTable::new();
        let mut e = entry(&[1, 2, 3]);
        table.set(key(), &mut e, None, Some(2));
        assert_eq!(e.winner(), Some(peer(3)));

        e.remove(peer(1)).unwrap();
        assert_eq!(e.winner(), Some(peer(3)), "the winner moved into slot 0");
        e.remove(peer(2)).unwrap();
        assert_eq!(e.winner(), Some(peer(3)), "a candidate after it left");
        assert!(table.consistent_with(&std::iter::once((key(), e)).collect()));
    }

    /// Removing the winner leaves none, and the next `set` with the winner
    /// read before moves its count.
    #[test]
    fn removing_the_winner_leaves_none_until_set() {
        let mut table = BestTable::new();
        let mut e = entry(&[1, 2]);
        table.set(key(), &mut e, None, Some(0));
        assert_eq!(table.win_count(peer(1)), 1);

        e.remove(peer(1)).unwrap();
        assert_eq!(e.winner(), None);
        table.set(key(), &mut e, Some(peer(1)), Some(0));
        assert_eq!(e.winner(), Some(peer(2)));
        assert_eq!(table.win_count(peer(1)), 0);
        assert_eq!(table.win_count(peer(2)), 1);
        assert_eq!(table.len(), 1);
        assert!(table.consistent_with(&std::iter::once((key(), e)).collect()));
    }

    /// Removing a candidate that is neither the winner nor last leaves the
    /// index alone; removing an absent peer changes nothing.
    #[test]
    fn removing_a_middle_candidate_keeps_an_earlier_winner() {
        let mut table = BestTable::new();
        let mut e = entry(&[1, 2, 3]);
        table.set(key(), &mut e, None, Some(0));
        e.remove(peer(2)).unwrap();
        assert_eq!(e.winner(), Some(peer(1)));
        assert!(e.remove(peer(9)).is_none());
        assert_eq!(e.winner(), Some(peer(1)));
    }

    /// Negative control for the audit: a winner written behind `set`'s back
    /// is caught.
    #[test]
    fn consistent_with_catches_a_winner_set_outside_set() {
        let mut table = BestTable::new();
        let mut e = entry(&[1, 2]);
        table.set(key(), &mut e, None, Some(0));
        e.winner = 1;
        assert!(!table.consistent_with(&std::iter::once((key(), e)).collect()));
    }
}
