//! RFC 7606 handling of an incorrect `MP_REACH_NLRI` / `MP_UNREACH_NLRI`
//! (issue #353).
//!
//! Expected behaviour is derived from the RFC text, not from the decoder.
//!
//! RFC 7606 §3(j):
//!
//! > in order to use the approach of "treat-as-withdraw", the entire NLRI field
//! > and/or the MP_REACH_NLRI and MP_UNREACH_NLRI attributes need to be
//! > successfully parsed [...] If this is not possible, the procedures of
//! > [RFC4271] and/or [RFC4760] continue to apply, meaning that the "session
//! > reset" approach (or the "AFI/SAFI disable" approach) MUST be followed.
//!
//! RFC 7606 §5.3, the `MP_REACH_NLRI` or `MP_UNREACH_NLRI` attribute "SHALL be
//! considered to be incorrect" if an NLRI length is inconsistent with the
//! AFI/SAFI, if the last NLRI exceeds what remains of the attribute, if the
//! attribute flags are inconsistent with RFC 4760, or if "The length of the
//! MP_UNREACH_NLRI attribute is less than 3, or the length of the
//! MP_REACH_NLRI attribute is less than 5."
//!
//! RFC 7606 §7.11: for an unexpected Length of Next Hop Network Address, "the
//! "session reset" or "AFI/SAFI disable" approach MUST be used."
//!
//! This speaker takes the "session reset" approach. RFC 7606 §3(a) requires an
//! UPDATE Message Error NOTIFICATION; RFC 4760 §7 says the session "SHOULD be
//! terminated with the Notification message code/subcode indicating "UPDATE
//! Message Error"/"Optional Attribute Error""; RFC 4271 §6.3: "The Data field
//! MUST contain the attribute (type, length, and value)", where §4.3 defines
//! the attribute type as the flags octet followed by the type code.
//!
//! Every attribute below is written out by hand from RFC 4271 §4.3 and RFC
//! 4760 §3 / §4, and every UPDATE is decoded by the production codec.

#![allow(clippy::doc_markdown)] // quoted RFC prose, not identifiers

use pathvector_types::Nlri;

use super::{
    AttributeErrorPolicy, BgpMessage, MalformedUpdate, NotificationError, NotificationMessage,
    PathAttribute, UpdateMsgError,
};
use crate::fsm::UpdateRecovery;

/// Optional, non-transitive: the flags RFC 4760 §3 / §4 give both attributes.
const OPTIONAL: u8 = 0x80;
const MP_REACH: u8 = 14;
const MP_UNREACH: u8 = 15;

const ORIGIN_IGP: [u8; 4] = [0x40, 0x01, 0x01, 0x00];
/// An empty `AS_PATH`.
const AS_PATH: [u8; 3] = [0x40, 0x02, 0x00];
const NEXT_HOP: [u8; 7] = [0x40, 0x03, 0x04, 192, 0, 2, 1];
/// The classic NLRI field announcing 198.51.100.0/24.
const CLASSIC_NLRI: [u8; 4] = [24, 198, 51, 100];

const AFI_IPV4: u8 = 1;
const AFI_IPV6: u8 = 2;
const SAFI_UNICAST: u8 = 1;
const SAFI_MULTICAST: u8 = 2;

/// 2001:db8:1::/48 in RFC 4760 §5 encoding.
const V6_PREFIX: [u8; 7] = [48, 0x20, 0x01, 0x0d, 0xb8, 0x00, 0x01];
/// 203.0.113.0/24.
const V4_PREFIX: [u8; 4] = [24, 203, 0, 113];

/// One path attribute with a one-octet length.
fn attr(flags: u8, type_code: u8, value: &[u8]) -> Vec<u8> {
    let mut out = vec![flags, type_code, u8::try_from(value.len()).unwrap()];
    out.extend_from_slice(value);
    out
}

/// An `MP_REACH_NLRI` value (RFC 4760 §3).
fn reach_value(afi: u8, safi: u8, next_hop: &[u8], nlri: &[u8]) -> Vec<u8> {
    let mut v = vec![0, afi, safi, u8::try_from(next_hop.len()).unwrap()];
    v.extend_from_slice(next_hop);
    v.push(0); // Reserved
    v.extend_from_slice(nlri);
    v
}

