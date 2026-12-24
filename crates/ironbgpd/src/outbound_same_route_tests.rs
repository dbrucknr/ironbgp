//! RFC 4271 §9.2 at egress (issue #77): "A BGP speaker SHOULD NOT advertise a
//! given feasible BGP route from its Adj-RIB-Out if it would produce an UPDATE
//! message containing the same BGP route as was previously advertised."
//!
//! `Route::advertises_same` decides it without encoding. The encoder is the
//! oracle here: for any two routes and any kind of peer, the answer is "the
//! same" exactly when the attributes of the two UPDATEs are equal. The two
//! directions differ in weight. "Different" for equal UPDATEs repeats a route;
//! "the same" for different ones leaves the peer with the old route.

use std::net::{Ipv4Addr, Ipv6Addr};

use ironbgp_rib::{Route, RouteBuilder, Staleness};
use ironbgp_session::message::encode_attributes;
use ironbgp_types::{
    Aggregator, AsPath, Asn, Community, ExtendedCommunity, IpAddress, LargeCommunity, LocalPref,
    Med, NextHop, Nlri, Origin, PeerType,
};
use proptest::prelude::*;

use super::{route_to_attributes, route_v6_to_attributes};

const TO: [PeerType; 3] = [
    PeerType::External,
    PeerType::ConfedMember,
    PeerType::Internal,
];

/// Every way two routes for a prefix can differ, one bit each.
const FIELDS: [&str; 18] = [
    "origin",
    "as_path",
    "next_hop",
    "local_pref",
    "med",
    "communities",
    "large_communities",
    "transitive extended community",
    "non-transitive extended community",
    "cluster_list",
    "atomic_aggregate",
    "aggregator",
    "originator_id",
    "otc",
    "next_hop_required",
    "peer_type",
    "peer_bgp_id",
    "staleness",
];

/// The fields no UPDATE to a `to` peer carries: by hand, from RFC 4456 §8
/// (`ORIGINATOR_ID` and `CLUSTER_LIST` are "optional, non-transitive", and
/// their use is within the AS), RFC 4360 §6 (a non-transitive community leaves
/// a Member-AS but not the AS), and what is local state.
fn never_sent(to: PeerType) -> Vec<&'static str> {
    let mut fields = vec!["next_hop_required", "peer_type", "peer_bgp_id", "staleness"];
    if to != PeerType::Internal {
        fields.extend(["cluster_list", "originator_id"]);
    }
    if to == PeerType::External {
        fields.push("non-transitive extended community");
    }
    fields
}

fn route<A: IpAddress>(nlri: Nlri<A>, next_hops: [NextHop; 2], set: u32) -> Route<A> {
    let on = |field: &str| set & (1 << FIELDS.iter().position(|f| *f == field).unwrap()) != 0;
    let path = if on("as_path") { 64497 } else { 64498 };
    let mut route = RouteBuilder::new(
        nlri,
        if on("origin") {
            Origin::Incomplete
        } else {
            Origin::Igp
        },
        AsPath::from_sequence(vec![Asn::new(path)]),
    )
    .next_hop(next_hops[usize::from(on("next_hop"))])
    .build();
    route.local_pref = on("local_pref").then(|| LocalPref::new(200));
    route.med = on("med").then(|| Med::new(7));
    if on("peer_type") {
        route.peer_type = PeerType::Local;
    }
    if on("peer_bgp_id") {
        route.peer_bgp_id = Some(Ipv4Addr::new(192, 0, 2, 9));
    }
    if on("staleness") {
        route.staleness = Staleness::GrStale;
    }
    let rare = route.rare_mut();
    if on("communities") {
        rare.communities.push(Community::from_parts(64496, 1));
    }
    if on("large_communities") {
        rare.large_communities = vec![LargeCommunity {
            global_administrator: 64496,
            local_data_1: 1,
            local_data_2: 2,
        }]
        .into();
    }
    // RFC 4360 §2: the T bit is 0x40 of the type octet.
    if on("transitive extended community") {
        rare.extended_communities
            .push(ExtendedCommunity::from_bytes([
                0, 2, 0xfb, 0xf0, 0, 0, 0, 1,
            ]));
    }
    if on("non-transitive extended community") {
        rare.extended_communities
            .push(ExtendedCommunity::from_bytes([
                0x40, 4, 0xfb, 0xf0, 0, 0, 0, 1,
            ]));
    }
    if on("cluster_list") {
        rare.cluster_list.push(99);
    }
    rare.atomic_aggregate = on("atomic_aggregate");
    if on("aggregator") {
        rare.aggregator = Some(Aggregator::new(
            Asn::new(64499),
            Ipv4Addr::new(192, 0, 2, 3),
        ));
    }
    if on("originator_id") {
        rare.originator_id = Some(Ipv4Addr::new(192, 0, 2, 4));
    }
    if on("otc") {
        rare.otc = Some(Asn::new(64500));
    }
    rare.next_hop_required = on("next_hop_required");
    route
}

