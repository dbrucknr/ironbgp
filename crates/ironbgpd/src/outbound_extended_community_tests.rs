//! RFC 4360 §6 at egress: non-transitive extended communities (issue #549).
//!
//! "If a route has a non-transitivity extended community, then before
//! advertising the route across the Autonomous System boundary the community
//! SHOULD be removed from the route. However, the community SHOULD NOT be
//! removed when advertising the route across the BGP Confederation boundary."
//!
//! The T bit is 0x40 of the first type octet (RFC 4360 §2: "Value 1: The
//! community is non-transitive across ASes"). RFC 7153 §5.1 keeps that
//! meaning in every range: transitive types are 0x00-0x3F and 0x80-0xBF,
//! non-transitive ones 0x40-0x7F and 0xC0-0xFF.
//!
//! The expected results here are written out by hand from those clauses, and
//! the verdict is read from the encoded bytes by a scanner of its own, so it
//! does not lean on the code under test.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ironbgp_policy::{
    Accept, Action, ActionSequence, AnyCondition, BgpRoute, Decision, DefaultAction, Policy, Term,
};
use ironbgp_rib::{
    AdjRibOut, LocRib, PeerId, Route, RouteBuilder, next_hop::NextHopTreatment,
    oracle::AlwaysReachable,
};
use ironbgp_session::message::{BgpMessage, encode_attributes};
use ironbgp_types::{AsPath, Asn, ExtendedCommunity, IpAddress, NextHop, Nlri, Origin, PeerType};
use proptest::prelude::*;
use tokio::sync::mpsc;

use super::{
    PrefixDecision, PrefixDecisionV6, flush_updates, flush_updates_v6, propagate_prefix,
    propagate_prefix_v6, route_to_attributes, route_v6_to_attributes,
};

/// The type code of EXTENDED COMMUNITIES (RFC 4360 §2).
const ATTR_EXTENDED_COMMUNITIES: u8 = 16;

// Non-transitive: T bit set.
/// Non-transitive two-octet AS-specific (RFC 7153 §5.1.2, type 0x40).
const NT_AS2: [u8; 8] = [0x40, 0x04, 0xfb, 0xf0, 0, 0, 0, 1];
/// Non-transitive opaque (type 0x43).
const NT_OPAQUE: [u8; 8] = [0x43, 0x00, 0, 0, 0, 0, 0, 2];
/// Non-transitive experimental use (type 0xC0): I bit and T bit both set.
const NT_EXPERIMENTAL: [u8; 8] = [0xc0, 0x01, 0, 0, 0, 0, 0, 3];
// Transitive: T bit clear.
/// Route Target, two-octet AS (RFC 4360 §4, type 0x00 sub-type 0x02).
const T_ROUTE_TARGET: [u8; 8] = [0x00, 0x02, 0xfb, 0xf0, 0, 0, 0, 4];
/// Generic transitive experimental use (RFC 7153 §5.1.1, type 0x80): the I
/// bit alone does not make a community non-transitive.
const T_EXPERIMENTAL: [u8; 8] = [0x80, 0x00, 0, 0, 0, 0, 0, 5];

/// A route's extended communities and what each kind of peer must receive.
struct Case {
    name: &'static str,
    communities: &'static [[u8; 8]],
    /// What an external peer receives. Empty: no EXTENDED COMMUNITIES
    /// attribute at all.
    to_external: &'static [[u8; 8]],
}

const CASES: &[Case] = &[
    Case {
        name: "mixed",
        communities: &[
            NT_AS2,
            T_ROUTE_TARGET,
            NT_EXPERIMENTAL,
            T_EXPERIMENTAL,
            NT_OPAQUE,
        ],
        to_external: &[T_ROUTE_TARGET, T_EXPERIMENTAL],
    },
    Case {
        name: "all non-transitive",
        communities: &[NT_AS2, NT_OPAQUE, NT_EXPERIMENTAL],
        to_external: &[],
    },
    Case {
        name: "transitive only",
        communities: &[T_ROUTE_TARGET, T_EXPERIMENTAL],
        to_external: &[T_ROUTE_TARGET, T_EXPERIMENTAL],
    },
];

/// Our AS and the one an external peer sees. In a confederation `local` is
/// our Member-AS Number and `public` the confederation identifier.
#[derive(Debug, Clone, Copy)]
struct Speaker {
    local_as: u32,
    public_as: u32,
}

const PLAIN: Speaker = Speaker {
    local_as: 64496,
    public_as: 64496,
};
const CONFED_MEMBER: Speaker = Speaker {
    local_as: 64512,
    public_as: 64496,
};

