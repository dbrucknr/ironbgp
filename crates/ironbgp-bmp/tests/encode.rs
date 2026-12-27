//! The encoder against messages written out by hand from RFC 7854 §4, and
//! against this crate's own decoder, which is tested apart from it
//! (`messages.rs`, and captures of other implementations).

use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, SystemTime};

use ironbgp_bmp::encode::{self, PeerConnection, PeerDown};
use ironbgp_bmp::message::{
    BmpMessage, MessageType, PeerDownReason, PeerType, PerPeerHeader, TerminationReason,
};

/// An OPEN of AS 65001, 10.0.0.1, with no Optional Parameters (RFC 4271 §4.2).
const SENT_OPEN: [u8; 29] = open([0xfd, 0xe9], [10, 0, 0, 1]);
/// The same of AS 65002, 10.0.0.2.
const RECEIVED_OPEN: [u8; 29] = open([0xfd, 0xea], [10, 0, 0, 2]);
/// Cease / Administrative Shutdown (RFC 4486 §4).
const CEASE: [u8; 21] = {
    let mut m = [0xff; 21];
    m[16] = 0;
    m[17] = 21;
    m[18] = 3;
    m[19] = 6;
    m[20] = 2;
    m
};

const fn open(asn: [u8; 2], id: [u8; 4]) -> [u8; 29] {
    let mut m = [0xff; 29];
    m[16] = 0;
    m[17] = 29;
    m[18] = 1;
    m[19] = 4;
    m[20] = asn[0];
    m[21] = asn[1];
    m[22] = 0;
    m[23] = 90;
    m[24] = id[0];
    m[25] = id[1];
    m[26] = id[2];
    m[27] = id[3];
    m[28] = 0;
    m
}

fn at(secs: u64, micros: u32) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::new(secs, micros * 1000)
}

fn v4_peer() -> PerPeerHeader {
    PerPeerHeader::global(
        "192.0.2.7".parse().unwrap(),
        65002,
        Ipv4Addr::new(10, 0, 0, 2),
        Some(at(0x0102_0304, 5)),
    )
}

/// §4.2, for [`v4_peer`]: type 0, no flag, distinguisher 0, the address in the
/// last 4 of 16 octets, AS, BGP ID, seconds, microseconds.
fn v4_peer_octets() -> Vec<u8> {
    let mut o = vec![0, 0];
    o.extend([0; 8]);
    o.extend([0; 12]);
    o.extend([192, 0, 2, 7]);
    o.extend([0, 0, 0xfd, 0xea]);
    o.extend([10, 0, 0, 2]);
    o.extend([1, 2, 3, 4]);
    o.extend([0, 0, 0, 5]);
    assert_eq!(o.len(), 42);
    o
}

/// §4.1: version 3, the length of the whole message, the type.
fn with_header(message_type: u8, body: &[u8]) -> Vec<u8> {
    let length = u32::try_from(6 + body.len()).unwrap();
    [&[3], &length.to_be_bytes()[..], &[message_type], body].concat()
}

#[test]
fn initiation_carries_sys_descr_and_sys_name() {
    let body = [&[0, 1, 0, 3][..], b"abc", &[0, 2, 0, 2], b"r1"].concat();
    assert_eq!(encode::initiation("abc", "r1"), with_header(4, &body));
}

#[test]
fn peer_up_carries_the_connection_and_both_opens_unchanged() {
    let connection = PeerConnection {
        local_address: "192.0.2.1".parse().unwrap(),
        local_port: 179,
        remote_port: 50_000,
        sent_open: &SENT_OPEN,
        received_open: &RECEIVED_OPEN,
    };
    let mut body = v4_peer_octets();
    body.extend([0; 12]);
    body.extend([192, 0, 2, 1]);
    body.extend([0, 179, 0xc3, 0x50]);
    body.extend(SENT_OPEN);
    body.extend(RECEIVED_OPEN);
    assert_eq!(
        encode::peer_up(&v4_peer(), &connection),
        with_header(3, &body)
    );
}

/// §4.2: "The V flag indicates that the Peer address is an IPv6 address", and
/// §4.10 has it say the same of the Local Address.
#[test]
fn an_ipv6_peer_has_the_v_flag_and_whole_addresses() {
    let peer: IpAddr = "2001:db8::7".parse().unwrap();
    let local: IpAddr = "2001:db8::1".parse().unwrap();
    let header = PerPeerHeader::global(peer, 65002, Ipv4Addr::new(10, 0, 0, 2), None);
    let connection = PeerConnection {
        local_address: local,
        local_port: 1,
        remote_port: 2,
        sent_open: &SENT_OPEN,
        received_open: &RECEIVED_OPEN,
    };
    let encoded = encode::peer_up(&header, &connection);
    assert_eq!(encoded[6..8], [0, 0x80]);
    assert_eq!(
        encoded[16..32],
        [0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7]
    );
    assert_eq!(
        encoded[48..64],
        [0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]
    );
    let Ok(BmpMessage::PeerUp(up)) = BmpMessage::decode(&encoded) else {
        panic!("not a Peer Up");
    };
    assert_eq!(up.peer.address(), Some(peer));
    assert_eq!(up.local_address, local);
}

