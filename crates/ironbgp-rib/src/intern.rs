//! [`RareAttrsInterner`]: one allocation per distinct [`RareAttrs`] value.
//!
//! Routes already share a [`RareAttrs`] when they come from one UPDATE, and the
//! Adj-RIB-In, Loc-RIB and Adj-RIB-Out copies of a route share it too. Routes
//! built one by one, such as locally originated routes, each get their own,
//! even when every one of them carries the same attributes: about 200 bytes
//! per route. The interner gives every route with an equal value the same
//! `Arc` (ADR-025).
//!
//! Sharing changes storage only. Two values are merged only when they are
//! equal in every field ([`RareAttrs`]'s derived `Eq` and `Hash` cover all of
//! them), and a route that changes its attributes copies them first
//! ([`Route::rare_mut`](crate::Route::rare_mut) is copy-on-write).

use std::sync::Arc;

use ahash::AHashSet;

use crate::RareAttrs;

/// Below this many entries, [`RareAttrsInterner::maybe_sweep`] sweeps whenever
/// anything was interned or released since the last sweep: cheap, and it frees
/// an unused set at the end of the batch that released it.
const ALWAYS_SWEEP_BELOW: usize = 1024;

/// Hands out one shared `Arc<RareAttrs>` per distinct value.
///
/// # Eviction
///
/// The interner holds a strong reference to each value. An entry is unused
/// once that reference is the only one left, and a sweep frees it. The caller
/// reports work through [`intern`](Self::intern), called for every route it
/// stores, with or without rare attributes, and [`released`](Self::released),
/// for every route it drops, and calls [`maybe_sweep`](Self::maybe_sweep)
/// after each batch. A sweep runs when fewer than 1,024 entries are held, or
/// once the operations since the last sweep reach the number of entries it
/// left. So:
///
/// - after each batch the interner holds fewer than 1,024 entries or fewer
///   than twice the entries the last sweep kept (and a sweep keeps only sets
///   in use), so it cannot grow without bound under churn; during a batch it
///   can also hold that batch's new sets;
/// - each sweep costs O(entries) and follows at least as many operations, so
///   the cost per route stays O(1) amortized;
/// - releasing every route that uses a set, in batches totalling at least as
///   many routes as the interner then holds, frees it by the end of the batch.
///
/// An entry whose routes are gone but that some other table still references
/// (a reader's snapshot, an Adj-RIB-Out not yet updated) is not unused, and a
/// later sweep frees it.
#[derive(Debug, Default)]
pub struct RareAttrsInterner {
    entries: AHashSet<Arc<RareAttrs>>,
    /// Interned or released routes since the last sweep.
    ops_since_sweep: usize,
    /// Entries the last sweep kept.
    kept_by_last_sweep: usize,
}

impl RareAttrsInterner {
    /// An empty interner.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The shared allocation equal to `rare`, or `rare` itself, now shared,
    /// when no equal value is held. `None` (a route with no rare attribute)
    /// stays `None`.
    ///
    /// Every call counts toward the next sweep, `None` included: the route
    /// may replace one whose set it no longer uses.
    pub fn intern(&mut self, rare: Option<Arc<RareAttrs>>) -> Option<Arc<RareAttrs>> {
        self.ops_since_sweep = self.ops_since_sweep.saturating_add(1);
        let rare = rare?;
        if let Some(shared) = self.entries.get(&*rare) {
            return Some(Arc::clone(shared));
        }
        self.entries.insert(Arc::clone(&rare));
        Some(rare)
    }

    /// Records that `routes` routes stopped using whatever set they held:
    /// they were withdrawn. A route replaced through [`intern`](Self::intern),
    /// with or without rare attributes, needs no separate report.
    pub fn released(&mut self, routes: usize) {
        self.ops_since_sweep = self.ops_since_sweep.saturating_add(routes);
    }

    /// Sweeps if the policy in the type's documentation calls for it. Returns
    /// whether it swept.
    pub fn maybe_sweep(&mut self) -> bool {
        let due = self.ops_since_sweep > 0
            && (self.entries.len() < ALWAYS_SWEEP_BELOW
                || self.ops_since_sweep >= self.kept_by_last_sweep);
        if due {
            self.sweep();
        }
        due
    }

    /// Frees every entry that only the interner references, and the table
    /// space a large release leaves unused.
    pub fn sweep(&mut self) {
        self.entries.retain(|shared| Arc::strong_count(shared) > 1);
        let kept = self.entries.len();
        if self.entries.capacity() > 4 * kept.max(ALWAYS_SWEEP_BELOW) {
            self.entries.shrink_to(2 * kept);
        }
        self.ops_since_sweep = 0;
        self.kept_by_last_sweep = kept;
    }

