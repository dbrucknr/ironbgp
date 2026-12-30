//! Heap bytes the Loc-RIB and an Adj-RIB-Out spend per prefix.
//!
//! The winner of each prefix used to live in a stride-4 prefix tree without
//! path compression. A /128 with its own interface ID cost a chain of about
//! 16–20 single-child nodes there: about 2.9 KB a prefix for a
//! host-route-heavy IPv6 table, and 5 KB for random /128s (ADR-050). These
//! tests hold the Loc-RIB to a budget a structure like that cannot meet, so
//! the cost cannot quietly return.
//!
//! Bytes are counted by dhat's allocator, as the sizes requested: no
//! allocator slack, so the counts are deterministic. dhat counts the whole
//! process, so this file holds a single test and runs its cases in turn. The
//! routes are built before counting starts and handed in as `SharedRoute`s, so what
//! is counted is the Loc-RIB's own state: the candidate map, each prefix's
//! candidate list, and the ordered set of prefixes with a winner.
//!
//! An Adj-RIB-Out stores each prefix once, as the NLRI and a pointer to an
//! attribute set shared by every route with equal attributes (ADR-084). It
//! used to be a map from NLRI to route, which held every prefix twice, and
//! then a table of routes by value; it is checked against both, filled with
//! the same routes, which here share one attribute set.
//!
//! Negative controls: the old structure, a `RouteMap` of winners, measured
//! the same way, exceeds the IPv6 budget tenfold; routes stored by value
//! exceed the Adj-RIB-Out's budget; and an extra allocation per prefix made
//! inside the window is counted.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ahash::AHashMap;
use ironbgp_rib::{
    AdjRibIn, AdjRibOut, AttrRecord, LocRib, PeerId, Route, RouteBuilder, SharedRoute,
    oracle::AlwaysReachable,
};
use ironbgp_types::{AsPath, IpAddress, Nlri, Origin, PeerType};
use routemap::RouteMap;

#[global_allocator]
static GLOBAL: dhat::Alloc = dhat::Alloc;

fn live() -> usize {
    dhat::HeapStats::get().curr_bytes
}

/// Heap bytes held by what `build` returns, per prefix.
fn bytes_per_prefix<T>(prefixes: usize, build: impl FnOnce() -> T) -> f64 {
    let before = live();
    let held = build();
    let bytes = live() - before;
    drop(held);
    // Counts here stay far below 2^52.
    #[allow(clippy::cast_precision_loss)]
    let per = bytes as f64 / prefixes as f64;
    per
}

const N: u32 = 20_000;

/// splitmix64: a fixed, well-mixed sequence, so the "random" table is the
/// same on every run.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn v6(top: u16, rest: u128) -> Ipv6Addr {
    Ipv6Addr::from((u128::from(top) << 112) | rest)
}

/// /32s, one /24 in 32: the IPv4 capacity workload.
fn v4_hosts(i: u32) -> Nlri<Ipv4Addr> {
    if i % 32 == 31 {
        Nlri::new(Ipv4Addr::from(0x8000_0000 + ((i / 32) << 8)), 24).unwrap()
    } else {
        Nlri::new(Ipv4Addr::from(0x1000_0000 + i), 32).unwrap()
    }
}

/// Of every 32: 24 /128s each in its own /64, 7 /64s, one /48 — the IPv6
/// capacity workload.
fn v6_mix(i: u32) -> Nlri<Ipv6Addr> {
    match i % 32 {
        31 => Nlri::new(v6(0x2c00, u128::from(i / 32) << 80), 48).unwrap(),
        24..=30 => Nlri::new(v6(0x2b00, u128::from(i) << 64), 64).unwrap(),
        _ => Nlri::new(v6(0x2a00, (u128::from(i) << 64) | 1), 128).unwrap(),
    }
}

