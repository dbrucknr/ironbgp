//! BMP messages from a monitored router that are well framed but carry
//! content the RFCs do not allow, or values this decoder does not name.
//!
//! Expectations come from RFC 7854 (and RFC 9069 for reason 6), fetched from
//! rfc-editor.org, not from the decoder's current output.

mod common;

use std::net::Ipv4Addr;

use common::*;
use pathvector_bmp::message::{
    BmpMessage, DecodeError, MirrorTlv, PeerDownReason, PeerType, StatValue, TerminationReason,
    stat_type,
};

fn peer() -> Peer {
    Peer::v4([198, 51, 100, 7], 64512)
}

fn router_open() -> Vec<u8> {
    open(
        65000,
        Ipv4Addr::new(192, 0, 2, 254),
        &[four_octet_as(65000)],
    )
}

fn peer_up_with(sent: &[u8], received: &[u8]) -> Vec<u8> {
    peer_up(
        &peer(),
        "192.0.2.254".parse().unwrap(),
        sent,
        received,
        &[],
    )
}

/// RFC 7854 §4.10: "Sent OPEN Message: The full OPEN message transmitted by
/// the monitored router to its peer." A KEEPALIVE in its place is not a
/// Peer Up the station can use, so the message is refused, naming the field.
#[test]
fn a_peer_up_whose_sent_open_is_not_an_open_is_refused() {
    let keepalive = bgp(4, &[]);

    let error = BmpMessage::decode(&peer_up_with(&keepalive, &router_open())).unwrap_err();

    let DecodeError::BgpPdu { field, detail } = &error else {
        panic!("{error:?}")
    };
    assert!(field.eq_ignore_ascii_case("sent open"), "{field}");
    assert!(detail.contains("not OPEN"), "{detail}");
    // The operator-facing text names the PDU that was wrong.
    assert!(
        error.to_string().to_ascii_lowercase().contains("sent open"),
        "{error}"
    );
}

/// RFC 7854 §4.10, "Received OPEN Message: The full OPEN message received by
/// the monitored router from its peer": an OPEN whose body cannot be read
/// (here a version-4 OPEN cut short of its BGP Identifier) is refused.
#[test]
fn a_peer_up_whose_received_open_cannot_be_read_is_refused() {
    // Version 4, My AS, Hold Time, then two bytes of a four-byte BGP
    // Identifier and no Optional Parameters Length.
    let short_open = bgp(1, &[4, 0xFC, 0x00, 0, 90, 198, 51]);

    let error = BmpMessage::decode(&peer_up_with(&router_open(), &short_open)).unwrap_err();

    assert!(
        matches!(&error, DecodeError::BgpPdu { field, .. } if field.eq_ignore_ascii_case("received open")),
        "{error:?}"
    );
}

/// RFC 4271 §4.1: the BGP header's Length "MUST always be greater than or
/// equal to 19". The Peer Up's OPENs are delimited only by their own
/// headers, so a length below 19 cannot delimit anything and is refused
/// (rather than read as a zero-length PDU).
#[test]
fn a_peer_up_with_a_bgp_length_below_the_header_is_refused() {
    let mut bad = router_open();
    bad[16..18].copy_from_slice(&18u16.to_be_bytes());

    let error = BmpMessage::decode(&peer_up_with(&bad, &router_open())).unwrap_err();

    let DecodeError::BgpPdu { detail, .. } = &error else {
        panic!("{error:?}")
    };
    assert!(detail.contains("18"), "{detail}");
}

/// RFC 7854 §4.6: "Following the common BMP header and per-peer header is a
/// BGP Update PDU." A Route Monitoring message with none carries no route
/// change at all and is refused, not passed on as an empty UPDATE.
#[test]
fn a_route_monitoring_message_without_an_update_is_refused() {
    let error = BmpMessage::decode(&route_monitoring(&peer(), &[])).unwrap_err();

    assert!(
        matches!(&error, DecodeError::Truncated { available: 0, .. }),
        "{error:?}"
    );
}

/// RFC 9069 §5.3: reason 6 is followed by "data in TLV format". TLV data
/// that cannot be read still says the peer went down (RFC 7854 §4.9: "A
/// Peer Down message implicitly withdraws all routes"); the reason and its
/// raw data are kept, not lost to a decode error.
#[test]
fn a_loc_rib_peer_down_with_unreadable_tlvs_is_still_a_peer_down() {
    // A TLV header announcing 16 bytes of value, with 1 present.
    let data = [0, 3, 0, 16, b'g'];

    let BmpMessage::PeerDown { reason, .. } =
        BmpMessage::decode(&peer_down(&peer(), 6, &data)).unwrap()
    else {
        panic!("not a Peer Down")
    };

    assert_eq!(
        reason,
        PeerDownReason::Other {
            reason: 6,
            data: data.to_vec()
        }
    );
}

