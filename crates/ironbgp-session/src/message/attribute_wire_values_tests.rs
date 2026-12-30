//! The Attribute Flags and Attribute Type Code each path attribute is sent
//! with, as exact octets.
//!
//! The type codes are typed in by hand from the IANA "BGP Path Attributes"
//! registry (<https://www.iana.org/assignments/bgp-parameters/bgp-parameters.xhtml>,
//! last updated 2026-12-10), and the flags from each attribute's defining
//! text, never from the encoder's constants. RFC 4271 §4.3: the high-order bit
//! of the flags octet "is the Optional bit. It defines whether the attribute
//! is optional (if set to 1) or well-known (if set to 0)", the second "is the
//! Transitive bit. It defines whether an optional attribute is transitive (if
//! set to 1) or non-transitive (if set to 0). For well-known attributes, the
//! Transitive bit MUST be set to 1." So well-known is `0x40`, optional
//! non-transitive `0x80` and optional transitive `0xC0`; the Partial bit is
//! 0 on what this speaker originates, and every value here is short enough
//! for a one-octet length (Extended Length 0).
//!
//! | Type | Name | Definition | Flags |
//! |---|---|---|---|
//! | 1 | ORIGIN | RFC 4271 §5.1.1 "well-known mandatory" | `0x40` |
//! | 2 | AS_PATH | RFC 4271 §5.1.2 "well-known mandatory" | `0x40` |
//! | 3 | NEXT_HOP | RFC 4271 §5.1.3 "well-known mandatory" | `0x40` |
//! | 4 | MULTI_EXIT_DISC | RFC 4271 §5.1.4 "optional non-transitive" | `0x80` |
//! | 5 | LOCAL_PREF | RFC 4271 §4.3 e) "a well-known attribute" | `0x40` |
//! | 6 | ATOMIC_AGGREGATE | RFC 4271 §5.1.6 "well-known discretionary" | `0x40` |
//! | 7 | AGGREGATOR | RFC 4271 §5.1.7 "optional transitive" | `0xC0` |
//! | 8 | COMMUNITIES | RFC 1997 "an optional transitive attribute" | `0xC0` |
//! | 9 | ORIGINATOR_ID | RFC 4456 §8 "optional, non-transitive" | `0x80` |
//! | 10 | CLUSTER_LIST | RFC 4456 §8 "optional, non-transitive" | `0x80` |
//! | 14 | MP_REACH_NLRI | RFC 4760 §3 "an optional non-transitive attribute" | `0x80` |
//! | 15 | MP_UNREACH_NLRI | RFC 4760 §4 "an optional non-transitive attribute" | `0x80` |
//! | 16 | EXTENDED COMMUNITIES | RFC 4360 §2 "a transitive optional BGP attribute" | `0xC0` |
//! | 17 | AS4_PATH | RFC 6793 §3 "optional transitive" | `0xC0` |
//! | 18 | AS4_AGGREGATOR | RFC 6793 §3 "which is optional transitive" | `0xC0` |
//! | 32 | LARGE_COMMUNITY | RFC 8092 §3 "an optional transitive path attribute" | `0xC0` |
//! | 35 | Only to Customer (OTC) | RFC 9234 §5 "an optional transitive Path Attribute" | `0xC0` |

use std::net::Ipv4Addr;

use ironbgp_types::{
    Afi, AfiSafi, Aggregator, AsPath, Asn, Community, ExtendedCommunity, LargeCommunity, NextHop,
    Nlri, Origin, PeerType, Safi,
};

use super::{
    AsnWidth, BgpMessage, MpReachNlri, MpReachUndecoded, MpUnreachNlri, PathAttribute, Prefix,
    encode_attributes,
};

const WELL_KNOWN: u8 = 0x40;
const OPTIONAL_NON_TRANSITIVE: u8 = 0x80;
const OPTIONAL_TRANSITIVE: u8 = 0xC0;

/// AS 65002 as four octets.
const AS: [u8; 4] = [0x00, 0x00, 0xFD, 0xEA];

