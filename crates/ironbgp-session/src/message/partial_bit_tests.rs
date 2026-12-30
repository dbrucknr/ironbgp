//! The Partial bit of recognised optional transitive attributes (issue #511).
//!
//! RFC 4271 §5: "If a path with a recognized, transitive optional attribute is
//! accepted and passed along to other BGP peers and the Partial bit in the
//! Attribute Flags octet is set to 1 by some previous AS, it MUST NOT be set
//! back to 0 by the current AS." §4.3: "For well-known attributes and for
//! optional non-transitive attributes, the Partial bit MUST be set to 0."
//!
//! RFC 7606 §3(c), which replaces the flags check of RFC 4271 §6.3, judges only
//! "the Optional or Transitive bits", so a Partial bit never makes an
//! attribute malformed. RFC 1997, 4360, 8092, 6793 and 9234 say nothing about
//! the bit of the attributes they define.
//!
//! Frames are written and read here byte by byte, not with the codec.

use super::{AsnWidth, BgpMessage, MAX_LEN, PathAttribute, UpdateMessage};
use ironbgp_types::{PartialBits, PeerType};

/// AS 23456, `AS_TRANS` (RFC 6793 §9), as two octets.
const AS_TRANS: [u8; 2] = [0x5b, 0xa0];
/// AS 131072: not mappable to two octets.
const WIDE_AS: [u8; 4] = [0, 2, 0, 0];

fn frame(attributes: &[Vec<u8>]) -> Vec<u8> {
    let attrs = attributes.concat();
    let mut msg = vec![0xff; 16];
    msg.extend_from_slice(
        &u16::try_from(19 + 4 + attrs.len() + 4)
            .unwrap()
            .to_be_bytes(),
    );
    msg.extend_from_slice(&[2, 0, 0]);
    msg.extend_from_slice(&u16::try_from(attrs.len()).unwrap().to_be_bytes());
    msg.extend_from_slice(&attrs);
    msg.extend_from_slice(&[24, 198, 51, 100]);
    msg
}

fn attribute(flags: u8, type_code: u8, value: &[u8]) -> Vec<u8> {
    let mut a = vec![flags, type_code, u8::try_from(value.len()).unwrap()];
    a.extend_from_slice(value);
    a
}

/// (type code, flags) of each attribute of an UPDATE, all of short length.
fn flags_of(msg: &[u8]) -> Vec<(u8, u8)> {
    let len = usize::from(u16::from_be_bytes([msg[21], msg[22]]));
    let mut rest = &msg[23..23 + len];
    let mut out = Vec::new();
    while !rest.is_empty() {
        assert_eq!(rest[0] & 0x10, 0, "extended length in {msg:02x?}");
        out.push((rest[1], rest[0]));
        rest = &rest[3 + usize::from(rest[2])..];
    }
    out
}

fn decode(msg: &[u8], width: AsnWidth) -> UpdateMessage {
    match BgpMessage::decode_with_limit_and_caps(msg, MAX_LEN, width, PeerType::External) {
        Ok(BgpMessage::Update(update)) => update,
        other => panic!("not a clean UPDATE: {other:?}"),
    }
}

/// The mandatory attributes, with an `AS_PATH` of AS 65002.
fn mandatory(width: AsnWidth, flags: u8) -> Vec<Vec<u8>> {
    let path: &[u8] = match width {
        AsnWidth::Four => &[2, 1, 0, 0, 0xfd, 0xea],
        AsnWidth::Two => &[2, 1, 0xfd, 0xea],
    };
    vec![
        attribute(flags, 1, &[0]),
        attribute(flags, 2, path),
        attribute(flags, 3, &[192, 0, 2, 1]),
    ]
}

/// The recognised optional transitive attributes a route keeps, by type code,
/// with a well-formed value for a session of `width`.
fn recognised(width: AsnWidth) -> Vec<(u8, Vec<u8>)> {
    let aggregator = match width {
        AsnWidth::Four => vec![0, 0, 0xfd, 0xea, 192, 0, 2, 9],
        AsnWidth::Two => vec![0xfd, 0xea, 192, 0, 2, 9],
    };
    vec![
        (7, aggregator),
        (8, vec![0xfd, 0xea, 0, 1]),
        (16, vec![0, 2, 0xfd, 0xea, 0, 0, 0, 1]),
        (32, vec![0, 0, 0xfd, 0xea, 0, 0, 0, 1, 0, 0, 0, 2]),
        (35, vec![0, 0, 0xfd, 0xea]),
    ]
}

/// Every combination of the five attributes' Partial bits, at both widths:
/// each is sent as it was received, and no other bit is touched.
#[test]
fn each_received_partial_bit_is_sent_as_it_came() {
    for width in [AsnWidth::Four, AsnWidth::Two] {
        for set in 0u8..1 << 5 {
            let mut attributes = mandatory(width, 0x40);
            let mut expected = vec![(1, 0x40), (2, 0x40), (3, 0x40)];
            for (i, (type_code, value)) in recognised(width).into_iter().enumerate() {
                let flags = if set & (1 << i) == 0 { 0xc0 } else { 0xe0 };
                attributes.push(attribute(flags, type_code, &value));
                expected.push((type_code, flags));
            }
            let update = decode(&frame(&attributes), width);
            assert_eq!(
                update
                    .attributes
                    .iter()
                    .any(|a| matches!(a, PathAttribute::PartialBits(_))),
                set != 0,
                "recorded only when there is one"
            );
            let sent = BgpMessage::Update(update.clone()).encode_with(width);
            assert_eq!(flags_of(&sent), expected, "{width:?} {set:#07b}");
            assert_eq!(decode(&sent, width), update);
        }
    }
}