/// An `MP_UNREACH_NLRI` value (RFC 4760 §4).
fn unreach_value(afi: u8, safi: u8, nlri: &[u8]) -> Vec<u8> {
    let mut v = vec![0, afi, safi];
    v.extend_from_slice(nlri);
    v
}

/// 2001:db8::1, or the first `len` octets of a longer filler.
fn next_hop(len: usize) -> Vec<u8> {
    let mut nh = vec![0u8; len];
    for (i, b) in [0x20, 0x01, 0x0d, 0xb8].iter().enumerate() {
        if i < len {
            nh[i] = *b;
        }
    }
    if let Some(last) = nh.last_mut() {
        *last = 1;
    }
    nh
}

/// A complete UPDATE with `attrs` as the path attributes and `nlri` as the
/// classic NLRI field.
fn frame(attrs: &[u8], nlri: &[u8]) -> Vec<u8> {
    let mut body = vec![0u8, 0]; // Withdrawn Routes Length
    body.extend_from_slice(&u16::try_from(attrs.len()).unwrap().to_be_bytes());
    body.extend_from_slice(attrs);
    body.extend_from_slice(nlri);
    let mut f = vec![0xFF; 16];
    f.extend_from_slice(&u16::try_from(19 + body.len()).unwrap().to_be_bytes());
    f.push(2);
    f.extend_from_slice(&body);
    f
}

/// The two shapes an UPDATE carrying `broken` can take: on its own, and next
/// to a classic IPv4 route with its mandatory attributes. The second is the
/// one where treating the UPDATE as a withdrawal would leave the routes the
/// broken attribute was replacing installed.
fn shapes(broken: &[u8]) -> [(&'static str, Vec<u8>); 2] {
    let mut alone = broken.to_vec();
    alone.extend_from_slice(&ORIGIN_IGP);
    alone.extend_from_slice(&AS_PATH);
    let mut mixed = alone.clone();
    mixed.extend_from_slice(&NEXT_HOP);
    [
        ("alone", frame(&alone, &[])),
        ("with classic NLRI", frame(&mixed, &CLASSIC_NLRI)),
    ]
}

fn decode_malformed(bytes: &[u8]) -> MalformedUpdate {
    match BgpMessage::decode(bytes).expect("an attribute error is not a framing error") {
        BgpMessage::MalformedUpdate(m) => m,
        other => panic!("expected a malformed UPDATE, got {other:?}"),
    }
}

/// UPDATE Message Error / Optional Attribute Error, Data = the attribute.
fn optional_attribute_error(attribute: &[u8]) -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::UpdateMessage(UpdateMsgError::OptionalAttributeError),
        data: attribute.to_vec(),
    }
}

/// Asserts the session-reset approach for `broken`, whatever else the UPDATE
/// carries.
#[track_caller]
fn assert_resets(case: &str, broken: &[u8]) {
    for (shape, bytes) in shapes(broken) {
        let recovery = UpdateRecovery::classify(decode_malformed(&bytes));
        assert_eq!(
            recovery.notification(),
            Some(&optional_attribute_error(broken)),
            "{case}, {shape}"
        );
    }
}

/// RFC 7606 §7.11: the next hop for IPv6 unicast is 16 octets, or 32 with a
/// link-local address (RFC 2545 §3).
#[test]
fn rfc7606_7_11_unexpected_ipv6_next_hop_length_resets_the_session() {
    for len in [0, 4, 12, 15, 17, 24, 31, 33] {
        let broken = attr(
            OPTIONAL,
            MP_REACH,
            &reach_value(AFI_IPV6, SAFI_UNICAST, &next_hop(len), &V6_PREFIX),
        );
        assert_resets(&format!("IPv6 next hop of {len} octets"), &broken);
    }
}

/// RFC 7606 §7.11, RFC 4760 §3: an IPv4 next hop is 4 octets. RFC 8950, which
/// would also allow 16 or 32, is not advertised.
#[test]
fn rfc7606_7_11_unexpected_ipv4_next_hop_length_resets_the_session() {
    for len in [0, 3, 5, 12, 16, 32] {
        let broken = attr(
            OPTIONAL,
            MP_REACH,
            &reach_value(AFI_IPV4, SAFI_UNICAST, &next_hop(len), &V4_PREFIX),
        );
        assert_resets(&format!("IPv4 next hop of {len} octets"), &broken);
    }
}

