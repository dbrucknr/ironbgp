//! Hash tables that grow a segment at a time (ADR-071).
//!
//! A `hashbrown` table that runs out of room allocates one twice the size,
//! moves every entry into it and frees the old one, all in the insert that
//! found it full. At 3M routes that insert moves 3M entries and frees some
//! 200–400 MB: in the daemon, 60 ms for the Loc-RIB and up to 1.7 s for eight
//! peers' Adj-RIBs-Out growing in the same hold of the state lock (#107). A
//! table whose deleted slots have used up its room is rebuilt in place the
//! same way.
//!
//! [`GrowingTable`] is an extendible hash table: a directory of `2^depth`
//! slots, each naming one of a set of segments, every segment a small
//! `hashbrown` table of at most [`SEGMENT_BUCKETS`] buckets. Bits 32 and up of
//! an entry's hash choose its directory slot; a segment of local depth `d`
//! holds the entries whose low `d` of those bits are its pattern, and every
//! slot that ends in that pattern names it. When a full segment is at its
//! largest it is split in two on its next bit, and only the slots that name it
//! change; when its depth is the directory's, the directory doubles first.
//!
//! # What one operation can cost
//!
//! Every insert, remove or lookup touches one segment. The costliest
//! operations are:
//!
//! - a split: it scans one segment's [`SEGMENT_BUCKETS`] buckets, moves about
//!   half of its at most [`SEGMENT_ENTRIES`] entries into a new segment of
//!   [`SEGMENT_BUCKETS`] buckets, and renames the slots that ended in its
//!   pattern;
//! - a segment that is not yet at its largest growing, or one whose deleted
//!   slots have used up its room being rebuilt in place, by `hashbrown`: at
//!   most [`SEGMENT_ENTRIES`] entries moved;
//! - the directory doubling: a copy of `2^depth` slot numbers of 4 bytes, one
//!   for every 450–900 entries.
//!
//! None of them allocates more than two segments or frees more than one, and
//! none moves more than [`SEGMENT_ENTRIES`] entries, whatever the size of the
//! table. Only the directory copy grows with it, by 4 bytes per slot: some
//! 32 KB at 3M entries.
//!
//! The segment size trades the cost of the costliest operation (larger,
//! dearer) against the size of the directory (smaller, larger). Correctness
//! holds at any size: a segment that cannot be split (one at
//! [`MAX_DEPTH`]) is left to grow as a `hashbrown` table does.

use std::hash::Hash;

use hashbrown::HashTable;

/// The most buckets a segment has before it is split. A segment holds at most
/// `7/8` of them ([`SEGMENT_ENTRIES`]). A split's cost is proportional: at
/// 4,096 buckets, splits in a hold that inserted into many tables took it
/// past its 2 ms budget at times (ADR-071), so they are a quarter of that.
pub const SEGMENT_BUCKETS: usize = 1024;

/// The most entries a segment of [`SEGMENT_BUCKETS`] holds: `hashbrown`'s
/// load factor of `7/8`.
pub const SEGMENT_ENTRIES: usize = SEGMENT_BUCKETS / 8 * 7;

/// The deepest the directory goes: `2^24` slots (64 MiB of them) and some 60
/// billion entries. A segment that would need to split past it grows instead.
/// The directory bits are hash bits 32 to 55, apart from the bits `hashbrown`
/// uses within a segment (the lowest, and the top seven).
pub const MAX_DEPTH: u32 = 24;

/// Where an entry of a [`GrowingTable`] is, from
/// [`position`](GrowingTable::position).
#[derive(Debug, Clone, Copy)]
pub struct Position {
    segment: usize,
    bucket: usize,
}

/// A hash table of `T` that grows a segment at a time.
///
/// Each method that can find or store an entry takes its `hash` and an `eq`
/// that recognises it, and, if it may move entries, a `hasher` that hashes
/// any stored entry: as [`hashbrown::HashTable`], which each segment is. The
/// hash must be the same for an entry whenever it is computed.
#[derive(Clone)]
pub struct GrowingTable<T> {
    /// `2^depth` slots, each the index of a segment.
    directory: Vec<u32>,
    depth: u32,
    segments: Vec<Segment<T>>,
    len: usize,
    /// Test builds: never split, so the table grows as one `hashbrown`
    /// table (see [`one_table`](Self::one_table)).
    #[cfg(test)]
    one_table: bool,
}

#[derive(Clone)]
struct Segment<T> {
    table: HashTable<T>,
    /// How many of the directory bits all of its entries share.
    depth: u32,
    /// Their value: the low `depth` directory bits of every entry.
    pattern: u32,
}

