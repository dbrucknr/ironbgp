//! RFC 7606 §4: path attributes whose lengths conflict with the Total
//! Attribute Length (issue #354).
//!
//! > There are two error cases in which the Total Attribute Length value can
//! > be in conflict with the enclosed path attributes [...]
//! >
//! > o  In the first case, the length of the last encountered path attribute
//! >    would cause the Total Attribute Length to be exceeded when parsing the
//! >    enclosed path attributes.
//! >
//! > o  In the second case, fewer than three octets remain (or fewer than four
//! >    octets, if the Attribute Flags field has the Extended Length bit set)
//! >    when beginning to parse the attribute.
//! >
//! > In either of these cases, an error condition exists and the "treat-as-
//! > withdraw" approach MUST be used (unless some other, more severe error is
//! > encountered dictating a stronger approach), and the Total Attribute Length
//! > MUST be relied upon to enable the beginning of the NLRI field to be
//! > located.
//!
//! Two other clauses bound it. §3(j): treat-as-withdraw needs the
//! `MP_REACH_NLRI` / `MP_UNREACH_NLRI` attributes "successfully parsed", so
//! when the attribute that cannot be framed names itself as one of them, the
//! session is reset. §5.2: an UPDATE with attributes but no reachable NLRI
//! cannot be known to have been parsed, so any error stronger than attribute
//! discard resets the session.
//!
//! All bytes are written out by hand; responses are what the state machine
//! does with the decoded message in `Established`.

#![allow(clippy::doc_markdown)] // quoted RFC prose, not identifiers

use std::net::Ipv4Addr;

use pathvector_types::{AfiSafi, Nlri};

use super::{
    BgpMessage, Capability, CodecError, MpUnreachNlri, NotificationError, NotificationMessage,
    OpenMessage, PathAttribute, Prefix, UpdateMessage, UpdateMsgError,
};
use crate::fsm::{Fsm, FsmConfig, FsmInput, FsmOutput, SendHoldTime};

const ORIGIN_IGP: [u8; 4] = [0x40, 0x01, 0x01, 0x00];
const AS_PATH: [u8; 3] = [0x40, 0x02, 0x00];
const NEXT_HOP: [u8; 7] = [0x40, 0x03, 0x04, 192, 0, 2, 1];
/// The classic NLRI field announcing 198.51.100.0/24.
pub(super) const NLRI: [u8; 4] = [24, 198, 51, 100];
/// The Withdrawn Routes field retracting 192.0.2.0/24.
const WITHDRAWN: [u8; 4] = [24, 192, 0, 2];
/// MP_REACH_NLRI announcing 2001:db8:1::/48 via 2001:db8::1.
const MP_REACH: [u8; 31] = [
    0x80, 0x0E, 28, 0x00, 0x02, 0x01, 16, 0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    1, 0, 48, 0x20, 0x01, 0x0d, 0xb8, 0x00, 0x01,
];
/// MP_UNREACH_NLRI withdrawing 2001:db8:2::/48.
const MP_UNREACH: [u8; 13] = [
    0x80, 0x0F, 10, 0x00, 0x02, 0x01, 48, 0x20, 0x01, 0x0d, 0xb8, 0x00, 0x02,
];

/// COMMUNITY claiming eight octets with four present.
const COMMUNITY_OVERRUN: [u8; 7] = [0xC0, 0x08, 8, 0xFD, 0xE9, 0x00, 0x01];

pub(super) fn mandatory() -> Vec<u8> {
    [&ORIGIN_IGP[..], &AS_PATH, &NEXT_HOP].concat()
}

pub(super) fn frame(withdrawn: &[u8], attrs: &[u8], nlri: &[u8]) -> Vec<u8> {
    let mut body = u16::try_from(withdrawn.len())
        .unwrap()
        .to_be_bytes()
        .to_vec();
    body.extend_from_slice(withdrawn);
    body.extend_from_slice(&u16::try_from(attrs.len()).unwrap().to_be_bytes());
    body.extend_from_slice(attrs);
    body.extend_from_slice(nlri);
    let mut f = vec![0xFF; 16];
    f.extend_from_slice(&u16::try_from(19 + body.len()).unwrap().to_be_bytes());
    f.push(2);
    f.extend_from_slice(&body);
    f
}

fn established() -> Fsm {
    let mut fsm = Fsm::new(FsmConfig {
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: vec![Capability::FourByteAsn(65001)],
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        send_hold_time: SendHoldTime::default(),
    });
    fsm.process(FsmInput::ManualStart);
    fsm.process(FsmInput::TcpConnected);
    fsm.process(FsmInput::MessageReceived(BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: vec![Capability::FourByteAsn(65002)],
    })));
    fsm.process(FsmInput::MessageReceived(BgpMessage::Keepalive));
    fsm
}

