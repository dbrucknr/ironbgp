//! Wire-level proof for issue #687: the encoder writes path attributes in
//! ascending order of type code, after `MP_REACH_NLRI` / `MP_UNREACH_NLRI`.
//!
//! RFC 4271 §5:
//!
//! > The sender of an UPDATE message SHOULD order path attributes within the
//! > UPDATE message in ascending order of attribute type.
//!
//! RFC 7606 §5.1, which updates RFC 4271:
//!
//! > The MP_REACH_NLRI or MP_UNREACH_NLRI attribute (if present) SHALL be
//! > encoded as the very first path attribute in an UPDATE message.
//!
//! Only the order is the encoder's to choose. The properties below also check
//! that ordering changes nothing else: the attributes written are, octet for
//! octet, those written when each is encoded alone.

use std::net::Ipv4Addr;

use ironbgp_types::{
    AfiSafi, Aggregator, AsPath, Asn, Community, ExtendedCommunity, LargeCommunity, NextHop, Origin,
};
use proptest::prelude::*;

use super::{
    AsnWidth, BgpMessage, MpReachNlri, MpUnreachNlri, PathAttribute, Prefix, UpdateMessage,
    encode_attributes,
};

/// Not mappable to two octets (RFC 6793 §1), so a two-octet session needs
/// `AS4_PATH` or `AS4_AGGREGATOR` for it.
const WIDE_AS: u32 = 131_072;

fn encode(attributes: &[PathAttribute], width: AsnWidth) -> Vec<u8> {
    BgpMessage::Update(UpdateMessage {
        withdrawn: vec![],
        attributes: attributes.to_vec(),
        announced: vec![],
    })
    .encode_with(width)
}

/// The path attributes of an encoded UPDATE, each as its whole octets, in wire
/// order. Reads the headers by hand (RFC 4271 §4.3: flag `0x10` means a
/// two-octet length), not through the decoder.
fn wire_attributes(message: &[u8]) -> Vec<Vec<u8>> {
    let body = &message[19..];
    assert_eq!(body[..2], [0, 0], "no withdrawn routes in these tests");
    let mut rest = &body[4..];
    assert_eq!(
        usize::from(u16::from_be_bytes([body[2], body[3]])),
        rest.len(),
        "Total Path Attribute Length, with no NLRI"
    );
    let mut attributes = Vec::new();
    while !rest.is_empty() {
        let len = if rest[0] & 0x10 == 0 {
            3 + usize::from(rest[2])
        } else {
            4 + usize::from(u16::from_be_bytes([rest[2], rest[3]]))
        };
        let (attribute, after) = rest.split_at(len);
        attributes.push(attribute.to_vec());
        rest = after;
    }
    attributes
}

fn type_codes(message: &[u8]) -> Vec<u8> {
    wire_attributes(message).iter().map(|a| a[1]).collect()
}

fn unknown(type_code: u8, value: Vec<u8>) -> PathAttribute {
    // Optional and transitive: passed on unrecognised (RFC 4271 §5).
    PathAttribute::Unknown {
        flags: 0xC0,
        type_code,
        value,
    }
}

fn mp_reach() -> PathAttribute {
    PathAttribute::MpReachNlri(MpReachNlri {
        afi_safi: AfiSafi::IPV6_UNICAST,
        next_hop: NextHop::V6("2001:db8::1".parse().unwrap()),
        prefixes: vec![Prefix::V6("2001:db8::/32".parse().unwrap())],
    })
}

fn mp_unreach() -> PathAttribute {
    PathAttribute::MpUnreachNlri(MpUnreachNlri {
        afi_safi: AfiSafi::IPV6_UNICAST,
        prefixes: vec![Prefix::V6("2001:db8::/32".parse().unwrap())],
    })
}

/// The set from the RFC audit (#685, row G1), in the order the daemon builds
/// it: `LOCAL_PREF` before `MULTI_EXIT_DISC`, and `LARGE_COMMUNITY` before
/// EXTENDED COMMUNITIES.
#[test]
fn rfc4271_5_the_audits_attributes_are_sent_in_ascending_order() {
    let wire = encode(
        &[
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::new()),
            PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
            PathAttribute::LocalPref(100),
            PathAttribute::Med(5),
            PathAttribute::Communities(vec![Community::new(0xFDE8_0001)]),
            PathAttribute::LargeCommunities(vec![LargeCommunity::new(65000, 1, 2)].into()),
            PathAttribute::ExtendedCommunities(vec![ExtendedCommunity::from_bytes([
                0x00, 0x02, 0xFD, 0xE8, 0, 0, 0, 1,
            ])]),
        ],
        AsnWidth::Four,
    );
    // Flags, type, length and value of each, from RFC 4271 §4.3 and §5.1,
    // RFC 1997, RFC 4360 §2 and RFC 8092 §3.
    let expected: [&[u8]; 8] = [
        &[0x40, 1, 1, 0],
        &[0x40, 2, 0],
        &[0x40, 3, 4, 192, 0, 2, 1],
        &[0x80, 4, 4, 0, 0, 0, 5],
        &[0x40, 5, 4, 0, 0, 0, 100],
        &[0xC0, 8, 4, 0xFD, 0xE8, 0, 1],
        &[0xC0, 16, 8, 0x00, 0x02, 0xFD, 0xE8, 0, 0, 0, 1],
        &[0xC0, 32, 12, 0, 0, 0xFD, 0xE8, 0, 0, 0, 1, 0, 0, 0, 2],
    ];
    assert_eq!(wire_attributes(&wire), expected);
}

