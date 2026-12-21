//! LOCAL_PREF at egress (issue #369), read from the bytes sent.
//!
//! RFC 4271 §5.1.5: "LOCAL_PREF is a well-known attribute that SHALL be
//! included in all UPDATE messages that a given BGP speaker sends to other
//! internal peers. A BGP speaker SHALL calculate the degree of preference for
//! each external route based on the locally-configured policy, and include
//! the degree of preference when advertising a route to its internal peers."
//! And: "A BGP speaker MUST NOT include this attribute in UPDATE messages it
//! sends to external peers, except in the case of BGP Confederations."
//!
//! RFC 5065 §5.2: "the restriction against sending the LOCAL_PREF attribute
//! to peers in a neighboring autonomous system within the same confederation
//! is removed", and §5.3 has members select "the same rules used for
//! information received from members inside the same autonomous system". So
//! a member peer is sent it too, as an internal one is.
//!
//! The degree of preference of a route with no LOCAL_PREF of its own is the
//! one selection gives it, 100 (`LocalPref::DEFAULT`, RFC 4271 leaves the
//! value to local policy). The expected values are written out from those
//! clauses, and read from the encoded UPDATE by a scanner of their own
//! (RFC 4271 §4.3), not from the code under test.

use std::collections::{BTreeSet, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ironbgp_policy::{
    Accept, ActionSequence, AnyCondition, DefaultAction, Policy, SetLocalPref, Term,
};
use ironbgp_rib::{
    AdjRibOut, LocRib, PeerId, Route, RouteBuilder, next_hop::NextHopTreatment,
    oracle::AlwaysReachable,
};
use ironbgp_session::message::BgpMessage;
use ironbgp_types::{AsPath, Asn, IpAddress, LocalPref, NextHop, Nlri, Origin, PeerType};
use proptest::prelude::*;
use tokio::sync::mpsc;

use super::{
    PrefixDecision, PrefixDecisionV6, flush_updates, flush_updates_v6, propagate_prefix,
    propagate_prefix_v6,
};
use crate::daemon::mutants::{Mutant, activate};

/// The type code of LOCAL_PREF (RFC 4271 §4.3 (g)).
const ATTR_LOCAL_PREF: u8 = 5;

const LOCAL_AS: u32 = 64500;
const PUBLIC_AS: u32 = 64496;

fn source() -> PeerId {
    PeerId::from(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)))
}

fn destination() -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3))
}

/// A route learned over eBGP from AS 64497 (so iBGP split horizon does not
/// withhold it from internal peers), with `local_pref` as import policy left
/// it.
fn route_with<A: IpAddress>(nlri: Nlri<A>, next_hop: NextHop, local_pref: Option<u32>) -> Route<A> {
    let mut builder = RouteBuilder::new(
        nlri,
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(64497)]),
    )
    .next_hop(next_hop)
    .peer_type(PeerType::External);
    if let Some(lp) = local_pref {
        builder = builder.local_pref(LocalPref::new(lp));
    }
    builder.build()
}

fn v4_route(local_pref: Option<u32>) -> Route<Ipv4Addr> {
    route_with(
        "198.51.100.0/24".parse().unwrap(),
        NextHop::V4(Ipv4Addr::new(192, 0, 2, 2)),
        local_pref,
    )
}

fn v6_route(local_pref: Option<u32>) -> Route<Ipv6Addr> {
    route_with(
        "2001:db8:1::/48".parse().unwrap(),
        NextHop::V6("2001:db8::2".parse().unwrap()),
        local_pref,
    )
}

/// The path attribute block of an encoded UPDATE (RFC 4271 §4.3).
fn update_attribute_block(update: &[u8]) -> &[u8] {
    assert_eq!(update[18], 2, "not an UPDATE");
    let body = &update[19..];
    let withdrawn = usize::from(u16::from_be_bytes([body[0], body[1]]));
    let rest = &body[2 + withdrawn..];
    let attrs_len = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
    &rest[2..2 + attrs_len]
}