/// What an Established session does with one received frame.
#[derive(Debug, PartialEq)]
pub(super) enum Response {
    Processed(UpdateMessage),
    Reset(NotificationMessage),
}

pub(super) fn respond(bytes: &[u8]) -> Response {
    let msg = BgpMessage::decode(bytes).expect("an attribute error is not a framing error");
    let out = established().process(FsmInput::MessageReceived(msg));
    out.into_iter()
        .find_map(|o| match o {
            FsmOutput::RouteUpdate(u) => Some(Response::Processed(u)),
            FsmOutput::SendMessage(BgpMessage::Notification(n)) => Some(Response::Reset(n)),
            _ => None,
        })
        .expect("a route update or a NOTIFICATION")
}

fn v4(s: &str) -> Nlri<Ipv4Addr> {
    s.parse().unwrap()
}

fn v6_unreach(s: &str) -> PathAttribute {
    PathAttribute::MpUnreachNlri(MpUnreachNlri {
        afi_safi: AfiSafi::IPV6_UNICAST,
        prefixes: vec![Prefix::V6(s.parse().unwrap())],
    })
}

/// Treat-as-withdraw of an UPDATE whose classic NLRI is 198.51.100.0/24.
pub(super) fn classic_route_withdrawn() -> Response {
    Response::Processed(UpdateMessage {
        withdrawn: vec![v4("198.51.100.0/24")],
        attributes: vec![],
        announced: vec![],
    })
}

pub(super) fn malformed_attribute_list() -> Response {
    Response::Reset(NotificationMessage {
        error: NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList),
        data: vec![],
    })
}

fn optional_attribute_error(data: &[u8]) -> Response {
    Response::Reset(NotificationMessage {
        error: NotificationError::UpdateMessage(UpdateMsgError::OptionalAttributeError),
        data: data.to_vec(),
    })
}

/// §4, first case: the last attribute's length exceeds what remains.
#[test]
fn rfc7606_4_overrunning_attribute_is_treat_as_withdraw() {
    let cases: [(&str, &[u8]); 5] = [
        ("one-octet length", &COMMUNITY_OVERRUN),
        ("no value at all", &[0xC0, 0x08, 4]),
        ("extended length", &[0xD0, 0x08, 0x01, 0x00, 0xFD, 0xE9]),
        ("unknown optional attribute", &[0x80, 200, 9, 1]),
        ("recognized well-known attribute", &[0x40, 0x01, 9, 0]),
    ];
    for (case, broken) in cases {
        let attrs = [&mandatory()[..], broken].concat();
        assert_eq!(
            respond(&frame(&[], &attrs, &NLRI)),
            classic_route_withdrawn(),
            "{case}"
        );
    }
}

/// §4, second case: too few octets left to hold an attribute header.
#[test]
fn rfc7606_4_leftover_octets_are_treat_as_withdraw() {
    let cases: [&[u8]; 4] = [
        &[0x40],
        &[0xC0, 0x08],
        // Extended Length set: three octets are one too few.
        &[0xD0, 0x08, 0x00],
        &[0x50, 0x01],
    ];
    for leftover in cases {
        let attrs = [&mandatory()[..], leftover].concat();
        assert_eq!(
            respond(&frame(&[], &attrs, &NLRI)),
            classic_route_withdrawn(),
            "{leftover:02x?}"
        );
    }
}

/// §4: "the Total Attribute Length MUST be relied upon to enable the
/// beginning of the NLRI field to be located" — even when the broken length
/// points past it, and when it is the first attribute.
#[test]
fn rfc7606_4_the_total_attribute_length_locates_the_nlri() {
    assert_eq!(
        respond(&frame(&[], &[0xC0, 0x08, 0xFF], &NLRI)),
        classic_route_withdrawn()
    );
}

/// §2: the routes the UPDATE already withdraws stay withdrawn.
#[test]
fn rfc7606_2_withdrawals_survive_the_overrun() {
    let attrs = [&MP_UNREACH[..], &mandatory(), &COMMUNITY_OVERRUN].concat();
    assert_eq!(
        respond(&frame(&WITHDRAWN, &attrs, &NLRI)),
        Response::Processed(UpdateMessage {
            withdrawn: vec![v4("192.0.2.0/24"), v4("198.51.100.0/24")],
            attributes: vec![v6_unreach("2001:db8:2::/48")],
            announced: vec![],
        })
    );
}

/// §5.1 puts MP_REACH_NLRI first, so it is parsed before a later overrun and
/// its prefixes are withdrawn.
#[test]
fn rfc7606_4_mp_reach_parsed_before_the_overrun_is_withdrawn() {
    for broken in [&COMMUNITY_OVERRUN[..], &[0xC0]] {
        let attrs = [&MP_REACH[..], &ORIGIN_IGP, &AS_PATH, broken].concat();
        assert_eq!(
            respond(&frame(&[], &attrs, &[])),
            Response::Processed(UpdateMessage {
                withdrawn: vec![],
                attributes: vec![v6_unreach("2001:db8:1::/48")],
                announced: vec![],
            })
        );
    }
}

