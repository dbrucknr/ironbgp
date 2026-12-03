//! Decoding of each BMP message, checked against the RFC 7854 figures (and
//! the RFC 8671, 9069 and 9736 amendments) the bytes were built from.

mod common;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use common::*;
use pathvector_bmp::message::{
    BmpMessage, DecodeError, MirrorTlv, PeerDownReason, PeerType, StatValue, TerminationReason,
    stat_type,
};
use pathvector_types::AfiSafi;

fn decode(bytes: &[u8]) -> BmpMessage {
    BmpMessage::decode(bytes).expect("decodes")
}

#[test]
fn initiation_keeps_sysdescr_sysname_and_string_order() {
    // RFC 7854 §4.3/§4.4: sysDescr (1) and sysName (2) MUST be sent; String
    // (0) may repeat and "their ordering MUST be preserved".
    let body = [
        tlv(0, b"first"),
        tlv(1, b"Example OS 1.0"),
        tlv(2, b"rtr1.example"),
        tlv(0, b"second"),
    ]
    .concat();
    let BmpMessage::Initiation(init) = decode(&bmp(INITIATION, &body)) else {
        panic!("not an Initiation")
    };
    assert_eq!(init.sys_descr().as_deref(), Some("Example OS 1.0"));
    assert_eq!(init.sys_name().as_deref(), Some("rtr1.example"));
    assert_eq!(init.strings(), ["first", "second"]);
}

#[test]
fn ipv4_peer_address_is_the_last_four_of_sixteen_bytes() {
    // RFC 7854 §4.2: "It is 4 bytes long if an IPv4 address is carried in
    // this field (with the 12 most significant bytes zero-filled)".
    let peer = Peer::v4([198, 51, 100, 7], 64512);
    let BmpMessage::PeerDown { peer: h, .. } = decode(&peer_down(&peer, 4, &[])) else {
        panic!()
    };
    assert!(!h.is_ipv6());
    assert_eq!(
        h.address(),
        Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)))
    );
    assert_eq!(h.peer_as, 64512);
    assert_eq!(h.bgp_id, Ipv4Addr::new(198, 51, 100, 7));
}

#[test]
fn v_flag_selects_a_16_byte_ipv6_peer_address() {
    // RFC 7854 §4.2: "The V flag indicates that the Peer address is an IPv6
    // address."
    let mut peer = Peer::v4([0; 4], 64512).flags(FLAG_V);
    peer.address = "2001:db8::7".parse().unwrap();
    let BmpMessage::PeerDown { peer: h, .. } = decode(&peer_down(&peer, 4, &[])) else {
        panic!()
    };
    assert_eq!(h.address(), Some("2001:db8::7".parse::<IpAddr>().unwrap()));
}

#[test]
fn reserved_peer_flag_bits_are_ignored() {
    // RFC 7854 §4.2: reserved bits "MUST be transmitted as 0 and their
    // values MUST be ignored on receipt". RFC 8671 took bit 3 (O); bits 4–7
    // are still reserved.
    let peer = Peer::v4([198, 51, 100, 7], 64512).flags(0x0F);
    let BmpMessage::PeerDown { peer: h, .. } = decode(&peer_down(&peer, 4, &[])) else {
        panic!()
    };
    assert!(!h.is_ipv6() && !h.is_post_policy() && !h.is_legacy_as_path() && !h.is_adj_rib_out());
    assert_eq!(
        h.address(),
        Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)))
    );
}

#[test]
fn loc_rib_peer_f_flag_is_not_read_as_v() {
    // RFC 9069 §4.2: for peer type 3 the first flag bit is F ("the Loc-RIB
    // is filtered"), not V; §5.1: "The V flag is not applicable with the
    // Loc-RIB Instance Peer Type" and the address is zero-filled.
    let mut peer = Peer::v4([0; 4], 65000).flags(0x80);
    peer.peer_type = 3;
    let BmpMessage::PeerDown { peer: h, .. } = decode(&peer_down(&peer, 6, &[])) else {
        panic!()
    };
    assert_eq!(h.peer_type, PeerType::LocRib);
    assert!(h.is_filtered_loc_rib());
    assert!(!h.is_ipv6());
    assert_eq!(h.address(), None);
}

