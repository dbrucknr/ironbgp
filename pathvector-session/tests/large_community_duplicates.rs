//! RFC 8092 §3: "Duplicate BGP Large Community values MUST NOT be transmitted.
//! A receiving speaker MUST silently remove redundant BGP Large Community
//! values from a BGP Large Community attribute."
//!
//! Both directions go through the public codec. Neither side is checked with
//! the other: received bytes are written out by hand, and transmitted bytes are
//! walked by hand, so that a codec which kept duplicates in both directions
//! could not pass.

use std::net::Ipv4Addr;

use pathvector_session::message::{BgpMessage, PathAttribute, UpdateMessage};
use pathvector_types::{AsPath, Asn, LargeCommunity, Origin};

const ATTR_LARGE_COMMUNITY: u8 = 32;

fn community(n: u32) -> LargeCommunity {
    LargeCommunity::new(4_200_000_001, n, 7)
}

/// The 12 octets RFC 8092 §3 gives `community(n)`.
fn octets(n: u32) -> Vec<u8> {
    [4_200_000_001u32, n, 7]
        .iter()
        .flat_map(|field| field.to_be_bytes())
        .collect()
}

/// An UPDATE for 198.51.100.0/24 whose `LARGE_COMMUNITY` value is `value`,
/// laid out by hand from RFC 4271 §4.3.
fn update_bytes(value: &[u8]) -> Vec<u8> {
    let mut attributes = vec![
        0x40,
        1,
        1,
        0, // ORIGIN IGP
        0x40,
        2,
        6,
        2,
        1,
        0,
        0,
        0xFD,
        0xE9, // AS_PATH: sequence of 65001
        0x40,
        3,
        4,
        192,
        0,
        2,
        1, // NEXT_HOP
        0xD0,
        ATTR_LARGE_COMMUNITY, // optional transitive, extended length
    ];
    attributes.extend(u16::try_from(value.len()).unwrap().to_be_bytes());
    attributes.extend(value);

    let mut body = vec![0, 0]; // no withdrawn routes
    body.extend(u16::try_from(attributes.len()).unwrap().to_be_bytes());
    body.extend(attributes);
    body.extend([24, 198, 51, 100]); // NLRI

    let mut message = vec![0xFF; 16];
    message.extend(u16::try_from(19 + body.len()).unwrap().to_be_bytes());
    message.push(2); // UPDATE
    message.extend(body);
    message
}

/// The 12-octet chunks of every `LARGE_COMMUNITY` attribute in an encoded
/// UPDATE, found by walking the bytes.
fn wire_large_communities(message: &[u8]) -> Vec<Vec<u8>> {
    let body = &message[19..];
    let withdrawn_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
    let rest = &body[2 + withdrawn_len..];
    let attributes_len = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
    let mut attributes = &rest[2..2 + attributes_len];
    let mut found = Vec::new();
    while !attributes.is_empty() {
        let (flags, type_code) = (attributes[0], attributes[1]);
        let (len, header) = if flags & 0x10 == 0 {
            (usize::from(attributes[2]), 3)
        } else {
            (
                usize::from(u16::from_be_bytes([attributes[2], attributes[3]])),
                4,
            )
        };
        if type_code == ATTR_LARGE_COMMUNITY {
            let value = &attributes[header..header + len];
            assert_eq!(value.len() % 12, 0);
            found.extend(value.chunks(12).map(<[u8]>::to_vec));
        }
        attributes = &attributes[header + len..];
    }
    found
}

fn received(value: &[u8]) -> Vec<LargeCommunity> {
    match BgpMessage::decode(&update_bytes(value)).unwrap() {
        BgpMessage::Update(update) => update
            .attributes
            .iter()
            .find_map(|a| match a {
                PathAttribute::LargeCommunities(c) => Some(c.to_vec()),
                _ => None,
            })
            .expect("the attribute is kept: duplicates do not make it malformed (§6)"),
        other => panic!("expected a well-formed UPDATE, got {other:?}"),
    }
}

fn sent(communities: Vec<LargeCommunity>) -> Vec<Vec<u8>> {
    let message = BgpMessage::Update(UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65001)])),
            PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
            // A no-op conversion if the variant holds a plain list.
            #[allow(clippy::useless_conversion)]
            PathAttribute::LargeCommunities(communities.into()),
        ],
        announced: vec!["198.51.100.0/24".parse().unwrap()],
    });
    wire_large_communities(&message.encode())
}

#[test]
fn received_duplicates_are_silently_removed() {
    let value = [1, 2, 1, 1, 3, 2].map(octets).concat();
    assert_eq!(received(&value), [community(1), community(2), community(3)]);
}

/// 21,000 octets of values, far past what is compared one against another.
#[test]
fn received_duplicates_are_removed_from_a_large_attribute() {
    let value: Vec<u8> = (0..1750).flat_map(|i| octets(i % 500)).collect();
    let expected: Vec<LargeCommunity> = (0..500).map(community).collect();
    assert_eq!(received(&value), expected);
}

/// Values that differ in one field only are different communities.
#[test]
fn values_differing_in_one_field_are_all_kept() {
    let distinct = [
        LargeCommunity::new(1, 1, 1),
        LargeCommunity::new(2, 1, 1),
        LargeCommunity::new(1, 2, 1),
        LargeCommunity::new(1, 1, 2),
    ];
    let value: Vec<u8> = distinct.iter().flat_map(|c| c.to_bytes()).collect();
    assert_eq!(received(&value), distinct);
    assert_eq!(sent(distinct.to_vec()).len(), 4);
}

#[test]
fn duplicates_are_not_transmitted() {
    let communities = [1, 2, 1, 1, 3, 2].map(community).to_vec();
    assert_eq!(sent(communities), [octets(1), octets(2), octets(3)]);
}
