//! The Partial bit on routes the daemon passes on (issue #511, ADR-119).
//!
//! RFC 4271 §5: "If a path with a recognized, transitive optional attribute is
//! accepted and passed along to other BGP peers and the Partial bit in the
//! Attribute Flags octet is set to 1 by some previous AS, it MUST NOT be set
//! back to 0 by the current AS."
//!
//! UPDATEs go in and are read back as bytes, so the flags are the ones on the
//! wire.

use ironbgp_session::message::{AsnWidth, BgpMessage};
use ironbgp_types::Aggregator;

use super::*;

const FROM: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const EXTERNAL: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 3);
const INTERNAL: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 4);
/// An external peer without the four-octet AS capability.
const TWO_OCTET: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 5);
/// The AS of `FROM`: not mappable to two octets (RFC 6793 §1).
const WIDE_AS: u32 = 131_072;
const LOCAL_AS: u32 = 65001;

type Receivers = HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>;

/// AGGREGATOR, COMMUNITIES, EXTENDED_COMMUNITIES, LARGE_COMMUNITY and
/// ONLY_TO_CUSTOMER: type code and value (RFC 4271 §4.3 g, RFC 1997,
/// RFC 4360 §2, RFC 8092 §3, RFC 9234 §5).
const RECOGNISED: [(u8, &[u8]); 5] = [
    (7, &[0, 2, 0, 0, 192, 0, 2, 9]),
    (8, &[0xfd, 0xea, 0, 1]),
    (16, &[0, 2, 0xfd, 0xea, 0, 0, 0, 1]),
    (32, &[0, 0, 0xfd, 0xea, 0, 0, 0, 1, 0, 0, 0, 2]),
    (35, &[0, 0, 0xfd, 0xea]),
];

/// The sessions run over the family whose routes are sent, so that there is an
/// address of ours to be the next hop toward an external peer.
fn setup(v6: bool) -> (DaemonState, Receivers) {
    let peers = [
        (FROM, WIDE_AS, PeerType::External),
        (EXTERNAL, 65003, PeerType::External),
        (INTERNAL, LOCAL_AS, PeerType::Internal),
        (TWO_OCTET, 65005, PeerType::External),
    ];
    let (mut state, mut rxs) = make_state(LOCAL_AS, &peers.map(|(ip, asn, _)| (ip.into(), asn)));
    for (ip, asn, kind) in peers {
        let mut caps = vec![
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ];
        if ip != TWO_OCTET {
            caps.push(Capability::FourByteAsn(asn));
        }
        let local = v6.then_some(IpAddr::V6(INJECTED_LOCAL_V6));
        state.on_established(ip.into(), ip, kind, asn, 90, &caps, local);
    }
    drain_all(&mut rxs);
    (state, rxs)
}

fn attribute(flags: u8, type_code: u8, value: &[u8]) -> Vec<u8> {
    let mut a = vec![flags, type_code, u8::try_from(value.len()).unwrap()];
    a.extend_from_slice(value);
    a
}

/// An UPDATE from `FROM` with each of [`RECOGNISED`] whose bit is in
/// `present`, with the Partial bit if in `partial`: 198.51.100.0/24, or
/// 2001:db8:1::/48 in MP_REACH_NLRI (RFC 4760 §3).
fn received(v6: bool, present: u8, partial: u8) -> UpdateMessage {
    let mut attrs = Vec::new();
    if v6 {
        let next_hop = "2001:db8::2".parse::<std::net::Ipv6Addr>().unwrap();
        let mut value = vec![0, 2, 1, 16];
        value.extend_from_slice(&next_hop.octets());
        value.extend_from_slice(&[0, 48, 0x20, 0x01, 0x0d, 0xb8, 0, 1]);
        attrs.extend(attribute(0x80, 14, &value));
    }
    attrs.extend(attribute(0x40, 1, &[0]));
    attrs.extend(attribute(0x40, 2, &[2, 1, 0, 2, 0, 0]));
    if !v6 {
        attrs.extend(attribute(0x40, 3, &FROM.octets()));
    }
    for (i, (type_code, value)) in RECOGNISED.into_iter().enumerate() {
        if present & (1 << i) != 0 {
            let flags = if partial & (1 << i) == 0 { 0xc0 } else { 0xe0 };
            attrs.extend(attribute(flags, type_code, value));
        }
    }
    let nlri: &[u8] = if v6 { &[] } else { &[24, 198, 51, 100] };
    let mut msg = vec![0xff; 16];
    let len = 19 + 4 + attrs.len() + nlri.len();
    msg.extend_from_slice(&u16::try_from(len).unwrap().to_be_bytes());
    msg.extend_from_slice(&[2, 0, 0]);
    msg.extend_from_slice(&u16::try_from(attrs.len()).unwrap().to_be_bytes());
    msg.extend_from_slice(&attrs);
    msg.extend_from_slice(nlri);
    match BgpMessage::decode(&msg) {
        Ok(BgpMessage::Update(update)) => update,
        other => panic!("not a clean UPDATE: {other:?}"),
    }
}