/// The bits of `hash` that choose a directory slot.
fn directory_bits(hash: u64) -> u32 {
    // Bits 32..56 at most are read (`MAX_DEPTH`).
    #[allow(clippy::cast_possible_truncation, reason = "the high half")]
    let bits = (hash >> 32) as u32;
    bits
}

impl<T> Default for GrowingTable<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> GrowingTable<T> {
    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self {
            directory: vec![0],
            depth: 0,
            segments: vec![Segment {
                table: HashTable::new(),
                depth: 0,
                pattern: 0,
            }],
            len: 0,
            #[cfg(test)]
            one_table: false,
        }
    }

    /// Test builds, for negative controls: a table that never splits, as
    /// `Mutant::GrowAllAtOnce` makes every table, but only this one.
    #[cfg(test)]
    pub(crate) fn one_table() -> Self {
        Self {
            one_table: true,
            ..Self::new()
        }
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// `true` if there are no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// How many entries the segments can hold between them before one of
    /// them must grow or split. O(segments).
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.segments.iter().map(|s| s.table.capacity()).sum()
    }

    /// The number of segments.
    #[must_use]
    pub fn segments(&self) -> usize {
        self.segments.len()
    }

    fn segment_of(&self, hash: u64) -> usize {
        let mask = (1_u32 << self.depth) - 1;
        self.directory[(directory_bits(hash) & mask) as usize] as usize
    }

    /// The entry with `hash` for which `eq` holds.
    pub fn find(&self, hash: u64, eq: impl FnMut(&T) -> bool) -> Option<&T> {
        #[cfg(test)]
        probes::add();
        self.segments[self.segment_of(hash)].table.find(hash, eq)
    }

    /// [`find`](Self::find), mutably.
    pub fn find_mut(&mut self, hash: u64, eq: impl FnMut(&T) -> bool) -> Option<&mut T> {
        #[cfg(test)]
        probes::add();
        let s = self.segment_of(hash);
        self.segments[s].table.find_mut(hash, eq)
    }

    /// Where the entry with `hash` for which `eq` holds is, if there is one:
    /// for [`at_mut`](Self::at_mut), before the table changes. Lets a caller
    /// find an entry and then reach it mutably with one search, where
    /// [`find`](Self::find) then [`find_mut`](Self::find_mut) are two.
    pub fn position(&self, hash: u64, eq: impl FnMut(&T) -> bool) -> Option<Position> {
        #[cfg(test)]
        probes::add();
        let segment = self.segment_of(hash);
        self.segments[segment]
            .table
            .find_bucket_index(hash, eq)
            .map(|bucket| Position { segment, bucket })
    }

    /// The entry at `at`, which [`position`](Self::position) gave with no
    /// change to the table since. No search.
    ///
    /// # Panics
    ///
    /// If the table changed since `at` was given and its slot is now empty.
    pub fn at_mut(&mut self, at: Position) -> &mut T {
        self.segments[at.segment]
            .table
            .get_bucket_mut(at.bucket)
            .expect("a position given since the table last changed")
    }

    /// Every entry, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.segments.iter().flat_map(|s| s.table.iter())
    }

    /// The entries of the `n`th segment, or `None` past the last.
    ///
    /// For a walk of the table in steps, segment 0 first, with changes in
    /// between: segments are only ever added, at the end, and an entry only
    /// ever moves to one just added, so a walk to the end visits every entry
    /// that is there throughout. It may visit one twice, and may or may not
    /// visit one inserted meanwhile.
    #[must_use]
    pub fn segment(&self, n: usize) -> Option<impl ExactSizeIterator<Item = &T>> {
        self.segments.get(n).map(|s| s.table.iter())
    }

    /// Every entry, mutably, in no particular order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.segments.iter_mut().flat_map(|s| s.table.iter_mut())
    }

    /// Removes every entry.
    pub fn clear(&mut self) {
        *self = Self::new();
    }

    /// Stores `value`, the entry with `hash` for which `eq` holds, and returns
    /// the entry it replaces.
    pub fn insert(
        &mut self,
        hash: u64,
        mut eq: impl FnMut(&T) -> bool,
        value: T,
        hasher: impl Fn(&T) -> u64,
    ) -> Option<T> {
        if let Some(found) = self.find_mut(hash, &mut eq) {
            return Some(std::mem::replace(found, value));
        }
        self.insert_new(hash, value, hasher);
        None
    }

    /// Stores `value`, whose key the table does not hold, and returns it in
    /// place.
    pub fn insert_new(&mut self, hash: u64, value: T, hasher: impl Fn(&T) -> u64) -> &mut T {
        let (s, grows) = loop {
            let s = self.segment_of(hash);
            let segment = &self.segments[s];
            let table = &segment.table;
            let full = table.len() == table.capacity();
            if !full {
                break (s, false);
            }
            // Still small, rebuilt in place (its deleted slots used up its
            // room), or as deep as the directory goes: `hashbrown` grows or
            // rebuilds it, moving at most its entries.
            let small = table.num_buckets() < split_at();
            #[cfg(test)]
            let small = small || self.one_table;
            let mostly_deleted = table.len() <= SEGMENT_ENTRIES / 2;
            if small || mostly_deleted || segment.depth >= MAX_DEPTH {
                #[cfg(test)]
                moved::add(table.len());
                break (s, true);
            }
            let started = std::time::Instant::now();
            self.split(s, &hasher);
            stats::record(stats::Kind::Split, started);
        };
        self.len += 1;
        let started = grows.then(std::time::Instant::now);
        let stored = self.segments[s]
            .table
            .insert_unique(hash, value, &hasher)
            .into_mut();
        if let Some(started) = started {
            stats::record(stats::Kind::Grow, started);
        }
        stored
    }

    /// Removes and returns the entry with `hash` for which `eq` holds.
    pub fn remove(&mut self, hash: u64, eq: impl FnMut(&T) -> bool) -> Option<T> {
        #[cfg(test)]
        probes::add();
        let s = self.segment_of(hash);
        let removed = self.segments[s]
            .table
            .find_entry(hash, eq)
            .ok()
            .map(|slot| slot.remove().0);
        if removed.is_some() {
            self.len -= 1;
        }
        removed
    }

    /// Splits segment `s` on its next directory bit, doubling the directory
    /// first if the segment is as deep as it.
    fn split(&mut self, s: usize, hasher: &impl Fn(&T) -> u64) {
        let depth = self.segments[s].depth;
        if depth == self.depth {
            // Each new slot `i + 2^depth` names what slot `i` names.
            self.directory.extend_from_within(..);
            self.depth += 1;
        }
        let bit = 1_u32 << depth;
        let segment = &mut self.segments[s];
        // Both halves into new tables, so neither keeps the deleted slots a
        // removal in place would leave.
        let mut low = HashTable::with_capacity(SEGMENT_ENTRIES);
        let mut high = HashTable::with_capacity(SEGMENT_ENTRIES);
        for value in std::mem::take(&mut segment.table) {
            #[cfg(test)]
            moved::add(1);
            let hash = hasher(&value);
            let half = if directory_bits(hash) & bit == 0 {
                &mut low
            } else {
                &mut high
            };
            half.insert_unique(hash, value, hasher);
        }
        segment.table = low;
        let pattern = segment.pattern;
        segment.depth = depth + 1;
        let new = u32::try_from(self.segments.len()).expect("fewer than 2^32 segments");
        self.segments.push(Segment {
            table: high,
            depth: depth + 1,
            pattern: pattern | bit,
        });
        // The slots that end in the new segment's pattern: one in every
        // `2^(depth + 1)`.
        #[cfg(test)]
        if crate::mutants::active(crate::mutants::Mutant::SplitLeavesDirectory) {
            return;
        }
        let step = 1_usize << (depth + 1);
        let mut slot = (pattern | bit) as usize;
        while slot < self.directory.len() {
            self.directory[slot] = new;
            slot += step;
        }
    }
}