/// §5.2: with attributes and no reachable NLRI, the parse cannot be trusted:
/// an MP_REACH_NLRI may be among the octets that were never reached.
#[test]
fn rfc7606_5_2_no_reachable_nlri_resets_the_session() {
    let cases: [(&str, &[u8], Vec<u8>); 4] = [
        ("overrun alone", &[], COMMUNITY_OVERRUN.to_vec()),
        ("one stray octet alone", &[], vec![0x80]),
        (
            "MP_UNREACH then overrun",
            &[],
            [&MP_UNREACH[..], &COMMUNITY_OVERRUN].concat(),
        ),
        (
            "withdrawn routes and an overrun",
            &WITHDRAWN,
            COMMUNITY_OVERRUN.to_vec(),
        ),
    ];
    for (case, withdrawn, attrs) in cases {
        assert_eq!(
            respond(&frame(withdrawn, &attrs, &[])),
            malformed_attribute_list(),
            "{case}"
        );
    }
}

/// §3(j): a multiprotocol attribute that cannot be framed was not
/// "successfully parsed", so classic NLRI beside it does not make
/// treat-as-withdraw possible.
#[test]
fn rfc7606_3_j_an_overrunning_mp_attribute_resets_the_session() {
    let cases: [(&str, Vec<u8>); 7] = [
        // Flags that conflict (§5.3) change nothing about the verdict.
        ("MP_REACH sent as well-known", vec![0x40, 0x0E, 28, 0x00]),
        ("MP_REACH one octet short", MP_REACH[..30].to_vec()),
        ("MP_UNREACH one octet short", MP_UNREACH[..12].to_vec()),
        (
            "extended-length MP_REACH",
            vec![0x90, 0x0E, 0x01, 0x00, 0x00, 0x02],
        ),
        // Second case of §4, with the type code readable.
        ("MP_REACH flags and type only", vec![0x80, 0x0E]),
        ("MP_UNREACH flags and type only", vec![0x80, 0x0F]),
        ("extended-length MP_UNREACH header", vec![0x90, 0x0F, 0x00]),
    ];
    for (case, broken) in cases {
        let attrs = [&mandatory()[..], &broken].concat();
        assert_eq!(
            respond(&frame(&[], &attrs, &NLRI)),
            optional_attribute_error(&broken),
            "{case}"
        );
    }
}

/// §4: "unless some other, more severe error is encountered dictating a
/// stronger approach"; §3(h) takes the strongest.
#[test]
fn rfc7606_4_a_more_severe_error_still_wins() {
    // §3(g): MP_REACH_NLRI twice.
    let attrs = [&MP_REACH[..], &MP_REACH, &COMMUNITY_OVERRUN].concat();
    assert_eq!(
        respond(&frame(&[], &attrs, &NLRI)),
        malformed_attribute_list()
    );

    // RFC 4271 §6.3: unrecognized well-known attribute 210. The Data field
    // is "the unrecognized attribute (type, length, and value)", the type
    // being the flags and type code octets (§4.3).
    let attrs = [&mandatory()[..], &[0x40, 210, 1, 7], &COMMUNITY_OVERRUN].concat();
    assert_eq!(
        respond(&frame(&[], &attrs, &NLRI)),
        Response::Reset(NotificationMessage {
            error: NotificationError::UpdateMessage(UpdateMsgError::UnrecognizedWellKnownAttribute),
            data: vec![0x40, 210, 1, 7],
        })
    );
}

fn unrecognized_well_known(data: &[u8]) -> Response {
    Response::Reset(NotificationMessage {
        error: NotificationError::UpdateMessage(UpdateMsgError::UnrecognizedWellKnownAttribute),
        data: data.to_vec(),
    })
}

/// §4: "unless some other, more severe error is encountered". The flags and
/// type code of an overrunning attribute have been read, and an unrecognized
/// attribute with the Optional bit clear resets the session (RFC 4271 §6.3).
#[test]
fn rfc7606_4_an_overrunning_unrecognized_well_known_attribute_resets_the_session() {
    let cases: [(&str, &[u8]); 4] = [
        ("one-octet length", &[0x40, 210, 9, 7]),
        ("no value at all", &[0x40, 210, 4]),
        ("extended length", &[0x50, 210, 0x01, 0x00, 7]),
        ("Transitive bit clear too", &[0x00, 0x00, 9]),
    ];
    for (case, broken) in cases {
        let attrs = [&mandatory()[..], broken].concat();
        assert_eq!(
            respond(&frame(&[], &attrs, &NLRI)),
            unrecognized_well_known(broken),
            "{case}"
        );
    }
}

