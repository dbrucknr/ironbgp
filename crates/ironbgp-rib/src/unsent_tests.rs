//! Expected results come from ADR-101's rules, and in the property test from
//! [`Plain`], which applies them to a map one entry at a time and shares no
//! code with the trie, its prefix arithmetic included.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use proptest::prelude::*;

use super::*;
use crate::mutants::activate;

fn n(s: &str) -> Nlri<Ipv4Addr> {
    s.parse().unwrap()
}

/// What a removal of `prefix` made at `time` waits for.
fn waits_for(index: &UnsentIndex<Ipv4Addr>, prefix: &str, time: u64) -> Vec<String> {
    index
        .blocking(n(prefix), time)
        .map(|p| p.to_string())
        .collect()
}

#[test]
fn a_removal_waits_for_what_overlaps_it_and_is_as_old() {
    let mut index = UnsentIndex::new();
    for (prefix, since) in [
        ("198.51.0.0/16", 5),     // around it, as old
        ("198.51.100.0/25", 3),   // inside it, older
        ("198.51.100.128/25", 6), // inside it, newer
        ("203.0.113.0/24", 1),    // elsewhere
    ] {
        index.insert(n(prefix), since);
    }
    assert_eq!(
        waits_for(&index, "198.51.100.0/24", 5),
        ["198.51.0.0/16", "198.51.100.0/25"]
    );
    assert!(waits_for(&index, "198.51.100.0/24", 2).is_empty());
    assert_eq!(index.len(), 4);
    assert_eq!(index.oldest(), Some(1));

    // Sent: nothing to wait for any more.
    index.remove(n("198.51.0.0/16"));
    index.remove(n("198.51.100.0/25"));
    assert!(waits_for(&index, "198.51.100.0/24", 5).is_empty());
}

#[test]
fn an_announcement_made_again_keeps_its_place() {
    let mut index = UnsentIndex::new();
    index.insert(n("192.0.2.0/24"), 3);
    index.insert(n("192.0.2.0/24"), 9);
    assert_eq!(index.len(), 1);
    assert_eq!(
        index.get(n("192.0.2.0/24")),
        Some(Waiting {
            since: 3,
            part: None
        })
    );
}

/// The address bits past the prefix length name no other destination
/// (RFC 4271 §4.3: "the value of trailing bits is irrelevant").
#[test]
fn trailing_bits_are_irrelevant() {
    let mut index = UnsentIndex::new();
    index.insert(n("192.0.2.77/24"), 3);
    index.insert(n("192.0.2.0/24"), 4);
    assert_eq!(index.len(), 1);
    assert!(index.get(n("192.0.2.1/24")).is_some());
    assert_eq!(waits_for(&index, "192.0.2.9/25", 3), ["192.0.2.0/24"]);
    index.inherit(n("192.0.2.200/23"), 1);
    assert_eq!(index.remove(n("192.0.2.5/24")).map(|w| w.since), Some(1));
    assert!(index.is_empty());
}

/// A block is split, and withdrawn before it was sent: its pieces have waited
/// as long as it had, so an older route under them waits for them.
#[test]
fn routes_inside_a_withdrawn_one_take_its_time() {
    let mut index = UnsentIndex::new();
    index.insert(n("198.51.100.0/24"), 2);
    index.insert(n("198.51.100.0/25"), 7);
    index.insert(n("198.51.100.128/25"), 7);
    index.insert(n("203.0.113.0/24"), 7);
    let gone = index.remove(n("198.51.100.0/24")).unwrap();
    index.inherit(n("198.51.100.0/24"), gone.since);
    assert_eq!(
        waits_for(&index, "0.0.0.0/0", 2),
        ["198.51.100.0/25", "198.51.100.128/25"]
    );
}