/// RFC 6793 §4.2.2: toward a two-octet peer the encoder itself adds `AS4_PATH`
/// (17) and `AS4_AGGREGATOR` (18). They take their place in the order, between
/// EXTENDED COMMUNITIES (16) and `LARGE_COMMUNITY` (32), and not at the end.
#[test]
fn as4_attributes_the_encoder_adds_are_in_order() {
    let attributes = [
        mp_reach(),
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(WIDE_AS)])),
        PathAttribute::Aggregator(Aggregator::new(
            Asn::new(WIDE_AS),
            Ipv4Addr::new(192, 0, 2, 9),
        )),
        PathAttribute::ExtendedCommunities(vec![ExtendedCommunity::from_bytes([0; 8])]),
        PathAttribute::LargeCommunities(vec![LargeCommunity::new(1, 2, 3)].into()),
        PathAttribute::OnlyToCustomer(Asn::new(65001)),
    ];
    assert_eq!(
        type_codes(&encode(&attributes, AsnWidth::Two)),
        [14, 1, 2, 7, 16, 17, 18, 32, 35]
    );
    // The same when they are the last ones, and when the caller attached
    // them, in any place.
    assert_eq!(
        type_codes(&encode(&attributes[..4], AsnWidth::Two)),
        [14, 1, 2, 7, 17, 18]
    );
    let mut attached = attributes.to_vec();
    attached.push(PathAttribute::As4Aggregator {
        asn: WIDE_AS,
        bgp_id: Ipv4Addr::new(192, 0, 2, 9),
    });
    attached.push(PathAttribute::As4Path(AsPath::from_sequence(vec![
        Asn::new(WIDE_AS),
    ])));
    assert_eq!(
        type_codes(&encode(&attached, AsnWidth::Two)),
        [14, 1, 2, 7, 16, 17, 18, 32, 35]
    );
}

/// Attributes passed on unrecognised (RFC 4271 §5) are path attributes like
/// any other: they are ordered with the recognised ones, on both sides of
/// them, whatever order they arrived in. A receiver "MUST be prepared to
/// handle path attributes within UPDATE messages that are out of order", so
/// the UPDATE decoded here is well formed.
#[test]
fn unrecognised_attributes_received_out_of_order_are_sent_in_order() {
    let received: [&[u8]; 7] = [
        &[0xC0, 200, 1, 0xAA],
        &[0xC0, 32, 12, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3],
        &[0xC0, 20, 2, 0xBB, 0xCC],
        &[0x40, 2, 0],
        &[0xC0, 129, 0],
        &[0x40, 1, 1, 0],
        &[0x80, 4, 4, 0, 0, 0, 7],
    ];
    let attributes = received.concat();
    let mut message = vec![0xFF; 16];
    message.extend_from_slice(
        &u16::try_from(19 + 4 + attributes.len())
            .unwrap()
            .to_be_bytes(),
    );
    message.extend_from_slice(&[2, 0, 0]);
    message.extend_from_slice(&u16::try_from(attributes.len()).unwrap().to_be_bytes());
    message.extend_from_slice(&attributes);

    let decoded = BgpMessage::decode(&message).unwrap();
    let sent = wire_attributes(&decoded.encode_with(AsnWidth::Four));

    // §5: the Partial bit (0x20) is set on what was not recognised.
    let expected: [&[u8]; 7] = [
        &[0x40, 1, 1, 0],
        &[0x40, 2, 0],
        &[0x80, 4, 4, 0, 0, 0, 7],
        &[0xE0, 20, 2, 0xBB, 0xCC],
        &[0xC0, 32, 12, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3],
        &[0xE0, 129, 0],
        &[0xE0, 200, 1, 0xAA],
    ];
    assert_eq!(sent, expected);
}