/// The optional transitive attributes `peer` was sent since last asked, one
/// list for each UPDATE: (type code, flags).
fn sent_to(rxs: &mut Receivers, peer: Ipv4Addr) -> Vec<Vec<(u8, u8)>> {
    let width = if peer == TWO_OCTET {
        AsnWidth::Two
    } else {
        AsnWidth::Four
    };
    let rx = rxs.get_mut(&IpAddr::V4(peer)).unwrap();
    std::iter::from_fn(|| rx.try_recv().ok())
        .map(|update| {
            let msg = BgpMessage::Update(update).encode_with(width);
            let withdrawn = usize::from(u16::from_be_bytes([msg[19], msg[20]]));
            let at = 21 + withdrawn;
            let len = usize::from(u16::from_be_bytes([msg[at], msg[at + 1]]));
            let mut rest = &msg[at + 2..at + 2 + len];
            let mut out = Vec::new();
            while !rest.is_empty() {
                assert_eq!(rest[0] & 0x10, 0, "extended length");
                if rest[0] & 0xc0 == 0xc0 {
                    out.push((rest[1], rest[0]));
                }
                rest = &rest[3 + usize::from(rest[2])..];
            }
            out
        })
        .collect()
}

/// Every combination of the five Partial bits, both families: each peer is
/// sent each bit as it was received.
#[test]
fn each_received_partial_bit_reaches_every_peer() {
    for v6 in [false, true] {
        for partial in 0u8..1 << 5 {
            let (mut state, mut rxs) = setup(v6);
            state.on_route_update(FROM.into(), received(v6, 0x1f, partial));
            state.flush_pending();
            let expected: Vec<(u8, u8)> = RECOGNISED
                .iter()
                .enumerate()
                .map(|(i, (t, _))| (*t, if partial & (1 << i) == 0 { 0xc0 } else { 0xe0 }))
                .collect();
            for peer in [EXTERNAL, INTERNAL] {
                assert_eq!(
                    sent_to(&mut rxs, peer),
                    std::slice::from_ref(&expected),
                    "{peer} v6 {v6} {partial:#07b}"
                );
            }
        }
    }
}

/// The same route announced again with one Partial bit changed, either way: a
/// change of the bit alone is sent on, and a repeat is not (RFC 4271 §9.2).
#[test]
fn a_change_of_the_partial_bit_alone_is_sent_on() {
    for v6 in [false, true] {
        for i in 0..5u8 {
            let (mut state, mut rxs) = setup(v6);
            let type_code = RECOGNISED[usize::from(i)].0;
            let mut announce = |partial: u8| {
                state.on_route_update(FROM.into(), received(v6, 1 << i, partial));
                state.flush_pending();
                sent_to(&mut rxs, EXTERNAL)
            };
            assert_eq!(announce(0), [[(type_code, 0xc0)]]);
            assert_eq!(announce(1 << i), [[(type_code, 0xe0)]], "set");
            assert!(announce(1 << i).is_empty(), "a repeat");
            assert_eq!(announce(0), [[(type_code, 0xc0)]], "cleared upstream");
        }
    }
}