/// The nearest route around a withdrawn one takes its time for that part
/// only: a removal elsewhere under it does not wait, which is what keeps one
/// old route from holding back every withdrawal (ADR-101, review 2).
#[test]
fn the_route_around_a_withdrawn_one_takes_its_time_for_that_part_only() {
    let mut index = UnsentIndex::new();
    index.insert(n("0.0.0.0/0"), 8);
    index.insert(n("198.51.0.0/16"), 7);
    index.insert(n("198.51.100.1/32"), 2);
    let gone = index.remove(n("198.51.100.1/32")).unwrap();
    index.inherit(n("198.51.100.1/32"), gone.since);

    assert_eq!(
        index.get(n("198.51.0.0/16")),
        Some(Waiting {
            since: 7,
            part: Some(Part {
                prefix: n("198.51.100.1/32"),
                since: 2
            })
        })
    );
    assert_eq!(index.get(n("0.0.0.0/0")).unwrap().part, None, "not nearest");
    assert_eq!(waits_for(&index, "198.51.100.0/24", 6), ["198.51.0.0/16"]);
    assert!(waits_for(&index, "198.51.200.0/24", 6).is_empty());
    assert_eq!(index.oldest(), Some(2), "End-of-RIB waits for it");

    // A second is merged with it: around both, with the earlier time.
    index.inherit(n("198.51.101.1/32"), 4);
    assert_eq!(
        index.get(n("198.51.0.0/16")).unwrap().part,
        Some(Part {
            prefix: n("198.51.100.0/23"),
            since: 2
        })
    );
    // Once the whole has waited as long, the part says nothing.
    index.insert(n("198.51.0.0/16"), 2);
    assert_eq!(index.get(n("198.51.0.0/16")).unwrap().part, None);
}

/// A pending load of any size leaves nothing behind once its storage is
/// taken, which a small one need not be.
#[test]
fn an_empty_index_hands_over_the_memory_of_a_large_load() {
    let mut index = UnsentIndex::new();
    let all: Vec<_> = (0..100_000_u32)
        .map(|i| Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap())
        .collect();
    for &prefix in &all {
        index.insert(prefix, 1);
    }
    let full = index.chunks.len();
    assert!(full * CHUNK <= 2 * all.len() + CHUNK);
    for &prefix in &all {
        assert!(index.take_spare().is_none(), "in use");
        index.remove(prefix);
    }
    assert_eq!((index.len(), index.oldest()), (0, None));
    let spare = index.take_spare().expect("the load's storage");
    assert_eq!((spare.chunks.len(), index.chunks.len()), (full, 0));

    index.insert(all[0], 1);
    index.remove(all[0]);
    assert!(index.take_spare().is_none(), "a chunk is kept");
}

/// Nodes removed are used again: a small set that changes for ever does not
/// grow the index.
#[test]
fn a_set_that_keeps_changing_does_not_grow_the_index() {
    let mut index = UnsentIndex::new();
    for i in 0..200_000_u32 {
        index.insert(Nlri::new(Ipv4Addr::from(i * 7919), 32).unwrap(), 1);
        if i >= 100 {
            index.remove(Nlri::new(Ipv4Addr::from((i - 100) * 7919), 32).unwrap());
        }
    }
    assert_eq!(index.len(), 100);
    assert_eq!(index.chunks.len(), 1);
}

/// A node joins two routes or holds one, so the index of `n` routes is under
/// `2n` nodes, and one more for each route with a part; this is their size.
#[test]
fn a_node_is_small() {
    assert_eq!(std::mem::size_of::<Node<Ipv4Addr>>(), 48);
    assert!(std::mem::size_of::<Node<Ipv6Addr>>() <= 56);
}