/// RFC 7606 §5.3: "the length of the MP_REACH_NLRI attribute is less than 5".
#[test]
fn rfc7606_5_3_mp_reach_shorter_than_five_octets_resets_the_session() {
    let full = [0, AFI_IPV6, SAFI_UNICAST, 0];
    for len in 0..=full.len() {
        let broken = attr(OPTIONAL, MP_REACH, &full[..len]);
        assert_resets(&format!("MP_REACH_NLRI of {len} octets"), &broken);
    }
}

/// RFC 7606 §5.3: "The length of the MP_UNREACH_NLRI attribute is less than 3".
#[test]
fn rfc7606_5_3_mp_unreach_shorter_than_three_octets_resets_the_session() {
    let full = [0, AFI_IPV6];
    for len in 0..=full.len() {
        let broken = attr(OPTIONAL, MP_UNREACH, &full[..len]);
        assert_resets(&format!("MP_UNREACH_NLRI of {len} octets"), &broken);
    }
}

/// RFC 7606 §5.3: "if an IPv4 NLRI has a length greater than 32 or an IPv6
/// NLRI has a length greater than 128".
#[test]
fn rfc7606_5_3_nlri_length_too_long_for_the_family_resets_the_session() {
    // Enough octets follow each length for it to be the only defect.
    let long = |bits: u8| {
        let mut nlri = vec![bits];
        nlri.extend(std::iter::repeat_n(0xAA, usize::from(bits).div_ceil(8)));
        nlri
    };
    for (afi, safi, nh_len, bits) in [
        (AFI_IPV4, SAFI_UNICAST, 4, 33),
        (AFI_IPV6, SAFI_UNICAST, 16, 129),
        (AFI_IPV6, SAFI_UNICAST, 16, 255),
        (AFI_IPV4, SAFI_MULTICAST, 4, 33),
        (AFI_IPV6, SAFI_MULTICAST, 16, 129),
    ] {
        let case = format!("NLRI of {bits} bits, AFI {afi} SAFI {safi}");
        let reach = reach_value(afi, safi, &next_hop(nh_len), &long(bits));
        assert_resets(&case, &attr(OPTIONAL, MP_REACH, &reach));
        let unreach = unreach_value(afi, safi, &long(bits));
        assert_resets(&case, &attr(OPTIONAL, MP_UNREACH, &unreach));
    }
}

/// RFC 7606 §5.3: "the length of the last NLRI found exceeds the amount of
/// unconsumed data remaining in the attribute." A good prefix comes first, so
/// the error is only in the last one.
#[test]
fn rfc7606_5_3_last_nlri_overrunning_the_attribute_resets_the_session() {
    for (afi, nh_len, good) in [
        (AFI_IPV4, 4, &V4_PREFIX[..]),
        (AFI_IPV6, 16, &V6_PREFIX[..]),
    ] {
        let mut nlri = good.to_vec();
        nlri.extend_from_slice(&[24, 10, 0]); // /24 needs three octets
        let case = format!("truncated last NLRI, AFI {afi}");
        let reach = reach_value(afi, SAFI_UNICAST, &next_hop(nh_len), &nlri);
        assert_resets(&case, &attr(OPTIONAL, MP_REACH, &reach));
        let unreach = unreach_value(afi, SAFI_UNICAST, &nlri);
        assert_resets(&case, &attr(OPTIONAL, MP_UNREACH, &unreach));
    }
}

/// RFC 7606 §5.3: "The attribute flags of the attribute are inconsistent with
/// those specified in [RFC4760]" — optional and non-transitive. §3(c) allows
/// treat-as-withdraw for flag conflicts only where the attribute's own
/// specification does not mandate otherwise, as §5.3 does here.
#[test]
fn rfc7606_5_3_wrong_flags_reset_the_session() {
    let reach = reach_value(AFI_IPV6, SAFI_UNICAST, &next_hop(16), &V6_PREFIX);
    let unreach = unreach_value(AFI_IPV6, SAFI_UNICAST, &V6_PREFIX);
    // Optional+Transitive, well-known transitive, well-known non-transitive.
    for flags in [0xC0, 0x40, 0x00] {
        let case = format!("flags {flags:#04x}");
        assert_resets(&case, &attr(flags, MP_REACH, &reach));
        assert_resets(&case, &attr(flags, MP_UNREACH, &unreach));
    }
}