/// Each attribute the encoder writes, and the whole attribute it must be sent
/// as: flags, type code, one-octet length, value.
#[allow(clippy::too_many_lines)]
fn registered_attributes() -> Vec<(&'static str, PathAttribute, Vec<u8>)> {
    let v6_prefix = Prefix::V6(Nlri::new("2001:db8::".parse().unwrap(), 32).unwrap());
    vec![
        (
            "ORIGIN",
            PathAttribute::Origin(Origin::Igp),
            vec![WELL_KNOWN, 1, 1, 0],
        ),
        (
            "AS_PATH",
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
            [&[WELL_KNOWN, 2, 6, 2, 1][..], &AS].concat(),
        ),
        (
            "NEXT_HOP",
            PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
            vec![WELL_KNOWN, 3, 4, 192, 0, 2, 1],
        ),
        (
            "MULTI_EXIT_DISC",
            PathAttribute::Med(100),
            vec![OPTIONAL_NON_TRANSITIVE, 4, 4, 0, 0, 0, 100],
        ),
        (
            "LOCAL_PREF",
            PathAttribute::LocalPref(200),
            vec![WELL_KNOWN, 5, 4, 0, 0, 0, 200],
        ),
        (
            "ATOMIC_AGGREGATE",
            PathAttribute::AtomicAggregate,
            vec![WELL_KNOWN, 6, 0],
        ),
        (
            "AGGREGATOR",
            PathAttribute::Aggregator(Aggregator {
                asn: Asn::new(65002),
                ip: Ipv4Addr::new(192, 0, 2, 9),
            }),
            [&[OPTIONAL_TRANSITIVE, 7, 8][..], &AS, &[192, 0, 2, 9]].concat(),
        ),
        (
            "COMMUNITIES",
            PathAttribute::Communities(vec![Community::new(0xFFFF_FF01)]),
            vec![OPTIONAL_TRANSITIVE, 8, 4, 0xFF, 0xFF, 0xFF, 0x01],
        ),
        (
            "ORIGINATOR_ID",
            PathAttribute::OriginatorId(Ipv4Addr::new(192, 0, 2, 7)),
            vec![OPTIONAL_NON_TRANSITIVE, 9, 4, 192, 0, 2, 7],
        ),
        (
            "CLUSTER_LIST",
            PathAttribute::ClusterList(vec![1]),
            vec![OPTIONAL_NON_TRANSITIVE, 10, 4, 0, 0, 0, 1],
        ),
        (
            "MP_REACH_NLRI",
            PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6("2001:db8::1".parse().unwrap()),
                prefixes: vec![v6_prefix.clone()],
            }),
            [
                &[OPTIONAL_NON_TRANSITIVE, 14, 26, 0, 2, 1, 16][..],
                &[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                &[0, 32, 0x20, 0x01, 0x0d, 0xb8],
            ]
            .concat(),
        ),
        (
            "MP_REACH_NLRI (undecoded family)",
            PathAttribute::MpReachNlriUndecoded(MpReachUndecoded {
                afi_safi: AfiSafi::new(Afi::new(25), Safi::new(70)),
                value: vec![0, 25, 70, 0, 0],
            }),
            vec![OPTIONAL_NON_TRANSITIVE, 14, 5, 0, 25, 70, 0, 0],
        ),
        (
            "MP_UNREACH_NLRI",
            PathAttribute::MpUnreachNlri(MpUnreachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                prefixes: vec![v6_prefix],
            }),
            vec![
                OPTIONAL_NON_TRANSITIVE,
                15,
                8,
                0,
                2,
                1,
                32,
                0x20,
                0x01,
                0x0d,
                0xb8,
            ],
        ),
        (
            "EXTENDED COMMUNITIES",
            PathAttribute::ExtendedCommunities(vec![ExtendedCommunity::from_bytes([
                0x00, 0x02, 0xFD, 0xEA, 0, 0, 0, 1,
            ])]),
            vec![
                OPTIONAL_TRANSITIVE,
                16,
                8,
                0x00,
                0x02,
                0xFD,
                0xEA,
                0,
                0,
                0,
                1,
            ],
        ),
        (
            "AS4_PATH",
            PathAttribute::As4Path(AsPath::from_sequence(vec![Asn::new(65002)])),
            [&[OPTIONAL_TRANSITIVE, 17, 6, 2, 1][..], &AS].concat(),
        ),
        (
            "AS4_AGGREGATOR",
            PathAttribute::As4Aggregator {
                asn: 65002,
                bgp_id: Ipv4Addr::new(192, 0, 2, 9),
            },
            [&[OPTIONAL_TRANSITIVE, 18, 8][..], &AS, &[192, 0, 2, 9]].concat(),
        ),
        (
            "LARGE_COMMUNITY",
            PathAttribute::LargeCommunities(vec![LargeCommunity::new(65002, 1, 2)].into()),
            [
                &[OPTIONAL_TRANSITIVE, 32, 12][..],
                &AS,
                &[0, 0, 0, 1, 0, 0, 0, 2],
            ]
            .concat(),
        ),
        (
            "Only to Customer (OTC)",
            PathAttribute::OnlyToCustomer(Asn::new(65002)),
            [&[OPTIONAL_TRANSITIVE, 35, 4][..], &AS].concat(),
        ),
    ]
}