/// Every peer kind, and whether RFC 4360 §6 removes non-transitive
/// communities toward it.
///
/// - External, plain AS: across an AS boundary. Removed.
/// - External, while we are a confederation member: the peer is outside the
///   confederation, which it sees as one AS (RFC 5065 §1.2). Removed.
/// - ConfedMember: another Member-AS of our confederation, across the
///   confederation boundary the second sentence exempts. Kept.
/// - Internal: no boundary. Kept.
const PEERS: &[(PeerType, Speaker, bool)] = &[
    (PeerType::External, PLAIN, true),
    (PeerType::External, CONFED_MEMBER, true),
    (PeerType::ConfedMember, CONFED_MEMBER, false),
    (PeerType::Internal, PLAIN, false),
    (PeerType::Internal, CONFED_MEMBER, false),
];

fn source() -> PeerId {
    PeerId::from(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)))
}

fn destination() -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3))
}

fn route_with<A: IpAddress>(nlri: Nlri<A>, next_hop: NextHop, ecs: &[[u8; 8]]) -> Route<A> {
    // Learned over eBGP from AS 64497, so iBGP split horizon does not
    // withhold it from internal peers.
    let mut builder = RouteBuilder::new(
        nlri,
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(64497)]),
    )
    .next_hop(next_hop);
    for &ec in ecs {
        builder = builder.extended_community(ExtendedCommunity::from_bytes(ec));
    }
    builder.build()
}

fn v4_route(ecs: &[[u8; 8]]) -> Route<Ipv4Addr> {
    route_with(
        "198.51.100.0/24".parse().unwrap(),
        NextHop::V4(Ipv4Addr::new(192, 0, 2, 2)),
        ecs,
    )
}

fn v6_route(ecs: &[[u8; 8]]) -> Route<Ipv6Addr> {
    route_with(
        "2001:db8:1::/48".parse().unwrap(),
        NextHop::V6("2001:db8::2".parse().unwrap()),
        ecs,
    )
}

/// The value of every attribute of type `type_code` in an encoded path
/// attribute block, in order. Written from RFC 4271 §4.3: flags, type code,
/// then a one-octet length, or two octets with the Extended Length bit
/// (0x10).
fn attribute_values(mut block: &[u8], type_code: u8) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    while !block.is_empty() {
        let flags = block[0];
        let code = block[1];
        let (len, header) = if flags & 0x10 != 0 {
            (usize::from(u16::from_be_bytes([block[2], block[3]])), 4)
        } else {
            (usize::from(block[2]), 3)
        };
        if code == type_code {
            // Optional and transitive (RFC 4360 §2).
            assert_eq!(
                flags & 0xc0,
                0xc0,
                "EXTENDED COMMUNITIES flags {flags:#04x}"
            );
            found.push(block[header..header + len].to_vec());
        }
        block = &block[header + len..];
    }
    found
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

/// What the EXTENDED COMMUNITIES attribute must hold on the wire: absent when
/// there is nothing to send, otherwise the communities in order.
fn expected_wire(ecs: &[[u8; 8]]) -> Vec<Vec<u8>> {
    if ecs.is_empty() {
        Vec::new()
    } else {
        vec![ecs.concat()]
    }
}

fn export_policy<A: IpAddress>() -> Policy<Route<A>> {
    Policy::new(DefaultAction::Accept)
}