/// A reason code this decoder does not name (RFC 7854 §10.8 leaves the
/// registry open) is still a Peer Down, with the code and data kept.
#[test]
fn a_peer_down_with_an_unassigned_reason_is_still_a_peer_down() {
    let BmpMessage::PeerDown { reason, .. } =
        BmpMessage::decode(&peer_down(&peer(), 200, &[1, 2])).unwrap()
    else {
        panic!("not a Peer Down")
    };

    assert_eq!(
        reason,
        PeerDownReason::Other {
            reason: 200,
            data: vec![1, 2]
        }
    );
}

/// RFC 7854 §4.8: gauges are 64-bit, and the station "MUST ignore unexpected
/// data in the Stat Data field". A gauge sent in 4 bytes is not read as a
/// number.
#[test]
fn a_gauge_of_the_wrong_width_is_not_read() {
    let mut body = peer().bytes();
    body.extend_from_slice(&1u32.to_be_bytes());
    body.extend(tlv(stat_type::ADJ_RIB_IN_ROUTES, &7u32.to_be_bytes()));

    let BmpMessage::StatisticsReport { stats, .. } =
        BmpMessage::decode(&bmp(STATISTICS_REPORT, &body)).unwrap()
    else {
        panic!("not a Statistics Report")
    };

    assert_eq!(
        stats[0].value,
        StatValue::Uninterpreted(7u32.to_be_bytes().to_vec())
    );
}

/// RFC 7854 §4.7 defines Information codes 0 and 1 and TLV types 0 and 1.
/// Any other code or type is kept as sent, not dropped or misread as one of
/// the defined ones.
#[test]
fn route_mirroring_keeps_undefined_codes_and_types() {
    let mut body = peer().bytes();
    body.extend(tlv(1, &[0, 7]));
    body.extend(tlv(9, b"vendor"));

    let BmpMessage::RouteMirroring { tlvs, .. } =
        BmpMessage::decode(&bmp(ROUTE_MIRRORING, &body)).unwrap()
    else {
        panic!("not a Route Mirroring message")
    };

    assert_eq!(
        tlvs,
        [
            MirrorTlv::Information(vec![0, 7]),
            MirrorTlv::Unknown {
                kind: 9,
                value: b"vendor".to_vec()
            },
        ]
    );
}

/// RFC 7854 §4.2 Peer Type 2 (Local Instance Peer) and RFC 9069 §4.1 Peer
/// Type 3 (Loc-RIB Instance Peer).
#[test]
fn local_instance_and_loc_rib_peer_types() {
    for (code, expected) in [(2, PeerType::LocalInstance), (3, PeerType::LocRib)] {
        let mut p = peer();
        p.peer_type = code;
        let BmpMessage::PeerDown { peer: h, .. } =
            BmpMessage::decode(&peer_down(&p, 4, &[])).unwrap()
        else {
            panic!("not a Peer Down")
        };
        assert_eq!(h.peer_type, expected, "peer type {code}");
    }
}

/// RFC 7854 §4.5 Termination reasons 2 (out of resources) and 3 (redundant
/// connection).
#[test]
fn termination_reasons_out_of_resources_and_redundant_connection() {
    for (code, expected) in [
        (2, TerminationReason::OutOfResources),
        (3, TerminationReason::RedundantConnection),
    ] {
        let BmpMessage::Termination(t) = BmpMessage::decode(&termination(code)).unwrap() else {
            panic!("not a Termination")
        };
        assert_eq!(t.reason(), Some(expected), "reason {code}");
    }
}

/// RFC 7854 §4.1: "Message Length (4 bytes): Length of the message in
/// bytes (including headers, data, and encapsulated messages, if any)." A
/// length shorter than the common header itself is refused, and the error
/// says which length.
#[test]
fn a_message_length_shorter_than_the_common_header_is_refused() {
    let mut msg = initiation("d", "n");
    msg[1..5].copy_from_slice(&3u32.to_be_bytes());

    let error = BmpMessage::decode(&msg).unwrap_err();

    assert!(matches!(error, DecodeError::InvalidLength(3)), "{error:?}");
    assert!(error.to_string().contains('3'), "{error}");
}