/// §4, second case: with too few octets to hold an attribute there is no
/// attribute to be unrecognized, so the leftover is treat-as-withdraw.
#[test]
fn rfc7606_4_leftover_octets_are_not_an_unrecognized_attribute() {
    for leftover in [&[0x40, 210][..], &[0x50, 210, 0x00]] {
        let attrs = [&mandatory()[..], leftover].concat();
        assert_eq!(
            respond(&frame(&[], &attrs, &NLRI)),
            classic_route_withdrawn(),
            "{leftover:02x?}"
        );
    }
}

/// §3(g): later occurrences of an attribute "SHALL be discarded", so a broken
/// second occurrence is not judged as an unrecognized attribute.
#[test]
fn rfc7606_3_g_an_overrunning_duplicate_is_only_a_length_error() {
    let attrs = [&mandatory()[..], &[0x80, 210, 1, 7], &[0x40, 210, 9, 7]].concat();
    assert_eq!(
        respond(&frame(&[], &attrs, &NLRI)),
        classic_route_withdrawn()
    );
}

/// §3(g): a second MP_REACH_NLRI or MP_UNREACH_NLRI is Malformed Attribute
/// List, whether or not its length can be framed.
#[test]
fn rfc7606_3_g_an_overrunning_second_mp_attribute_is_a_duplicate() {
    for (first, second) in [
        (&MP_REACH[..], &MP_REACH[..30]),
        (&MP_UNREACH[..], &MP_UNREACH[..2]),
    ] {
        let attrs = [first, &mandatory(), second].concat();
        assert_eq!(
            respond(&frame(&[], &attrs, &NLRI)),
            malformed_attribute_list(),
            "{second:02x?}"
        );
    }
}

/// Cut a correct attribute block at every possible point, adjusting the Total
/// Attribute Length to match. §4 and §3(j) fix the answer for each: a cut at
/// an attribute boundary leaves a well-formed message, a cut inside a
/// multiprotocol attribute whose type code is still there resets the session,
/// and a cut anywhere else withdraws the routes.
#[test]
fn rfc7606_4_every_truncation_point_of_a_correct_block() {
    let parts: [&[u8]; 4] = [&ORIGIN_IGP, &AS_PATH, &NEXT_HOP, &MP_UNREACH];
    let block = parts.concat();
    let mut start = 0;
    for part in parts {
        for kept in 1..part.len() {
            let cut = &block[..start + kept];
            let response = respond(&frame(&[], cut, &NLRI));
            let multiprotocol = part[1] == 0x0E || part[1] == 0x0F;
            if multiprotocol && kept >= 2 {
                assert_eq!(
                    response,
                    optional_attribute_error(&part[..kept]),
                    "cut at {}",
                    start + kept
                );
            } else {
                assert_eq!(
                    response,
                    classic_route_withdrawn(),
                    "cut at {}",
                    start + kept
                );
            }
        }
        start += part.len();
        // At the boundary: nothing is malformed.
        assert!(
            matches!(
                BgpMessage::decode(&frame(&[], &block[..start], &NLRI)),
                Ok(BgpMessage::Update(_))
            ),
            "boundary at {start}"
        );
    }
}

/// §3(b), unchanged: "If the Withdrawn Routes Length or Total Attribute Length
/// is too large" for the message, the NLRI cannot be located at all.
#[test]
fn rfc7606_3_b_total_attribute_length_past_the_message_is_still_fatal() {
    let attrs = mandatory();
    let mut bytes = frame(&[], &attrs, &NLRI);
    // Total Attribute Length is at octets 21..23 with no withdrawn routes.
    bytes[22] = u8::try_from(attrs.len() + NLRI.len() + 1).unwrap();
    assert!(matches!(
        BgpMessage::decode(&bytes),
        Err(CodecError::Truncated { .. })
    ));
}

proptest::proptest! {
    /// With a Total Attribute Length consistent with the message and a good
    /// NLRI field, nothing inside the path attributes can stop the NLRI being
    /// found (§4, §5.1), so no attribute content is a framing error. What
    /// follows is either a reset, or the UPDATE as sent, or its withdrawal.
    #[test]
    fn rfc7606_4_no_attribute_content_is_a_framing_error(
        attrs in proptest::collection::vec(proptest::num::u8::ANY, 0..200),
    ) {
        let msg = BgpMessage::decode(&frame(&[], &attrs, &NLRI));
        match msg {
            Ok(BgpMessage::Update(u)) => {
                proptest::prop_assert_eq!(u.announced, vec![v4("198.51.100.0/24")]);
            }
            Ok(BgpMessage::MalformedUpdate(m)) => {
                proptest::prop_assert_eq!(m.update.announced, vec![v4("198.51.100.0/24")]);
            }
            other => proptest::prop_assert!(false, "{other:?}"),
        }
    }
}