/// RFC 7606 §3(g): of a repeated attribute, "all the occurrences of the
/// attribute other than the first one SHALL be discarded" by the receiver.
/// So ordering must not swap two of the same type: the receiver would keep the
/// other one. (The daemon never builds such a list; the encoder is public.)
#[test]
fn attributes_of_one_type_keep_their_order() {
    // Enough of them that an unstable sort would not be an insertion sort.
    let mut attributes: Vec<_> = (0..60).map(|i| unknown(200, vec![i])).collect();
    attributes.push(PathAttribute::Origin(Origin::Igp));
    let sent = wire_attributes(&encode(&attributes, AsnWidth::Four));
    assert_eq!(sent[0][1], 1);
    let values: Vec<u8> = sent[1..].iter().map(|a| a[3]).collect();
    assert_eq!(values, (0..60).collect::<Vec<u8>>());
}

/// The cost on the send path: a list already in wire order is written as it
/// stands, with no reordered copy made. Both lists are what the daemon builds
/// for most routes: `MP_REACH_NLRI` first for IPv6.
#[test]
fn a_list_already_in_order_is_not_copied() {
    let v4 = [
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::new()),
        PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
        PathAttribute::LocalPref(100),
        PathAttribute::Communities(vec![Community::new(1)]),
    ];
    let v6 = [
        mp_reach(),
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::new()),
        PathAttribute::LocalPref(100),
    ];
    assert!(super::update::reordered_for_wire(&v4).is_none());
    assert!(super::update::reordered_for_wire(&v6).is_none());
    assert!(super::update::reordered_for_wire(&[]).is_none());
    // Control: one that is out of order is.
    let swapped = [v4[1].clone(), v4[0].clone()];
    assert!(super::update::reordered_for_wire(&swapped).is_some());
}

/// One attribute of every type the encoder can write, except `AS4_PATH` and
/// `AS4_AGGREGATOR`, which it adds itself where they are needed.
fn every_type(asn: u32, unknown_codes: (u8, u8), long: bool) -> Vec<PathAttribute> {
    let communities = if long { 80 } else { 1 }; // 320 octets: Extended Length
    vec![
        PathAttribute::Origin(Origin::Egp),
        PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(asn), Asn::new(65_002)])),
        PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
        PathAttribute::Med(1),
        PathAttribute::LocalPref(2),
        PathAttribute::AtomicAggregate,
        PathAttribute::Aggregator(Aggregator::new(Asn::new(asn), Ipv4Addr::new(192, 0, 2, 2))),
        PathAttribute::Communities((0..communities).map(Community::new).collect()),
        PathAttribute::OriginatorId(Ipv4Addr::new(192, 0, 2, 3)),
        PathAttribute::ClusterList(vec![1, 2]),
        mp_reach(),
        mp_unreach(),
        PathAttribute::ExtendedCommunities(vec![ExtendedCommunity::from_bytes([1; 8])]),
        PathAttribute::LargeCommunities(vec![LargeCommunity::new(1, 2, 3)].into()),
        PathAttribute::OnlyToCustomer(Asn::new(65_003)),
        unknown(unknown_codes.0, vec![9]),
        unknown(unknown_codes.1, vec![]),
    ]
}

proptest! {
    /// Any subset of the attributes, listed in any order, toward either kind
    /// of peer.
    #[test]
    fn prop_sent_attributes_ascend_after_the_mp_ones(
        chosen in prop_oneof![Just(65_001), Just(WIDE_AS)]
            .prop_flat_map(|asn| (Just(asn), 19u8..=31, 36u8..=255, any::<bool>()))
            .prop_flat_map(|(asn, low, high, long)| {
                proptest::sample::subsequence(every_type(asn, (low, high), long), 0..=17)
            })
            .prop_shuffle(),
        two_octet in any::<bool>(),
    ) {
        let width = if two_octet { AsnWidth::Two } else { AsnWidth::Four };
        let wire = encode(&chosen, width);
        let sent = wire_attributes(&wire);

        // RFC 7606 §5.1, then RFC 4271 §5.
        let codes: Vec<u8> = sent.iter().map(|a| a[1]).collect();
        let mp = codes.iter().take_while(|c| matches!(c, 14 | 15)).count();
        let (first, rest) = codes.split_at(mp);
        prop_assert!(first.is_sorted(), "{:?}", codes);
        prop_assert!(rest.is_sorted(), "{:?}", codes);
        prop_assert!(!rest.contains(&14) && !rest.contains(&15), "{:?}", codes);

        // Ordering adds, drops and alters nothing.
        let mut sent = sent;
        let mut alone: Vec<Vec<u8>> = chosen
            .iter()
            .flat_map(|a| wire_attributes(&encode(std::slice::from_ref(a), width)))
            .collect();
        sent.sort();
        alone.sort();
        prop_assert_eq!(&sent, &alone);

        // The size the packer reckons with (four-octet ASNs, in list order) is
        // the size on the wire of a four-octet session.
        if !two_octet {
            prop_assert_eq!(wire.len(), 19 + 4 + encode_attributes(&chosen).len());
        }
    }
}