/// Every LOCAL_PREF value in an encoded UPDATE. RFC 4271 §4.3: flags, type
/// code, then a one-octet length, or two with Extended Length (0x10).
/// LOCAL_PREF is well-known (Optional bit 0), transitive (§5: "All well-known
/// attributes MUST be passed along"), and four octets (§4.3 (g)).
fn local_prefs(update: &[u8]) -> Vec<u32> {
    let mut block = update_attribute_block(update);
    let mut found = Vec::new();
    while !block.is_empty() {
        let flags = block[0];
        let code = block[1];
        let (len, header) = if flags & 0x10 != 0 {
            (usize::from(u16::from_be_bytes([block[2], block[3]])), 4)
        } else {
            (usize::from(block[2]), 3)
        };
        if code == ATTR_LOCAL_PREF {
            assert_eq!(flags & 0xc0, 0x40, "LOCAL_PREF flags {flags:#04x}");
            assert_eq!(len, 4, "LOCAL_PREF length");
            let v = &block[header..header + 4];
            found.push(u32::from_be_bytes([v[0], v[1], v[2], v[3]]));
        }
        block = &block[header + len..];
    }
    found
}

fn accept_all<A: IpAddress>() -> Policy<Route<A>> {
    Policy::new(DefaultAction::Accept)
}

fn setting<A: IpAddress + 'static>(action: SetLocalPref) -> Policy<Route<A>>
where
    Route<A>: ironbgp_policy::BgpRoute,
{
    let mut policy = Policy::new(DefaultAction::Accept);
    policy.add_term(Term::new(
        AnyCondition,
        ActionSequence::new().then(action).then(Accept),
    ));
    policy
}

/// The UPDATE that announces `route` to a `peer_type` peer, through the
/// export pipeline: [`propagate_prefix`] (outbound transforms, export policy,
/// Adj-RIB-Out) and [`flush_updates`] (wire attributes).
fn sent_v4(
    route: Route<Ipv4Addr>,
    policy: &Policy<Route<Ipv4Addr>>,
    peer_type: PeerType,
) -> Vec<u8> {
    let nlri = route.nlri;
    let mut loc_rib = LocRib::new();
    loc_rib.insert(source(), route, &AlwaysReachable);
    let mut out = AdjRibOut::new(PeerId::from(destination()), peer_type);
    let decision = propagate_prefix(
        nlri,
        &loc_rib,
        &mut out,
        &HashSet::new(),
        policy,
        peer_type,
        LOCAL_AS,
        PUBLIC_AS,
        &BTreeSet::new(),
        Some(Ipv4Addr::new(192, 0, 2, 1)),
        NextHopTreatment::from(false),
        false,
    );
    assert!(
        matches!(decision, PrefixDecision::Announce(_)),
        "{decision:?}"
    );
    let (tx, mut rx) = mpsc::channel(4);
    let withheld = flush_updates(destination(), vec![decision], 4096, &tx, peer_type, true)
        .expect("channel has room");
    assert!(withheld.0.is_empty());
    let update = rx.try_recv().expect("one UPDATE");
    assert!(rx.try_recv().is_err(), "exactly one UPDATE");
    BgpMessage::Update(update).encode()
}

/// [`sent_v4`] for IPv6 (MP_REACH_NLRI, RFC 4760).
fn sent_v6(
    route: Route<Ipv6Addr>,
    policy: &Policy<Route<Ipv6Addr>>,
    peer_type: PeerType,
) -> Vec<u8> {
    let nlri = route.nlri;
    let mut loc_rib = LocRib::new();
    loc_rib.insert(source(), route, &AlwaysReachable);
    let mut out = AdjRibOut::new(PeerId::from(destination()), peer_type);
    let decision = propagate_prefix_v6(
        nlri,
        &loc_rib,
        &mut out,
        &HashSet::new(),
        policy,
        peer_type,
        LOCAL_AS,
        PUBLIC_AS,
        &BTreeSet::new(),
        Some("2001:db8::1".parse().unwrap()),
        NextHopTreatment::from(false),
        false,
    );
    assert!(
        matches!(decision, PrefixDecisionV6::Announce(_)),
        "{decision:?}"
    );
    let (tx, mut rx) = mpsc::channel(4);
    let withheld = flush_updates_v6(destination(), vec![decision], 4096, &tx, peer_type, true)
        .expect("channel has room");
    assert!(withheld.0.is_empty());
    let update = rx.try_recv().expect("one UPDATE");
    assert!(rx.try_recv().is_err(), "exactly one UPDATE");
    BgpMessage::Update(update).encode()
}

/// What §5.1.5 and RFC 5065 §5.2 require on the wire: the route's degree of
/// preference toward an internal or member peer, nothing toward an external
/// one.
fn expected(peer_type: PeerType, degree: u32) -> Vec<u32> {
    match peer_type {
        PeerType::External => Vec::new(),
        _ => vec![degree],
    }
}

const PEER_TYPES: [PeerType; 3] = [
    PeerType::External,
    PeerType::ConfedMember,
    PeerType::Internal,
];