#[test]
fn peer_up_splits_the_two_opens_by_their_own_lengths() {
    // RFC 7854 §4.10: Local Address, Local Port, Remote Port, Sent OPEN,
    // Received OPEN, then optional TLVs whose presence is "inferred by
    // inspection of the Message Length". The OPENs differ in length here,
    // so only their BGP headers can delimit them.
    let peer = Peer::v4([198, 51, 100, 7], 64512);
    let sent = open(
        65000,
        Ipv4Addr::new(192, 0, 2, 254),
        &[four_octet_as(65000)],
    );
    let received = open(
        64512,
        Ipv4Addr::new(198, 51, 100, 7),
        &[four_octet_as(64512), capability(2, &[])],
    );
    assert_ne!(sent.len(), received.len());
    // RFC 9736 §3.3: the Peer Up TLV namespace — String (0), VRF/Table Name
    // (3), Admin Label (4, RFC 8671 §6.3.1, order preserved).
    let tlvs = [
        tlv(4, b"region=west"),
        tlv(3, b"global"),
        tlv(4, b"type=wholesale"),
        tlv(0, b"note"),
    ]
    .concat();
    let msg = peer_up(
        &peer,
        "192.0.2.254".parse().unwrap(),
        &sent,
        &received,
        &tlvs,
    );
    let BmpMessage::PeerUp(up) = decode(&msg) else {
        panic!()
    };
    assert_eq!(up.local_address, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 254)));
    assert_eq!((up.local_port, up.remote_port), (179, 50000));
    assert_eq!(up.sent_open.bgp_id, Ipv4Addr::new(192, 0, 2, 254));
    assert_eq!(up.received_open.my_as, 64512);
    assert_eq!(up.received_open.capabilities.len(), 2);
    assert_eq!(up.admin_labels(), ["region=west", "type=wholesale"]);
    assert_eq!(up.table_names(), ["global"]);
    assert_eq!(up.strings(), ["note"]);
}

#[test]
fn peer_up_without_information_tlvs() {
    // RFC 7854 §4.10: "Inclusion of the Information field is OPTIONAL."
    let peer = Peer::v4([198, 51, 100, 7], 64512);
    let BmpMessage::PeerUp(up) = decode(&simple_peer_up(&peer)) else {
        panic!()
    };
    assert!(up.information.is_empty());
}

#[test]
fn peer_down_reasons() {
    // RFC 7854 §4.9 reasons 1–5, RFC 9069 §5.3 reason 6.
    let peer = Peer::v4([198, 51, 100, 7], 64512);
    let reason = |r: u8, data: &[u8]| {
        let BmpMessage::PeerDown { reason, .. } = decode(&peer_down(&peer, r, data)) else {
            panic!()
        };
        reason
    };

    // 1: "Following the Reason is a BGP PDU containing a BGP NOTIFICATION".
    let PeerDownReason::LocalNotification(n) = reason(1, &notification(6, 2, &[])) else {
        panic!()
    };
    assert!(n.decoded.is_some());
    // 2: "a 2-byte field containing the code corresponding to the [FSM] Event".
    assert_eq!(
        reason(2, &[0, 18]),
        PeerDownReason::LocalNoNotification { fsm_event: 18 }
    );
    // 3: the NOTIFICATION "as received from the peer".
    assert!(matches!(
        reason(3, &notification(4, 0, &[])),
        PeerDownReason::RemoteNotification(_)
    ));
    assert_eq!(reason(4, &[]), PeerDownReason::RemoteNoNotification);
    assert_eq!(reason(5, &[]), PeerDownReason::Deconfigured);
    // 6: "Following the reason is data in TLV format" (VRF/Table Name, 3).
    let PeerDownReason::LocRibDown { tlvs } = reason(6, &tlv(3, b"global")) else {
        panic!()
    };
    assert_eq!(tlvs[0].as_text(), "global");
}

