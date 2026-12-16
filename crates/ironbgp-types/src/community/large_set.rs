//! [`LargeCommunities`]: the value of a `LARGE_COMMUNITY` attribute.

use std::collections::HashSet;

use super::LargeCommunity;

/// Up to this many values are compared one against another; beyond it a hash
/// set is cheaper than the quadratic scan. A received attribute can carry
/// thousands (RFC 8654), so the scan must not be unbounded.
const DEDUP_BY_SCAN_MAX: usize = 16;

/// The large communities of one route: no value is held twice.
///
/// RFC 8092 §3: "Duplicate BGP Large Community values MUST NOT be
/// transmitted. A receiving speaker MUST silently remove redundant BGP Large
/// Community values from a BGP Large Community attribute." Every way of
/// building this type drops repeats, so a decoded attribute, a stored route and
/// an encoded UPDATE that use it cannot carry one.
///
/// The first occurrence of each value keeps its place. RFC 8092 gives the order
/// no significance, but [`Eq`] and [`Hash`] compare it: the same members in
/// another order are a different byte string on the wire.
///
/// It reads as a slice. There is no mutable access to the slice, which could
/// write a repeat.
///
/// # Examples
///
/// ```
/// use ironbgp_types::{LargeCommunities, LargeCommunity};
///
/// let customer = LargeCommunity::new(65000, 1, 100);
/// let region = LargeCommunity::new(65000, 2, 200);
///
/// let mut set = LargeCommunities::from(vec![customer, region, customer]);
/// assert_eq!(*set, [customer, region]);
/// assert!(!set.insert(region), "already held");
/// assert_eq!(set.len(), 2);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct LargeCommunities(Vec<LargeCommunity>);

impl LargeCommunities {
    /// An empty set. Does not allocate.
    #[must_use]
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// Appends `community` unless it is already held, and says whether it was
    /// added.
    ///
    /// This compares against every value held. To add many at once use
    /// [`Extend`] or [`From`], which stay linear.
    pub fn insert(&mut self, community: LargeCommunity) -> bool {
        let new = !self.0.contains(&community);
        if new {
            self.0.push(community);
        }
        new
    }

    /// Removes every value.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Drops every value that already occurred earlier in `values`.
fn remove_repeats(values: &mut Vec<LargeCommunity>) {
    let before = values.len();
    if before <= DEDUP_BY_SCAN_MAX {
        let mut kept = 0;
        for i in 0..before {
            let value = values[i];
            if !values[..kept].contains(&value) {
                values[kept] = value;
                kept += 1;
            }
        }
        values.truncate(kept);
    } else {
        let mut seen = HashSet::with_capacity(before);
        values.retain(|value| seen.insert(*value));
    }
    // A peer that repeats values must not make a stored route hold the space.
    if values.len() < before {
        values.shrink_to_fit();
    }
}

impl std::ops::Deref for LargeCommunities {
    type Target = [LargeCommunity];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<Vec<LargeCommunity>> for LargeCommunities {
    /// Keeps the first occurrence of each value, reusing the allocation.
    fn from(mut values: Vec<LargeCommunity>) -> Self {
        remove_repeats(&mut values);
        Self(values)
    }
}

impl FromIterator<LargeCommunity> for LargeCommunities {
    fn from_iter<I: IntoIterator<Item = LargeCommunity>>(values: I) -> Self {
        Self::from(values.into_iter().collect::<Vec<_>>())
    }
}

impl Extend<LargeCommunity> for LargeCommunities {
    fn extend<I: IntoIterator<Item = LargeCommunity>>(&mut self, values: I) {
        self.0.extend(values);
        remove_repeats(&mut self.0);
    }
}

impl<'a> IntoIterator for &'a LargeCommunities {
    type Item = &'a LargeCommunity;
    type IntoIter = std::slice::Iter<'a, LargeCommunity>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn community(n: u32) -> LargeCommunity {
        LargeCommunity::new(65000, 0, n)
    }

    /// The model: walk the input, keep what has not been kept.
    fn first_occurrences(values: &[LargeCommunity]) -> Vec<LargeCommunity> {
        let mut kept: Vec<LargeCommunity> = Vec::new();
        for value in values {
            if kept.iter().all(|k| k != value) {
                kept.push(*value);
            }
        }
        kept
    }

    /// Lengths either side of the switch from scanning to hashing.
    #[test]
    fn repeats_are_dropped_either_side_of_the_scan_limit() {
        let limit = u32::try_from(DEDUP_BY_SCAN_MAX).unwrap();
        for len in [1, limit / 2, limit / 2 + 1, limit, limit * 4] {
            // Every value twice, the second time in reverse.
            let input: Vec<_> = (0..len).chain((0..len).rev()).map(community).collect();
            let expected: Vec<_> = (0..len).map(community).collect();
            assert_eq!(*LargeCommunities::from(input), expected[..], "{len}");
        }
    }

    #[test]
    fn clear_removes_every_value() {
        let mut set = LargeCommunities::from(vec![community(1), community(2)]);
        set.clear();
        assert!(set.is_empty());
        // A value held before the clear is new again afterwards.
        assert!(set.insert(community(1)));
        assert_eq!(*set, [community(1)]);
    }

    #[test]
    fn iterating_by_reference_yields_every_value_in_order() {
        let values = [community(3), community(1), community(2)];
        let set = LargeCommunities::from(values.to_vec());
        let seen: Vec<LargeCommunity> = (&set).into_iter().copied().collect();
        assert_eq!(seen, values);
        let mut count = 0;
        for value in &set {
            assert_eq!(*value, values[count]);
            count += 1;
        }
        assert_eq!(count, values.len());
    }

    // `From<Vec>` documents that it reuses the allocation. When there is no
    // repeat to drop there is no space to release, so the vector's capacity
    // is kept as it came.
    #[test]
    fn building_without_repeats_keeps_the_allocation() {
        let mut values = Vec::with_capacity(64);
        values.extend([community(1), community(2), community(3)]);
        let capacity = values.capacity();
        let set = LargeCommunities::from(values);
        assert_eq!(set.0.capacity(), capacity);
    }

    #[test]
    fn removing_repeats_releases_their_space() {
        let set = LargeCommunities::from(vec![community(1); 1000]);
        assert_eq!(set.0.len(), 1);
        assert!(set.0.capacity() < 1000);
    }

    proptest! {
        /// Whatever it is built from, and in however many steps, a set holds
        /// the first occurrence of each value in order.
        #[test]
        fn holds_first_occurrences_however_built(
            head in prop::collection::vec(0u32..24, 0..48),
            tail in prop::collection::vec(0u32..24, 0..48),
        ) {
            let head: Vec<_> = head.into_iter().map(community).collect();
            let tail: Vec<_> = tail.into_iter().map(community).collect();
            let all = [head.clone(), tail.clone()].concat();
            let expected = first_occurrences(&all);

            prop_assert_eq!(&*LargeCommunities::from(all.clone()), &expected[..]);
            let collected: LargeCommunities = all.iter().copied().collect();
            prop_assert_eq!(&*collected, &expected[..]);

            let mut extended = LargeCommunities::from(head);
            extended.extend(tail);
            prop_assert_eq!(&*extended, &expected[..]);

            let mut inserted = LargeCommunities::new();
            for value in all {
                let held = inserted.contains(&value);
                prop_assert_eq!(inserted.insert(value), !held);
            }
            prop_assert_eq!(&*inserted, &expected[..]);
        }
    }
}