/// The #369 regression, both families: a route with no LOCAL_PREF of its own
/// reaches an internal or member peer with 100, the degree of preference it
/// was selected with.
#[test]
fn a_route_without_local_pref_is_sent_the_default_to_internal_peers() {
    without_local_pref();
}

fn without_local_pref() {
    for peer_type in PEER_TYPES {
        let want = expected(peer_type, 100);
        let v4 = sent_v4(v4_route(None), &accept_all(), peer_type);
        assert_eq!(local_prefs(&v4), want, "IPv4 to {peer_type:?}");
        let v6 = sent_v6(v6_route(None), &accept_all(), peer_type);
        assert_eq!(local_prefs(&v6), want, "IPv6 to {peer_type:?}");
    }
}

/// A route's own LOCAL_PREF (set by import policy) is the one sent, not the
/// default.
#[test]
fn a_route_with_local_pref_keeps_it() {
    for peer_type in PEER_TYPES {
        let want = expected(peer_type, 250);
        let v4 = sent_v4(v4_route(Some(250)), &accept_all(), peer_type);
        assert_eq!(local_prefs(&v4), want, "IPv4 to {peer_type:?}");
        let v6 = sent_v6(v6_route(Some(250)), &accept_all(), peer_type);
        assert_eq!(local_prefs(&v6), want, "IPv6 to {peer_type:?}");
    }
}

/// Export policy runs first: a value it sets is the one sent, and one it
/// clears is still sent as the default, since §5.1.5 has no exception for
/// policy (an internal peer always gets the attribute). Toward an external
/// peer neither reaches the wire ("MUST NOT include").
#[test]
fn export_policy_sets_the_value_but_cannot_remove_the_attribute() {
    export_policy_sets_the_value();
}

fn export_policy_sets_the_value() {
    for peer_type in PEER_TYPES {
        let want = expected(peer_type, 300);
        let v4 = sent_v4(
            v4_route(None),
            &setting(SetLocalPref::new(LocalPref::new(300))),
            peer_type,
        );
        assert_eq!(local_prefs(&v4), want, "IPv4 set, to {peer_type:?}");
        let v6 = sent_v6(
            v6_route(Some(50)),
            &setting(SetLocalPref::new(LocalPref::new(300))),
            peer_type,
        );
        assert_eq!(local_prefs(&v6), want, "IPv6 set, to {peer_type:?}");

        let want = expected(peer_type, 100);
        let v4 = sent_v4(
            v4_route(Some(250)),
            &setting(SetLocalPref::clear()),
            peer_type,
        );
        assert_eq!(local_prefs(&v4), want, "IPv4 cleared, to {peer_type:?}");
        let v6 = sent_v6(
            v6_route(Some(250)),
            &setting(SetLocalPref::clear()),
            peer_type,
        );
        assert_eq!(local_prefs(&v6), want, "IPv6 cleared, to {peer_type:?}");
    }
}

/// Negative control: with the defect restored (`EgressLocalPrefOff`), both
/// checks above fail: no LOCAL_PREF toward an internal peer, and a
/// policy-set one toward an external peer.
#[test]
fn negative_control_egress_local_pref_off_is_seen() {
    let _on = activate(Mutant::EgressLocalPrefOff);
    for (name, check) in [
        ("without_local_pref", without_local_pref as fn()),
        ("export_policy_sets_the_value", export_policy_sets_the_value),
    ] {
        let failed = std::panic::catch_unwind(check);
        assert!(failed.is_err(), "{name} passed with the defect restored");
    }
}

fn peer_type_strategy() -> impl Strategy<Value = PeerType> {
    prop_oneof![
        Just(PeerType::External),
        Just(PeerType::ConfedMember),
        Just(PeerType::Internal),
    ]
}

proptest! {
    /// Any LOCAL_PREF or none, any peer type, both families: exactly one
    /// LOCAL_PREF toward an internal or member peer, the route's own or 100,
    /// and none toward an external peer.
    #[test]
    fn local_pref_is_sent_exactly_where_rfc_4271_requires(
        local_pref in proptest::option::of(any::<u32>()),
        peer_type in peer_type_strategy(),
    ) {
        let want = expected(peer_type, local_pref.unwrap_or(100));
        let v4 = sent_v4(v4_route(local_pref), &accept_all(), peer_type);
        prop_assert_eq!(local_prefs(&v4), want.clone());
        let v6 = sent_v6(v6_route(local_pref), &accept_all(), peer_type);
        prop_assert_eq!(local_prefs(&v6), want);
    }
}
