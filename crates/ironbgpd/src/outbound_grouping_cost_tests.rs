//! Counted-cost test of the packer's grouping (#509): a route with the same
//! path attributes as the route grouped before it joins that route's group
//! without its attributes being built and encoded again.
//!
//! Bound, from the design (`GroupingV4::last`): one encoding per run of
//! consecutive announcements that share their path attributes, so
//! `runs`, not one per route. The control (`Mutant::EncodeEveryRoute`) puts
//! back an encoding per route. Mutants are thread-local, and these tests run
//! on the test thread (TESTING.md lesson 22).
//!
//! What is sent must not change: the property test packs random batches with
//! and without the shortcut and compares the UPDATEs.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use ironbgp_rib::{Route, RouteBuilder};
use ironbgp_session::message::{MAX_LEN, MAX_LEN_EXTENDED};
use ironbgp_types::{AsPath, Asn, Community, Med, NextHop, Nlri, Origin, PeerType};
use proptest::prelude::*;

use super::grouping_costs;
use super::{PrefixDecision, PrefixDecisionV6, pack_updates, pack_updates_v6};
use crate::daemon::mutants::{self, Mutant};

const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));

/// Routes per run of shared attributes, and runs, in the counted batch.
const RUN: usize = 90;
const RUNS: usize = 8;

/// Host routes in the documentation ranges: 768 of them.
fn nlri_v4(i: usize) -> Nlri<Ipv4Addr> {
    let nets = [[192, 0, 2], [198, 51, 100], [203, 0, 113]];
    let [a, b, c] = nets[i / 256];
    let host = u8::try_from(i % 256).unwrap();
    Nlri::new(Ipv4Addr::new(a, b, c, host), 32).unwrap()
}

fn nlri_v6(i: usize) -> Nlri<Ipv6Addr> {
    let base = (0x2001_0db8u128 << 96) | (u128::try_from(i).unwrap() << 80);
    Nlri::new(Ipv6Addr::from(base), 48).unwrap()
}

/// The attributes of set `set`: three sets that alternate run by run, so
/// that every run but the first three joins a group made earlier, not the
/// one before it.
fn attributes(set: usize, shared: &[Arc<AsPath>; 3]) -> (Arc<AsPath>, u32) {
    (
        Arc::clone(&shared[set % 3]),
        u32::try_from(set % 3).unwrap(),
    )
}

fn shared_paths() -> [Arc<AsPath>; 3] {
    [64496, 64497, 64498].map(|asn| Arc::new(AsPath::from_sequence(vec![Asn::new(asn)])))
}

fn route_v4(i: usize, set: usize, shared: &[Arc<AsPath>; 3]) -> Route<Ipv4Addr> {
    let (path, med) = attributes(set, shared);
    let mut route = RouteBuilder::new(nlri_v4(i), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 7)))
        .med(Med::new(med))
        .build();
    route.as_path = path;
    route
}

fn route_v6(i: usize, set: usize, shared: &[Arc<AsPath>; 3]) -> Route<Ipv6Addr> {
    let (path, med) = attributes(set, shared);
    let mut route = RouteBuilder::new(nlri_v6(i), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V6("2001:db8::7".parse().unwrap()))
        .med(Med::new(med))
        .build();
    route.as_path = path;
    route
}

/// `(IPv4 encodings, IPv6 encodings)` for a batch
/// of `RUNS` runs of `RUN` routes, each run with the attributes of set
/// `run % 3`. Each route is built on its own (its own rare attributes, when
/// `distinct_rare`), as a batch's routes are.
fn count(distinct_rare: bool) -> (usize, usize) {
    let shared = shared_paths();
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for i in 0..RUN * RUNS {
        let set = i / RUN;
        let (mut r4, mut r6) = (route_v4(i, set, &shared), route_v6(i, set, &shared));
        if distinct_rare {
            let c = Community::from_parts(64496, 666);
            r4.rare_mut().communities.push(c);
            r6.rare_mut().communities.push(c);
        }
        v4.push(PrefixDecision::Announce(r4));
        v6.push(PrefixDecisionV6::Announce(r6));
    }
    grouping_costs::take();
    let _ = pack_updates(PEER, v4, MAX_LEN, PeerType::Internal, true, None);
    let e4 = grouping_costs::take();
    let _ = pack_updates_v6(PEER, v6, MAX_LEN, PeerType::Internal, true, None);
    let e6 = grouping_costs::take();
    (e4, e6)
}

/// Three attribute sets in eight runs: an encoding for each run's first
/// route, none for the rest, whether the routes share their rare attributes'
/// allocation or each has its own.
#[test]
fn a_run_of_routes_with_shared_attributes_is_encoded_once() {
    for distinct_rare in [false, true] {
        let (e4, e6) = count(distinct_rare);
        assert_eq!(
            (e4, e6),
            (RUNS, RUNS),
            "one encoding a run (distinct rare allocations: {distinct_rare})"
        );
    }
}