#[test]
fn peer_down_with_an_unreadable_notification_is_still_a_peer_down() {
    // RFC 7854 §4.9: "A Peer Down message implicitly withdraws all routes";
    // a NOTIFICATION the codec cannot read must not stop that.
    let peer = Peer::v4([198, 51, 100, 7], 64512);
    let BmpMessage::PeerDown {
        reason: PeerDownReason::RemoteNotification(n),
        ..
    } = decode(&peer_down(&peer, 3, &[0xFF; 10]))
    else {
        panic!()
    };
    assert_eq!(n.decoded, None);
    assert_eq!(n.raw, [0xFF; 10]);
}

#[test]
fn statistics_counters_gauges_and_per_family_gauges() {
    // RFC 7854 §4.8: Stats Count (4), then Type (2), Len (2), Data per stat.
    // Counters are 32-bit, gauges 64-bit, types 9/10 are AFI (2), SAFI (1),
    // 64-bit gauge. RFC 8671 §6.2 adds 14–17.
    let peer = Peer::v4([198, 51, 100, 7], 64512);
    let mut body = peer.bytes();
    body.extend_from_slice(&4u32.to_be_bytes());
    body.extend(tlv(stat_type::DUPLICATE_WITHDRAWS, &7u32.to_be_bytes()));
    body.extend(tlv(stat_type::ADJ_RIB_IN_ROUTES, &900_000u64.to_be_bytes()));
    let mut fam = vec![0, 2, 1];
    fam.extend_from_slice(&200_000u64.to_be_bytes());
    body.extend(tlv(stat_type::PER_AFI_SAFI_ADJ_RIB_IN_ROUTES, &fam));
    body.extend(tlv(
        stat_type::POST_POLICY_ADJ_RIB_OUT_ROUTES,
        &5u64.to_be_bytes(),
    ));
    let BmpMessage::StatisticsReport { stats, .. } = decode(&bmp(STATISTICS_REPORT, &body)) else {
        panic!()
    };
    let values: Vec<_> = stats.iter().map(|s| s.value.clone()).collect();
    assert_eq!(
        values,
        [
            StatValue::Counter(7),
            StatValue::Gauge(900_000),
            StatValue::AfiSafiGauge {
                afi_safi: AfiSafi::IPV6_UNICAST,
                value: 200_000
            },
            StatValue::Gauge(5),
        ]
    );
}

#[test]
fn unknown_stat_types_and_unexpected_stat_data_are_not_read() {
    // RFC 7854 §4.8: "A BMP implementation MUST ignore unrecognized stat
    // types on receipt, and likewise MUST ignore unexpected data in the
    // Stat Data field." A counter sent with 8 bytes is not read as a number.
    let peer = Peer::v4([198, 51, 100, 7], 64512);
    let mut body = peer.bytes();
    body.extend_from_slice(&3u32.to_be_bytes());
    body.extend(tlv(9999, &[1, 2, 3]));
    body.extend(tlv(stat_type::REJECTED_PREFIXES, &[0, 0, 0, 0, 0, 0, 0, 1]));
    body.extend(tlv(stat_type::AS_PATH_LOOP, &3u32.to_be_bytes()));
    let BmpMessage::StatisticsReport { stats, .. } = decode(&bmp(STATISTICS_REPORT, &body)) else {
        panic!()
    };
    assert_eq!(stats[0].value, StatValue::Uninterpreted(vec![1, 2, 3]));
    assert!(matches!(stats[1].value, StatValue::Uninterpreted(_)));
    assert_eq!(stats[2].value, StatValue::Counter(3));
}

#[test]
fn a_stats_count_beyond_the_message_is_malformed() {
    // A count of 2^32-1 with one stat present: the message ends early. The
    // count must not drive an allocation either.
    let peer = Peer::v4([198, 51, 100, 7], 64512);
    let mut body = peer.bytes();
    body.extend_from_slice(&u32::MAX.to_be_bytes());
    body.extend(tlv(0, &1u32.to_be_bytes()));
    assert!(matches!(
        BmpMessage::decode(&bmp(STATISTICS_REPORT, &body)),
        Err(DecodeError::Truncated { .. })
    ));
}

