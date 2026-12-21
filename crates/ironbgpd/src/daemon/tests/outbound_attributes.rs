use super::*;

#[test]
fn test_prepare_outbound_ebgp_prepends_local_as() {
    let route = ebgp_route_with_lp("10.0.0.0/8");
    let out = prepare_outbound(route, PeerType::External, 65001, 65001, bgp_id(), false);
    assert_eq!(out.as_path.path_length(), 2);
    assert!(out.as_path.contains(Asn::new(65001)));
    assert!(out.as_path.contains(Asn::new(65002)));
}

#[test]
fn test_prepare_outbound_ebgp_rewrites_next_hop() {
    let route = ebgp_route_with_lp("10.0.0.0/8");
    let out = prepare_outbound(route, PeerType::External, 65001, 65001, bgp_id(), false);
    assert_eq!(out.next_hop, Some(NextHop::V4(bgp_id())));
}

#[test]
fn test_prepare_outbound_ebgp_strips_local_pref() {
    let route = ebgp_route_with_lp("10.0.0.0/8");
    let out = prepare_outbound(route, PeerType::External, 65001, 65001, bgp_id(), false);
    assert!(
        out.local_pref.is_none(),
        "LOCAL_PREF must be stripped for eBGP"
    );
}

#[test]
fn test_prepare_outbound_ibgp_preserves_attributes() {
    let route = ibgp_route("10.0.0.0/8");
    let out = prepare_outbound(
        route.clone(),
        PeerType::Internal,
        65001,
        65001,
        bgp_id(),
        false,
    );
    assert_eq!(out.as_path.path_length(), route.as_path.path_length());
    assert_eq!(out.local_pref, route.local_pref);
    assert_eq!(out.next_hop, route.next_hop);
}

// ── route_to_attributes ───────────────────────────────────────────────────

fn route_to_update_for_test(route: &Route<Ipv4Addr>) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: route_to_attributes(route, PeerType::External, true),
        announced: vec![route.nlri],
    }
}

#[test]
fn test_route_to_update_contains_mandatory_attributes() {
    let route = RouteBuilder::new(
        nlri("10.0.0.0/8"),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(65001)]),
    )
    .next_hop(NextHop::V4(Ipv4Addr::new(10, 0, 0, 1)))
    .build();

    let msg = route_to_update_for_test(&route);
    assert_eq!(msg.announced, vec![nlri("10.0.0.0/8")]);
    assert!(msg.withdrawn.is_empty());
    assert!(
        msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::Origin(_)))
    );
    assert!(
        msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::AsPath(_)))
    );
    assert!(
        msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::NextHop(_)))
    );
}

#[test]
fn test_route_to_update_omits_absent_optional_attributes() {
    let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new()).build();
    let msg = route_to_update_for_test(&route);
    assert!(
        !msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::LocalPref(_)))
    );
    assert!(
        !msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::Med(_)))
    );
}

#[test]
fn test_route_to_update_includes_all_optional_attributes() {
    let route = RouteBuilder::new(
        nlri("10.0.0.0/8"),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(65001)]),
    )
    .next_hop(NextHop::V4(Ipv4Addr::new(10, 0, 0, 1)))
    .local_pref(LP::new(150))
    .med(Med::new(100))
    .community(Community::new(0xFFFF_FF01))
    .large_community(LargeCommunity::new(65001, 1, 1))
    .extended_community(ExtendedCommunity::route_target_as2(65001, 1))
    .atomic_aggregate()
    .aggregator(Aggregator::new(Asn::new(65001), Ipv4Addr::new(1, 1, 1, 1)))
    .build();

    // Use Internal peer type so MED and reflector attributes are not stripped.
    let msg = UpdateMessage {
        withdrawn: vec![],
        attributes: route_to_attributes(&route, PeerType::Internal, true),
        announced: vec![route.nlri],
    };
    assert!(
        msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::LocalPref(_)))
    );
    assert!(
        msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::Med(_)))
    );
    assert!(
        msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::Communities(_)))
    );
    assert!(
        msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::LargeCommunities(_)))
    );
    assert!(
        msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::ExtendedCommunities(_)))
    );
    assert!(
        msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::AtomicAggregate))
    );
    assert!(
        msg.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::Aggregator(_)))
    );
}

// Finding F (RFC 4456 §8) — eBGP attribute stripping: ORIGINATOR_ID and
// CLUSTER_LIST MUST be stripped before advertising to eBGP peers. Which MEDs an
// eBGP peer is sent (finding G, RFC 4271 §5.1.4) is decided before the
// attributes are built: `outbound::med_egress_tests`.