    /// Distinct values held, including any no longer used that the next sweep
    /// will free.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no value is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use ironbgp_types::{
        Aggregator, Asn, Community, ExtendedCommunity, LargeCommunity, UnknownAttribute,
    };

    use super::*;

    fn with_community(c: u32) -> Option<Arc<RareAttrs>> {
        RareAttrs {
            communities: vec![Community::from(c)],
            ..RareAttrs::default()
        }
        .into_shared()
    }

    #[test]
    fn equal_values_share_one_allocation() {
        let mut interner = RareAttrsInterner::new();
        let a = interner.intern(with_community(1)).unwrap();
        let b = interner.intern(with_community(1)).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(interner.len(), 1);
        assert!(!interner.is_empty());
    }

    #[test]
    fn none_is_not_interned() {
        let mut interner = RareAttrsInterner::new();
        assert!(interner.intern(None).is_none());
        assert!(interner.is_empty());
    }

    /// One variant per `RareAttrs` field, each differing from the base in that
    /// field alone. Any two must stay distinct: merging them would send or
    /// apply one route's attributes to another. A field added to `RareAttrs`
    /// without a variant here fails to compile the exhaustive pattern below.
    #[test]
    fn values_differing_in_any_one_field_are_never_merged() {
        let base = RareAttrs {
            communities: vec![Community::from(1), Community::from(2)],
            ..RareAttrs::default()
        };
        let RareAttrs {
            communities: _,
            large_communities: _,
            extended_communities: _,
            cluster_list: _,
            atomic_aggregate: _,
            aggregator: _,
            originator_id: _,
            otc: _,
            unknown: _,
            next_hop_required: _,
        } = &base;
        let variants = [
            base.clone(),
            RareAttrs {
                // Same members, other order: a different attribute on the wire.
                communities: vec![Community::from(2), Community::from(1)],
                ..base.clone()
            },
            RareAttrs {
                large_communities: vec![LargeCommunity {
                    global_administrator: 1,
                    local_data_1: 2,
                    local_data_2: 3,
                }]
                .into(),
                ..base.clone()
            },
            RareAttrs {
                extended_communities: vec![ExtendedCommunity::from_bytes([0, 2, 0, 1, 0, 0, 0, 7])],
                ..base.clone()
            },
            RareAttrs {
                cluster_list: vec![1],
                ..base.clone()
            },
            RareAttrs {
                atomic_aggregate: true,
                ..base.clone()
            },
            RareAttrs {
                aggregator: Some(Aggregator {
                    asn: Asn::new(65001),
                    ip: "192.0.2.1".parse().unwrap(),
                }),
                ..base.clone()
            },
            RareAttrs {
                originator_id: Some("192.0.2.2".parse().unwrap()),
                ..base.clone()
            },
            RareAttrs {
                otc: Some(Asn::new(65001)),
                ..base.clone()
            },
            RareAttrs {
                unknown: vec![UnknownAttribute::new(200, vec![1])],
                ..base.clone()
            },
            RareAttrs {
                unknown: vec![UnknownAttribute::new(200, vec![2])],
                ..base.clone()
            },
            RareAttrs {
                next_hop_required: true,
                ..base.clone()
            },
        ];
        let mut interner = RareAttrsInterner::new();
        let shared: Vec<_> = variants
            .iter()
            .map(|v| interner.intern(Some(Arc::new(v.clone()))).unwrap())
            .collect();
        assert_eq!(interner.len(), variants.len());
        for (i, a) in shared.iter().enumerate() {
            assert_eq!(**a, variants[i], "variant {i} kept its own value");
            for (j, b) in shared.iter().enumerate().skip(i + 1) {
                assert!(!Arc::ptr_eq(a, b), "variants {i} and {j} were merged");
            }
        }
        // And an equal value still finds each one.
        for (i, v) in variants.iter().enumerate() {
            let again = interner.intern(Some(Arc::new(v.clone()))).unwrap();
            assert!(Arc::ptr_eq(&again, &shared[i]), "variant {i}");
        }
    }

    #[test]
    fn a_sweep_frees_only_unused_entries() {
        let mut interner = RareAttrsInterner::new();
        let kept = interner.intern(with_community(1));
        drop(interner.intern(with_community(2)));
        assert_eq!(interner.len(), 2);
        interner.sweep();
        assert_eq!(interner.len(), 1);
        let again = interner.intern(with_community(1));
        assert!(Arc::ptr_eq(kept.as_ref().unwrap(), again.as_ref().unwrap()));
    }

    #[test]
    fn small_interners_sweep_after_every_batch_with_work() {
        let mut interner = RareAttrsInterner::new();
        assert!(!interner.maybe_sweep(), "nothing happened");
        let held = interner.intern(with_community(1));
        drop(held);
        interner.released(1);
        assert!(interner.maybe_sweep());
        assert!(interner.is_empty());
    }

    /// A route replaced by one with no rare attribute (`None`) also stops
    /// using its set, and must count toward the next sweep.
    #[test]
    fn a_replacement_without_rare_attributes_counts_toward_the_sweep() {
        let mut interner = RareAttrsInterner::new();
        drop(interner.intern(with_community(1)));
        interner.sweep();
        assert_eq!(interner.len(), 0, "precondition: swept");
        let held = interner.intern(with_community(2));
        interner.maybe_sweep();
        drop(held);
        assert!(interner.intern(None).is_none());
        assert!(
            interner.maybe_sweep(),
            "the replacement is work since the sweep"
        );
        assert!(interner.is_empty());
    }

    /// `n` distinct sets, interned and held by the returned routes, then swept,
    /// so the interner has just kept `n` entries.
    fn holding(interner: &mut RareAttrsInterner, n: u32) -> Vec<Option<Arc<RareAttrs>>> {
        let held: Vec<_> = (0..n).map(|c| interner.intern(with_community(c))).collect();
        interner.sweep();
        assert_eq!(interner.len(), usize::try_from(n).unwrap());
        held
    }

    /// The type's policy: "A sweep runs when fewer than 1,024 entries are
    /// held, or once the operations since the last sweep reach the number of
    /// entries it left." One operation since a sweep that kept 1,023 entries
    /// is due; one since a sweep that kept 1,024 is not, and the 1,024th is.
    #[test]
    fn a_sweep_is_due_below_1024_entries_or_after_as_many_operations_as_kept() {
        let mut below = RareAttrsInterner::new();
        let held_below = holding(&mut below, 1_023);
        below.intern(held_below[0].clone());
        assert!(below.maybe_sweep(), "1,023 entries: any work is due");

        let mut at = RareAttrsInterner::new();
        let held_at = holding(&mut at, 1_024);
        at.intern(held_at[0].clone());
        assert!(!at.maybe_sweep(), "1,024 entries, 1 operation: not due");
        for h in &held_at[1..1_023] {
            at.intern(h.clone());
        }
        assert!(!at.maybe_sweep(), "1,023 operations: not due");
        at.released(1);
        assert!(at.maybe_sweep(), "1,024 operations: due");
    }

    /// `sweep` frees "the table space a large release leaves unused": once
    /// 20,000 sets are released, the table no longer holds room for them.
    #[test]
    fn a_sweep_after_a_large_release_gives_back_the_table_space() {
        let mut interner = RareAttrsInterner::new();
        let held = holding(&mut interner, 20_000);
        let before = interner.entries.capacity();
        assert!(before >= 20_000);
        drop(held);
        interner.released(20_000);
        assert!(interner.maybe_sweep());
        assert!(interner.is_empty());
        assert!(
            interner.entries.capacity() < before / 4,
            "{} of {before} slots kept for no entries",
            interner.entries.capacity()
        );
    }

    /// Churn through many more distinct sets than are ever live at once: the
    /// interner stays within its bound, and is empty once every route is gone.
    #[test]
    fn churn_through_distinct_sets_stays_bounded_and_ends_empty() {
        const LIVE: usize = 5_000;
        const ROUNDS: u32 = 40;
        let mut interner = RareAttrsInterner::new();
        let mut routes: Vec<Option<Arc<RareAttrs>>> = Vec::new();
        let mut peak = 0;
        for round in 0..ROUNDS {
            // Withdraw the previous round's routes in batches of 500 ...
            while !routes.is_empty() {
                let n = routes.len().min(500);
                routes.drain(..n);
                interner.released(n);
                interner.maybe_sweep();
                peak = peak.max(interner.len());
            }
            // ... and originate LIVE new, distinct sets, also in batches.
            for batch in 0..(LIVE / 500) {
                for i in 0..500 {
                    let c = round * 1_000_000 + u32::try_from(batch * 500 + i).unwrap();
                    routes.push(interner.intern(with_community(c)));
                }
                interner.maybe_sweep();
                peak = peak.max(interner.len());
            }
        }
        assert!(
            peak < 2 * LIVE + ALWAYS_SWEEP_BELOW,
            "peak {peak} entries for {LIVE} live sets"
        );
        let n = routes.len();
        routes.clear();
        interner.released(n);
        interner.maybe_sweep();
        assert!(interner.is_empty(), "{} entries left", interner.len());
    }
}