fn v4(set: u32) -> Route<Ipv4Addr> {
    route(
        "198.51.100.0/24".parse().unwrap(),
        [
            NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)),
            NextHop::V4(Ipv4Addr::new(192, 0, 2, 2)),
        ],
        set,
    )
}

fn v6(set: u32) -> Route<Ipv6Addr> {
    route(
        "2001:db8:1::/48".parse().unwrap(),
        [
            NextHop::V6("2001:db8::1".parse().unwrap()),
            NextHop::V6("2001:db8::2".parse().unwrap()),
        ],
        set,
    )
}

fn check(a: u32, b: u32, to: PeerType, four_byte: bool) {
    let differ: Vec<_> = (0..FIELDS.len())
        .filter(|i| (a ^ b) & (1 << i) != 0)
        .map(|i| FIELDS[i])
        .collect();
    let v4_wire = |set| encode_attributes(&route_to_attributes(&v4(set), to, four_byte));
    assert_eq!(
        v4(a).advertises_same(&v4(b), to),
        v4_wire(a) == v4_wire(b),
        "IPv4 to {to:?}, differing in {differ:?}"
    );
    let v6_wire = |set| {
        let (attributes, mp) = route_v6_to_attributes(&v6(set), to, four_byte);
        (encode_attributes(&attributes), format!("{mp:?}"))
    };
    assert_eq!(
        v6(a).advertises_same(&v6(b), to),
        v6_wire(a) == v6_wire(b),
        "IPv6 to {to:?}, differing in {differ:?}"
    );
}

/// One field at a time: a change the peer is never sent is no change, and
/// every other one is.
#[test]
fn only_a_change_the_peer_would_see_is_a_change() {
    for to in TO {
        for (i, field) in FIELDS.iter().enumerate() {
            let changed = 1 << i;
            let unseen = never_sent(to).contains(field);
            assert_eq!(
                v4(0).advertises_same(&v4(changed), to),
                unseen,
                "{field} to {to:?}"
            );
            assert_eq!(
                v4(changed).advertises_same(&v4(0), to),
                unseen,
                "{field} to {to:?}"
            );
            assert_eq!(
                v6(0).advertises_same(&v6(changed), to),
                unseen,
                "{field} to {to:?}"
            );
            check(0, changed, to, true);
        }
    }
}

proptest! {
    /// Any two routes that differ in up to three fields, over any others.
    #[test]
    fn two_routes_are_the_same_exactly_when_their_updates_are(
        a in 0u32..(1 << 18),
        flips in prop::collection::vec(0u32..18, 0..4),
        to in prop::sample::select(TO.to_vec()),
        four_byte in any::<bool>(),
    ) {
        let b = flips.iter().fold(a, |b, f| b ^ (1 << f));
        check(a, b, to, four_byte);
    }
}
