//! Encoding the messages that open and close a BMP session and report peers
//! (RFC 7854 §4.3, §4.5, §4.9, §4.10; TLVs as RFC 9736 redefines them).
//!
//! Pure, like [`crate::message`]: values in, one whole message out. BGP PDUs
//! are taken as octets and carried unchanged, since RFC 7854 §4.10 asks for
//! "The full OPEN message" as it was transmitted or received.

use std::net::IpAddr;

use bytes::{BufMut, Bytes, BytesMut};

use crate::message::{
    BMP_VERSION, COMMON_HEADER_LEN, INIT_TLV_SYS_DESCR, INIT_TLV_SYS_NAME, MessageType,
    PEER_UP_TLV_VRF_TABLE_NAME, PerPeerHeader, TERM_TLV_REASON, TERM_TLV_STRING, TerminationReason,
    encode_address,
};

/// An Initiation message (RFC 7854 §4.3): "The sysDescr and sysName
/// Information TLVs MUST be sent". Both are ASCII strings (§4.4), which is the
/// caller's to keep.
#[must_use]
pub fn initiation(sys_descr: &str, sys_name: &str) -> Bytes {
    message(MessageType::Initiation, |body| {
        put_tlv(body, INIT_TLV_SYS_DESCR, sys_descr.as_bytes());
        put_tlv(body, INIT_TLV_SYS_NAME, sys_name.as_bytes());
    })
}

/// The connection a Peer Up reports (RFC 7854 §4.10).
#[derive(Debug, Clone, Copy)]
pub struct PeerConnection<'a> {
    /// The local address of the peering TCP session, of the same family as
    /// the header's peer address: one V flag covers both.
    pub local_address: IpAddr,
    /// The local port.
    pub local_port: u16,
    /// The peer's port.
    pub remote_port: u16,
    /// The OPEN sent to the peer: a whole BGP message, header included.
    pub sent_open: &'a [u8],
    /// The OPEN received from it, likewise.
    pub received_open: &'a [u8],
}

/// A Peer Up Notification (RFC 7854 §4.10), with no Information TLV: that part
/// "is OPTIONAL".
#[must_use]
pub fn peer_up(peer: &PerPeerHeader, connection: &PeerConnection<'_>) -> Bytes {
    message(MessageType::PeerUpNotification, |body| {
        put_per_peer_header(body, peer);
        body.put_slice(&encode_address(connection.local_address));
        body.put_u16(connection.local_port);
        body.put_u16(connection.remote_port);
        body.put_slice(connection.sent_open);
        body.put_slice(connection.received_open);
    })
}

