//! Issue #687: the UPDATEs the daemon sends carry their path attributes in
//! ascending order of type code.
//!
//! RFC 4271 §5: "The sender of an UPDATE message SHOULD order path attributes
//! within the UPDATE message in ascending order of attribute type." RFC 7606
//! §5.1: MP_REACH_NLRI, if present, "SHALL be encoded as the very first path
//! attribute in an UPDATE message."
//!
//! A reflected route is used because it keeps every attribute it was received
//! with (RFC 4456 §10) and gains two. The order is read from the bytes the
//! session's codec writes.

use ironbgp_session::message::AsnWidth;
use ironbgp_types::{Aggregator, Community, ExtendedCommunity, LargeCommunity};

use super::mp_nlri_first_on_wire::drain_on_wire;
use super::*;

/// Not mappable to two octets (RFC 6793 §1).
const WIDE_AS: u32 = 131_072;

/// A route with every attribute a reflector passes on, and two it does not
/// recognise, listed in descending order: well formed, as a receiver "MUST be
/// prepared to handle path attributes within UPDATE messages that are out of
/// order" (RFC 4271 §5).
fn attributes_in_descending_order() -> Vec<PathAttribute> {
    let unknown = |type_code| PathAttribute::Unknown {
        flags: 0xC0,
        type_code,
        value: vec![1, 2, 3],
    };
    vec![
        unknown(200),
        PathAttribute::OnlyToCustomer(Asn::new(65010)),
        PathAttribute::LargeCommunities(vec![LargeCommunity::new(65010, 1, 1)].into()),
        unknown(21),
        PathAttribute::ExtendedCommunities(vec![ExtendedCommunity::route_target_as2(65010, 1)]),
        PathAttribute::Communities(vec![Community::from_parts(65010, 1)]),
        PathAttribute::Aggregator(Aggregator::new(
            Asn::new(WIDE_AS),
            Ipv4Addr::new(192, 0, 2, 7),
        )),
        PathAttribute::AtomicAggregate,
        PathAttribute::LocalPref(200),
        PathAttribute::Med(10),
        PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(WIDE_AS)])),
        PathAttribute::Origin(Origin::Igp),
    ]
}

/// What the second client of a reflector is sent when the first announces
/// `update`: the type codes of the one announcement, in wire order.
fn reflected(update: UpdateMessage, receiver: AsnWidth) -> Vec<u8> {
    let (a, b) = (Ipv4Addr::new(10, 0, 0, 2), Ipv4Addr::new(10, 0, 0, 3));
    let (mut state, mut rxs) = make_rr_state(65001, 1, &[a, b], &[]);
    let families = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    for (client, width) in [(a, AsnWidth::Four), (b, receiver)] {
        let mut caps = families.to_vec();
        if width == AsnWidth::Four {
            caps.push(Capability::FourByteAsn(65001));
        }
        state.on_established(
            IpAddr::V4(client),
            client,
            PeerType::Internal,
            65001,
            90,
            &caps,
            None,
        );
    }
    drain_all(&mut rxs);
    state.on_route_update(IpAddr::V4(a), update);
    state.flush_pending();
    let sent = drain_on_wire(&mut rxs, b, receiver);
    assert_eq!(sent.len(), 1, "{sent:?}");
    sent.into_iter().next().unwrap().1
}

#[test]
fn a_reflected_ipv4_route_carries_its_attributes_in_ascending_order() {
    let update = || {
        let mut attributes = attributes_in_descending_order();
        attributes.insert(0, PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)));
        UpdateMessage {
            withdrawn: vec![],
            attributes,
            announced: vec![nlri("198.51.100.0/24")],
        }
    };
    assert_eq!(
        reflected(update(), AsnWidth::Four),
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 16, 21, 32, 35, 200]
    );
    // RFC 6793 §4.2.2: a two-octet peer is sent AS4_PATH and AS4_AGGREGATOR
    // too.
    assert_eq!(
        reflected(update(), AsnWidth::Two),
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 16, 17, 18, 21, 32, 35, 200]
    );
}

#[test]
fn a_reflected_ipv6_route_carries_mp_reach_then_ascending_order() {
    let update = || {
        let mut attributes = attributes_in_descending_order();
        attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            next_hop: NextHop::V6("2001:db8::2".parse().unwrap()),
            prefixes: vec![Prefix::V6(nlri_v6("2001:db8:1::/48"))],
        }));
        UpdateMessage {
            withdrawn: vec![],
            attributes,
            announced: vec![],
        }
    };
    assert_eq!(
        reflected(update(), AsnWidth::Four),
        [14, 1, 2, 4, 5, 6, 7, 8, 9, 10, 16, 21, 32, 35, 200]
    );
    assert_eq!(
        reflected(update(), AsnWidth::Two),
        [14, 1, 2, 4, 5, 6, 7, 8, 9, 10, 16, 17, 18, 21, 32, 35, 200]
    );
}
