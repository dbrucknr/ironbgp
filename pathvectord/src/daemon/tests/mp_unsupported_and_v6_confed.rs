//! Two UPDATE-handling paths in `daemon/route.rs` that no other test reached:
//! an MP_UNREACH_NLRI for an address family the daemon does not carry, and
//! a malformed AS_PATH (RFC 5065 §5) on an UPDATE whose only announcement is
//! an IPv6 route in MP_REACH_NLRI.
//!
//! Expectations come from the RFC text, fetched from rfc-editor.org:
//!
//! - RFC 4760 §4, MP_UNREACH_NLRI: the AFI "in combination with the
//!   Subsequent Address Family Identifier field identifies ... the semantics
//!   of the Network Layer Reachability Information that follows", and the
//!   withdrawn routes' "semantics of NLRI is identified by a combination of
//!   <AFI, SAFI> carried in the attribute." A withdrawal for <1, 2> (IPv4
//!   multicast) therefore names a different route from <1, 1> (IPv4
//!   unicast), even for the same prefix.
//! - RFC 5065 §5: "It is an error for a BGP speaker to receive an UPDATE
//!   message with an AS_PATH attribute that contains AS_CONFED_SEQUENCE or
//!   AS_CONFED_SET segments from a neighbor that is not located in the same
//!   confederation. ... it SHALL treat the message as having a malformed
//!   AS_PATH according to the procedures of [BGP-4], Section 6.3".
//! - RFC 7606 §3(e) amends that procedure: "Treat-as-withdraw MUST be used
//!   for the cases that specify a session reset and involve any of the
//!   attributes ORIGIN, AS_PATH, ...". §2 defines treat-as-withdraw: the
//!   contained routes are treated "as though all contained routes had been
//!   withdrawn just as if they had been listed in the WITHDRAWN ROUTES field
//!   (or in the MP_UNREACH_NLRI attribute if appropriate)". So an IPv6 route
//!   the peer announced earlier leaves the Adj-RIB-In and the Loc-RIB, and
//!   no NOTIFICATION is sent.
//!
//! Every fixture is an UPDATE the session's decoder can hand to
//! `handle_update`: at most one MP_REACH_NLRI and one MP_UNREACH_NLRI (RFC
//! 7606 §3(g) resets the session otherwise), and the mandatory attributes an
//! announcement needs.

use super::*;

/// Runs one UPDATE through `handle_update` against the given tables, from
/// an external peer with no confederation configured.
fn apply(
    msg: UpdateMessage,
    ari: &mut AdjRibIn<Ipv4Addr>,
    rib: &mut LocRib<Ipv4Addr>,
    ari_v6: &mut AdjRibIn<Ipv6Addr>,
    rib_v6: &mut LocRib<Ipv6Addr>,
) -> Option<NotificationMessage> {
    handle_update(
        peer(),
        msg,
        ari,
        rib,
        ari_v6,
        rib_v6,
        &accept_all(),
        &accept_all_v6(),
        PeerType::External,
        None,
        &AlwaysReachable,
        &AlwaysReachable,
        65002,
        None,
        None,
        None,
    )
    .notification
}

fn unicast_v4_announcement(prefix: &str) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65009)])),
            PathAttribute::NextHop(Ipv4Addr::new(10, 0, 0, 2)),
        ],
        announced: vec![nlri(prefix)],
    }
}

fn v6_announcement(prefix: &str, as_path: AsPath) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(as_path),
            PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6("2001:db8::2".parse().unwrap()),
                prefixes: vec![Prefix::V6(nlri_v6(prefix))],
            }),
        ],
        announced: vec![],
    }
}

/// RFC 4760 §4: an MP_UNREACH_NLRI for IPv4 multicast withdraws IPv4
/// multicast routes. It must not remove the peer's IPv4 unicast route for
/// the same prefix, and it is not an error that resets the session.
#[test]
fn mp_unreach_for_ipv4_multicast_leaves_the_unicast_route() {
    let p = peer();
    let mut ari = AdjRibIn::new(p);
    let mut rib = LocRib::new();
    let mut ari_v6 = AdjRibIn::new(p);
    let mut rib_v6 = LocRib::new();

    let n = apply(
        unicast_v4_announcement("10.0.0.0/8"),
        &mut ari,
        &mut rib,
        &mut ari_v6,
        &mut rib_v6,
    );
    assert!(n.is_none(), "setup announcement was refused: {n:?}");
    assert!(rib.best(&nlri("10.0.0.0/8")).is_some());

    let n = apply(
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
                afi_safi: AfiSafi::IPV4_MULTICAST,
                prefixes: vec![Prefix::V4(nlri("10.0.0.0/8"))],
            })],
            announced: vec![],
        },
        &mut ari,
        &mut rib,
        &mut ari_v6,
        &mut rib_v6,
    );

    assert!(
        n.is_none(),
        "a withdrawal for another <AFI, SAFI> is not an UPDATE error: {n:?}"
    );
    assert!(
        rib.best(&nlri("10.0.0.0/8")).is_some(),
        "the IPv4 multicast withdrawal removed the IPv4 unicast route"
    );
    assert_eq!(ari.len(), 1, "the unicast Adj-RIB-In entry must remain");
}