/// Each attribute is sent with the flags its RFC defines and the type code
/// the registry assigns.
#[test]
fn every_attribute_is_sent_with_its_registered_type_code_and_flags() {
    for (name, attr, expected) in registered_attributes() {
        assert_eq!(
            encode_attributes(std::slice::from_ref(&attr)),
            expected,
            "{name}"
        );
        assert_eq!(attr.type_code(), expected[1], "{name}: type_code()");
    }
}

/// The same octets in an UPDATE from an internal peer are read back as the
/// attribute: the decoder expects the same flags. `AS4_PATH` and
/// `AS4_AGGREGATOR` are left out (RFC 6793 §4.1: between four-octet speakers
/// they are discarded, and from a two-octet one merged into `AS_PATH` and
/// `AGGREGATOR`), and so is the undecoded family, which carries no route.
#[test]
fn the_registered_octets_are_read_as_the_attribute() {
    // ORIGIN, AS_PATH and NEXT_HOP in front, 198.51.100.0/24 behind.
    let mandatory = [
        WELL_KNOWN, 1, 1, 0, WELL_KNOWN, 2, 0, WELL_KNOWN, 3, 4, 192, 0, 2, 1,
    ];
    for (name, attr, octets) in registered_attributes() {
        if matches!(
            attr,
            PathAttribute::As4Path(_)
                | PathAttribute::As4Aggregator { .. }
                | PathAttribute::MpReachNlriUndecoded(_)
        ) {
            continue;
        }
        // The mandatory three, with this attribute in place of the one of its
        // type, or after them.
        let mut attrs = Vec::new();
        for chunk in [&mandatory[0..4], &mandatory[4..7], &mandatory[7..]] {
            attrs.extend_from_slice(if chunk[1] == octets[1] {
                &octets
            } else {
                chunk
            });
        }
        if octets[1] > 3 {
            attrs.extend_from_slice(&octets);
        }
        let mut body = vec![0, 0];
        body.extend_from_slice(&u16::try_from(attrs.len()).unwrap().to_be_bytes());
        body.extend_from_slice(&attrs);
        body.extend_from_slice(&[24, 198, 51, 100]);
        let mut msg = vec![0xFF; 16];
        msg.extend_from_slice(&u16::try_from(19 + body.len()).unwrap().to_be_bytes());
        msg.push(2);
        msg.extend_from_slice(&body);

        let decoded = BgpMessage::decode_with_limit_and_caps(
            &msg,
            super::MAX_LEN,
            AsnWidth::Four,
            PeerType::Internal,
        );
        let Ok(BgpMessage::Update(update)) = decoded else {
            panic!("{name}: {decoded:?}");
        };
        assert!(
            update.attributes.contains(&attr),
            "{name}: {attr:?} not in {:?}",
            update.attributes
        );
    }
}