/// Per thread: how many segments grew or split, and how long that took, so
/// a measurement can tell what part of a lock hold they were (ADR-071). One
/// clock reading per growth or split, which move hundreds of entries.
pub mod stats {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    /// What a segment did.
    #[derive(Clone, Copy)]
    pub(super) enum Kind {
        /// Grew, or was rebuilt in place, as a `hashbrown` table.
        Grow,
        /// Split in two.
        Split,
    }

    thread_local! {
        static COUNTS: Cell<[u64; 2]> = const { Cell::new([0; 2]) };
        static NANOS: Cell<[u64; 2]> = const { Cell::new([0; 2]) };
    }

    pub(super) fn record(kind: Kind, started: Instant) {
        let took = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let i = kind as usize;
        let mut counts = COUNTS.get();
        counts[i] += 1;
        COUNTS.set(counts);
        let mut nanos = NANOS.get();
        nanos[i] = nanos[i].saturating_add(took);
        NANOS.set(nanos);
    }

    /// This thread's totals so far: (growths, their time, splits, their time).
    #[must_use]
    pub fn totals() -> (u64, Duration, u64, Duration) {
        let (c, n) = (COUNTS.get(), NANOS.get());
        (
            c[0],
            Duration::from_nanos(n[0]),
            c[1],
            Duration::from_nanos(n[1]),
        )
    }
}