#[test]
fn termination_reason_and_strings() {
    // RFC 7854 §4.5: String (0) TLVs and the REQUIRED Reason (1) TLV.
    let body = [tlv(0, b"maintenance"), tlv(1, &4u16.to_be_bytes())].concat();
    let BmpMessage::Termination(t) = decode(&bmp(TERMINATION, &body)) else {
        panic!()
    };
    assert_eq!(
        t.reason(),
        Some(TerminationReason::PermanentlyAdministrativelyClosed)
    );
    assert_eq!(t.strings(), ["maintenance"]);
}

#[test]
fn route_mirroring_tlvs() {
    // RFC 7854 §4.7: type 0 BGP Message (last), type 1 Information with
    // code 0 Errored PDU or 1 Messages Lost.
    let peer = Peer::v4([198, 51, 100, 7], 64512);
    let pdu = notification(6, 4, &[]);
    let mut body = peer.bytes();
    body.extend(tlv(1, &[0, 0]));
    body.extend(tlv(1, &[0, 1]));
    body.extend(tlv(0, &pdu));
    let BmpMessage::RouteMirroring { tlvs, .. } = decode(&bmp(ROUTE_MIRRORING, &body)) else {
        panic!()
    };
    assert_eq!(
        tlvs,
        [
            MirrorTlv::ErroredPdu,
            MirrorTlv::MessagesLost,
            MirrorTlv::BgpMessage(pdu)
        ]
    );
}

#[test]
fn unknown_message_types_decode_to_unknown() {
    // RFC 7854 §4.1: "A BMP implementation MUST ignore unrecognized message
    // types upon receipt."
    assert_eq!(
        decode(&bmp(7, &[1, 2, 3])),
        BmpMessage::Unknown { message_type: 7 }
    );
}

#[test]
fn route_monitoring_carries_the_update_pdu() {
    // RFC 7854 §4.6: "Following the common BMP header and per-peer header is
    // a BGP Update PDU."
    let peer = Peer::v4([198, 51, 100, 7], 64512).flags(FLAG_L);
    let pdu = announce_v4(64512, &[([203, 0, 113, 0], 24)]);
    let BmpMessage::RouteMonitoring { peer: h, update } = decode(&route_monitoring(&peer, &pdu))
    else {
        panic!()
    };
    assert!(h.is_post_policy());
    assert_eq!(update, pdu);
}

#[test]
fn a_truncated_per_peer_header_is_malformed() {
    let peer = Peer::v4([198, 51, 100, 7], 64512);
    assert!(matches!(
        BmpMessage::decode(&bmp(PEER_DOWN, &peer.bytes()[..30])),
        Err(DecodeError::Truncated { .. })
    ));
}

#[test]
fn a_length_that_disagrees_with_the_bytes_is_refused() {
    let mut msg = initiation("d", "n");
    msg.push(0);
    assert!(matches!(
        BmpMessage::decode(&msg),
        Err(DecodeError::InvalidLength(_))
    ));
}

#[test]
fn ipv6_local_address_in_peer_up() {
    // RFC 7854 §4.10: the Local Address is read per the V flag, as the peer
    // address is.
    let mut peer = Peer::v4([0; 4], 64512).flags(FLAG_V);
    peer.address = "2001:db8::7".parse().unwrap();
    let local: Ipv6Addr = "2001:db8::1".parse().unwrap();
    let msg = peer_up(
        &peer,
        IpAddr::V6(local),
        &open(65000, Ipv4Addr::new(192, 0, 2, 254), &[]),
        &open(64512, Ipv4Addr::new(198, 51, 100, 7), &[]),
        &[],
    );
    let BmpMessage::PeerUp(up) = decode(&msg) else {
        panic!()
    };
    assert_eq!(up.local_address, IpAddr::V6(local));
}