/// §4.2: "If zero, the time is unavailable." So is one the field can't hold.
#[test]
fn a_time_that_is_unknown_or_out_of_range_is_zero() {
    let past_2106 = Some(at(1 << 32, 7));
    let before_1970 = Some(SystemTime::UNIX_EPOCH - Duration::from_secs(1));
    for time in [None, past_2106, before_1970] {
        let header = PerPeerHeader::global(
            "192.0.2.7".parse().unwrap(),
            1,
            Ipv4Addr::new(1, 1, 1, 1),
            time,
        );
        assert_eq!(
            (header.timestamp_secs, header.timestamp_micros),
            (0, 0),
            "{time:?}"
        );
    }
}

#[test]
fn peer_down_has_the_data_of_its_reason() {
    let cases: [(PeerDown<'_>, Vec<u8>); 4] = [
        (
            PeerDown::LocalNotification(&CEASE),
            [&[1][..], &CEASE].concat(),
        ),
        (
            PeerDown::LocalNoNotification { fsm_event: 2 },
            vec![2, 0, 2],
        ),
        (
            PeerDown::RemoteNotification(&CEASE),
            [&[3][..], &CEASE].concat(),
        ),
        (PeerDown::RemoteNoNotification, vec![4]),
    ];
    for (reason, data) in cases {
        let body = [v4_peer_octets(), data].concat();
        assert_eq!(
            encode::peer_down(&v4_peer(), reason),
            with_header(2, &body),
            "{reason:?}"
        );
    }
}

/// §4.5: Reason, "Inclusion of this TLV is REQUIRED", and an optional String.
#[test]
fn termination_carries_its_reason_and_the_detail_if_any() {
    let reason = TerminationReason::AdministrativelyClosed;
    assert_eq!(
        encode::termination(reason, None),
        with_header(5, &[0, 1, 0, 2, 0, 0])
    );
    let with_detail = [&[0, 1, 0, 2, 0, 0][..], &[0, 0, 0, 4], b"stop"].concat();
    assert_eq!(
        encode::termination(reason, Some("stop")),
        with_header(5, &with_detail)
    );
}

/// A value too long for the TLV's length field must not put the reader out of
/// step with what follows it.
#[test]
fn an_overlong_string_is_cut_and_the_message_stays_readable() {
    let long = "x".repeat(70_000);
    let encoded = encode::initiation(&long, "r1");
    let Ok(BmpMessage::Initiation(initiation)) = BmpMessage::decode(&encoded) else {
        panic!("not an Initiation");
    };
    assert_eq!(initiation.sys_descr().unwrap().len(), 65_535);
    assert_eq!(initiation.sys_name().as_deref(), Some("r1"));
}

#[test]
fn the_decoder_reads_back_what_was_given() {
    let encoded = encode::peer_down(&v4_peer(), PeerDown::RemoteNotification(&CEASE));
    let Ok(BmpMessage::PeerDown { peer, reason }) = BmpMessage::decode(&encoded) else {
        panic!("not a Peer Down");
    };
    assert_eq!(peer, v4_peer());
    let PeerDownReason::RemoteNotification(carried) = reason else {
        panic!("{reason:?}");
    };
    assert_eq!(carried.raw, CEASE);
    assert!(carried.decoded.is_some());
}

/// A sender bounds what waits for a station by the messages' lengths, so a
/// message must not hold a larger buffer than its length says.
#[test]
fn a_message_holds_no_more_memory_than_its_length() {
    for name in ["r", &"r".repeat(1000)] {
        let message = encode::initiation("", name);
        let length = message.len();
        let buffer = message.try_into_mut().expect("the only handle");
        assert_eq!(buffer.capacity(), length);
    }
}

/// Every code is written as it is read, those this crate has no name for
/// included. That each name has the right code: RFC 7854 §4.1, §4.2 with RFC
/// 9069 §4.1, and §4.5.
#[test]
fn every_type_and_reason_is_written_as_its_code() {
    use MessageType as M;
    use PeerType as P;
    use TerminationReason as T;
    let messages = [
        (M::RouteMonitoring, 0),
        (M::StatisticsReport, 1),
        (M::PeerDownNotification, 2),
        (M::PeerUpNotification, 3),
        (M::Initiation, 4),
        (M::Termination, 5),
        (M::RouteMirroring, 6),
        (M::Unknown(200), 200),
    ];
    for (message, code) in messages {
        assert_eq!(u8::from(message), code);
    }
    let peers = [
        (P::Global, 0),
        (P::RouteDistinguisher, 1),
        (P::LocalInstance, 2),
        (P::LocRib, 3),
        (P::Unknown(200), 200),
    ];
    for (peer, code) in peers {
        assert_eq!(u8::from(peer), code);
    }
    let reasons = [
        (T::AdministrativelyClosed, 0),
        (T::Unspecified, 1),
        (T::OutOfResources, 2),
        (T::RedundantConnection, 3),
        (T::PermanentlyAdministrativelyClosed, 4),
        (T::Unknown(40_000), 40_000),
    ];
    for (reason, code) in reasons {
        assert_eq!(u16::from(reason), code);
    }
    for code in 0..=u8::MAX {
        assert_eq!(u8::from(M::from(code)), code);
        assert_eq!(u8::from(P::from(code)), code);
        assert_eq!(u16::from(T::from(u16::from(code))), u16::from(code));
    }
}

// ── The Loc-RIB's emulated peer (RFC 9069) ───────────────────────────────────

/// The per-peer header of RFC 9069 §5.1: type 3, no flag, zero distinguisher
/// and address, our AS 65001 and identifier 10.0.0.1, and 1 s, 2 us.
const LOC_RIB_HEADER: [u8; 42] = {
    let mut h = [0; 42];
    h[0] = 3;
    h[28] = 0xfd;
    h[29] = 0xe9;
    h[30] = 10;
    h[33] = 1;
    h[37] = 1;
    h[41] = 2;
    h
};
/// The VRF/Table Name TLV: type 3, length 6, "global" (RFC 9069 §5.2.1).
const GLOBAL: [u8; 10] = *b"\0\x03\0\x06global";

fn loc_rib_peer() -> PerPeerHeader {
    PerPeerHeader::loc_rib(65001, "10.0.0.1".parse().unwrap(), Some(at(1, 2)))
}

/// A whole message: version 3, its length, `kind`, then `parts`.
fn whole(kind: u8, parts: &[&[u8]]) -> Vec<u8> {
    let body = parts.concat();
    let length = u32::try_from(6 + body.len()).unwrap();
    [&[3][..], &length.to_be_bytes(), &[kind], &body].concat()
}

/// RFC 9069 §5.2: zero address and ports, and the received OPEN a "repeat of
/// the same sent OPEN message".
#[test]
fn the_loc_rib_comes_up_as_an_emulated_peer() {
    let up = encode::loc_rib_up(&loc_rib_peer(), &SENT_OPEN);
    let expected = [
        &LOC_RIB_HEADER[..],
        &[0; 20],
        &SENT_OPEN,
        &SENT_OPEN,
        &GLOBAL,
    ];
    assert_eq!(up, whole(3, &expected));
    let BmpMessage::PeerUp(up) = BmpMessage::decode(&up).unwrap() else {
        panic!("not a Peer Up");
    };
    assert_eq!(up.peer.peer_type, PeerType::LocRib);
    assert_eq!(up.table_names(), ["global"]);
}

/// RFC 9069 §5.3: reason 6 and, since the Peer Up had it, the table name.
#[test]
fn the_loc_rib_goes_down_with_reason_6_and_its_name() {
    let down = encode::loc_rib_down(&loc_rib_peer());
    assert_eq!(down, whole(2, &[&LOC_RIB_HEADER, &[6], &GLOBAL]));
    let decoded = BmpMessage::decode(&down).unwrap();
    let BmpMessage::PeerDown { reason, .. } = decoded else {
        panic!("not a Peer Down");
    };
    assert!(
        matches!(reason, PeerDownReason::LocRibDown { .. }),
        "{reason:?}"
    );
}

/// RFC 7854 §4.6: "Following the common BMP header and per-peer header is a BGP
/// Update PDU." Here the End-of-RIB of IPv4 unicast, an UPDATE of the minimum
/// length (RFC 4724 §2).
#[test]
fn route_monitoring_is_the_header_and_the_update() {
    let mut end_of_rib = [0xff; 23];
    end_of_rib[16..].copy_from_slice(&[0, 23, 2, 0, 0, 0, 0]);
    let message = encode::route_monitoring(&loc_rib_peer(), &end_of_rib);
    assert_eq!(message, whole(0, &[&LOC_RIB_HEADER, &end_of_rib]));
    assert!(matches!(
        BmpMessage::decode(&message).unwrap(),
        BmpMessage::RouteMonitoring { .. }
    ));
}