/// RFC 7606 §3(j): a next hop that runs past the attribute, or no room for
/// the Reserved octet after it, means the NLRI cannot be located. This holds
/// for any AFI/SAFI, since RFC 4760 §3 fixes this framing.
#[test]
fn rfc7606_3_j_next_hop_overrunning_the_attribute_resets_the_session() {
    for (afi, safi) in [(2, 1), (1, 1), (25, 70), (1, 128)] {
        // Next hop length 16 with only four octets following.
        let overrun = [0, afi, safi, 16, 0x20, 0x01, 0x0d, 0xb8];
        assert_resets(
            &format!("next hop overrun, AFI {afi} SAFI {safi}"),
            &attr(OPTIONAL, MP_REACH, &overrun),
        );
        // Next hop complete, Reserved octet missing.
        let no_reserved = [0, afi, safi, 4, 192, 0, 2, 1];
        assert_resets(
            &format!("no Reserved octet, AFI {afi} SAFI {safi}"),
            &attr(OPTIONAL, MP_REACH, &no_reserved),
        );
    }
}

/// RFC 4271 §4.3: an Extended Length attribute carries a two-octet length,
/// and the Data field returns the attribute as it was sent.
#[test]
fn an_extended_length_attribute_is_returned_whole_in_the_data_field() {
    let value = reach_value(AFI_IPV6, SAFI_UNICAST, &next_hop(4), &V6_PREFIX);
    let mut broken = vec![0x90, MP_REACH, 0, u8::try_from(value.len()).unwrap()];
    broken.extend_from_slice(&value);
    assert_resets("extended length", &broken);
}

/// RFC 7606 §3(h): "the approach with the strongest action MUST be used": a
/// treat-as-withdraw error beside a broken `MP_UNREACH_NLRI` does not soften
/// the reset.
#[test]
fn rfc7606_3_h_the_reset_beats_a_treat_as_withdraw_error() {
    let broken = attr(OPTIONAL, MP_UNREACH, &[0, AFI_IPV6]);
    let mut attrs = vec![0x40, 0x01, 0x01, 0x07]; // undefined ORIGIN value
    attrs.extend_from_slice(&AS_PATH);
    attrs.extend_from_slice(&NEXT_HOP);
    attrs.extend_from_slice(&broken);
    let m = decode_malformed(&frame(&attrs, &CLASSIC_NLRI));
    assert!(m.treat_as_withdraw && m.session_reset);
    assert_eq!(
        UpdateRecovery::classify(m).notification(),
        Some(&optional_attribute_error(&broken))
    );
}

/// Negative control: everything RFC 4760 allows still decodes cleanly.
#[test]
fn correct_mp_attributes_are_accepted() {
    let mut cases = vec![
        // IPv6 with a global next hop, and with a link-local one (RFC 2545 §3).
        attr(
            OPTIONAL,
            MP_REACH,
            &reach_value(AFI_IPV6, SAFI_UNICAST, &next_hop(16), &V6_PREFIX),
        ),
        attr(
            OPTIONAL,
            MP_REACH,
            &reach_value(AFI_IPV6, SAFI_UNICAST, &next_hop(32), &V6_PREFIX),
        ),
        attr(
            OPTIONAL,
            MP_REACH,
            &reach_value(AFI_IPV4, SAFI_MULTICAST, &next_hop(4), &V4_PREFIX),
        ),
        // The shortest legal values: 5 octets and 3 (RFC 4724 §2's EoR).
        attr(
            OPTIONAL,
            MP_UNREACH,
            &unreach_value(AFI_IPV6, SAFI_UNICAST, &[]),
        ),
        // Host routes.
        attr(
            OPTIONAL,
            MP_UNREACH,
            &unreach_value(AFI_IPV4, SAFI_UNICAST, &[32, 192, 0, 2, 9]),
        ),
        // The Partial bit is not one RFC 7606 §3(c) judges.
        attr(
            0xA0,
            MP_UNREACH,
            &unreach_value(AFI_IPV6, SAFI_UNICAST, &V6_PREFIX),
        ),
    ];
    let mut host_v6 = vec![128];
    host_v6.extend(next_hop(16));
    cases.push(attr(
        OPTIONAL,
        MP_UNREACH,
        &unreach_value(AFI_IPV6, SAFI_UNICAST, &host_v6),
    ));
    for attribute in cases {
        for (shape, bytes) in shapes(&attribute) {
            let msg = BgpMessage::decode(&bytes).unwrap();
            assert!(
                matches!(msg, BgpMessage::Update(_)),
                "{shape}: {attribute:02x?} gave {msg:?}"
            );
        }
    }
}