#[test]
fn test_route_to_attributes_ibgp_preserves_med() {
    let route = RouteBuilder::new(
        nlri("10.0.0.0/8"),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(65001)]),
    )
    .next_hop(NextHop::V4(Ipv4Addr::new(10, 0, 0, 1)))
    .med(Med::new(100))
    .build();

    let attrs = route_to_attributes(&route, PeerType::Internal, true);
    assert!(
        attrs.iter().any(|a| matches!(a, PathAttribute::Med(_))),
        "MED must be preserved for iBGP peers"
    );
}

#[test]
fn test_route_to_attributes_ebgp_strips_originator_id_and_cluster_list() {
    let mut route = RouteBuilder::new(
        nlri("10.0.0.0/8"),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(65001)]),
    )
    .next_hop(NextHop::V4(Ipv4Addr::new(10, 0, 0, 1)))
    .build();
    route.rare_mut().originator_id = Some("1.1.1.1".parse::<Ipv4Addr>().unwrap());
    route.rare_mut().cluster_list = vec![0x0101_0101u32];

    let attrs = route_to_attributes(&route, PeerType::External, true);
    assert!(
        !attrs
            .iter()
            .any(|a| matches!(a, PathAttribute::OriginatorId(_))),
        "ORIGINATOR_ID must be stripped for eBGP peers (RFC 4456 §8)"
    );
    assert!(
        !attrs
            .iter()
            .any(|a| matches!(a, PathAttribute::ClusterList(_))),
        "CLUSTER_LIST must be stripped for eBGP peers (RFC 4456 §8)"
    );
}

/// Toward a peer in another Member-AS of our confederation, ORIGINATOR_ID and
/// CLUSTER_LIST are left out, as toward an external peer.
///
/// RFC 4456 §8 makes both "optional, non-transitive", and ORIGINATOR_ID
/// "will carry the BGP Identifier of the originator of the route in the local
/// AS". RFC 5065 §4: "A member of a BGP confederation MUST use its Member-AS
/// Number in all transactions with peers that are members of the same
/// confederation", so toward a `ConfedMember` peer the local AS is our
/// Member-AS, and that peer is outside it. RFC 5065 §5.2 lifts the
/// AS-boundary rules for exactly three attributes, "an unchanged NEXT_HOP and
/// MULTI_EXIT_DISC" and LOCAL_PREF ("the restriction against sending the
/// LOCAL_PREF attribute to peers in a neighboring autonomous system within
/// the same confederation is removed"); it says nothing of ORIGINATOR_ID or
/// CLUSTER_LIST, and neither does RFC 4456. So nothing requires them to
/// cross the boundary, and route reflection gives them no meaning beyond it:
/// RFC 4456 §5, "The internal peers of an RR are divided into two groups",
/// and "An RR along with its client peers form a cluster". LOCAL_PREF and
/// MED, which §5.2
/// does let across, are checked alongside to show the route is otherwise
/// sent as to an internal peer.
#[test]
fn route_to_attributes_strips_rr_attributes_toward_a_confed_member() {
    let mut route = RouteBuilder::new(
        nlri("10.0.0.0/8"),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(65001)]),
    )
    .next_hop(NextHop::V4(Ipv4Addr::new(10, 0, 0, 1)))
    .local_pref(LP::new(150))
    .med(Med::new(20))
    .build();
    route.rare_mut().originator_id = Some(Ipv4Addr::new(192, 0, 2, 7));
    route.rare_mut().cluster_list = vec![1, 2];

    let attrs = route_to_attributes(&route, PeerType::ConfedMember, true);

    assert!(
        !attrs.iter().any(|a| matches!(
            a,
            PathAttribute::OriginatorId(_) | PathAttribute::ClusterList(_)
        )),
        "{attrs:?}"
    );
    assert!(attrs.contains(&PathAttribute::LocalPref(150)), "{attrs:?}");
    assert!(attrs.contains(&PathAttribute::Med(20)), "{attrs:?}");
}