/// [`SEGMENT_BUCKETS`]; unbounded under `Mutant::GrowAllAtOnce`, which never
/// splits, so the table grows as one `hashbrown` table.
fn split_at() -> usize {
    #[cfg(test)]
    if crate::mutants::active(crate::mutants::Mutant::GrowAllAtOnce) {
        return usize::MAX;
    }
    SEGMENT_BUCKETS
}

/// A map from `K` to `V` on a [`GrowingTable`]: no insert or remove moves or
/// allocates more than a segment. Hashed with `ahash`, as the other RIB
/// tables: the keys are not chosen by an attacker who can see the seed.
#[derive(Clone)]
pub struct GrowingMap<K, V> {
    table: GrowingTable<(K, V)>,
    hasher: ahash::RandomState,
}

impl<K, V> Default for GrowingMap<K, V> {
    fn default() -> Self {
        Self {
            table: GrowingTable::new(),
            hasher: ahash::RandomState::new(),
        }
    }
}

impl<K: Hash + Eq, V> FromIterator<(K, V)> for GrowingMap<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut map = Self::default();
        for (k, v) in iter {
            map.insert(k, v);
        }
        map
    }
}

impl<K: std::fmt::Debug + Hash + Eq, V: std::fmt::Debug> std::fmt::Debug for GrowingMap<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K: Hash + Eq, V> GrowingMap<K, V> {
    /// An empty map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn hash(&self, key: &K) -> u64 {
        self.hasher.hash_one(key)
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.table.len()
    }

    /// `true` if there are no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// How many entries the map can hold before a segment must grow or
    /// split. O(segments).
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.table.capacity()
    }

    /// The number of segments: the size of the map's storage, whatever it
    /// holds. Removals keep them all, so a map emptied by removals is as large
    /// as it ever was, while [`capacity`](Self::capacity) counts only the room
    /// their deleted slots left.
    #[must_use]
    pub fn segments(&self) -> usize {
        self.table.segments()
    }

    /// The value of `key`.
    pub fn get(&self, key: &K) -> Option<&V> {
        self.table
            .find(self.hash(key), |(k, _)| k == key)
            .map(|(_, v)| v)
    }

    /// The value of `key`, mutably.
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let hash = self.hash(key);
        self.table.find_mut(hash, |(k, _)| k == key).map(|(_, v)| v)
    }

    /// `true` if `key` has a value.
    pub fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    /// Sets the value of `key`, returning the value it replaces.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if let Some(stored) = self.get_mut(&key) {
            return Some(std::mem::replace(stored, value));
        }
        let Self { table, hasher } = self;
        let hash = hasher.hash_one(&key);
        table.insert_new(hash, (key, value), |(k, _)| hasher.hash_one(k));
        None
    }

    /// Stores `value` for `key`, which the map does not hold, without
    /// looking for it first: for a caller that has just looked and found
    /// nothing, where [`insert`](Self::insert) would look again.
    ///
    /// # Panics
    ///
    /// In a debug build, if the map holds `key`. A release build would hold
    /// it twice.
    pub fn insert_absent(&mut self, key: K, value: V) -> &mut V {
        debug_assert!(!self.contains_key(&key), "insert_absent of a key held");
        let Self { table, hasher } = self;
        let hash = hasher.hash_one(&key);
        &mut table
            .insert_new(hash, (key, value), |(k, _)| hasher.hash_one(k))
            .1
    }

    /// Removes `key`, returning its value.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        let hash = self.hash(key);
        self.table.remove(hash, |(k, _)| k == key).map(|(_, v)| v)
    }

    /// The value of `key`, set by `make` first if it has none.
    ///
    /// # Panics
    ///
    /// Never: an entry just found is still there.
    pub fn get_or_insert_with(&mut self, key: K, make: impl FnOnce() -> V) -> &mut V {
        let Self { table, hasher } = self;
        let hash = hasher.hash_one(&key);
        if crate::mutants::active(crate::mutants::Mutant::PrefixLookedUpAgain) {
            if table.find(hash, |(k, _)| *k == key).is_some() {
                return &mut table
                    .find_mut(hash, |(k, _)| *k == key)
                    .expect("just found")
                    .1;
            }
            return &mut table
                .insert_new(hash, (key, make()), |(k, _)| hasher.hash_one(k))
                .1;
        }
        if let Some(at) = table.position(hash, |(k, _)| *k == key) {
            return &mut table.at_mut(at).1;
        }
        &mut table
            .insert_new(hash, (key, make()), |(k, _)| hasher.hash_one(k))
            .1
    }

    /// Removes every entry.
    pub fn clear(&mut self) {
        self.table.clear();
    }

    /// Every entry, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.table.iter().map(|(k, v)| (k, v))
    }

    /// The entries of the `n`th segment ([`GrowingTable::segment`]).
    #[must_use]
    pub fn segment(&self, n: usize) -> Option<impl ExactSizeIterator<Item = (&K, &V)>> {
        self.table.segment(n).map(|s| s.map(|(k, v)| (k, v)))
    }

    /// Every entry, values mutably, in no particular order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.table.iter_mut().map(|(k, v)| (&*k, v))
    }

    /// Every key, in no particular order.
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.table.iter().map(|(k, _)| k)
    }

    /// Every value, in no particular order.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.table.iter().map(|(_, v)| v)
    }
}