/// Why a peer went down, with the data RFC 7854 §4.9 has follow the reason. A
/// NOTIFICATION is a whole BGP message, header included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerDown<'a> {
    /// Reason 1: this system closed the session with this NOTIFICATION, or
    /// would have, had it been possible to write it.
    LocalNotification(&'a [u8]),
    /// Reason 2: this system closed the session without a NOTIFICATION, on
    /// this event of RFC 4271 §8.1. 0 is "no relevant Event code is defined".
    LocalNoNotification {
        /// The FSM Event code.
        fsm_event: u16,
    },
    /// Reason 3: the peer closed the session with this NOTIFICATION.
    RemoteNotification(&'a [u8]),
    /// Reason 4: the peer closed the session without one, which "includes any
    /// unexpected termination of the transport session".
    RemoteNoNotification,
}

/// A Peer Down Notification (RFC 7854 §4.9).
#[must_use]
pub fn peer_down(peer: &PerPeerHeader, reason: PeerDown<'_>) -> Bytes {
    message(MessageType::PeerDownNotification, |body| {
        put_per_peer_header(body, peer);
        match reason {
            PeerDown::LocalNotification(pdu) => {
                body.put_u8(1);
                body.put_slice(pdu);
            }
            PeerDown::LocalNoNotification { fsm_event } => {
                body.put_u8(2);
                body.put_u16(fsm_event);
            }
            PeerDown::RemoteNotification(pdu) => {
                body.put_u8(3);
                body.put_slice(pdu);
            }
            PeerDown::RemoteNoNotification => body.put_u8(4),
        }
    })
}

/// The name of the default Loc-RIB instance: "The default value of "global"
/// MUST be used for the default Loc-RIB instance with a zero-filled
/// distinguisher" (RFC 9069 §5.2.1).
const LOC_RIB_NAME: &[u8] = b"global";

/// The Peer Up of the emulated peer that stands for the Loc-RIB (RFC 9069
/// §5.2), whose header is [`PerPeerHeader::loc_rib`]. `open` is "a fabricated
/// BGP OPEN message" with the capabilities its Route Monitoring uses, the
/// four-octet AS number always among them, sent for both directions.
#[must_use]
pub fn loc_rib_up(peer: &PerPeerHeader, open: &[u8]) -> Bytes {
    message(MessageType::PeerUpNotification, |body| {
        put_per_peer_header(body, peer);
        // The local address and both ports: "not applicable".
        body.put_bytes(0, 16 + 2 + 2);
        body.put_slice(open);
        body.put_slice(open);
        put_tlv(body, PEER_UP_TLV_VRF_TABLE_NAME, LOC_RIB_NAME);
    })
}

/// The Peer Down of that peer: "MUST use reason code 6", with the table name,
/// which "MUST be included if it was in the Peer Up" (RFC 9069 §5.3).
#[must_use]
pub fn loc_rib_down(peer: &PerPeerHeader) -> Bytes {
    message(MessageType::PeerDownNotification, |body| {
        put_per_peer_header(body, peer);
        body.put_u8(6);
        put_tlv(body, PEER_UP_TLV_VRF_TABLE_NAME, LOC_RIB_NAME);
    })
}

/// A Route Monitoring message (RFC 7854 §4.6): the per-peer header and one
/// whole BGP UPDATE, header included.
#[must_use]
pub fn route_monitoring(peer: &PerPeerHeader, update: &[u8]) -> Bytes {
    message(MessageType::RouteMonitoring, |body| {
        put_per_peer_header(body, peer);
        body.put_slice(update);
    })
}

/// A Termination message (RFC 7854 §4.5), with a String TLV that says more if
/// `detail` is given. "Once the router has sent a termination message, it MUST
/// close the TCP session without sending any further messages."
#[must_use]
pub fn termination(reason: TerminationReason, detail: Option<&str>) -> Bytes {
    message(MessageType::Termination, |body| {
        put_tlv(body, TERM_TLV_REASON, &u16::from(reason).to_be_bytes());
        if let Some(detail) = detail {
            put_tlv(body, TERM_TLV_STRING, detail.as_bytes());
        }
    })
}

/// The common header (RFC 7854 §4.1) and whatever `body` appends to it.
fn message(message_type: MessageType, body: impl FnOnce(&mut BytesMut)) -> Bytes {
    let mut out = BytesMut::with_capacity(256);
    out.put_u8(BMP_VERSION);
    out.put_u32(0);
    out.put_u8(message_type.into());
    debug_assert_eq!(out.len(), COMMON_HEADER_LEN);
    body(&mut out);
    // Everything in a message is bounded: two BGP messages and a few TLVs of
    // at most 65,535 octets each.
    let length = u32::try_from(out.len()).expect("a BMP message is far below 4 GiB");
    out[1..5].copy_from_slice(&length.to_be_bytes());
    // A copy of exactly this size: what waits for a station is counted by its
    // length, and `freeze` would keep the whole buffer.
    Bytes::copy_from_slice(&out)
}

fn put_per_peer_header(out: &mut BytesMut, peer: &PerPeerHeader) {
    out.put_u8(peer.peer_type.into());
    out.put_u8(peer.flags);
    out.put_u64(peer.distinguisher);
    out.put_slice(&peer.address_bytes);
    out.put_u32(peer.peer_as);
    out.put_slice(&peer.bgp_id.octets());
    out.put_u32(peer.timestamp_secs);
    out.put_u32(peer.timestamp_micros);
}

/// One TLV: type, length, value (RFC 7854 §4.4). A value longer than the
/// length field can state is cut to what it can, so that the length is true of
/// what follows and the rest of the stream stays readable.
fn put_tlv(out: &mut BytesMut, kind: u16, value: &[u8]) {
    let length = u16::try_from(value.len()).unwrap_or(u16::MAX);
    out.put_u16(kind);
    out.put_u16(length);
    out.put_slice(&value[..usize::from(length)]);
}
