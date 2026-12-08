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
use std::sync::Arc;

use ahash::AHashMap;
use ipnetx::interfaces::IpAddress;

use crate::{canonical::CanonicalNlri, peer::PeerId, route::Route};

/// One prefix's candidate routes, one per peer, and which of them is
/// selected.
///
/// The winner is an index into the routes rather than a [`PeerId`]: four
/// bytes (in what was padding of the map's bucket) instead of eighteen.
/// Removing a candidate moves the last one into its place, and
/// [`remove`](Self::remove) moves the index with it.
#[derive(Clone)]
pub(crate) struct Candidates<A: IpAddress> {
    routes: Vec<(PeerId, Arc<Route<A>>)>,
    /// Index into `routes` of the selected candidate. Written only by
    /// [`BestTable::set`] and kept pointing at the same route by
    /// [`remove`](Self::remove).
    winner: Option<u32>,
}

impl<A: IpAddress> Candidates<A> {
    /// The candidates, in no particular order.
    pub(crate) fn routes(&self) -> &[(PeerId, Arc<Route<A>>)] {
        &self.routes
    }

    /// The peer whose candidate is selected.
    pub(crate) fn winner(&self) -> Option<PeerId> {
        self.selected().map(|(peer, _)| peer)
    }

    /// The selected candidate and its peer.
    pub(crate) fn selected(&self) -> Option<(PeerId, &Route<A>)> {
        self.winner.map(|i| {
            let (peer, route) = &self.routes[i as usize];
            (*peer, route.as_ref())
        })
    }

    /// `peer`'s candidate, if it has one.
    pub(crate) fn get(&self, peer: PeerId) -> Option<&Route<A>> {
        self.routes
            .iter()
            .find(|(p, _)| *p == peer)
            .map(|(_, r)| r.as_ref())
    }

    /// Stores `route` as `peer`'s candidate and returns the one it replaces.
    /// Leaves the winner's index on the same peer.
    pub(crate) fn upsert(&mut self, peer: PeerId, route: Arc<Route<A>>) -> Option<Arc<Route<A>>> {
        if let Some(slot) = self.routes.iter_mut().find(|(p, _)| *p == peer) {
            Some(std::mem::replace(&mut slot.1, route))
        } else {
            // A first `push` would reserve room for four; most prefixes have
            // one candidate.
            self.routes.reserve_exact(1);
            self.routes.push((peer, route));
            None
        }
    }

    /// Removes `peer`'s candidate, if it has one. If it was the winner, the
    /// prefix is left with none until the caller re-runs selection and
    /// calls [`BestTable::set`] with the winner it read before.
    pub(crate) fn remove(&mut self, peer: PeerId) -> Option<Arc<Route<A>>> {
        let i = self.routes.iter().position(|(p, _)| *p == peer)?;
        let (_, route) = self.routes.swap_remove(i);
        let last = self.routes.len();
        self.winner = match self.winner.map(|w| w as usize) {
            Some(w) if w == i => None,
            // `swap_remove` moved the last candidate into `i`.
            Some(w) if w == last => Some(index(i)),
            other => other.map(index),
        };
        self.routes.shrink_to_fit();
        Some(route)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }
}

impl<A: IpAddress> Default for Candidates<A> {
    fn default() -> Self {
        Self {
            routes: Vec::new(),
            winner: None,
        }
    }
}

/// A candidate index as stored. A prefix has at most one candidate per peer,
/// so it fits.
fn index(i: usize) -> u32 {
    u32::try_from(i).expect("fewer than 2^32 candidates for one prefix")
}

/// Per-peer win counts and the prefixes with a winner, in order.
#[derive(Clone)]
pub(crate) struct BestTable<A: IpAddress> {
    /// Number of prefixes each peer currently wins. A peer that wins nothing
    /// has no entry (counts never sit at zero), so the map is bounded by the
    /// number of peers, not by table size.
    wins: AHashMap<PeerId, usize>,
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
        entry: &mut Candidates<A>,
        previous: Option<PeerId>,
        winner: Option<usize>,
    ) {
        entry.winner = winner.map(index);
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

    fn decrement(&mut self, peer: PeerId) {
        if let Some(count) = self.wins.get_mut(&peer) {
            *count -= 1;
            if *count == 0 {
                self.wins.remove(&peer);
            }
        }
    }

    /// Number of prefixes for which `peer` is the winner. O(1).
    pub(crate) fn win_count(&self, peer: PeerId) -> usize {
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
        candidates: &crate::growing::GrowingMap<CanonicalNlri<A>, Candidates<A>>,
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

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use pathvector_types::{AsPath, Nlri, Origin};

    use super::*;
    use crate::RouteBuilder;

    fn peer(n: u8) -> PeerId {
        PeerId::new(std::net::IpAddr::V4(Ipv4Addr::new(10, 0, 0, n)))
    }

    fn route() -> Arc<Route<Ipv4Addr>> {
        let nlri: Nlri<Ipv4Addr> = "192.0.2.0/24".parse().unwrap();
        Arc::new(RouteBuilder::new(nlri, Origin::Igp, AsPath::new()).build())
    }

    fn key() -> CanonicalNlri<Ipv4Addr> {
        CanonicalNlri::new("192.0.2.0/24".parse().unwrap())
    }

    fn entry(peers: &[u8]) -> Candidates<Ipv4Addr> {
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
        e.winner = Some(1);
        assert!(!table.consistent_with(&std::iter::once((key(), e)).collect()));
    }
}