/// The cost of one operation is one visit per bit of prefix length at most,
/// whatever the index holds, and that of a query, per answer.
#[test]
fn an_operation_costs_one_way_down() {
    let mut index = UnsentIndex::new();
    let leaf = |i: u32| Nlri::new(Ipv4Addr::from(i << 8), 24).unwrap();
    for i in 0..65_536 {
        index.insert(leaf(i), 10 + u64::from(i % 5));
    }
    let cost = |index: &mut UnsentIndex<Ipv4Addr>, f: &dyn Fn(&mut UnsentIndex<Ipv4Addr>)| {
        index.visited.set(0);
        f(index);
        index.visited.get()
    };
    let all = n("0.0.0.0/0");
    let way = 33;
    assert!(cost(&mut index, &|x| x.insert(leaf(777), 3)) <= way);
    // Everything takes a time, and one route is asked for.
    assert!(cost(&mut index, &|x| x.inherit(all, 9)) <= way);
    assert!(
        cost(&mut index, &|x| assert!(
            x.blocking(all, 9).next().is_some()
        )) <= way
    );
    assert!(cost(&mut index, &|x| assert_eq!(x.blocking(all, 8).count(), 1)) <= 2 * way);
    assert!(cost(&mut index, &|x| assert_eq!(x.blocking(all, 2).count(), 0)) <= way);
    assert!(cost(&mut index, &|x| assert!(x.remove(leaf(9)).is_some())) <= way);
}

// ── Against a plain map ──────────────────────────────────────────────────────

/// A prefix as its bits, most significant first.
type Bits = Vec<bool>;

/// ADR-101's rules applied to a map, entry by entry.
#[derive(Default)]
struct Plain(BTreeMap<Bits, (u64, Option<(Bits, u64)>)>);

impl Plain {
    fn tidy((since, part): (u64, Option<(Bits, u64)>)) -> (u64, Option<(Bits, u64)>) {
        (since, part.filter(|p| p.1 < since))
    }

    fn insert(&mut self, p: &Bits, t: u64) {
        let (since, part) = self.0.remove(p).unwrap_or((t, None));
        self.0.insert(p.clone(), Self::tidy((since.min(t), part)));
    }

    fn inherit(&mut self, gone: &Bits, t: u64) {
        for (p, entry) in &mut self.0 {
            if p.starts_with(gone) {
                *entry = Self::tidy((entry.0.min(t), entry.1.take()));
            }
        }
        let nearest = self
            .0
            .iter_mut()
            .filter(|(p, _)| *p != gone && gone.starts_with(p))
            .max_by_key(|(p, _)| p.len());
        if let Some((_, (since, part))) = nearest
            && t < *since
        {
            *part = Some(match part.take() {
                None => (gone.clone(), t),
                Some((old, u)) => {
                    let same = old.iter().zip(gone).take_while(|(a, b)| a == b).count();
                    (gone[..same].to_vec(), u.min(t))
                }
            });
        }
    }

    fn blocking(&self, p: &Bits, t: u64) -> Vec<Bits> {
        let over = |a: &Bits, b: &Bits| a.starts_with(b) || b.starts_with(a);
        self.0
            .iter()
            .filter(|(q, (since, part))| {
                over(p, q)
                    && (*since <= t || part.as_ref().is_some_and(|(x, u)| *u <= t && over(x, p)))
            })
            .map(|(q, _)| q.clone())
            .collect()
    }

    fn oldest(&self) -> Option<u64> {
        self.0
            .values()
            .flat_map(|(since, part)| [Some(*since), part.as_ref().map(|p| p.1)])
            .flatten()
            .min()
    }
}

trait Family: IpAddress {
    fn of(bits: &Bits) -> Nlri<Self> {
        let address = bits.iter().enumerate().fold(0_u128, |a, (i, &b)| {
            a | (u128::from(b) << (usize::from(Self::BITS) - 1 - i))
        });
        Nlri::new(Self::from_u128(address), u8::try_from(bits.len()).unwrap()).unwrap()
    }
}
impl Family for Ipv4Addr {}
impl Family for Ipv6Addr {}

#[derive(Debug, Clone)]
enum Op {
    Insert(Bits, u64),
    Remove(Bits),
    /// Withdrawn unsent: removed, and what overlaps it inherits its times.
    Lose(Bits),
    /// A route a walk had yet to reach is withdrawn: never in the index.
    Inherit(Bits, u64),
}