/// The same for an IPv6 route.
#[test]
fn route_v6_to_attributes_strips_rr_attributes_toward_a_confed_member() {
    let mut route = RouteBuilder::new(nlri_v6("2001:db8::/32"), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V6("2001:db8::1".parse().unwrap()))
        .local_pref(LP::new(150))
        .med(Med::new(20))
        .build();
    route.rare_mut().originator_id = Some(Ipv4Addr::new(192, 0, 2, 7));
    route.rare_mut().cluster_list = vec![1, 2];

    let (attrs, _) = crate::outbound::route_v6_to_attributes(&route, PeerType::ConfedMember, true);

    assert!(
        !attrs.iter().any(|a| matches!(
            a,
            PathAttribute::OriginatorId(_) | PathAttribute::ClusterList(_)
        )),
        "{attrs:?}"
    );
    assert!(attrs.contains(&PathAttribute::LocalPref(150)), "{attrs:?}");
    assert!(attrs.contains(&PathAttribute::Med(20)), "{attrs:?}");
}

#[test]
fn test_route_to_attributes_ibgp_preserves_rr_attributes() {
    let mut route = RouteBuilder::new(
        nlri("10.0.0.0/8"),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(65001)]),
    )
    .next_hop(NextHop::V4(Ipv4Addr::new(10, 0, 0, 1)))
    .build();
    route.rare_mut().originator_id = Some("1.1.1.1".parse::<Ipv4Addr>().unwrap());
    route.rare_mut().cluster_list = vec![0x0101_0101u32];

    let attrs = route_to_attributes(&route, PeerType::Internal, true);
    assert!(
        attrs
            .iter()
            .any(|a| matches!(a, PathAttribute::OriginatorId(_))),
        "ORIGINATOR_ID must be preserved for iBGP peers"
    );
    assert!(
        attrs
            .iter()
            .any(|a| matches!(a, PathAttribute::ClusterList(_))),
        "CLUSTER_LIST must be preserved for iBGP peers"
    );
}

// ── RFC 8092 §3: no duplicate large community leaves the daemon ──────────────

/// The `LARGE_COMMUNITY` values in the bytes `attributes` encode to, read back
/// by walking the bytes (the decoder removes duplicates itself, so it cannot
/// tell whether any were sent).
fn encoded_large_communities(attributes: Vec<PathAttribute>) -> Vec<Vec<u8>> {
    let message = ironbgp_session::message::BgpMessage::Update(UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced: vec![],
    })
    .encode();
    // header(19) | withdrawn length(2) | attributes length(2) | attributes
    let mut attributes = &message[23..];
    let mut found = Vec::new();
    while !attributes.is_empty() {
        let extended = attributes[0] & 0x10 != 0;
        let (len, header) = if extended {
            (
                usize::from(u16::from_be_bytes([attributes[2], attributes[3]])),
                4,
            )
        } else {
            (usize::from(attributes[2]), 3)
        };
        if attributes[1] == 32 {
            found.extend(
                attributes[header..header + len]
                    .chunks(12)
                    .map(<[u8]>::to_vec),
            );
        }
        attributes = &attributes[header + len..];
    }
    found
}

/// A route that arrived at the builder with a duplicate, and then had the same
/// community added by policy twice more.
fn route_with_repeated_large_community<A: ironbgp_types::IpAddress>(nlri: Nlri<A>) -> Route<A> {
    use ironbgp_policy::{Action, AddLargeCommunity};
    let repeated = LargeCommunity::new(65001, 1, 2);
    let mut route = RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
        .large_community(repeated)
        .large_community(LargeCommunity::new(65001, 1, 3))
        .large_community(repeated)
        .build();
    AddLargeCommunity::new(repeated).apply(&mut route);
    AddLargeCommunity::new(repeated).apply(&mut route);
    route
}

fn two_distinct() -> [Vec<u8>; 2] {
    [2u32, 3].map(|last| {
        [65001u32, 1, last]
            .iter()
            .flat_map(|f| f.to_be_bytes())
            .collect()
    })
}

#[test]
fn ipv4_export_carries_each_large_community_once() {
    let route = route_with_repeated_large_community(nlri("10.0.0.0/8"));
    assert_eq!(route.large_communities().len(), 2, "stored as a set");
    for peer_type in [PeerType::External, PeerType::Internal] {
        let attributes = route_to_attributes(&route, peer_type, true);
        assert_eq!(encoded_large_communities(attributes), two_distinct());
    }
}

#[test]
fn ipv6_export_carries_each_large_community_once() {
    let route = route_with_repeated_large_community::<Ipv6Addr>("2001:db8::/32".parse().unwrap());
    for peer_type in [PeerType::External, PeerType::Internal] {
        let (attributes, _) = crate::outbound::route_v6_to_attributes(&route, peer_type, true);
        assert_eq!(encoded_large_communities(attributes), two_distinct());
    }
}