/// /128s with random interface IDs: the worst case for an uncompressed tree.
fn v6_random(i: u32) -> Nlri<Ipv6Addr> {
    let hi = u128::from(mix(u64::from(i)));
    let lo = u128::from(mix(u64::from(i) ^ 0xDEAD_BEEF));
    let bits = ((hi << 64) | lo) & ((1 << 112) - 1);
    Nlri::new(v6(0x2a00, bits), 128).unwrap()
}

fn origin() -> PeerId {
    PeerId::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))
}

fn routes<A: IpAddress>(prefix: fn(u32) -> Nlri<A>) -> Vec<SharedRoute<A>> {
    (0..N)
        .map(|i| {
            SharedRoute::from(RouteBuilder::new(prefix(i), Origin::Igp, AsPath::new()).build())
        })
        .collect()
}

fn loc_rib<A: IpAddress>(routes: &[SharedRoute<A>]) -> LocRib<A> {
    let mut rib = LocRib::new();
    for route in routes {
        rib.insert(origin(), route.clone(), &AlwaysReachable);
    }
    assert_eq!(rib.best_len(), routes.len());
    rib
}

fn adj_rib_out<A: IpAddress>(routes: &[SharedRoute<A>]) -> AdjRibOut<A> {
    let mut out = AdjRibOut::new(origin(), PeerType::External);
    for route in routes {
        out.insert(route.view().to_route());
    }
    assert_eq!(out.len(), routes.len());
    out
}

/// The old Adj-RIB-Out table: the key held beside the route.
fn old_adj_rib_out<A: IpAddress>(routes: &[SharedRoute<A>]) -> AHashMap<Nlri<A>, Route<A>> {
    routes
        .iter()
        .map(|r| (r.view().nlri(), r.view().to_route()))
        .collect()
}

/// The old winner table alone, as main kept it before ADR-050.
fn old_tree<A: IpAddress>(routes: &[SharedRoute<A>]) -> RouteMap<A, PeerId> {
    let mut tree = RouteMap::new();
    for route in routes {
        tree.insert(route.view().nlri().prefix(), origin());
    }
    tree
}

/// Budgets, bytes per prefix of Loc-RIB state at 20,000 prefixes with one
/// candidate each. Measured: 81.6 (IPv4), 129 (IPv6 mix), 122 (IPv6 random); 113, 161
/// and 154 with a candidate list allocated per prefix, before ADR-105. The map's
/// capacity is a power of two, so it sits between 1.14× and 2.3× its length
/// depending on the count; the budgets leave room for that, not for a tree.
const BUDGET_V4: f64 = 200.0;
const BUDGET_V6: f64 = 250.0;

fn peer_n(n: u8) -> PeerId {
    PeerId::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10 + n)))
}

/// A Loc-RIB holding every route from each of `peers` peers.
fn loc_rib_from<A: IpAddress>(routes: &[SharedRoute<A>], peers: u8) -> LocRib<A> {
    let mut rib = LocRib::new();
    for p in 0..peers {
        for route in routes {
            rib.insert(peer_n(p), route.clone(), &AlwaysReachable);
        }
    }
    assert_eq!(rib.best_len(), routes.len());
    rib
}

/// The candidate lists as they were before ADR-105: per prefix, a `Vec` of
/// `(PeerId, Arc<Route>)`, 32 bytes a candidate, grown one at a time.
fn old_candidate_lists<A: IpAddress>(
    routes: &[SharedRoute<A>],
    peers: u8,
) -> Vec<Vec<(PeerId, SharedRoute<A>)>> {
    routes
        .iter()
        .map(|route| {
            let mut list = Vec::new();
            for p in 0..peers {
                list.reserve_exact(1);
                list.push((peer_n(p), route.clone()));
            }
            list
        })
        .collect()
}

/// Loc-RIB state per route per peer at 8 peers, each with every route.
/// Measured: 26.2 (IPv4; 42.2 before ADR-105). A candidate is a 4-byte peer index and a pointer,
/// 16 bytes; the rest is the map entry and the order, shared by the 8. The
/// old candidates, 32 bytes each, cannot meet it on their own.
const BUDGET_V4_8_PEERS: f64 = 28.0;