/// RFC 4760 §4, alongside the classic fields: one UPDATE withdraws an IPv4
/// unicast route in WITHDRAWN ROUTES and carries a single MP_UNREACH_NLRI
/// for IPv4 multicast naming another prefix. The unicast withdrawal takes
/// effect; the multicast one leaves the unicast route for its prefix.
///
/// Only one MP_UNREACH_NLRI: RFC 7606 §3(g) — "If the MP_REACH_NLRI
/// attribute or the MP_UNREACH_NLRI [RFC4760] attribute appears more than
/// once in the UPDATE message, then a NOTIFICATION message MUST be sent
/// with the Error Subcode \"Malformed Attribute List\"" — so an UPDATE with
/// two never reaches `handle_update` (the decoder resets the session; see
/// `transport::tests::error_paths::duplicate_mp_unreach_on_the_wire_resets_the_session`).
#[test]
fn mp_unreach_for_ipv4_multicast_beside_a_classic_withdrawal() {
    let p = peer();
    let mut ari = AdjRibIn::new(p);
    let mut rib = LocRib::new();
    let mut ari_v6 = AdjRibIn::new(p);
    let mut rib_v6 = LocRib::new();
    for prefix in ["10.0.0.0/8", "10.1.0.0/16"] {
        let n = apply(
            unicast_v4_announcement(prefix),
            &mut ari,
            &mut rib,
            &mut ari_v6,
            &mut rib_v6,
        );
        assert!(n.is_none(), "setup announcement was refused: {n:?}");
    }

    let n = apply(
        UpdateMessage {
            withdrawn: vec![nlri("10.1.0.0/16")],
            attributes: vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
                afi_safi: AfiSafi::IPV4_MULTICAST,
                prefixes: vec![Prefix::V4(nlri("10.0.0.0/8"))],
            })],
            announced: vec![],
        },
        &mut ari,
        &mut rib,
        &mut ari_v6,
        &mut rib_v6,
    );

    assert!(n.is_none(), "{n:?}");
    assert!(
        rib.best(&nlri("10.1.0.0/16")).is_none(),
        "the classic withdrawal must take effect"
    );
    assert!(
        rib.best(&nlri("10.0.0.0/8")).is_some(),
        "the IPv4 multicast withdrawal removed the IPv4 unicast route"
    );
}

/// RFC 5065 §5 + RFC 7606 §3(e) and §2: an external peer re-announces its
/// IPv6 route with an AS_CONFED_SEQUENCE in AS_PATH. The UPDATE is
/// treat-as-withdraw: the earlier route leaves both tables, the malformed
/// one is not installed, and no NOTIFICATION is sent.
#[test]
fn confed_segment_from_external_peer_withdraws_its_ipv6_route() {
    let p = peer();
    let mut ari = AdjRibIn::new(p);
    let mut rib = LocRib::new();
    let mut ari_v6 = AdjRibIn::new(p);
    let mut rib_v6 = LocRib::new();

    let n = apply(
        v6_announcement(
            "2001:db8:1::/48",
            AsPath::from_sequence(vec![Asn::new(65009)]),
        ),
        &mut ari,
        &mut rib,
        &mut ari_v6,
        &mut rib_v6,
    );
    assert!(n.is_none(), "setup announcement was refused: {n:?}");
    assert!(rib_v6.best(&nlri_v6("2001:db8:1::/48")).is_some());

    let n = apply(
        v6_announcement(
            "2001:db8:1::/48",
            AsPath::from_segments(vec![
                pathvector_types::AsPathSegment::ConfedSequence(vec![Asn::new(65100)]),
                pathvector_types::AsPathSegment::Sequence(vec![Asn::new(65009)]),
            ]),
        ),
        &mut ari,
        &mut rib,
        &mut ari_v6,
        &mut rib_v6,
    );

    assert!(
        n.is_none(),
        "RFC 7606 §3(e): treat-as-withdraw, not a session reset; got {n:?}"
    );
    assert!(
        rib_v6.best(&nlri_v6("2001:db8:1::/48")).is_none(),
        "the earlier IPv6 route must be withdrawn from the Loc-RIB"
    );
    assert!(
        ari_v6.is_empty(),
        "treat-as-withdraw removes the route from the Adj-RIB-In"
    );
}
