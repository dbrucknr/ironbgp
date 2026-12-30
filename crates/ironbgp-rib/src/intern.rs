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
//! ([`RouteAttrs::rare_mut`](crate::RouteAttrs::rare_mut) is copy-on-write).

use std::{
    collections::HashSet,
    hash::BuildHasher,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::RareAttrs;

/// Below this many entries, [`RareAttrsInterner::maybe_sweep`] sweeps whenever
/// anything was interned or released since the last sweep: cheap, and it frees
/// an unused set at the end of the batch that released it.
const ALWAYS_SWEEP_BELOW: usize = 1024;

/// The table is split by hash into this many shards, so that a settle can
/// sweep a bounded part of it per tick.
const SHARDS: usize = 64;

/// Shards one [`RareAttrsInterner::settle`] sweeps: an eighth of the table
/// per tick, so a settle holds the write lock for an eighth of a full sweep.
const SHARDS_PER_SETTLE: usize = 8;

/// Settles in one pass over the table: the ticks a settle takes, after the
/// first quiet one, to have swept every shard.
pub const SETTLE_TICKS: u64 = (SHARDS / SHARDS_PER_SETTLE) as u64;

/// The most quiet ticks between the settles of an interner that still
/// holds entries ([`RareAttrsInterner::settle_due`]): at the daemon's
/// heartbeat, about a minute.
pub const SETTLE_RETRY_MAX: u64 = 64;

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
/// later sweep frees it: the next one due by count, or a
/// [`settle`](Self::settle), which a periodic caller makes once work stops
/// ([`settle_due`](Self::settle_due)), and again, less and less often (at
/// most every [`SETTLE_RETRY_MAX`] ticks), while it still holds entries. So
/// once routes stop changing and those tables let go, however much later,
/// the interner holds only sets in use within that many ticks, plus the
/// [`SETTLE_TICKS`] a pass takes. A settle sweeps one eighth of the table
/// (its shards, split by hash), so no tick holds the caller's lock for a
/// whole sweep.
///
/// # Scope
///
/// The daemon keeps one for originated routes and one for received routes,
/// each shared by every peer and both families. `S` is the table's hasher;
/// tests give it one that sends every value to one bucket, to show that
/// values with equal hashes are still told apart by `Eq`.
#[derive(Debug)]
pub struct RareAttrsInterner<S = ahash::RandomState> {
    /// The values, in [`SHARDS`] tables by `shard_hasher`.
    entries: Vec<HashSet<Arc<RareAttrs>, S>>,
    shard_hasher: S,
    /// Entries in all shards.
    len: usize,
    /// The next shard a settle sweeps.
    cursor: usize,
    /// Shards the current settle pass has still to sweep; 0 between passes.
    pass_left: usize,
    /// Whether the current pass started from a retry, not from work.
    pass_is_retry: bool,
    /// Entries the current pass has freed.
    pass_freed: usize,
    /// Entries visited by sweeps and settles ever, for tests of their cost.
    visited: u64,
    /// Interned or released routes since the last sweep.
    ops_since_sweep: usize,
    /// Entries the last sweep kept.
    kept_by_last_sweep: usize,
    /// Interned or released routes ever, for [`settle_due`](Self::settle_due).
    ops_total: u64,
    /// `ops_total` at the last [`settle`](Self::settle).
    settled_at: u64,
    /// `ops_total` as the last [`settle_due`](Self::settle_due) saw it.
    seen_by_tick: AtomicU64,
    /// Quiet ticks left before a settled interner settles again.
    retry_in: AtomicU64,
    /// Quiet ticks between those retries: 1 after work or a retry that
    /// freed something, doubled by one that freed nothing, up to
    /// [`SETTLE_RETRY_MAX`].
    retry_every: u64,
}

impl RareAttrsInterner {
    /// An empty interner.
    #[must_use]
    pub fn new() -> Self {
        Self::with_hasher()
    }
}

impl<S: BuildHasher + Default> Default for RareAttrsInterner<S> {
    fn default() -> Self {
        Self::with_hasher()
    }
}

impl<S: BuildHasher + Default> RareAttrsInterner<S> {
    /// An empty interner with hasher `S`.
    #[must_use]
    pub fn with_hasher() -> Self {
        Self {
            entries: (0..SHARDS)
                .map(|_| HashSet::with_hasher(S::default()))
                .collect(),
            shard_hasher: S::default(),
            len: 0,
            cursor: 0,
            pass_left: 0,
            pass_is_retry: false,
            pass_freed: 0,
            visited: 0,
            ops_since_sweep: 0,
            kept_by_last_sweep: 0,
            ops_total: 0,
            settled_at: 0,
            seen_by_tick: AtomicU64::new(0),
            retry_in: AtomicU64::new(1),
            retry_every: 1,
        }
    }

    /// The shared allocation equal to `rare`, or `rare` itself, now shared,
    /// when no equal value is held. `None` (a route with no rare attribute)
    /// stays `None`.
    ///
    /// Every call counts toward the next sweep, `None` included: the route
    /// may replace one whose set it no longer uses.
    pub fn intern(&mut self, rare: Option<Arc<RareAttrs>>) -> Option<Arc<RareAttrs>> {
        self.ops_since_sweep = self.ops_since_sweep.saturating_add(1);
        self.ops_total = self.ops_total.wrapping_add(1);
        let rare = rare?;
        let shard = &mut self.entries[shard_of(&self.shard_hasher, &rare)];
        if let Some(shared) = shard.get(&*rare) {
            return Some(Arc::clone(shared));
        }
        shard.insert(Arc::clone(&rare));
        self.len += 1;
        Some(rare)
    }

    /// Records that `routes` routes stopped using whatever set they held:
    /// they were withdrawn. A route replaced through [`intern`](Self::intern),
    /// with or without rare attributes, needs no separate report.
    pub fn released(&mut self, routes: usize) {
        self.ops_since_sweep = self.ops_since_sweep.saturating_add(routes);
        self.ops_total = self
            .ops_total
            .wrapping_add(u64::try_from(routes).unwrap_or(u64::MAX));
    }

    /// For a periodic tick (the daemon's heartbeat): whether a
    /// [`settle`](Self::settle) is due. It is due once there has been work
    /// since the last settle and none since the previous call, so once per
    /// quiet spell after activity, never while routes keep coming.
    ///
    /// A sweep made right after a batch can find a set still in use by a
    /// table that lets go of it a little later (an Adj-RIB-Out updated when
    /// its peer is sent the change, a table dropped off the lock), and the
    /// next sweep due by operation count may then be far off. A settle a
    /// tick after the work stops frees those sets. A table can hold on longer
    /// (an Adj-RIB-Out whose peer is not reading), and its letting go is not
    /// work the interner sees, so while it holds entries a settled interner
    /// settles again on quiet ticks: after 1, then after twice as many each
    /// time a retry frees nothing, up to [`SETTLE_RETRY_MAX`]. Each settle
    /// sweeps an eighth of the table, so a pass, once due, is due on each
    /// quiet tick until it has swept every shard ([`SETTLE_TICKS`]). Takes
    /// `&self`, so it can be asked under a read lock.
    pub fn settle_due(&self) -> bool {
        let now = self.ops_total;
        let before = self.seen_by_tick.swap(now, Ordering::Relaxed);
        if before != now {
            return false;
        }
        if now != self.settled_at || self.pass_left > 0 {
            return true;
        }
        if self.len == 0 {
            return false;
        }
        let left = self.retry_in.load(Ordering::Relaxed);
        if left <= 1 {
            return true;
        }
        self.retry_in.store(left - 1, Ordering::Relaxed);
        false
    }

    /// Sweeps the next eighth of the table, starting a pass over all of it
    /// if work has been done since the last began, or if none is under way
    /// (a retry). At the end of a pass, sets when the next retry is due.
    pub fn settle(&mut self) {
        if self.settled_at != self.ops_total {
            self.settled_at = self.ops_total;
            self.pass_left = SHARDS;
            self.pass_is_retry = false;
            self.pass_freed = 0;
        } else if self.pass_left == 0 {
            self.pass_left = SHARDS;
            self.pass_is_retry = true;
            self.pass_freed = 0;
        }
        for _ in 0..SHARDS_PER_SETTLE.min(self.pass_left) {
            self.pass_freed += self.sweep_shard(self.cursor);
            self.cursor = (self.cursor + 1) % SHARDS;
            self.pass_left -= 1;
        }
        if self.pass_left == 0 {
            self.retry_every = if self.pass_is_retry && self.pass_freed == 0 {
                (self.retry_every * 2).min(SETTLE_RETRY_MAX)
            } else {
                1
            };
            self.retry_in.store(self.retry_every, Ordering::Relaxed);
        }
    }

    /// Sweeps if the policy in the type's documentation calls for it. Returns
    /// whether it swept.
    pub fn maybe_sweep(&mut self) -> bool {
        let due = self.ops_since_sweep > 0
            && (self.len < ALWAYS_SWEEP_BELOW || self.ops_since_sweep >= self.kept_by_last_sweep);
        if due {
            self.sweep();
        }
        due
    }

    /// Frees every entry that only the interner references, and the table
    /// space a large release leaves unused.
    pub fn sweep(&mut self) {
        for shard in 0..SHARDS {
            self.sweep_shard(shard);
        }
        self.ops_since_sweep = 0;
        self.kept_by_last_sweep = self.len;
    }

    /// Frees the unused entries of one shard, and returns how many.
    fn sweep_shard(&mut self, shard: usize) -> usize {
        let table = &mut self.entries[shard];
        let before = table.len();
        self.visited += before as u64;
        table.retain(|shared| Arc::strong_count(shared) > 1);
        let kept = table.len();
        if table.capacity() > 4 * kept.max(ALWAYS_SWEEP_BELOW / SHARDS) {
            table.shrink_to(2 * kept);
        }
        self.len -= before - kept;
        before - kept
    }

    /// Entries visited by sweeps and settles so far: their cost, for tests.
    #[cfg(test)]
    fn visited(&self) -> u64 {
        self.visited
    }

    /// Whether `rare` is the allocation this interner holds for its value:
    /// what every route that went through [`intern`](Self::intern), and is
    /// still stored, must point at. For consistency checks
    /// ([`invariants`](crate::invariants)).
    #[must_use]
    pub fn holds(&self, rare: &Arc<RareAttrs>) -> bool {
        self.entries[shard_of(&self.shard_hasher, rare)]
            .get(&**rare)
            .is_some_and(|held| Arc::ptr_eq(held, rare))
    }

    /// Distinct values held, including any no longer used that the next sweep
    /// will free.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no value is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// The shard `rare`'s value belongs in.
fn shard_of<S: BuildHasher>(hasher: &S, rare: &RareAttrs) -> usize {
    // The high bits: the shard's own table uses the low ones of its hash.
    (hasher.hash_one(rare) >> 58) as usize % SHARDS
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

    /// A hasher that gives every value the same hash, so every lookup lands
    /// in one bucket and only `Eq` can tell values apart.
    #[derive(Default, Clone)]
    struct OneBucket;
    struct ConstantHasher;
    impl std::hash::Hasher for ConstantHasher {
        fn finish(&self) -> u64 {
            7
        }
        fn write(&mut self, _: &[u8]) {}
    }
    impl BuildHasher for OneBucket {
        type Hasher = ConstantHasher;
        fn build_hasher(&self) -> ConstantHasher {
            ConstantHasher
        }
    }

    /// Values whose hashes collide are still distinct: each keeps its own
    /// allocation and value, and an equal value finds the right one.
    #[test]
    fn colliding_hashes_never_merge_unequal_values() {
        let mut interner = RareAttrsInterner::<OneBucket>::with_hasher();
        let shared: Vec<_> = (0..64)
            .map(|c| interner.intern(with_community(c)).unwrap())
            .collect();
        assert_eq!(interner.len(), 64);
        for (c, a) in (0..).zip(&shared) {
            assert_eq!(a.communities, vec![Community::from(c)]);
            let again = interner.intern(with_community(c)).unwrap();
            assert!(Arc::ptr_eq(&again, a), "community {c}");
        }
        drop(shared);
        interner.sweep();
        assert!(interner.is_empty());
    }

    /// Changing one holder's copy, as `Route::rare_mut` and policy actions do
    /// (`Arc::make_mut`), copies it first: the interned value, and every
    /// other holder, keep the old one, and a later intern of the old value
    /// still finds it unchanged.
    #[test]
    fn changing_one_holder_never_changes_the_interned_value() {
        let mut interner = RareAttrsInterner::new();
        let first = interner.intern(with_community(1)).unwrap();
        let mut second = interner.intern(with_community(1)).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        Arc::make_mut(&mut second)
            .communities
            .push(Community::from(2));
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(first.communities, vec![Community::from(1)]);
        let again = interner.intern(with_community(1)).unwrap();
        assert!(Arc::ptr_eq(&again, &first));
        assert_eq!(again.communities, vec![Community::from(1)]);
    }

    /// `holds` is true for the interned allocation only: an equal value in
    /// another allocation, or a value never interned, is not held.
    #[test]
    fn holds_only_the_interned_allocation() {
        let mut interner = RareAttrsInterner::new();
        let shared = interner.intern(with_community(1)).unwrap();
        assert!(interner.holds(&shared));
        assert!(
            !interner.holds(&with_community(1).unwrap()),
            "equal, not the same"
        );
        assert!(
            !interner.holds(&with_community(2).unwrap()),
            "never interned"
        );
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
            partial: _,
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
            RareAttrs {
                partial: ironbgp_types::PartialBits::COMMUNITIES,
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

    /// Quiet ticks, settling when due, until a settle is no longer due or
    /// `limit` ticks have passed. Returns the ticks on which it settled.
    fn ticks(interner: &mut RareAttrsInterner, limit: u64) -> Vec<u64> {
        let mut settled = Vec::new();
        for tick in 1..=limit {
            if interner.settle_due() {
                interner.settle();
                settled.push(tick);
            } else if !settled.is_empty() && interner.pass_left == 0 {
                break;
            }
        }
        settled
    }

    /// A set still held elsewhere when the batch's sweep runs is freed by
    /// the settle pass that starts a tick after work stops, not before: one
    /// tick with no work is needed, then [`SETTLE_TICKS`] settles each sweep
    /// an eighth of the table.
    #[test]
    fn a_settle_frees_sets_let_go_after_the_last_sweep() {
        let mut interner = RareAttrsInterner::new();
        let held = interner.intern(with_community(1));
        interner.released(1);
        assert!(interner.maybe_sweep());
        assert_eq!(interner.len(), 1, "still held at the sweep");
        drop(held);
        assert!(!interner.settle_due(), "work since the previous tick");
        let settled = ticks(&mut interner, 100);
        assert_eq!(settled, (1..=SETTLE_TICKS).collect::<Vec<_>>(), "one pass");
        assert!(interner.is_empty());
        assert!(
            !interner.settle_due(),
            "settled and empty: nothing to retry"
        );
        // Work again: due once more only after a quiet tick.
        drop(interner.intern(with_community(2)));
        assert!(!interner.settle_due());
        interner.released(1);
        assert!(!interner.settle_due(), "still working");
        assert_eq!(ticks(&mut interner, 100).len() as u64, SETTLE_TICKS);
        assert!(interner.is_empty());
    }

    /// Work during a pass restarts it: every shard is swept after the last
    /// work, not only those the pass had left.
    #[test]
    fn work_during_a_pass_restarts_it() {
        let mut interner = RareAttrsInterner::new();
        let held: Vec<_> = (0..512)
            .map(|c| interner.intern(with_community(c)))
            .collect();
        interner.sweep();
        assert!(!interner.settle_due(), "work since the previous tick");
        assert!(interner.settle_due());
        // One eighth of a pass, then work.
        interner.settle();
        assert!(interner.pass_left > 0);
        drop(held);
        interner.released(512);
        assert!(!interner.settle_due(), "work since the previous tick");
        let settled = ticks(&mut interner, 100);
        assert_eq!(settled.len() as u64, SETTLE_TICKS);
        assert!(interner.is_empty(), "{} left", interner.len());
    }

    /// No settle sweeps more than an eighth of the table, and a quiet tick
    /// that is not due sweeps nothing: what a heartbeat holds the lock for is
    /// bounded, however large the table.
    #[test]
    fn a_settle_sweeps_an_eighth_of_the_table_and_an_idle_tick_none() {
        let mut interner = RareAttrsInterner::new();
        let held: Vec<_> = (0..20_000)
            .map(|c| interner.intern(with_community(c)))
            .collect();
        interner.sweep();
        let mut most = 0;
        for _ in 0..300 {
            let before = interner.visited();
            if interner.settle_due() {
                interner.settle();
            }
            most = most.max(interner.visited() - before);
        }
        // Shards are filled by hash, so an eighth is an eighth on average.
        assert!(
            most > 0 && most < 20_000 / 6,
            "a settle visited {most} of 20,000"
        );
        // Retries are at most every SETTLE_RETRY_MAX ticks by now: a stretch
        // shorter than that, not due, visits nothing.
        let quiet_from = interner.visited();
        let mut due = 0;
        for _ in 0..SETTLE_RETRY_MAX - 1 {
            if interner.settle_due() {
                due += 1;
                interner.settle();
            }
        }
        assert!(due <= SETTLE_TICKS, "{due}");
        if due == 0 {
            assert_eq!(interner.visited(), quiet_from);
        }
        drop(held);
    }

    /// A set let go only after a settle pass, with no work in between (an
    /// Adj-RIB-Out whose peer was slow), is freed by a retry pass: passes
    /// start 1 quiet tick apart, then 2, 4 and so on while retries free
    /// nothing, never more than [`SETTLE_RETRY_MAX`] apart, and back to 1
    /// once one frees something.
    #[test]
    fn a_set_let_go_after_the_settle_is_freed_by_a_retry() {
        let mut interner = RareAttrsInterner::new();
        let kept = interner.intern(with_community(1));
        let late = interner.intern(with_community(2));
        assert!(!interner.settle_due());
        let pass = |i: &mut RareAttrsInterner| {
            while i.pass_left > 0 && i.settle_due() {
                i.settle();
            }
        };
        assert!(interner.settle_due());
        interner.settle();
        pass(&mut interner);
        assert_eq!(interner.len(), 2, "both still held");
        // Retries that free nothing back off.
        let mut gaps = Vec::new();
        for _ in 0..8 {
            let mut ticks = 1;
            while !interner.settle_due() {
                ticks += 1;
                assert!(ticks <= SETTLE_RETRY_MAX, "a retry within the cap");
            }
            gaps.push(ticks);
            interner.settle();
            pass(&mut interner);
        }
        assert_eq!(gaps, [1, 2, 4, 8, 16, 32, 64, 64]);
        // The late holder lets go; the next retry pass frees its set.
        drop(late);
        let mut ticks = 1;
        while !interner.settle_due() {
            ticks += 1;
        }
        assert!(ticks <= SETTLE_RETRY_MAX);
        interner.settle();
        pass(&mut interner);
        assert_eq!(interner.len(), 1);
        assert!(interner.settle_due(), "back to 1 tick");
        drop(kept);
    }

    /// A fresh interner, or one that has done nothing, never settles.
    #[test]
    fn an_idle_interner_is_never_due_to_settle() {
        let interner = RareAttrsInterner::new();
        for _ in 0..3 {
            assert!(!interner.settle_due());
        }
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
        let capacity =
            |i: &RareAttrsInterner| i.entries.iter().map(HashSet::capacity).sum::<usize>();
        let before = capacity(&interner);
        assert!(before >= 20_000);
        drop(held);
        interner.released(20_000);
        assert!(interner.maybe_sweep());
        assert!(interner.is_empty());
        assert!(
            capacity(&interner) < before / 4,
            "{} of {before} slots kept for no entries",
            capacity(&interner)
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

/// What a heartbeat's settle holds the write lock for, at the size the
/// memory study found (224,350 distinct sets at 8 full-table peers), every
/// set still in use: the worst case, since nothing is freed. Run with
/// `cargo test --release -p ironbgp-rib --lib -- --ignored --nocapture
/// settle_cost`.
#[cfg(test)]
mod cost {
    use std::{sync::Arc, time::Instant};

    use ironbgp_types::Community;

    use super::RareAttrsInterner;
    use crate::RareAttrs;

    #[test]
    #[ignore = "timing, for the record: run in release"]
    fn settle_cost() {
        let mut interner = RareAttrsInterner::new();
        let held: Vec<_> = (0..224_350u32)
            .map(|c| {
                interner.intern(Some(Arc::new(RareAttrs {
                    communities: vec![Community::from(c)],
                    ..RareAttrs::default()
                })))
            })
            .collect();
        interner.sweep();
        let mut worst = std::time::Duration::ZERO;
        let mut total = std::time::Duration::ZERO;
        let mut ticks = 0;
        // Work, then quiet ticks until the settle is no longer due.
        interner.released(1);
        for _ in 0..200 {
            if interner.settle_due() {
                let t = Instant::now();
                interner.settle();
                let d = t.elapsed();
                worst = worst.max(d);
                total += d;
                ticks += 1;
            }
        }
        println!(
            "settle at {} sets: {ticks} settles, longest {worst:?}, total {total:?}",
            interner.len()
        );
        drop(held);
    }
}
