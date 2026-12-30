//! Heap allocations made by best-path selection (#522).
//!
//! Selection runs on every insert and withdrawal with two or more candidates.
//! It built its sets on the heap: the reachable routes twice, the contenders
//! and a copy of them for step (c), a hash map of neighboring-AS groups with
//! a vector for each group, and the group winners.
//!
//! Bound, from the design: selection holds its sets inline for up to eight
//! candidates (`INLINE_CANDIDATES`), so for that many or fewer it allocates
//! nothing. Past it, each of its four sets (the reachable routes, the
//! contenders, their copy for step (c), the group winners) moves to the heap
//! and grows by doubling from eight: at most `ceil(log2(k / 8)) + 1` blocks
//! each, counting the move. For 20 candidates from 20 neighboring ASes that
//! is 3 a set, 12 in all. The size only changes the cost: the result is the
//! same either way (`best_path::before_tests`).
//!
//! dhat counts the whole process, so this file holds a single test and runs
//! its cases in turn. The candidates are built before counting starts.
//!
//! Negative control: one allocation per selection, made inside the window,
//! is counted. The code before #522 fails the bound: 7 blocks for two
//! candidates from one neighboring AS (two vectors of reachable routes, the
//! contenders and their copy, the map, one group, the winners), measured with
//! it restored.

use std::net::{IpAddr, Ipv4Addr};

use ironbgp_rib::{
    PeerId, Route, RouteBuilder, best_path::select_best_among, oracle::NextHopOracle,
};
use ironbgp_types::{AsPath, Asn, LocalPref, Med, NextHop, Nlri, Origin, PeerType};

#[global_allocator]
static GLOBAL: dhat::Alloc = dhat::Alloc;

/// Every next hop reachable, at IGP cost 10: step (e) is applied.
struct Costed;

impl NextHopOracle for Costed {
    fn is_reachable(&self, _: &NextHop) -> bool {
        true
    }

    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        Some(10)
    }
}

/// `k` eBGP candidates, from `groups` neighboring ASes in turn, tied up to
/// the MED, which differs within a group.
fn candidates(k: usize, groups: u32) -> Vec<(PeerId, Route<Ipv4Addr>)> {
    let nlri: Nlri<Ipv4Addr> = "203.0.113.0/24".parse().unwrap();
    (0..k)
        .map(|i| {
            let i32 = u32::try_from(i).unwrap();
            let peer = PeerId::new(IpAddr::V4(Ipv4Addr::new(
                192,
                0,
                2,
                1 + u8::try_from(i).unwrap(),
            )));
            let route = RouteBuilder::new(
                nlri,
                Origin::Igp,
                AsPath::from_sequence(vec![Asn::new(64496 + i32 % groups), Asn::new(64511)]),
            )
            .local_pref(LocalPref::new(100))
            .med(Med::new(i32 / groups))
            .peer_type(PeerType::External)
            .next_hop(NextHop::V4(Ipv4Addr::new(
                198,
                51,
                100,
                1 + u8::try_from(i).unwrap(),
            )))
            .build();
            (peer, route)
        })
        .collect()
}

/// Heap blocks allocated by one selection over `set`, and the winner;
/// `extra` allocates one more inside the window (the negative control).
fn blocks(set: &[(PeerId, Route<Ipv4Addr>)], extra: bool) -> (Option<PeerId>, u64) {
    let before = dhat::HeapStats::get().total_blocks;
    let winner = select_best_among(set.iter().map(|(p, r)| (p, r.view())), &Costed).map(|(p, _)| p);
    let held = extra.then(|| Box::new(winner));
    let after = dhat::HeapStats::get().total_blocks;
    drop(held);
    (winner, after - before)
}

#[test]
fn selection_allocates_nothing_up_to_eight_candidates() {
    let _profiler = dhat::Profiler::builder().testing().build();
    // Each case: candidates, neighboring ASes.
    let inline = [(2, 1), (2, 2), (3, 2), (4, 4), (8, 1), (8, 3), (8, 8)];
    for (k, groups) in inline {
        let set = candidates(k, groups);
        let (winner, n) = blocks(&set, false);
        assert!(winner.is_some());
        assert_eq!(n, 0, "{k} candidates from {groups} neighboring ASes");
        // Negative control: an allocation in the window is seen.
        assert_eq!(blocks(&set, true).1, 1, "{k} from {groups}, control");
    }
    // Past the inline size: four sets, each moved to the heap and doubled
    // from 8 to 32, at most 3 blocks each.
    let set = candidates(20, 20);
    let (winner, n) = blocks(&set, false);
    assert!(winner.is_some());
    assert!((1..=12).contains(&n), "20 candidates: {n} blocks");
}