/// Prefixes that overlap often: up to `deep` bits of their own, after a common
/// stem. With the longest stem, the longest are host routes.
fn bits(stem: usize, deep: usize) -> impl Strategy<Value = Bits> {
    prop::collection::vec(any::<bool>(), 0..=deep).prop_map(move |own| {
        let mut p = vec![true; stem];
        p.extend(own);
        p
    })
}

fn ops(stem: usize, deep: usize) -> impl Strategy<Value = Vec<(Op, Bits, u64)>> {
    let p = move || bits(stem, deep);
    let op = prop_oneof![
        5 => (p(), 0..40_u64).prop_map(|(p, t)| Op::Insert(p, t)),
        2 => p().prop_map(Op::Remove),
        2 => p().prop_map(Op::Lose),
        1 => (p(), 0..40_u64).prop_map(|(p, t)| Op::Inherit(p, t)),
    ];
    prop::collection::vec((op, p(), 0..41_u64), 1..120)
}

/// Runs `ops` on both and compares everything the index can be asked, after
/// each. The first difference, if any.
fn differs<A: Family>(ops: &[(Op, Bits, u64)]) -> Option<String> {
    let (mut index, mut plain) = (UnsentIndex::<A>::new(), Plain::default());
    let entry = |w: Waiting<A>| (w.since, w.part.map(|p| (p.prefix, p.since)));
    let same =
        |(since, part): (u64, Option<(Bits, u64)>)| (since, part.map(|(p, t)| (A::of(&p), t)));
    for (i, (op, ask, time)) in ops.iter().enumerate() {
        match op {
            Op::Insert(p, t) => {
                index.insert(A::of(p), *t);
                plain.insert(p, *t);
            }
            Op::Remove(p) | Op::Lose(p) => {
                let (got, want) = (index.remove(A::of(p)), plain.0.remove(p));
                if got.map(entry) != want.clone().map(same) {
                    return Some(format!("{i} {op:?}: {got:?}, not {want:?}"));
                }
                if let (Op::Lose(_), Some((since, part))) = (op, want) {
                    for (p, t) in [Some((p.clone(), since)), part].into_iter().flatten() {
                        index.inherit(A::of(&p), t);
                        plain.inherit(&p, t);
                    }
                }
            }
            Op::Inherit(p, t) => {
                index.inherit(A::of(p), *t);
                plain.inherit(p, *t);
            }
        }
        let got: Vec<_> = index.blocking(A::of(ask), *time).collect();
        let want: Vec<_> = plain.blocking(ask, *time).iter().map(A::of).collect();
        let one = index.get(A::of(ask)).map(entry);
        if got != want
            || one != plain.0.get(ask).cloned().map(same)
            || index.oldest() != plain.oldest()
            || index.len() != plain.0.len()
        {
            return Some(format!(
                "{i} {op:?}: {ask:?} at {time}: {got:?}, not {want:?}; {one:?}"
            ));
        }
    }
    None
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn the_index_says_what_a_plain_map_says_v4(
        ops in prop_oneof![ops(0, 6), ops(26, 6), ops(0, 32)]
    ) {
        prop_assert_eq!(differs::<Ipv4Addr>(&ops), None);
    }

    #[test]
    fn the_index_says_what_a_plain_map_says_v6(
        ops in prop_oneof![ops(0, 6), ops(122, 6), ops(40, 60)]
    ) {
        prop_assert_eq!(differs::<Ipv6Addr>(&ops), None);
    }
}

/// How many of 200 random sequences show a difference with `mutant` on.
fn caught(mutant: Mutant) -> usize {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::deterministic();
    let _on = activate(mutant);
    (0..200)
        .filter(|_| {
            let ops = ops(0, 5).new_tree(&mut runner).unwrap().current();
            differs::<Ipv4Addr>(&ops).is_some()
        })
        .count()
}

/// Negative controls of the comparison.
#[test]
fn control_a_broken_index_differs_from_the_plain_map() {
    assert!(caught(Mutant::UnsentCapNotPassedDown) > 50);
    assert!(caught(Mutant::UnsentPartForgotten) > 50);
}
