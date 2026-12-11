//! The Attribute Flags an UPDATE is encoded with describe what is written,
//! whatever flags an unrecognised attribute was received with. Found by the
//! `update_rfc7606` fuzz target (`tools/ironbgp-fuzz`), which decodes, encodes
//! and decodes again every UPDATE that decodes clean.
//!
//! RFC 4271 §4.3:
//!
//! > The fourth high-order bit (bit 3) of the Attribute Flags octet is the
//! > Extended Length bit. It defines whether the Attribute Length is one
//! > octet (if set to 0) or two octets (if set to 1).
//! >
//! > The lower-order four bits of the Attribute Flags octet are unused. They
//! > MUST be zero when sent and MUST be ignored when received.
//!
//! > For well-known attributes and for optional non-transitive attributes,
//! > the Partial bit MUST be set to 0.
//!
//! A peer may set Extended Length on a short value; the encoder used to copy
//! that bit while writing a one-octet length, so the attribute list it wrote
//! could not be framed (RFC 7606 §4 makes that treat-as-withdraw, an older
//! receiver a session reset). Expected bytes are written out by hand.

use super::{AsnWidth, BgpMessage, PathAttribute};
use ironbgp_types::PeerType;

/// ORIGIN IGP, empty `AS_PATH`, `NEXT_HOP` 192.0.2.1.
const MANDATORY: [u8; 14] = [
    0x40, 0x01, 0x01, 0x00, 0x40, 0x02, 0x00, 0x40, 0x03, 0x04, 192, 0, 2, 1,
];
/// 198.51.100.0/24.
const NLRI: [u8; 4] = [24, 198, 51, 100];

fn update_with(attribute: &[u8]) -> Vec<u8> {
    let mut attrs = MANDATORY.to_vec();
    attrs.extend_from_slice(attribute);
    let mut body = vec![0, 0];
    body.extend_from_slice(&u16::try_from(attrs.len()).unwrap().to_be_bytes());
    body.extend_from_slice(&attrs);
    body.extend_from_slice(&NLRI);
    let mut msg = vec![0xff; 16];
    msg.extend_from_slice(&u16::try_from(19 + body.len()).unwrap().to_be_bytes());
    msg.push(2);
    msg.extend_from_slice(&body);
    msg
}

/// Decodes `received`, which must be clean, and encodes it again.
fn reencode(received: &[u8]) -> Vec<u8> {
    let Ok(BgpMessage::Update(update)) = BgpMessage::decode(received) else {
        panic!("not a clean UPDATE: {received:02x?}");
    };
    BgpMessage::Update(update).encode_with(AsnWidth::Four)
}

/// The re-encoded UPDATE carries `expected` (flags, type, length, value) and
/// decodes again, clean, to the same attributes.
#[track_caller]
fn assert_sent_as(received_attribute: &[u8], expected: &[u8]) {
    let received = update_with(received_attribute);
    let sent = reencode(&received);
    assert!(
        sent.windows(expected.len()).any(|w| w == expected),
        "expected {expected:02x?} in {sent:02x?}"
    );
    let first = BgpMessage::decode(&received).unwrap();
    let again = BgpMessage::decode_with_limit_and_caps(
        &sent,
        super::MAX_LEN,
        AsnWidth::Four,
        PeerType::Internal,
    );
    let (Ok(BgpMessage::Update(a)), BgpMessage::Update(b)) = (&again, &first) else {
        panic!("the re-encoded UPDATE decoded as {again:?}");
    };
    let values = |u: &super::UpdateMessage| -> Vec<(u8, Vec<u8>)> {
        u.attributes
            .iter()
            .filter_map(|attr| match attr {
                PathAttribute::Unknown {
                    type_code, value, ..
                } => Some((*type_code, value.clone())),
                _ => None,
            })
            .collect()
    };
    assert_eq!(values(a), values(b));
}

#[test]
fn extended_length_on_a_short_value_is_sent_with_a_one_octet_length() {
    // Optional, Transitive, Extended Length; type 0xf0; two-octet length 2.
    // Sent with Partial set (RFC 4271 §5) and a one-octet length.
    assert_sent_as(
        &[0xd0, 0xf0, 0x00, 0x02, 0xab, 0xcd],
        &[0xe0, 0xf0, 0x02, 0xab, 0xcd],
    );
}

#[test]
fn extended_length_on_an_empty_value_is_sent_with_a_one_octet_length() {
    assert_sent_as(&[0xd0, 0xf0, 0x00, 0x00], &[0xe0, 0xf0, 0x00]);
}

#[test]
fn a_long_value_is_sent_with_extended_length() {
    let value = vec![0x5a; 300];
    let mut ext = vec![0xd0, 0xf0];
    ext.extend_from_slice(&300u16.to_be_bytes());
    ext.extend_from_slice(&value);
    let mut expected = vec![0xf0, 0xf0];
    expected.extend_from_slice(&300u16.to_be_bytes());
    expected.extend_from_slice(&value);
    assert_sent_as(&ext, &expected);
}

#[test]
fn the_unused_flag_bits_are_sent_as_zero() {
    // Optional, Transitive, and all four unused bits set.
    assert_sent_as(&[0xcf, 0xf0, 0x01, 0x07], &[0xe0, 0xf0, 0x01, 0x07]);
}

#[test]
fn an_optional_non_transitive_attribute_is_sent_with_partial_clear() {
    // Optional, Partial (wrongly), not Transitive.
    assert_sent_as(&[0xa0, 0xf1, 0x01, 0x07], &[0x80, 0xf1, 0x01, 0x07]);
}