/// Test builds: the most entries one operation moved, on this thread.
#[cfg(test)]
pub(crate) mod moved {
    use std::cell::Cell;

    thread_local! {
        static NOW: Cell<usize> = const { Cell::new(0) };
        static MOST: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn add(n: usize) {
        NOW.set(NOW.get() + n);
        MOST.set(MOST.get().max(NOW.get()));
    }

    /// Starts counting one operation's moves.
    pub(crate) fn begin() {
        NOW.set(0);
    }

    /// The most moved by one operation since the last call.
    pub(crate) fn take_most() -> usize {
        NOW.set(0);
        MOST.replace(0)
    }
}

/// Searches of a [`GrowingTable`] on this thread, for the counted-cost tests:
/// every `find`, `find_mut`, `position` and `remove`.
#[cfg(test)]
pub(crate) mod probes {
    thread_local! {
        static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn add() {
        COUNT.with(|c| c.set(c.get() + 1));
    }

    /// The count since the last call.
    pub(crate) fn take() -> usize {
        COUNT.with(|c| c.replace(0))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::mutants::{Mutant, activate};

    /// A small deterministic generator, so a failure names its seed.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// `ops` random operations on keys below `keys`, `insert_share` in 100 of
    /// them inserts, checked after each against `std`'s `HashMap`; returns
    /// the most entries one operation moved, and the map.
    fn run(seed: u64, ops: usize, keys: u64, insert_share: u64) -> (usize, GrowingMap<u64, u64>) {
        let mut rng = Rng(seed | 1);
        let mut map: GrowingMap<u64, u64> = GrowingMap::new();
        let mut model: HashMap<u64, u64> = HashMap::new();
        let _ = moved::take_most();
        for op in 0..ops {
            let key = rng.below(keys);
            moved::begin();
            let pick = rng.below(100);
            if pick < insert_share {
                let value = rng.next();
                assert_eq!(
                    map.insert(key, value),
                    model.insert(key, value),
                    "seed {seed} op {op}"
                );
            } else if pick < insert_share + 5 {
                let value = rng.next();
                let stored = *map.get_or_insert_with(key, || value);
                assert_eq!(
                    stored,
                    *model.entry(key).or_insert(value),
                    "seed {seed} op {op}"
                );
            } else {
                assert_eq!(map.remove(&key), model.remove(&key), "seed {seed} op {op}");
            }
            assert_eq!(map.len(), model.len(), "seed {seed} op {op}");
            let probe = rng.below(keys);
            assert_eq!(map.get(&probe), model.get(&probe), "seed {seed} op {op}");
            if op % 4_096 == 0 {
                let mut all: Vec<_> = map.iter().map(|(k, v)| (*k, *v)).collect();
                all.sort_unstable();
                let mut expected: Vec<_> = model.iter().map(|(k, v)| (*k, *v)).collect();
                expected.sort_unstable();
                assert_eq!(all, expected, "seed {seed} op {op}");
                for (k, v) in &model {
                    assert_eq!(map.get(k), Some(v), "seed {seed} op {op}: lost {k}");
                }
            }
        }
        (moved::take_most(), map)
    }

    /// The table holds what a `HashMap` would after any sequence of inserts
    /// and removes: through many splits, with deleted slots (churn) and
    /// without (inserts only). No operation moves more than a segment's
    /// entries, whatever the size of the table.
    #[test]
    fn a_growing_map_agrees_with_a_hash_map_and_never_moves_more_than_a_segment() {
        for (seed, ops, keys, inserts) in [
            (1, 300_000, 1 << 40, 100), // inserts only: about 120 segments
            (2, 300_000, 60_000, 60),   // churn around a steady size
            (3, 200_000, 2_000, 50),    // churn in one segment
            (4, 200_000, 1 << 40, 90),
            (5, 50_000, 300, 70),
        ] {
            let (most, map) = run(seed, ops, keys, inserts);
            assert!(
                most <= SEGMENT_ENTRIES,
                "seed {seed}: one operation moved {most} entries"
            );
            if keys > 50_000 {
                assert!(map.table.segments() > 8, "seed {seed}: never split");
            }
        }
    }

    /// `insert_absent` stores a key as `insert` does, through splits.
    #[test]
    fn insert_absent_stores_a_key_as_insert_does() {
        let mut map = GrowingMap::new();
        for k in 0..20_000u64 {
            assert!(map.get_mut(&k).is_none());
            *map.insert_absent(k, k) += 1;
        }
        assert_eq!(map.len(), 20_000);
        assert!((0..20_000u64).all(|k| map.get(&k) == Some(&(k + 1))));
        assert!(map.table.segments() > 1, "never split");
    }

    /// A debug build refuses a key the map holds.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "insert_absent of a key held")]
    fn insert_absent_of_a_key_held_panics() {
        let mut map = GrowingMap::new();
        map.insert(1u32, ());
        map.insert_absent(1, ());
    }

    /// Negative control: a table that never splits grows as one `hashbrown`
    /// table, moving every entry in one insert, and the check above sees it.
    #[test]
    fn growing_as_one_table_is_caught() {
        let _m = activate(Mutant::GrowAllAtOnce);
        let (most, map) = run(1, 50_000, 1 << 40, 100);
        assert_eq!(map.table.segments(), 1);
        assert!(most > 10_000, "{most}");
    }

    /// Negative control: a split that does not rename the directory's slots
    /// loses the moved entries to lookups, and the model check sees it.
    #[test]
    fn a_split_that_leaves_the_directory_is_caught() {
        let _m = activate(Mutant::SplitLeavesDirectory);
        let caught = std::panic::catch_unwind(|| run(1, 20_000, 1 << 40, 100)).is_err();
        assert!(caught);
    }

    /// A hash whose directory bits (32 to 55) are `dir` and whose other bits
    /// vary with `k`, so a test chooses the segment an entry goes to.
    fn hash_in_slot(dir: u32, k: u64) -> u64 {
        let mut x = k.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x ^= x >> 29;
        (x & !(0xFF_FFFF << 32)) | (u64::from(dir & 0xFF_FFFF) << 32)
    }

    /// The module's invariant: a segment of local depth `d` holds only
    /// entries whose low `d` directory bits are its pattern, and every
    /// directory slot that ends in that pattern names it, and no other does.
    fn assert_directory_invariant(t: &GrowingTable<(u64, u64)>) {
        assert_eq!(t.directory.len(), 1 << t.depth);
        for (i, s) in t.segments.iter().enumerate() {
            let mask = (1_u32 << s.depth) - 1;
            for (k, h) in &s.table {
                assert_eq!(
                    directory_bits(*h) & mask,
                    s.pattern,
                    "key {k} in segment {i}"
                );
            }
            for (slot, named) in t.directory.iter().enumerate() {
                let ends_in_pattern = u32::try_from(slot).unwrap() & mask == s.pattern;
                assert_eq!(
                    ends_in_pattern,
                    *named as usize == i,
                    "slot {slot:#b}, segment {i} (pattern {:#b}, depth {})",
                    s.pattern,
                    s.depth
                );
            }
        }
    }

    /// The segment that directory slot `slot` names.
    fn segment_at(t: &GrowingTable<(u64, u64)>, slot: usize) -> &Segment<(u64, u64)> {
        &t.segments[t.directory[slot] as usize]
    }

    /// A segment that splits while the directory is two bits deeper than it
    /// renames every slot that ends in its new half's pattern, and only those
    /// (the module's invariant), so every entry is still found. With uniform
    /// hashes, segments differ in depth by at most one until tables far
    /// larger than a test's, so the random-key model above never splits a
    /// segment this shallow; here the hashes are chosen to.
    #[test]
    fn a_split_two_levels_below_the_directory_renames_exactly_its_slots() {
        let mut t: GrowingTable<(u64, u64)> = GrowingTable::new();
        let mut held: Vec<(u64, u64)> = Vec::new();
        let mut put = |t: &mut GrowingTable<(u64, u64)>, k: u64, dir: u32| {
            let h = hash_in_slot(dir, k);
            assert!(
                t.insert(h, |e| e.0 == k, (k, h), |e| e.1).is_none(),
                "key {k} new"
            );
            held.push((k, h));
        };
        // One split on bit 0: segments for patterns 0 and 1, about 500 each.
        for k in 0..1_000 {
            put(&mut t, k, u32::try_from(k).unwrap());
        }
        // Only pattern 1 grows: it splits on bit 1, then its halves on bit 2.
        for k in 1_000..3_000 {
            put(&mut t, k, 1 | (u32::try_from(k).unwrap() << 1));
        }
        assert_eq!(t.depth, 3, "the directory is three bits deep");
        assert_eq!(
            segment_at(&t, 0).depth,
            1,
            "pattern 0 is still one bit deep"
        );
        assert_directory_invariant(&t);
        // Now pattern 0 fills and splits on bit 1 with the directory at 3:
        // its new half, pattern 0b10, takes slots 0b010 and 0b110, not 0b100.
        for k in 3_000..4_000 {
            put(&mut t, k, u32::try_from(k).unwrap() << 1);
        }
        assert_eq!(segment_at(&t, 0).depth, 2, "pattern 0 split");
        assert_directory_invariant(&t);
        assert_eq!(t.len(), held.len());
        for (k, h) in &held {
            assert_eq!(t.find(*h, |e| e.0 == *k), Some(&(*k, *h)), "key {k} lost");
        }
        // `insert` of a key held replaces it and returns the old entry.
        let (k, h) = held[3_500];
        assert_eq!(t.insert(h, |e| e.0 == k, (k, h), |e| e.1), Some((k, h)));
        assert_eq!(t.len(), held.len());
        // `clear` leaves an empty table that works as a new one.
        t.clear();
        assert_eq!((t.len(), t.segments(), t.depth), (0, 1, 0));
        assert!(
            held.iter()
                .all(|(k, h)| t.find(*h, |e| e.0 == *k).is_none())
        );
        assert!(t.insert(h, |e| e.0 == k, (k, h), |e| e.1).is_none());
        assert_eq!(t.find(h, |e| e.0 == k), Some(&(k, h)));
    }

    /// A segment at its largest whose deleted slots have used up its room,
    /// with no more than half of it live, is rebuilt in place (counted as a
    /// growth in [`stats`]), not split (module documentation, "What one
    /// operation can cost"). Splitting it would add a segment at every such
    /// rebuild, so churn at a steady size would grow the table without bound.
    ///
    /// The hashes are chosen, not random: key `k` goes to bucket `k` modulo
    /// the segment's buckets, so the live keys are one solid run. `hashbrown`
    /// frees the slot of a removed entry unless it lies in a run of occupied
    /// slots at least a probe group (16 at most) long, when it marks it
    /// deleted; here every removal has the rest of the run after it. With
    /// random hashes most removals freed their slot, and about 1 seed in
    /// 14,000 never used up the segment's room.
    #[test]
    fn churn_at_a_steady_size_rebuilds_in_place_and_never_splits() {
        const LIVE: u64 = 300;
        const CHURN: u64 = 20_000;
        let mut t: GrowingTable<u64> = GrowingTable::new();
        let hash = |k: &u64| *k;
        let full = u64::try_from(SEGMENT_ENTRIES).unwrap();
        // One segment of `SEGMENT_BUCKETS` buckets, full: the next new key
        // would split it.
        for k in 0..full {
            t.insert_new(k, k, hash);
        }
        assert_eq!((t.segments(), t.capacity()), (1, SEGMENT_ENTRIES));
        for k in 0..full - LIVE {
            assert_eq!(t.remove(k, |e| *e == k), Some(k));
        }
        assert_eq!(
            t.capacity(),
            t.len(),
            "a removal freed its slot: the segment's room is not used up"
        );
        let (grows_before, _, splits_before, _) = stats::totals();
        for k in full..full + CHURN {
            t.insert_new(k, k, hash);
            let old = k - LIVE;
            assert_eq!(t.remove(old, |e| *e == old), Some(old));
        }
        let (grows, _, splits, _) = stats::totals();
        assert_eq!(splits, splits_before, "a mostly deleted segment was split");
        // Each rebuild leaves room for the entries the segment holds less the
        // live ones, one of which every step uses up.
        assert!(
            grows - grows_before >= CHURN / full,
            "{} rebuilds in place: the case was not reached",
            grows - grows_before
        );
        assert_eq!(t.segments(), 1);
        let mut held: Vec<u64> = t.iter().copied().collect();
        held.sort_unstable();
        let first = full + CHURN - LIVE;
        assert_eq!(held, (first..first + LIVE).collect::<Vec<_>>());
    }

    /// A walk by segment, with inserts (which split segments), replacements
    /// and removals between its steps, visits every key held throughout, and
    /// each segment is small.
    #[test]
    fn a_walk_by_segment_visits_every_key_held_throughout() {
        let mut map: GrowingMap<u64, u64> = GrowingMap::new();
        assert_eq!(map.segment(0).unwrap().len(), 0);
        assert!(map.segment(1).is_none());
        for k in 0..10_000 {
            map.insert(k, k);
        }
        let before = map.segments();
        let mut seen = std::collections::HashSet::new();
        let mut n = 0_usize;
        while n < map.segments() {
            {
                let entries = map.segment(n).unwrap();
                assert!(entries.len() <= SEGMENT_ENTRIES);
                seen.extend(entries.map(|(k, _)| *k));
            }
            // Three times as many again while it walks, and some go.
            let step = n as u64;
            if step < 30 {
                for k in 0..1_000 {
                    map.insert(10_000 + step * 1_000 + k, k);
                }
                map.remove(&(step * 3));
                map.insert(step * 3 + 1, 0);
            }
            n += 1;
        }
        assert!(map.segments() > before, "nothing split during the walk");
        for k in (0..10_000).filter(|k| *k >= 90 || k % 3 != 0) {
            assert!(seen.contains(&k), "{k} was held throughout and missed");
        }
    }

    /// `values` and `clear` see the same entries `get` does, after churn.
    #[test]
    fn values_and_clear_see_what_get_does() {
        let mut map: GrowingMap<u64, u64> = GrowingMap::new();
        for k in 0..2_000 {
            map.insert(k, k);
        }
        for k in 0..1_700 {
            map.remove(&k);
        }
        let mut values: Vec<u64> = map.values().copied().collect();
        values.sort_unstable();
        assert_eq!(values, (1_700..2_000).collect::<Vec<_>>());
        assert!(values.iter().all(|k| map.get(k) == Some(k)));
        map.clear();
        assert!(map.is_empty());
        assert_eq!(map.get(&1_700), None);
        assert_eq!(map.values().count(), 0);
    }

    /// The longest single insert while filling a table of `IRONBGP_GROWING_N`
    /// (default 3M) entries of a route's size, for this map and for
    /// `hashbrown`'s own: what one operation can cost a lock hold. A
    /// measurement (it depends on the machine), so ignored; run it with
    /// `cargo test --release -p ironbgp-rib growing_longest_insert --
    /// --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn growing_longest_insert() {
        use std::time::{Duration, Instant};
        let n: u64 = std::env::var("IRONBGP_GROWING_N")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3_000_000);
        let value = [0_u8; 88];
        let mut growing: GrowingMap<u64, [u8; 88]> = GrowingMap::new();
        let mut longest = (Duration::ZERO, 0);
        let started = Instant::now();
        for k in 0..n {
            let t = Instant::now();
            growing.insert(k, value);
            let took = t.elapsed();
            if took > longest.0 {
                longest = (took, k);
            }
        }
        let fill = started.elapsed();
        let started = Instant::now();
        let found = (0..n).filter(|k| growing.get(k).is_some()).count();
        let look = started.elapsed();
        assert_eq!(found, usize::try_from(n).unwrap());
        println!(
            "GROWING n={n} growing map: longest insert {:?} at {}, fill {fill:?}, \
             lookups {look:?}, {} segments",
            longest.0,
            longest.1,
            growing.table.segments()
        );
        let started = Instant::now();
        drop(growing);
        println!(
            "GROWING n={n} freeing the growing map: {:?}",
            started.elapsed()
        );
        let mut plain: hashbrown::HashMap<u64, [u8; 88], ahash::RandomState> =
            hashbrown::HashMap::with_hasher(ahash::RandomState::new());
        let mut longest = (Duration::ZERO, 0);
        let started = Instant::now();
        for k in 0..n {
            let t = Instant::now();
            plain.insert(k, value);
            let took = t.elapsed();
            if took > longest.0 {
                longest = (took, k);
            }
        }
        let fill = started.elapsed();
        let started = Instant::now();
        let found = (0..n).filter(|k| plain.get(k).is_some()).count();
        let look = started.elapsed();
        assert_eq!(found, usize::try_from(n).unwrap());
        println!(
            "GROWING n={n} hashbrown map: longest insert {:?} at {}, fill {fill:?}, lookups {look:?}",
            longest.0, longest.1
        );
        let started = Instant::now();
        drop(plain);
        println!(
            "GROWING n={n} freeing the hashbrown map: {:?}",
            started.elapsed()
        );
    }
}