/// `AS4_PATH` and `AS4_AGGREGATOR` for a two-octet peer are constructed here
/// (RFC 6793 §4.2.2). RFC 4271 §5: "If they are not attached by the
/// originator, the Partial bit in the Attribute Flags octet is set to 1." So
/// they are partial on a received route and complete on an originated one,
/// also when both are sent together and equal in all else.
#[test]
fn as4_attributes_are_partial_unless_the_route_is_originated_here() {
    let (mut state, mut rxs) = setup(false);
    state.on_route_update(FROM.into(), received(false, 1, 0));
    state.flush_pending();
    assert_eq!(
        sent_to(&mut rxs, TWO_OCTET),
        [[(7, 0xc0), (17, 0xe0), (18, 0xe0)]]
    );

    let originated = RouteBuilder::new(
        nlri("203.0.113.0/24"),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(WIDE_AS)]),
    )
    .aggregator(Aggregator::new(
        Asn::new(WIDE_AS),
        Ipv4Addr::new(192, 0, 2, 9),
    ))
    .next_hop(NextHop::V4(FROM))
    .peer_type(PeerType::Local)
    .build();
    state.originate_route(originated.clone());
    assert_eq!(
        sent_to(&mut rxs, TWO_OCTET),
        [[(7, 0xc0), (17, 0xc0), (18, 0xc0)]]
    );

    // Two routes with the same path attributes, one of each kind, in one batch.
    let received = RouteBuilder::new(
        nlri("198.51.100.0/24"),
        Origin::Igp,
        (*originated.as_path).clone(),
    )
    .aggregator(originated.rare_or_default().aggregator.unwrap())
    .next_hop(NextHop::V4(FROM))
    .build();
    assert!(received.same_path_attributes(&originated));
    let packed = crate::outbound::pack_updates(
        TWO_OCTET.into(),
        vec![
            PrefixDecision::Announce(received),
            PrefixDecision::Announce(originated),
        ],
        ironbgp_session::message::MAX_LEN,
        PeerType::External,
        false,
        None,
    );
    assert_eq!(packed.updates.len(), 2, "one UPDATE cannot hold both");
}

/// RFC 4271 §5: "New, transitive optional attributes MAY be attached to the
/// path by the originator or by any other BGP speaker in the path. If they are
/// not attached by the originator, the Partial bit in the Attribute Flags
/// octet is set to 1." A policy adds a community on export and RFC 9234 §5
/// adds OTC: partial on the route received, complete on the one originated,
/// and a community added to a list received complete leaves it so.
#[test]
fn an_attribute_attached_here_is_partial_unless_the_route_is_originated_here() {
    use ironbgp_policy::{AddCommunity, AnyCondition, DefaultAction, SetOtc, Term};
    let (mut state, mut rxs) = setup(false);
    let community = ironbgp_types::Community::from_parts(65001, 9);
    let mut policy = Policy::new(DefaultAction::Accept);
    policy.add_term(Term::new(AnyCondition, AddCommunity::new(community)));
    policy.add_term(Term::new(AnyCondition, SetOtc::new(Asn::new(LOCAL_AS))));
    state.export_policies.insert(EXTERNAL.into(), policy);

    state.on_route_update(FROM.into(), received(false, 0, 0));
    state.flush_pending();
    assert_eq!(sent_to(&mut rxs, EXTERNAL), [[(8, 0xe0), (35, 0xe0)]]);

    state.on_route_update(FROM.into(), received(false, 0b10, 0));
    state.flush_pending();
    assert_eq!(sent_to(&mut rxs, EXTERNAL), [[(8, 0xc0), (35, 0xe0)]]);

    state.originate_route(
        RouteBuilder::new(nlri("203.0.113.0/24"), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(FROM))
            .peer_type(PeerType::Local)
            .build(),
    );
    assert_eq!(sent_to(&mut rxs, EXTERNAL), [[(8, 0xc0), (35, 0xc0)]]);
}