/// One candidate per prefix: it is stored inline, so the Loc-RIB costs its
/// map entry and order, no list. Measured: 81.6 (IPv4); 113.6 with the old
/// list, whose own allocation was 32 bytes.
const BUDGET_V4_ONE: f64 = 96.0;

/// One test: dhat's counts are per process.
#[test]
fn loc_rib_bytes_per_prefix_stay_within_budget() {
    let _profiler = dhat::Profiler::builder().testing().build();
    let v4 = routes(v4_hosts);
    let mix = routes(v6_mix);
    let random = routes(v6_random);
    let n = v4.len();

    let measured = [
        ("IPv4", bytes_per_prefix(n, || loc_rib(&v4)), BUDGET_V4),
        ("IPv6 mix", bytes_per_prefix(n, || loc_rib(&mix)), BUDGET_V6),
        (
            "IPv6 random",
            bytes_per_prefix(n, || loc_rib(&random)),
            BUDGET_V6,
        ),
    ];
    println!("Loc-RIB bytes per prefix: {measured:?}");
    for (name, per, budget) in measured {
        assert!(per <= budget, "{name}: {per:.1} bytes a prefix > {budget}");
    }

    // ADR-105: one candidate needs no list of its own.
    let one = bytes_per_prefix(n, || loc_rib(&v4));
    assert!(
        one <= BUDGET_V4_ONE,
        "one candidate: {one:.1} > {BUDGET_V4_ONE}"
    );
    // Negative control: the old list, one allocation per prefix, made in the
    // window, breaks it.
    let with_old_list = bytes_per_prefix(n, || (loc_rib(&v4), old_candidate_lists(&v4, 1)));
    println!("one candidate: {one:.1}; with the old list beside it {with_old_list:.1}");
    assert!(
        with_old_list > BUDGET_V4_ONE,
        "the old list measured {with_old_list:.1} with the table; the count is not seeing it"
    );

    // ADR-105: at 8 peers, per route per peer.
    let route_peers = 8 * n;
    let eight = bytes_per_prefix(route_peers, || loc_rib_from(&v4, 8));
    let old_lists = bytes_per_prefix(route_peers, || old_candidate_lists(&v4, 8));
    println!(
        "8 peers: Loc-RIB {eight:.1} bytes a route-peer; the old candidate lists alone {old_lists:.1}"
    );
    assert!(
        eight <= BUDGET_V4_8_PEERS,
        "8 peers: {eight:.1} bytes a route-peer > {BUDGET_V4_8_PEERS}"
    );
    // Negative control: the old candidates alone exceed the whole budget.
    assert!(
        old_lists > BUDGET_V4_8_PEERS,
        "the old lists measured {old_lists:.1}; the count is not seeing them"
    );

    // Negative control: the prefix tree that held the winners, alone, breaks
    // the IPv6 budget by an order of magnitude.
    for (name, routes) in [("mix", &mix), ("random", &random)] {
        let per = bytes_per_prefix(n, || old_tree(routes));
        println!("old winner tree, IPv6 {name}: {per:.1} bytes a prefix");
        assert!(
            per > 10.0 * BUDGET_V6,
            "{name}: the old tree measured {per:.1} bytes a prefix; the count is not seeing it"
        );
    }

    // The Adj-RIB-Out holds each prefix once. Both tables grow the same way,
    // so the difference is the key: 17 bytes of IPv6 NLRI, padded to 24, per
    // bucket, of which there are more than prefixes.
    for (name, routes) in [("IPv6 mix", &mix), ("IPv6 random", &random)] {
        let new = bytes_per_prefix(n, || adj_rib_out(routes));
        let old = bytes_per_prefix(n, || old_adj_rib_out(routes));
        println!("Adj-RIB-Out, {name}: {new:.1} bytes a prefix, keyed map {old:.1}");
        assert!(
            new + 24.0 <= old,
            "{name}: Adj-RIB-Out {new:.1}, keyed map {old:.1}"
        );
    }
    let new = bytes_per_prefix(n, || adj_rib_out(&v4));
    let old = bytes_per_prefix(n, || old_adj_rib_out(&v4));
    println!("Adj-RIB-Out, IPv4: {new:.1} bytes a prefix, keyed map {old:.1}");
    assert!(
        new + 8.0 <= old,
        "IPv4: Adj-RIB-Out {new:.1}, keyed map {old:.1}"
    );

    // One attribute set (ADR-084): a prefix costs its entry, the NLRI and a
    // pointer to the shared set, not a route. An entry is 16 bytes for IPv4
    // and 32 for IPv6, plus a control byte, in a table between 1.14 and 2.3
    // times its length (as above): at most 39 and 76 bytes a prefix. A route
    // stored by value (88 bytes for IPv4) cannot meet either.
    one_attribute_set_within("IPv4", &v4, 40.0);
    one_attribute_set_within("IPv6 mix", &mix, 76.0);
    one_attribute_set_within("IPv6 random", &random, 76.0);

    // ADR-113: a received route costs the same entry in an Adj-RIB-In when it
    // shares its attribute record, as the routes of one UPDATE do.
    one_record_within("IPv4", &v4, 40.0);
    one_record_within("IPv6 mix", &mix, 76.0);
    one_record_within("IPv6 random", &random, 76.0);

    // Negative control: one more allocation per prefix, made while the
    // Loc-RIB is built, is counted.
    let plain = bytes_per_prefix(n, || loc_rib(&random));
    let padded = bytes_per_prefix(n, || {
        let extra: Vec<Box<[u8; 256]>> = random.iter().map(|_| Box::new([0; 256])).collect();
        (loc_rib(&random), extra)
    });
    assert!(
        padded - plain >= 256.0,
        "plain {plain:.1}, padded {padded:.1}"
    );
    assert!(padded > BUDGET_V6);
}