/// Negative control: with an encoding per route, the count is the routes.
#[test]
fn the_encoding_count_fails_when_every_route_is_encoded() {
    let _m = mutants::activate(Mutant::EncodeEveryRoute);
    let (e4, e6) = count(false);
    assert_eq!((e4, e6), (RUN * RUNS, RUN * RUNS));
    assert_ne!((e4, e6), (RUNS, RUNS));
}

/// One generated announcement or withdrawal: a prefix out of a small pool,
/// and which of a few attribute variants it carries.
#[derive(Debug, Clone)]
enum Spec {
    Announce { prefix: usize, variant: u8 },
    Withdraw { prefix: usize },
}

fn arb_spec() -> impl Strategy<Value = Spec> {
    prop_oneof![
        4 => (0usize..64, 0u8..8).prop_map(|(prefix, variant)| Spec::Announce { prefix, variant }),
        1 => (0usize..64).prop_map(|prefix| Spec::Withdraw { prefix }),
    ]
}

/// Applies `variant`'s attribute changes: each bit changes one attribute,
/// and copies of shared allocations stand in for the shared ones, so equal
/// attributes are sometimes shared and sometimes not.
fn vary<A: ironbgp_types::IpAddress>(route: &mut Route<A>, variant: u8, shared: &Arc<AsPath>) {
    route.as_path = if variant & 1 == 0 {
        Arc::clone(shared)
    } else {
        Arc::new((**shared).clone())
    };
    if variant & 2 != 0 {
        route.med = Some(Med::new(5));
    }
    if variant & 4 != 0 {
        route
            .rare_mut()
            .communities
            .push(Community::from_parts(64496, 666));
    }
    // Not encoded: never separates two routes' groups.
    route.peer_bgp_id = Some(Ipv4Addr::new(192, 0, 2, variant));
}

proptest! {
    /// The UPDATEs, withheld prefixes and remainder are the same with the
    /// shortcut as with an encoding per route, for any batch, peer type and
    /// message limit.
    #[test]
    fn grouping_packs_the_same_with_and_without_the_shortcut(
        specs in prop::collection::vec(arb_spec(), 0..120),
        ebgp in any::<bool>(),
        four_byte in any::<bool>(),
        extended in any::<bool>(),
        limit in prop::option::of(1usize..6),
    ) {
        let shared = Arc::new(AsPath::from_sequence(vec![Asn::new(64496), Asn::new(64511)]));
        let peer_type = if ebgp { PeerType::External } else { PeerType::Internal };
        let max_len = if extended { MAX_LEN_EXTENDED } else { MAX_LEN };
        let v4: Vec<PrefixDecision> = specs.iter().map(|s| match *s {
            Spec::Announce { prefix, variant } => {
                let mut r = route_v4(prefix, 0, &shared_paths());
                r.med = None;
                vary(&mut r, variant, &shared);
                PrefixDecision::Announce(r)
            }
            Spec::Withdraw { prefix } => PrefixDecision::Withdraw(nlri_v4(prefix)),
        }).collect();
        let v6: Vec<PrefixDecisionV6> = specs.iter().map(|s| match *s {
            Spec::Announce { prefix, variant } => {
                let mut r = route_v6(prefix, 0, &shared_paths());
                r.med = None;
                vary(&mut r, variant, &shared);
                PrefixDecisionV6::Announce(r)
            }
            Spec::Withdraw { prefix } => PrefixDecisionV6::Withdraw(nlri_v6(prefix)),
        }).collect();

        let fast4 = pack_updates(PEER, v4.clone(), max_len, peer_type, four_byte, limit);
        let fast6 = pack_updates_v6(PEER, v6.clone(), max_len, peer_type, four_byte, limit);
        let _m = mutants::activate(Mutant::EncodeEveryRoute);
        let every4 = pack_updates(PEER, v4, max_len, peer_type, four_byte, limit);
        let every6 = pack_updates_v6(PEER, v6, max_len, peer_type, four_byte, limit);
        prop_assert_eq!(&fast4.updates, &every4.updates);
        prop_assert_eq!(&fast6.updates, &every6.updates);
        prop_assert_eq!(format!("{:?}", fast4.remainder), format!("{:?}", every4.remainder));
        prop_assert_eq!(format!("{:?}", fast6.remainder), format!("{:?}", every6.remainder));
        prop_assert_eq!(format!("{:?}", fast4.withheld), format!("{:?}", every4.withheld));
        prop_assert_eq!(format!("{:?}", fast6.withheld), format!("{:?}", every6.withheld));
    }
}
