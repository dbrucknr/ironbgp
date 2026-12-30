//! [`PeerSlots`]: the Loc-RIB's compact peer index.
//!
//! Every Loc-RIB candidate names the peer it came from. A [`PeerId`] is the
//! peer's address, 17 bytes, which made each `(peer, route)` candidate 32
//! bytes after padding; a [`PeerIdx`] is 4, and makes it 16 (ADR-105). The
//! slots map an index to its peer and back, and count the candidates that
//! name each index: that count is the Loc-RIB's per-peer candidate count,
//! kept here instead of in a map of its own.
//!
//! # Reuse
//!
//! An index is given to a peer when the peer stores its first candidate and
//! taken back when its last candidate goes, never earlier. So an index is
//! only ever reused once no candidate refers to it: a candidate can never be
//! attributed to a peer other than the one that stored it, whatever order
//! peers come and go in (no ABA). Each slot also carries a generation, raised
//! each time it is taken back, which tests use to tell one tenant of a slot
//! from the next. [`PeerSlots::consistent_with`] checks the counts, mapping
//! and free list against a recount of the table: `LocRib::consistency`, run
//! by the daemon in a build with the `invariants` feature, with
//! `LocRib::consistency_slice` for a large table ([`crate::invariants`]).
//!
//! The number of slots is the most peers that have held candidates at once:
//! bounded by the configured peers (plus the local-origin peer), not by the
//! table or by churn.

use ahash::AHashMap;

use crate::peer::PeerId;

/// A peer's index in one Loc-RIB's [`PeerSlots`]. Meaningful only while that
/// peer holds a candidate there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct PeerIdx(u32);

impl PeerIdx {
    pub(crate) fn get(self) -> usize {
        self.0 as usize
    }

    /// An index by number, for tests of the tables that store them.
    #[cfg(test)]
    pub(crate) fn from_raw(n: u32) -> Self {
        Self(n)
    }
}

#[derive(Debug, Clone)]
struct Slot {
    peer: PeerId,
    /// Candidates naming this index. 0 exactly when the slot is free.
    held: usize,
    /// Raised each time the slot is freed.
    generation: u32,
}

/// Index ↔ peer, and candidates per index.
#[derive(Debug, Clone, Default)]
pub(crate) struct PeerSlots {
    slots: Vec<Slot>,
    by_peer: AHashMap<PeerId, PeerIdx>,
    /// Free slots, reused last-freed first.
    free: Vec<PeerIdx>,
}

impl PeerSlots {
    /// `peer`'s index, if it holds any candidate.
    pub(crate) fn find(&self, peer: PeerId) -> Option<PeerIdx> {
        self.by_peer.get(&peer).copied()
    }

    /// `peer`'s index, given a free slot if it holds no candidate yet. The
    /// caller must store a candidate under it and call
    /// [`add`](Self::add) before anything else frees slots.
    pub(crate) fn find_or_assign(&mut self, peer: PeerId) -> PeerIdx {
        if let Some(idx) = self.find(peer) {
            return idx;
        }
        let idx = if let Some(idx) = self.free.pop() {
            let slot = &mut self.slots[idx.get()];
            debug_assert_eq!(slot.held, 0, "a free slot names no candidate");
            slot.peer = peer;
            idx
        } else {
            let idx = PeerIdx(u32::try_from(self.slots.len()).expect("fewer than 2^32 peers"));
            self.slots.push(Slot {
                peer,
                held: 0,
                generation: 0,
            });
            idx
        };
        self.by_peer.insert(peer, idx);
        idx
    }

    /// The peer `idx` names. `idx` must be in use.
    pub(crate) fn peer(&self, idx: PeerIdx) -> PeerId {
        self.peer_ref(idx).to_owned()
    }

    /// [`peer`](Self::peer), by reference, for selection.
    pub(crate) fn peer_ref(&self, idx: PeerIdx) -> &PeerId {
        let slot = &self.slots[idx.get()];
        debug_assert!(slot.held > 0, "slot {idx:?} is free");
        &slot.peer
    }

    /// A candidate was stored under `idx`.
    pub(crate) fn add(&mut self, idx: PeerIdx) {
        self.slots[idx.get()].held += 1;
    }

    /// A candidate stored under `idx` was removed. Frees the slot with its
    /// last one.
    pub(crate) fn remove(&mut self, idx: PeerIdx) {
        let slot = &mut self.slots[idx.get()];
        debug_assert!(slot.held > 0, "slot {idx:?} has no candidate to remove");
        slot.held -= 1;
        if crate::mutants::active(crate::mutants::Mutant::PeerSlotFreedWhileHeld) {
            slot.held = 0;
        }
        if slot.held == 0 {
            slot.generation = slot.generation.wrapping_add(1);
            self.by_peer.remove(&slot.peer);
            self.free.push(idx);
        }
    }

    /// Candidates `peer` holds. O(1).
    pub(crate) fn held(&self, peer: PeerId) -> usize {
        self.find(peer).map_or(0, |idx| self.slots[idx.get()].held)
    }

