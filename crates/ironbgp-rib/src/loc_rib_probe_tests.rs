//! Counted cost of the Loc-RIB's prefix table (#522): an insert or a
//! withdrawal searches it for its prefix once.
//!
//! Bound, from the design: `insert` finds or makes the prefix's entry with
//! one search (`GrowingMap::get_or_insert_with`, through
//! `GrowingTable::position`), and selection runs on the entry in hand. A
//! withdrawal finds the entry with one search, and a second removes it when
//! its last candidate goes. Until #522 an insert of a prefix already held
//! searched three times (found, found again mutably, then again for
//! selection) and a withdrawal twice. Every search the table makes is
//! counted (`growing::probes`).

use std::net::{IpAddr, Ipv4Addr};

use ironbgp_types::{AsPath, Asn, LocalPref, NextHop, Nlri, Origin, PeerType};
use proptest::prelude::*;

use super::{BestPathChange, LocRib};
use crate::growing::probes;
use crate::mutants::{Mutant, activate};
use crate::oracle::AlwaysReachable;
use crate::{PeerId, Route, RouteBuilder};

const PEERS: u8 = 4;
const PREFIXES: u32 = 100;

fn peer(i: u8) -> PeerId {
    PeerId::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1 + i)))
}

fn prefix(n: u32) -> Nlri<Ipv4Addr> {
    Nlri::new(
        Ipv4Addr::from((198 << 24) | (51 << 16) | (100 << 8) | n),
        32,
    )
    .unwrap()
}

/// Peer `i`'s route to prefix `n`. Its receipt time is pinned: two runs
/// compared across a second would otherwise differ in it (`TESTING_LESSONS.md` entry 3).
fn route(i: u8, n: u32, local_pref: u32) -> Route<Ipv4Addr> {
    let mut route = RouteBuilder::new(
        prefix(n),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(64497 + u32::from(i))]),
    )
    .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1 + i)))
    .local_pref(LocalPref::new(local_pref))
    .peer_type(PeerType::External)
    .build();
    route.received_at = 0;
    route
}

/// Searches for: each peer inserting every prefix (the first peer making
/// each entry), then the first three withdrawing theirs, then the last.
fn steps() -> [(&'static str, usize); 4] {
    let mut rib = LocRib::new();
    probes::take();
    for n in 0..PREFIXES {
        rib.insert(peer(0), route(0, n, 100), &AlwaysReachable);
    }
    let first = probes::take();
    for i in 1..PEERS {
        for n in 0..PREFIXES {
            rib.insert(peer(i), route(i, n, 100 + u32::from(i)), &AlwaysReachable);
        }
    }
    let more = probes::take();
    for i in 0..PEERS - 1 {
        for n in 0..PREFIXES {
            rib.withdraw(&peer(i), &prefix(n), &AlwaysReachable);
        }
    }
    let withdrawn = probes::take();
    for n in 0..PREFIXES {
        rib.withdraw(&peer(PEERS - 1), &prefix(n), &AlwaysReachable);
    }
    let last = probes::take();
    assert!(rib.is_empty());
    [
        ("first insert", first),
        ("further inserts", more),
        ("withdrawals", withdrawn),
        ("last withdrawals", last),
    ]
}

const N: usize = PREFIXES as usize;
const OTHERS: usize = (PEERS - 1) as usize;

const BOUND: [(&str, usize); 4] = [
    ("first insert", N),
    ("further inserts", OTHERS * N),
    ("withdrawals", OTHERS * N),
    // Found, then removed with its last candidate.
    ("last withdrawals", 2 * N),
];

#[test]
fn an_insert_or_a_withdrawal_searches_the_prefix_table_once() {
    assert_eq!(steps(), BOUND);
}

/// Negative control: looking the prefix up again, as before #522. The bound
/// fails, by the searches the old code made, counted from it: an insert
/// looks the prefix up to find or make its entry (twice if found), once more
/// to run selection, and once more to clone the winner for an announcement.
/// Each peer here outbids the last, so every insert announces; the
/// withdrawals of the losers announce nothing.
#[test]
fn the_search_count_fails_when_the_prefix_is_looked_up_again() {
    let _m = activate(Mutant::PrefixLookedUpAgain);
    let counts = steps();
    assert_ne!(counts[..3], BOUND[..3]);
    assert_eq!(
        counts,
        [
            // Not found, selection, announcement.
            ("first insert", 3 * N),
            // Found, found mutably, selection, announcement.
            ("further inserts", 4 * OTHERS * N),
            // Found, selection; the winner is kept.
            ("withdrawals", 2 * OTHERS * N),
            ("last withdrawals", 2 * N),
        ]
    );
}

#[derive(Debug, Clone)]
enum Op {
    Insert {
        peer: u8,
        prefix: u32,
        local_pref: u32,
    },
    Withdraw {
        peer: u8,
        prefix: u32,
    },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..PEERS, 0..8u32, 90..110u32)
            .prop_map(|(peer, prefix, local_pref)| Op::Insert { peer, prefix, local_pref }),
        1 => (0..PEERS, 0..8u32).prop_map(|(peer, prefix)| Op::Withdraw { peer, prefix }),
    ]
}

fn run(ops: &[Op]) -> (Vec<BestPathChange<Ipv4Addr>>, Vec<Option<PeerId>>, usize) {
    let mut rib = LocRib::new();
    let changes = ops
        .iter()
        .map(|op| match *op {
            Op::Insert {
                peer: i,
                prefix: n,
                local_pref,
            } => rib.insert(peer(i), route(i, n, local_pref), &AlwaysReachable),
            Op::Withdraw { peer: i, prefix: n } => {
                rib.withdraw(&peer(i), &prefix(n), &AlwaysReachable)
            }
        })
        .collect();
    let best = (0..8).map(|n| rib.best_peer(&prefix(n))).collect();
    (changes, best, rib.len())
}

proptest! {
    /// Every change returned, every prefix's winner and the table's size are
    /// the same as with the extra lookups.
    #[test]
    fn the_loc_rib_behaves_as_with_the_extra_lookups(ops in prop::collection::vec(op(), 0..80)) {
        let fast = run(&ops);
        let old = {
            let _m = activate(Mutant::PrefixLookedUpAgain);
            run(&ops)
        };
        prop_assert_eq!(fast, old);
    }
}