/// An Adj-RIB-Out of `routes`, which share one attribute set, within
/// `budget` bytes a prefix; and, as a negative control, the same routes
/// stored by value beyond it.
fn one_attribute_set_within<A: IpAddress>(name: &str, routes: &[SharedRoute<A>], budget: f64) {
    let n = routes.len();
    let shared = bytes_per_prefix(n, || adj_rib_out(routes));
    println!("Adj-RIB-Out, one attribute set, {name}: {shared:.1} bytes a prefix");
    assert!(
        shared <= budget,
        "{name}: Adj-RIB-Out {shared:.1} bytes a prefix > {budget}"
    );
    let by_value = bytes_per_prefix(n, || old_adj_rib_out(routes));
    assert!(
        by_value > budget,
        "{name}: routes by value measured {by_value:.1}; the count is not seeing them"
    );
}

/// An Adj-RIB-In of `routes` in UPDATEs of 100, one record each, within
/// `budget` bytes a prefix; and, as a negative control, the same routes with a
/// record each beyond it.
fn one_record_within<A: IpAddress>(name: &str, routes: &[SharedRoute<A>], budget: f64) {
    let table = |per_update: usize| {
        let mut rib = AdjRibIn::new(origin());
        for update in routes.chunks(per_update) {
            let record = AttrRecord::new(update[0].view().to_route().attrs);
            for route in update {
                rib.insert(SharedRoute::new(route.view().nlri(), record.clone()));
            }
        }
        assert_eq!(rib.len(), routes.len());
        rib
    };
    let shared = bytes_per_prefix(routes.len(), || table(100));
    let own = bytes_per_prefix(routes.len(), || table(1));
    println!("Adj-RIB-In, {name}: {shared:.1} bytes a prefix, {own:.1} with a record each");
    assert!(shared <= budget, "{name}: {shared:.1} > {budget}");
    assert!(own > budget, "{name}: {own:.1}; the count misses records");
}