    /// Candidates of every peer together. O(slots).
    pub(crate) fn candidates(&self) -> usize {
        self.slots.iter().map(|slot| slot.held).sum()
    }

    /// Slots in use: peers holding at least one candidate.
    pub(crate) fn in_use(&self) -> usize {
        self.by_peer.len()
    }

    /// Slots allocated, in use or free: the most peers that have held
    /// candidates at once.
    pub(crate) fn allocated(&self) -> usize {
        self.slots.len()
    }

    /// `idx`'s generation, for tests.
    #[cfg(test)]
    pub(crate) fn generation(&self, idx: PeerIdx) -> u32 {
        self.slots[idx.get()].generation
    }

    /// Whether `idx` names a slot in use, whose peer maps back to it, and
    /// the slots in use and free add up to those allocated: what one
    /// candidate's index must satisfy, checked without a recount. O(1).
    pub(crate) fn in_use_by_one_peer(&self, idx: PeerIdx) -> Result<(), String> {
        let Some(slot) = self.slots.get(idx.get()) else {
            return Err(format!("slot {idx:?} is not allocated"));
        };
        if slot.held == 0 {
            return Err(format!("a candidate names free slot {idx:?}"));
        }
        if self.by_peer.get(&slot.peer) != Some(&idx) {
            return Err(format!("slot {idx:?}'s peer does not map back to it"));
        }
        if self.by_peer.len() + self.free.len() != self.slots.len() {
            return Err("slots in use and free do not add up to those allocated".into());
        }
        Ok(())
    }

    /// Whether the slots agree with `recount`, the candidates naming each
    /// index counted from the table: every counted index is in use by one
    /// peer with exactly that count, every slot in use is counted, and free
    /// slots are exactly the others. O(slots).
    pub(crate) fn consistent_with(&self, recount: &AHashMap<PeerIdx, usize>) -> Result<(), String> {
        let mut free = vec![false; self.slots.len()];
        for idx in &self.free {
            if std::mem::replace(&mut free[idx.get()], true) {
                return Err(format!("slot {idx:?} is free twice"));
            }
        }
        for (i, slot) in self.slots.iter().enumerate() {
            let idx = PeerIdx(u32::try_from(i).expect("fewer than 2^32 peers"));
            let counted = recount.get(&idx).copied().unwrap_or(0);
            if counted != slot.held {
                return Err(format!(
                    "slot {i} ({}) holds {} by its count, {counted} in the table",
                    slot.peer, slot.held
                ));
            }
            let mapped = self.by_peer.get(&slot.peer) == Some(&idx);
            match (slot.held > 0, free[i], mapped) {
                (true, false, true) | (false, true, false) => {}
                (in_use, is_free, mapped) => {
                    return Err(format!(
                        "slot {i} ({}): {in_use} in use, {is_free} free, {mapped} mapped",
                        slot.peer
                    ));
                }
            }
        }
        if self.by_peer.len() + self.free.len() != self.slots.len() {
            return Err("a peer is mapped to a slot that does not name it".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;

    fn peer(n: u8) -> PeerId {
        PeerId::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, n)))
    }

    /// A peer keeps its index while it holds candidates; its last one gone,
    /// the index is free and the next new peer is given it, as a new
    /// generation, never while a candidate still names it.
    #[test]
    fn an_index_is_reused_only_once_no_candidate_names_it() {
        let mut slots = PeerSlots::default();
        let a = slots.find_or_assign(peer(1));
        slots.add(a);
        slots.add(a);
        let b = slots.find_or_assign(peer(2));
        slots.add(b);
        assert_ne!(a, b);
        assert_eq!(slots.find_or_assign(peer(1)), a, "held: same index");

        slots.remove(a);
        assert_eq!(slots.find(peer(1)), Some(a), "one candidate left");
        let c = slots.find_or_assign(peer(3));
        assert!(c != a && c != b, "a's slot is still in use");
        slots.add(c);

        let before = slots.generation(a);
        slots.remove(a);
        assert_eq!(slots.find(peer(1)), None);
        assert_eq!(slots.held(peer(1)), 0);
        let d = slots.find_or_assign(peer(4));
        assert_eq!(d, a, "the free slot is reused");
        assert_eq!(slots.generation(d), before + 1, "as a new tenant");
        slots.add(d);
        assert_eq!(slots.peer(d), peer(4));
        assert_eq!(slots.allocated(), 3);
        assert_eq!(slots.in_use(), 3);
    }

    #[test]
    fn the_consistency_check_catches_a_wrong_count() {
        let mut slots = PeerSlots::default();
        let a = slots.find_or_assign(peer(1));
        slots.add(a);
        let mut recount = AHashMap::new();
        recount.insert(a, 1);
        assert_eq!(slots.consistent_with(&recount), Ok(()));
        recount.insert(a, 2);
        assert!(slots.consistent_with(&recount).is_err());
        recount.clear();
        assert!(slots.consistent_with(&recount).is_err());
    }
}