/// A family whose next hop and NLRI encodings this speaker does not implement
/// (here VPN-IPv4, SAFI 128, and L2VPN EVPN) is never installed, so there is
/// nothing a reset would protect: RFC 4760 §7 asks that its routes be deleted
/// and ignored, and none are held. Its next hop is not judged against another
/// family's, and the session stays up.
#[test]
fn an_unimplemented_family_does_not_reset_the_session() {
    for (afi, safi, nh_len) in [(1, 128, 12), (25, 70, 4), (1, 4, 4)] {
        // A labelled NLRI: a length of 112 bits is longer than an IPv4 prefix.
        let nlri = [112, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 10, 0, 0];
        let reach = attr(
            OPTIONAL,
            MP_REACH,
            &reach_value(afi, safi, &next_hop(nh_len), &nlri),
        );
        let unreach = attr(OPTIONAL, MP_UNREACH, &unreach_value(afi, safi, &nlri));
        for attribute in [reach, unreach] {
            let mut attrs = attribute.clone();
            attrs.extend_from_slice(&ORIGIN_IGP);
            attrs.extend_from_slice(&AS_PATH);
            attrs.extend_from_slice(&NEXT_HOP);
            let bytes = frame(&attrs, &CLASSIC_NLRI);
            let msg = BgpMessage::decode(&bytes).unwrap();
            let session_reset = matches!(&msg, BgpMessage::MalformedUpdate(m) if m.session_reset);
            assert!(!session_reset, "AFI {afi} SAFI {safi}: {msg:?}");
        }
    }
}

/// The decoded UPDATE keeps nothing of a broken attribute: no prefix it
/// carried is announced to the consumer.
#[test]
fn a_broken_mp_attribute_contributes_no_prefixes() {
    let mut nlri = V6_PREFIX.to_vec();
    nlri.push(129);
    let broken = attr(
        OPTIONAL,
        MP_REACH,
        &reach_value(AFI_IPV6, SAFI_UNICAST, &next_hop(16), &nlri),
    );
    for (_, bytes) in shapes(&broken) {
        let m = decode_malformed(&bytes);
        assert!(
            !m.update
                .attributes
                .iter()
                .any(|a| matches!(a, PathAttribute::MpReachNlri(_)))
        );
        assert!(m.errors.iter().any(|e| e.type_code == MP_REACH
            && matches!(e.policy, AttributeErrorPolicy::SessionReset { .. })));
        let classic: Nlri<std::net::Ipv4Addr> = "198.51.100.0/24".parse().unwrap();
        assert!(m.update.announced.iter().all(|n| *n == classic));
    }
}

proptest::proptest! {
    /// RFC 7606 §3(j) leaves two answers for a multiprotocol attribute of a
    /// family this speaker implements: it parses, or the session is reset
    /// (§5.3, §7.11). Whatever the value octets are, it is never treated as a
    /// withdrawal and never discarded.
    #[test]
    fn rfc7606_3_j_an_implemented_family_is_parsed_or_reset(
        reach in proptest::bool::ANY,
        afi in proptest::sample::select(vec![AFI_IPV4, AFI_IPV6]),
        safi in proptest::sample::select(vec![SAFI_UNICAST, SAFI_MULTICAST]),
        nh_len in proptest::sample::select(vec![0u8, 4, 16, 32]),
        tail in proptest::collection::vec(proptest::num::u8::ANY, 0..80),
    ) {
        let mut value = vec![0, afi, safi];
        if reach {
            value.push(nh_len);
        }
        value.extend_from_slice(&tail);
        let type_code = if reach { MP_REACH } else { MP_UNREACH };
        let broken = attr(OPTIONAL, type_code, &value);
        for (_, bytes) in shapes(&broken) {
            match BgpMessage::decode(&bytes).unwrap() {
                BgpMessage::Update(_) => {}
                BgpMessage::MalformedUpdate(m) => {
                    let recovery = UpdateRecovery::classify(m);
                    proptest::prop_assert_eq!(
                        recovery.notification(),
                        Some(&optional_attribute_error(&broken))
                    );
                }
                other => proptest::prop_assert!(false, "{other:?}"),
            }
        }
    }
}