/// The bytes of the UPDATE that announces `route` to a `peer_type` peer,
/// through the export pipeline: [`propagate_prefix`] (outbound transforms,
/// export policy, Adj-RIB-Out) and [`flush_updates`] (wire attributes).
fn sent_v4(
    route: Route<Ipv4Addr>,
    policy: &Policy<Route<Ipv4Addr>>,
    peer_type: PeerType,
    speaker: Speaker,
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
        speaker.local_as,
        speaker.public_as,
        &std::collections::BTreeSet::new(),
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
    speaker: Speaker,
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
        speaker.local_as,
        speaker.public_as,
        &std::collections::BTreeSet::new(),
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

/// The issue #549 regression, both families, on the bytes sent.
#[test]
fn non_transitive_extended_communities_stop_at_an_as_boundary_on_the_wire() {
    for case in CASES {
        for &(peer_type, speaker, removes) in PEERS {
            let want = expected_wire(if removes {
                case.to_external
            } else {
                case.communities
            });
            let context = format!("{} to {peer_type:?} from {speaker:?}", case.name);

            let v4 = sent_v4(
                v4_route(case.communities),
                &export_policy(),
                peer_type,
                speaker,
            );
            let got = attribute_values(update_attribute_block(&v4), ATTR_EXTENDED_COMMUNITIES);
            assert_eq!(got, want, "IPv4, {context}");

            let v6 = sent_v6(
                v6_route(case.communities),
                &export_policy(),
                peer_type,
                speaker,
            );
            let got = attribute_values(update_attribute_block(&v6), ATTR_EXTENDED_COMMUNITIES);
            assert_eq!(got, want, "IPv6, {context}");
        }
    }
}

/// The exact octets of the IPv4 mixed case to an ordinary external peer: one
/// EXTENDED COMMUNITIES attribute, flags Optional|Transitive, length 16, the
/// two transitive communities in their received order.
#[test]
fn the_mixed_set_reaches_an_external_peer_as_these_octets() {
    let update = sent_v4(
        v4_route(CASES[0].communities),
        &export_policy(),
        PeerType::External,
        PLAIN,
    );
    let block = update_attribute_block(&update);
    let want: &[u8] = &[
        0xc0, 0x10, 0x10, // flags, type 16, length 16
        0x00, 0x02, 0xfb, 0xf0, 0, 0, 0, 4, // T_ROUTE_TARGET
        0x80, 0x00, 0, 0, 0, 0, 0, 5, // T_EXPERIMENTAL
    ];
    assert!(
        block.windows(want.len()).any(|w| w == want),
        "attribute block {block:02x?} lacks {want:02x?}"
    );
    // And no non-transitive community anywhere in the message.
    for nt in [NT_AS2, NT_OPAQUE, NT_EXPERIMENTAL] {
        assert!(
            !update.windows(8).any(|w| w == nt),
            "{nt:02x?} sent in {update:02x?}"
        );
    }
}

/// Appends an extended community: an export policy action that the daemon
/// does not offer through configuration (it has no extended-community
/// action), written here to fix where the removal stands relative to policy.
struct AppendExtendedCommunity(ExtendedCommunity);

impl<R: BgpRoute> Action<R> for AppendExtendedCommunity {
    fn apply(&self, route: &mut R) -> Decision {
        let mut ecs = route.extended_communities().to_vec();
        ecs.push(self.0);
        route.set_extended_communities(ecs);
        Decision::Next
    }
}

fn appending<A: IpAddress + 'static>(ec: [u8; 8]) -> Policy<Route<A>> {
    let mut policy = Policy::new(DefaultAction::Accept);
    policy.add_term(Term::new(
        AnyCondition,
        ActionSequence::new()
            .then(AppendExtendedCommunity(ExtendedCommunity::from_bytes(ec)))
            .then(Accept),
    ));
    policy
}

/// RFC 4360 §6 judges the route "before advertising the route across the
/// Autonomous System boundary", so a non-transitive community an export
/// policy adds is removed too: the removal comes after export policy.
#[test]
fn a_non_transitive_community_added_by_export_policy_is_removed_too() {
    for &(peer_type, speaker, removes) in PEERS {
        let want = expected_wire(if removes {
            &[T_ROUTE_TARGET]
        } else {
            &[T_ROUTE_TARGET, NT_OPAQUE]
        });
        let v4 = sent_v4(
            v4_route(&[T_ROUTE_TARGET]),
            &appending(NT_OPAQUE),
            peer_type,
            speaker,
        );
        let got = attribute_values(update_attribute_block(&v4), ATTR_EXTENDED_COMMUNITIES);
        assert_eq!(got, want, "IPv4 to {peer_type:?} from {speaker:?}");

        let v6 = sent_v6(
            v6_route(&[T_ROUTE_TARGET]),
            &appending(NT_OPAQUE),
            peer_type,
            speaker,
        );
        let got = attribute_values(update_attribute_block(&v6), ATTR_EXTENDED_COMMUNITIES);
        assert_eq!(got, want, "IPv6 to {peer_type:?} from {speaker:?}");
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
    /// Any set of extended communities, any type octet, repeats allowed: an
    /// external peer is sent exactly those whose type octet has bit 0x40
    /// clear, in order, and no attribute if there are none; every other peer
    /// is sent all of them.
    #[test]
    fn only_transitive_extended_communities_leave_the_as(
        ecs in prop::collection::vec(any::<[u8; 8]>(), 0..12),
        peer_type in peer_type_strategy(),
        four_byte in any::<bool>(),
    ) {
        let want: Vec<[u8; 8]> = if peer_type == PeerType::External {
            ecs.iter().copied().filter(|ec| ec[0] & 0x40 == 0).collect()
        } else {
            ecs.clone()
        };
        let want = expected_wire(&want);

        let v4 = encode_attributes(&route_to_attributes(&v4_route(&ecs), peer_type, four_byte));
        prop_assert_eq!(&attribute_values(&v4, ATTR_EXTENDED_COMMUNITIES), &want);

        let v6 = encode_attributes(
            &route_v6_to_attributes(&v6_route(&ecs), peer_type, four_byte).0,
        );
        prop_assert_eq!(&attribute_values(&v6, ATTR_EXTENDED_COMMUNITIES), &want);
    }
}