/// §4.3: the bit received, wrongly, on well-known and optional non-transitive
/// attributes is neither an error (RFC 7606 §3(c)) nor sent on.
#[test]
fn a_partial_bit_where_none_belongs_is_not_passed_on() {
    let mut attributes = mandatory(AsnWidth::Four, 0x60);
    attributes.push(attribute(0xa0, 4, &[0, 0, 0, 7])); // MULTI_EXIT_DISC
    attributes.push(attribute(0x60, 6, &[])); // ATOMIC_AGGREGATE
    let update = decode(&frame(&attributes), AsnWidth::Four);
    let sent = BgpMessage::Update(update).encode_with(AsnWidth::Four);
    assert_eq!(
        flags_of(&sent),
        [(1, 0x40), (2, 0x40), (3, 0x40), (4, 0x80), (6, 0x40)]
    );
}

/// RFC 7606 §3(g): "all the occurrences of the attribute other than the first
/// one SHALL be discarded", and their flags with them.
#[test]
fn the_partial_bit_of_a_discarded_repeat_does_not_count() {
    for (first, second) in [(0xc0, 0xe0), (0xe0, 0xc0)] {
        let mut attributes = mandatory(AsnWidth::Four, 0x40);
        attributes.push(attribute(first, 8, &[0xfd, 0xea, 0, 1]));
        attributes.push(attribute(second, 8, &[0xfd, 0xea, 0, 2]));
        let decoded = BgpMessage::decode(&frame(&attributes)).unwrap();
        let BgpMessage::MalformedUpdate(malformed) = decoded else {
            panic!("{decoded:?}");
        };
        let sent = BgpMessage::Update(malformed.update).encode_with(AsnWidth::Four);
        assert_eq!(flags_of(&sent)[3..], [(8, first)]);
    }
}

/// An attribute discarded for its content (AS 0 in `AGGREGATOR`, RFC 7607 §2)
/// leaves no bit behind.
#[test]
fn a_discarded_attribute_leaves_no_partial_bit() {
    let mut attributes = mandatory(AsnWidth::Four, 0x40);
    attributes.push(attribute(0xe0, 7, &[0, 0, 0, 0, 192, 0, 2, 9]));
    let decoded = BgpMessage::decode(&frame(&attributes)).unwrap();
    let BgpMessage::MalformedUpdate(malformed) = decoded else {
        panic!("{decoded:?}");
    };
    assert_eq!(malformed.update.attributes.len(), 3, "{malformed:?}");
}

/// RFC 6793 §4.2.3, from a two-octet peer: with `AS_TRANS` in `AGGREGATOR`,
/// "the `AS4_AGGREGATOR` attribute SHALL be taken as the information about the
/// aggregating node". What is then passed on as `AGGREGATOR` is partial if
/// either was. Where `AS4_AGGREGATOR` "SHALL be ignored", so is its bit.
#[test]
fn an_aggregator_taken_from_as4_aggregator_is_partial_if_either_was() {
    for (agg_as, agg, as4, expected) in [
        (AS_TRANS, 0xc0, 0xc0, 0xc0),
        (AS_TRANS, 0xc0, 0xe0, 0xe0),
        (AS_TRANS, 0xe0, 0xc0, 0xe0),
        (AS_TRANS, 0xe0, 0xe0, 0xe0),
        ([0xfd, 0xea], 0xc0, 0xe0, 0xc0),
        ([0xfd, 0xea], 0xe0, 0xc0, 0xe0),
    ] {
        let mut attributes = mandatory(AsnWidth::Two, 0x40);
        attributes.push(attribute(agg, 7, &[&agg_as[..], &[192, 0, 2, 9]].concat()));
        attributes.push(attribute(
            as4,
            18,
            &[&WIDE_AS[..], &[192, 0, 2, 9]].concat(),
        ));
        let update = decode(&frame(&attributes), AsnWidth::Two);
        let sent = BgpMessage::Update(update).encode_with(AsnWidth::Four);
        assert_eq!(
            flags_of(&sent)[3..],
            [(7, expected)],
            "{agg_as:?} {agg:#x} {as4:#x}"
        );
    }
}

/// The caller's word covers the `AS4_*` attributes the encoder adds itself
/// for a two-octet peer, and only the attributes named.
#[test]
fn the_as4_attributes_the_encoder_adds_take_their_named_bit() {
    let mut attributes = mandatory(AsnWidth::Four, 0x40);
    attributes[1] = attribute(0x40, 2, &[&[2, 1][..], &WIDE_AS].concat());
    attributes.push(attribute(
        0xc0,
        7,
        &[&WIDE_AS[..], &[192, 0, 2, 9]].concat(),
    ));
    let update = decode(&frame(&attributes), AsnWidth::Four);
    for (named, as4_path, as4_aggregator) in [
        (PartialBits::NONE, 0xc0, 0xc0),
        (PartialBits::AS4_PATH, 0xe0, 0xc0),
        (PartialBits::AS4_AGGREGATOR, 0xc0, 0xe0),
        // No COMMUNITIES here: nothing is sent for it.
        (PartialBits::COMMUNITIES, 0xc0, 0xc0),
    ] {
        let mut update = update.clone();
        update.attributes.push(PathAttribute::PartialBits(named));
        let sent = BgpMessage::Update(update).encode_with(AsnWidth::Two);
        assert_eq!(
            flags_of(&sent),
            [
                (1, 0x40),
                (2, 0x40),
                (3, 0x40),
                (7, 0xc0),
                (17, as4_path),
                (18, as4_aggregator)
            ],
            "{named:?}"
        );
    }
}
