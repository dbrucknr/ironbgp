//! Recovery after a session is torn down for a protocol error, over real
//! loopback TCP.
//!
//! The expectations come from the wire: what a peer receives, and whether it is
//! dialled again.
//!
//! * RFC 4271 §6.2: "All errors detected while processing the OPEN message MUST
//!   be indicated by sending the NOTIFICATION message with the Error Code OPEN
//!   Message Error."
//! * RFC 6608 §4: an unexpected message is a Finite State Machine Error, with
//!   subcode 1 (`OpenSent`), 2 (`OpenConfirm`) or 3 (Established), and "The
//!   Data field is a 1-octet, unsigned integer that indicates the type of the
//!   unexpected message."
//! * RFC 4271 §8.2.2 leaves each of these in Idle. When it is started again is
//!   local policy (§8.1.1 `AllowAutomaticStart`): here, after the
//!   `IdleHoldTimer` (`tests/reconnect_timing.rs` has its timing). `ManualStop`
//!   and a stop carrying a NOTIFICATION are not undone.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::codec::FramedRead;

use ironbgp_types::AfiSafi;

use ironbgp_session::framing::BgpCodec;
use ironbgp_session::message::{
    BgpMessage, Capability, CeaseError, MsgHeaderError, NotificationError, NotificationMessage,
    OpenMessage, OpenMsgError, RouteRefreshMessage, UpdateMessage, UpdateMsgError,
};
use ironbgp_session::transport::{
    SessionCommand, SessionConfig, SessionEvent, SessionHandle, SpawnedSessionHandle,
    TerminationReason, UpdateSender, spawn,
};

/// Shorter than the session's floor on the interval, so each retry here takes
/// the floor.
const CONNECT_RETRY: Duration = Duration::from_millis(100);
/// Longer than the floor by a wide margin: long enough that "no redial" means
/// none is due.
const QUIET: Duration = Duration::from_millis(2500);
const TIMEOUT: Duration = Duration::from_secs(5);

fn config(peer_addr: SocketAddr, connect_retry_time: Duration) -> SessionConfig {
    SessionConfig {
        ttl: ironbgp_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: ironbgp_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: vec![Capability::FourByteAsn(65001)],
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        peer_addr,
        tcp_md5: None,
        idle_hold: ironbgp_session::transport::IdleHoldPolicy::default(),
        connect_retry_time,
        send_hold_time: ironbgp_session::fsm::SendHoldTime::default(),
    }
}

fn open_from(peer_as: u16) -> OpenMessage {
    OpenMessage {
        version: 4,
        my_as: peer_as,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: vec![Capability::FourByteAsn(u32::from(peer_as))],
    }
}

/// The OPEN the session is configured to accept.
fn good_open() -> OpenMessage {
    open_from(65002)
}

/// The session under test and the listener it dials.
struct Session {
    handle: SpawnedSessionHandle,
    listener: TcpListener,
}

/// One connection, from the peer's end.
struct Peer {
    reader: FramedRead<OwnedReadHalf, BgpCodec>,
    writer: OwnedWriteHalf,
}

impl Session {
    async fn start() -> Self {
        Self::start_with(CONNECT_RETRY).await
    }

    async fn start_with(connect_retry_time: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let handle = spawn(config(listener.local_addr().unwrap(), connect_retry_time));
        handle.start().await;
        Self { handle, listener }
    }

    /// Accepts the session's next dial and reads its OPEN (the session is then
    /// in `OpenSent`).
    async fn accept(&self) -> Peer {
        let (stream, _) = tokio::time::timeout(TIMEOUT, self.listener.accept())
            .await
            .expect("the session never dialled the peer again")
            .unwrap();
        let (r, writer) = stream.into_split();
        let mut peer = Peer {
            reader: FramedRead::new(r, BgpCodec::new()),
            writer,
        };
        assert!(matches!(peer.recv().await, Some(BgpMessage::Open(_))));
        peer
    }

    async fn open_confirm(&self) -> Peer {
        let mut peer = self.accept().await;
        peer.send(BgpMessage::Open(good_open())).await;
        assert_eq!(peer.recv().await, Some(BgpMessage::Keepalive));
        peer
    }

    async fn established(&mut self) -> Peer {
        let mut peer = self.open_confirm().await;
        peer.send(BgpMessage::Keepalive).await;
        let event = self.next_event().await;
        assert!(
            matches!(event, SessionEvent::Established(_)),
            "expected Established, got {event:?}"
        );
        peer
    }

    async fn next_event(&mut self) -> SessionEvent {
        tokio::time::timeout(TIMEOUT, self.handle.next_event())
            .await
            .expect("timed out waiting for a session event")
            .expect("the session ended")
    }

    async fn send_command(&self, command: SessionCommand) {
        self.handle.stop_sender().send(command).await.unwrap();
    }

    async fn assert_no_redial(&self) {
        assert!(
            tokio::time::timeout(QUIET, self.listener.accept())
                .await
                .is_err(),
            "a session held down dialled the peer again"
        );
    }
}

impl Peer {
    async fn recv(&mut self) -> Option<BgpMessage> {
        tokio::time::timeout(TIMEOUT, self.reader.next())
            .await
            .expect("timed out waiting for the session")
            .map(|m| m.expect("decode error"))
    }

    async fn send(&mut self, msg: BgpMessage) {
        self.send_bytes(&msg.encode()).await;
    }

    async fn send_bytes(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.unwrap();
    }

    /// The session's NOTIFICATION, after which it closes the connection.
    async fn rejected_with(&mut self, error: NotificationError, data: &[u8]) {
        assert_eq!(
            self.recv().await,
            Some(BgpMessage::Notification(NotificationMessage {
                error,
                data: data.to_vec(),
            }))
        );
        assert_eq!(self.recv().await, None, "the connection was left open");
    }
}

fn empty_update() -> BgpMessage {
    BgpMessage::Update(UpdateMessage {
        withdrawn: vec![],
        attributes: vec![],
        announced: vec![],
    })
}

fn route_refresh() -> BgpMessage {
    BgpMessage::RouteRefresh(RouteRefreshMessage::new(AfiSafi::IPV4_UNICAST))
}

fn bad_marker() -> Vec<u8> {
    let mut bytes = BgpMessage::Keepalive.encode();
    bytes[0] = 0;
    bytes
}

// ── A rejected OPEN ──────────────────────────────────────────────────────────

/// Issue #164: the peer is first configured with the wrong AS, then fixed. The
/// session recovers without being stopped, restarted or replaced.
#[tokio::test]
async fn wrong_peer_as_is_rejected_and_a_corrected_open_recovers() {
    let mut session = Session::start().await;

    let mut wrong = session.accept().await;
    wrong.send(BgpMessage::Open(open_from(65099))).await;
    wrong
        .rejected_with(NotificationError::OpenMessage(OpenMsgError::BadPeerAs), &[])
        .await;

    let _peer = session.established().await;
}

#[tokio::test]
async fn unacceptable_hold_time_is_rejected_and_retried() {
    let mut session = Session::start().await;
    let mut peer = session.accept().await;
    peer.send(BgpMessage::Open(OpenMessage {
        hold_time: 1,
        ..good_open()
    }))
    .await;
    peer.rejected_with(
        NotificationError::OpenMessage(OpenMsgError::UnacceptableHoldTime),
        &[],
    )
    .await;
    let _peer = session.established().await;
}

#[tokio::test]
async fn bad_bgp_identifier_is_rejected_and_retried() {
    let mut session = Session::start().await;
    let mut peer = session.accept().await;
    peer.send(BgpMessage::Open(OpenMessage {
        bgp_id: Ipv4Addr::UNSPECIFIED,
        ..good_open()
    }))
    .await;
    peer.rejected_with(
        NotificationError::OpenMessage(OpenMsgError::BadBgpIdentifier),
        &[],
    )
    .await;
    let _peer = session.established().await;
}

// ── Unexpected messages: Finite State Machine Error ──────────────────────────

#[tokio::test]
async fn open_sent_keepalive_is_fsm_error_1_and_is_retried() {
    let mut session = Session::start().await;
    let mut peer = session.accept().await;
    peer.send(BgpMessage::Keepalive).await;
    peer.rejected_with(NotificationError::FsmErrorOpenSent, &[4])
        .await;
    let _peer = session.established().await;
}

#[tokio::test]
async fn open_sent_update_is_fsm_error_1_and_is_retried() {
    let mut session = Session::start().await;
    let mut peer = session.accept().await;
    peer.send(empty_update()).await;
    peer.rejected_with(NotificationError::FsmErrorOpenSent, &[2])
        .await;
    let _peer = session.established().await;
}

#[tokio::test]
async fn open_confirm_second_open_is_fsm_error_2_and_is_retried() {
    let mut session = Session::start().await;
    let mut peer = session.open_confirm().await;
    peer.send(BgpMessage::Open(good_open())).await;
    peer.rejected_with(NotificationError::FsmErrorOpenConfirm, &[1])
        .await;
    let _peer = session.established().await;
}

/// The teardown is reported with the NOTIFICATION that caused it, then the
/// session recovers.
async fn established_unexpected_message(msg: BgpMessage, type_code: u8) {
    let mut session = Session::start().await;
    let mut peer = session.established().await;
    peer.send(msg).await;
    peer.rejected_with(NotificationError::FsmErrorEstablished, &[type_code])
        .await;
    let event = session.next_event().await;
    assert!(
        matches!(
            &event,
            SessionEvent::Terminated(TerminationReason::NotificationSent(n))
                if n.error == NotificationError::FsmErrorEstablished && n.data == [type_code]
        ),
        "{event:?}"
    );
    let _peer = session.established().await;
}

#[tokio::test]
async fn established_open_is_fsm_error_3_and_is_retried() {
    established_unexpected_message(BgpMessage::Open(good_open()), 1).await;
}

#[tokio::test]
async fn established_unnegotiated_route_refresh_is_fsm_error_3_and_is_retried() {
    established_unexpected_message(route_refresh(), 5).await;
}

// ── Messages that do not decode ──────────────────────────────────────────────

/// RFC 4271 §6.1: a header whose Marker is wrong is "Connection Not
/// Synchronized". The same in every state with a connection.
async fn bad_header_is_retried(session: Session, mut peer: Peer) {
    peer.send_bytes(&bad_marker()).await;
    peer.rejected_with(
        NotificationError::MessageHeader(MsgHeaderError::ConnectionNotSynchronized),
        &[],
    )
    .await;
    // A retry that follows an Established session first reports its end.
    let again = session.accept().await;
    drop(again);
}

#[tokio::test]
async fn open_sent_header_error_is_retried() {
    let session = Session::start().await;
    let peer = session.accept().await;
    bad_header_is_retried(session, peer).await;
}

#[tokio::test]
async fn open_confirm_header_error_is_retried() {
    let session = Session::start().await;
    let peer = session.open_confirm().await;
    bad_header_is_retried(session, peer).await;
}

#[tokio::test]
async fn established_header_error_is_retried() {
    let mut session = Session::start().await;
    let peer = session.established().await;
    bad_header_is_retried(session, peer).await;
}

/// RFC 4271 §6.2: Unsupported Optional Parameter, found while decoding.
#[tokio::test]
async fn unsupported_optional_parameter_is_retried() {
    let mut session = Session::start().await;
    let mut peer = session.accept().await;
    let mut open = BgpMessage::Open(OpenMessage {
        capabilities: vec![],
        ..good_open()
    })
    .encode();
    // One optional parameter of unknown type 1, with no value.
    *open.last_mut().unwrap() = 2;
    open.extend([1, 0]);
    open[17] += 2;
    peer.send_bytes(&open).await;
    peer.rejected_with(
        NotificationError::OpenMessage(OpenMsgError::UnsupportedOptionalParameter),
        &[],
    )
    .await;
    let _peer = session.established().await;
}

// ── Bodies that do not decode ────────────────────────────────────────────────
//
// Built octet by octet, so that the wire form does not depend on the encoder.
// RFC 4271 §4.1: Marker (16 octets of ones), Length, Type.

const OPEN: u8 = 1;
const UPDATE: u8 = 2;
const NOTIFICATION: u8 = 3;
const ROUTE_REFRESH: u8 = 5;

fn frame(msg_type: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0xFF; 16];
    bytes.extend(u16::try_from(19 + body.len()).unwrap().to_be_bytes());
    bytes.push(msg_type);
    bytes.extend(body);
    bytes
}

/// An OPEN body with an acceptable fixed part: version, AS 65002, hold time 90,
/// identifier 10.0.0.2, then `Opt Parm Len` and the parameters as given.
fn open_body(version: u8, opt_len: u8, params: &[u8]) -> Vec<u8> {
    let mut body = vec![version, 0xFD, 0xEA, 0, 90, 10, 0, 0, 2, opt_len];
    body.extend(params);
    body
}

/// An OPEN with one Capabilities parameter holding `capabilities`.
fn open_with_capabilities(capabilities: &[u8]) -> Vec<u8> {
    let length = u8::try_from(capabilities.len()).unwrap();
    let mut params = vec![2, length];
    params.extend(capabilities);
    frame(OPEN, &open_body(4, length + 2, &params))
}

/// Sends `bytes` as the first message after the session's OPEN, expects the
/// NOTIFICATION, then a retry that can reach Established.
async fn open_sent_rejects(bytes: Vec<u8>, error: NotificationError, data: &[u8]) {
    let mut session = Session::start().await;
    let mut peer = session.accept().await;
    peer.send_bytes(&bytes).await;
    peer.rejected_with(error, data).await;
    let _peer = session.established().await;
}

/// RFC 4271 §6.2: "Unsupported Version Number. The Data field is a 2-octet
/// unsigned integer, which indicates the largest, locally-supported version
/// number less than the version the remote BGP peer bid ..., or if the
/// smallest, locally-supported version number is greater than the version the
/// remote BGP peer bid, then the smallest, locally-supported version number."
/// Only version 4 is supported, so either way the answer is 4.
#[tokio::test]
async fn unsupported_version_is_answered_with_version_4() {
    for version in [0, 3, 5, 255] {
        open_sent_rejects(
            frame(OPEN, &open_body(version, 0, &[])),
            NotificationError::OpenMessage(OpenMsgError::UnsupportedVersionNumber),
            &[0, 4],
        )
        .await;
    }
}

/// RFC 4271 §6.2: "If one of the Optional Parameters in the OPEN message is
/// recognized, but is malformed, then the Error Subcode MUST be set to 0
/// (Unspecific)." Here a Four-Octet AS capability (code 65) of two octets,
/// where RFC 6793 §3 has four.
#[tokio::test]
async fn malformed_capability_is_open_error_unspecific() {
    open_sent_rejects(
        open_with_capabilities(&[65, 2, 0xFD, 0xEA]),
        NotificationError::OpenMessage(OpenMsgError::Unknown(0)),
        &[],
    )
    .await;
}

/// As above: a capability, a parameter, or the parameters running past what
/// holds them.
#[tokio::test]
async fn truncated_optional_parameters_are_open_error_unspecific() {
    for bytes in [
        // A capability of 9 octets in a parameter holding none of them.
        open_with_capabilities(&[2, 9]),
        // A Capabilities parameter of 9 octets with none following.
        frame(OPEN, &open_body(4, 2, &[2, 9])),
        // Opt Parm Len of 9 with nothing following.
        frame(OPEN, &open_body(4, 9, &[])),
    ] {
        open_sent_rejects(
            bytes,
            NotificationError::OpenMessage(OpenMsgError::Unknown(0)),
            &[],
        )
        .await;
    }
}

/// An OPEN in the RFC 9072 §2 extended encoding: Non-Ext OP Len., Non-Ext OP
/// Type (255), the two-octet Extended Opt. Parm. Length, then parameters whose
/// own lengths have two octets.
fn extended_open(non_ext_len: u8, params: &[u8]) -> Vec<u8> {
    let mut rest = vec![255];
    rest.extend(u16::try_from(params.len()).unwrap().to_be_bytes());
    rest.extend(params);
    frame(OPEN, &open_body(4, non_ext_len, &rest))
}

/// RFC 9072 §3: a speaker without that specification "will not recognize that
/// type code by definition", and "is expected to close the connection with a
/// NOTIFICATION with an error code of "OPEN Message Error" and an error
/// subcode of "Unsupported Optional Parameters"". §2 has the Non-Ext OP Len.
/// "ignored on receipt", so it says nothing about how many octets follow; a
/// sender SHOULD make it 255 and "MUST NOT" make it 0.
#[tokio::test]
async fn an_extended_format_open_is_an_unsupported_optional_parameter() {
    // One Capabilities parameter (type 2, length 6): Four-Octet AS 65002.
    let capability = [2, 0, 6, 65, 4, 0, 0, 0xFD, 0xEA];
    for bytes in [
        extended_open(255, &capability),
        // Fewer octets than follow, down to less than the Extended Length.
        extended_open(9, &capability),
        extended_open(1, &capability),
        // "If the value of this field is zero, no Optional Parameters are
        // present."
        extended_open(255, &[]),
    ] {
        open_sent_rejects(
            bytes,
            NotificationError::OpenMessage(OpenMsgError::UnsupportedOptionalParameter),
            &[],
        )
        .await;
    }
}

/// RFC 9072 §2 reads the next octet only "if the one-octet Optional Parameters
/// Length field ... is non-zero". After a zero there are no parameters, so the
/// octets that follow are padding, which RFC 4271 §4.1 does not allow: "The
/// Length field MUST have the smallest value required, given the rest of the
/// message." (§6.1: Bad Message Length, with the Length: 29 + 3.)
#[tokio::test]
async fn a_zero_parameters_length_is_never_the_extended_format() {
    open_sent_rejects(
        frame(OPEN, &open_body(4, 0, &[255, 0, 0])),
        NotificationError::MessageHeader(MsgHeaderError::BadMessageLength),
        &[0, 32],
    )
    .await;
}

/// RFC 4271 §6.2, as above, for a capability one octet longer than its RFC
/// defines. Lengths: Multiprotocol 4 (RFC 4760 §8), Route Refresh 0 (RFC 2918
/// §2), Extended Message 0 (RFC 8654 §3), BGP Role 1 (RFC 9234 §4.1),
/// Four-Octet AS 4 (RFC 6793 §3).
#[tokio::test]
async fn an_overlong_capability_is_open_error_unspecific() {
    for capability in [
        &[1, 5, 0, 1, 0, 1, 0][..],
        &[2, 1, 0],
        &[6, 1, 0],
        &[9, 2, 0, 0],
        &[65, 5, 0, 0, 0xFD, 0xEA, 0],
    ] {
        open_sent_rejects(
            open_with_capabilities(capability),
            NotificationError::OpenMessage(OpenMsgError::Unknown(0)),
            &[],
        )
        .await;
    }
}

/// RFC 4271 §6.1: "If the Marker field of the message header is not as
/// expected, then a synchronization error has occurred and the Error Subcode
/// MUST be set to Connection Not Synchronized." Without synchronization the
/// octets in the Length position are not a Length, whatever they say: over the
/// maximum, under the minimum, or valid with the rest of the message missing.
#[tokio::test]
async fn a_bad_marker_is_not_synchronized_whatever_the_length_says() {
    for length in [5000_u16, 18, 4096] {
        let mut header = vec![0; 16];
        header.extend(length.to_be_bytes());
        header.push(OPEN);
        open_sent_rejects(
            header,
            NotificationError::MessageHeader(MsgHeaderError::ConnectionNotSynchronized),
            &[],
        )
        .await;
    }
    // What a mistaken port answers with.
    open_sent_rejects(
        b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec(),
        NotificationError::MessageHeader(MsgHeaderError::ConnectionNotSynchronized),
        &[],
    )
    .await;
}

/// RFC 4271 §6.1: "if the Length field of an OPEN message is less than the
/// minimum length of the OPEN message" (29, §4.2), "the Error Subcode MUST be
/// set to Bad Message Length. The Data field MUST contain the erroneous Length
/// field."
#[tokio::test]
async fn short_open_is_bad_message_length() {
    open_sent_rejects(
        frame(OPEN, &[4, 0xFD, 0xEA, 0, 90]),
        NotificationError::MessageHeader(MsgHeaderError::BadMessageLength),
        &[0, 24],
    )
    .await;
}

/// RFC 2918 §3: the ROUTE-REFRESH body is AFI, Res and SAFI, four octets. A
/// shorter one has an erroneous Length (RFC 4271 §6.1). RFC 7313 §5's own
/// error applies only with its capability, which is not advertised.
#[tokio::test]
async fn short_route_refresh_is_bad_message_length() {
    open_sent_rejects(
        frame(ROUTE_REFRESH, &[0, 1, 0]),
        NotificationError::MessageHeader(MsgHeaderError::BadMessageLength),
        &[0, 22],
    )
    .await;
}

/// Sends `bytes` in Established, expects the NOTIFICATION, and the session
/// reporting that it ended with it.
async fn established_rejects(bytes: Vec<u8>, error: NotificationError, data: &[u8]) {
    let mut session = Session::start().await;
    let mut peer = session.established().await;
    peer.send_bytes(&bytes).await;
    peer.rejected_with(error.clone(), data).await;
    let event = session.next_event().await;
    assert!(
        matches!(
            &event,
            SessionEvent::Terminated(TerminationReason::NotificationSent(n))
                if n.error == error && n.data == data
        ),
        "{event:?}"
    );
    let _peer = session.established().await;
}

/// RFC 4271 §6.3, kept by RFC 7606 §3 (b): "If the Withdrawn Routes Length or
/// Total Attribute Length is too large (i.e., if Withdrawn Routes Length +
/// Total Attribute Length + 23 exceeds the message Length), then the Error
/// Subcode MUST be set to Malformed Attribute List."
#[tokio::test]
async fn update_lengths_past_the_message_are_malformed_attribute_list() {
    for body in [[0, 9, 0, 0], [0, 0, 0, 9]] {
        established_rejects(
            frame(UPDATE, &body),
            NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList),
            &[],
        )
        .await;
    }
}

/// RFC 4271 §6.3: "If the field is syntactically incorrect, then the Error
/// Subcode MUST be set to Invalid Network Field." RFC 7606 §5.3: incorrect if
/// an NLRI length is over 32 or overruns the field; §3 (i) checks Withdrawn
/// Routes the same way, and §3 (j) leaves the session reset in place.
#[tokio::test]
async fn syntactically_incorrect_nlri_is_invalid_network_field() {
    for body in [
        // NLRI: a /33.
        vec![0, 0, 0, 0, 33, 10, 0, 0, 0, 0],
        // NLRI: a /24 with one of its three octets.
        vec![0, 0, 0, 0, 24, 10],
        // Withdrawn Routes: a /33.
        vec![0, 6, 33, 10, 0, 0, 0, 0, 0, 0],
        // Withdrawn Routes: a /24 with one of its three octets.
        vec![0, 2, 24, 10, 0, 0],
    ] {
        established_rejects(
            frame(UPDATE, &body),
            NotificationError::UpdateMessage(UpdateMsgError::InvalidNetworkField),
            &[],
        )
        .await;
    }
}

/// An attribute running past Total Attribute Length is treat-as-withdraw
/// (RFC 7606 §4), but this UPDATE announces nothing to withdraw, so §5.2 resets
/// the session.
#[tokio::test]
async fn attribute_overrun_is_malformed_attribute_list() {
    // Total Attribute Length 3: ORIGIN, claiming 9 octets of value.
    established_rejects(
        frame(UPDATE, &[0, 0, 0, 3, 0x40, 1, 9]),
        NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList),
        &[],
    )
    .await;
}

/// RFC 4271 §6.1: the minimum UPDATE is 23 octets (§4.3).
#[tokio::test]
async fn short_update_is_bad_message_length() {
    established_rejects(
        frame(UPDATE, &[0, 0, 0]),
        NotificationError::MessageHeader(MsgHeaderError::BadMessageLength),
        &[0, 22],
    )
    .await;
}

/// RFC 4271 §8.2.2 `OpenSent` and `OpenConfirm`: an `UpdateMsgErr` (Event 28) is
/// among the events answered with a Finite State Machine Error; no UPDATE is
/// examined before Established. RFC 6608 §4: subcode 1 or 2, data the type.
#[tokio::test]
async fn undecodable_update_before_established_is_an_fsm_error() {
    let bad_update = frame(UPDATE, &[0, 9, 0, 0]);

    open_sent_rejects(
        bad_update.clone(),
        NotificationError::FsmErrorOpenSent,
        &[UPDATE],
    )
    .await;

    let mut session = Session::start().await;
    let mut peer = session.open_confirm().await;
    peer.send_bytes(&bad_update).await;
    peer.rejected_with(NotificationError::FsmErrorOpenConfirm, &[UPDATE])
        .await;
    let _peer = session.established().await;
}

/// RFC 4271 §8.2.2 `OpenConfirm`: "OPEN message checking detects an error (Event
/// 22) ... sends a NOTIFICATION message with the appropriate error code".
#[tokio::test]
async fn undecodable_open_in_open_confirm_is_an_open_error() {
    let mut session = Session::start().await;
    let mut peer = session.open_confirm().await;
    peer.send_bytes(&frame(OPEN, &open_body(3, 0, &[]))).await;
    peer.rejected_with(
        NotificationError::OpenMessage(OpenMsgError::UnsupportedVersionNumber),
        &[0, 4],
    )
    .await;
    let _peer = session.established().await;
}

/// RFC 4271 §8.2.2 Established lists `OpenMsgErr` (Event 22) with the events
/// answered by a Finite State Machine Error.
#[tokio::test]
async fn undecodable_open_in_established_is_an_fsm_error() {
    established_rejects(
        frame(OPEN, &open_body(3, 0, &[])),
        NotificationError::FsmErrorEstablished,
        &[OPEN],
    )
    .await;
}

/// RFC 4271 §6.4: "If a peer sends a NOTIFICATION message, and the receiver of
/// the message detects an error in that message, the receiver cannot use a
/// NOTIFICATION message to report this error back to the peer."
#[tokio::test]
async fn malformed_notification_is_not_answered() {
    // No body, and an Error Code with no Subcode.
    for body in [&[][..], &[6][..]] {
        let mut session = Session::start().await;
        let mut peer = session.accept().await;
        peer.send_bytes(&frame(NOTIFICATION, body)).await;
        assert_eq!(peer.recv().await, None, "{body:?} was answered");
        let _peer = session.established().await;
    }
}

/// RFC 4724 §4: "the normal BGP procedures MUST be followed when the TCP
/// session terminates due to the sending or receiving of a BGP NOTIFICATION
/// message." One was received, however little of it can be read.
#[tokio::test]
async fn malformed_notification_ends_the_session_as_a_received_one() {
    let mut session = Session::start().await;
    let mut peer = session.established().await;
    peer.send_bytes(&frame(NOTIFICATION, &[6])).await;
    assert_eq!(peer.recv().await, None, "it was answered");
    let event = session.next_event().await;
    assert!(
        matches!(
            &event,
            SessionEvent::Terminated(TerminationReason::Notification(n))
                if n.error == NotificationError::Cease(CeaseError::Unknown(0))
                    && n.data.is_empty()
        ),
        "{event:?}"
    );
    let _peer = session.established().await;
}

// ── Staying down ─────────────────────────────────────────────────────────────

async fn rejected_open(session: &Session) {
    let mut peer = session.accept().await;
    peer.send(BgpMessage::Open(open_from(65099))).await;
    peer.rejected_with(NotificationError::OpenMessage(OpenMsgError::BadPeerAs), &[])
        .await;
}

fn cease(subcode: CeaseError) -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    }
}

#[tokio::test]
async fn stop_cancels_the_retry_after_a_rejected_open() {
    let session = Session::start().await;
    rejected_open(&session).await;
    session.send_command(SessionCommand::Stop).await;
    session.assert_no_redial().await;
}

/// Peer removal: `HardStop` holds the session down like `Notification`.
#[tokio::test]
async fn hard_stop_cancels_the_retry_after_a_rejected_open() {
    let session = Session::start().await;
    rejected_open(&session).await;
    session
        .send_command(SessionCommand::HardStop(cease(
            CeaseError::AdministrativeShutdown,
        )))
        .await;
    session.assert_no_redial().await;
}

/// How a maximum-prefix limit holds a session down: its NOTIFICATION arrives
/// while the retry for an error teardown is already pending.
#[tokio::test]
async fn prefix_limit_notification_cancels_the_retry_after_an_fsm_error() {
    let mut session = Session::start().await;
    let mut peer = session.established().await;
    peer.send(BgpMessage::Open(good_open())).await;
    peer.rejected_with(NotificationError::FsmErrorEstablished, &[1])
        .await;
    session
        .send_command(SessionCommand::Notification(cease(
            CeaseError::MaximumNumberOfPrefixesReached,
        )))
        .await;
    session.assert_no_redial().await;
}

/// The limit may only be acted on once the session has already dialled again.
/// It holds from there, and only `Start` releases it.
#[tokio::test]
async fn prefix_limit_notification_holds_a_session_that_has_redialled() {
    let session = Session::start().await;
    rejected_open(&session).await;
    let mut peer = session.accept().await;
    let limit = cease(CeaseError::MaximumNumberOfPrefixesReached);
    session
        .send_command(SessionCommand::Notification(limit.clone()))
        .await;
    assert_eq!(peer.recv().await, Some(BgpMessage::Notification(limit)));
    assert_eq!(peer.recv().await, None);
    session.assert_no_redial().await;

    session.send_command(SessionCommand::Start).await;
    let _peer = session.accept().await;
}

/// RFC 4271 §8.2.2 Idle: `AutomaticStop` is ignored, so it must not cancel the
/// recovery either. (No session is Established here to name, so the command
/// names one that is over.)
#[tokio::test]
async fn automatic_stop_does_not_cancel_a_pending_retry() {
    let session = Session::start().await;
    rejected_open(&session).await;
    session
        .send_command(SessionCommand::AutomaticStop {
            session: UpdateSender(tokio::sync::mpsc::channel(1).0),
            notification: cease(CeaseError::OutOfResources),
        })
        .await;
    let _peer = session.accept().await;
}

// ── No rapid loop ────────────────────────────────────────────────────────────

/// Rejects every connection for `window` and counts them.
async fn dials_within(session: &Session, window: Duration, reply: &[u8]) -> usize {
    let deadline = Instant::now() + window;
    let mut dials = 0;
    while let Ok(accepted) = tokio::time::timeout(
        deadline.saturating_duration_since(Instant::now()),
        session.listener.accept(),
    )
    .await
    {
        let (mut stream, _) = accepted.unwrap();
        dials += 1;
        // The session may already have given up on this connection.
        let _ = stream.write_all(reply).await;
        let _ = tokio::time::timeout(Duration::from_millis(50), async {
            let mut sink = Vec::new();
            stream.read_to_end(&mut sink).await
        })
        .await;
    }
    dials
}

/// A configured interval of zero must not make repeated invalid input a busy
/// loop. The interval has a one-second floor, so 2.5 s holds the first dial and
/// at most two retries.
async fn zero_retry_time_is_bounded(reply: Vec<u8>) {
    let session = Session::start_with(Duration::ZERO).await;
    let dials = dials_within(&session, QUIET, &reply).await;
    assert!((2..=3).contains(&dials), "{dials} dials in {QUIET:?}");
}

#[tokio::test]
async fn zero_retry_time_does_not_spin_on_a_rejected_open() {
    zero_retry_time_is_bounded(BgpMessage::Open(open_from(65099)).encode()).await;
}

#[tokio::test]
async fn zero_retry_time_does_not_spin_on_header_errors() {
    zero_retry_time_is_bounded(bad_marker()).await;
}

#[tokio::test]
async fn zero_retry_time_does_not_spin_on_notifications() {
    zero_retry_time_is_bounded(
        BgpMessage::Notification(cease(CeaseError::ConnectionRejected)).encode(),
    )
    .await;
}

/// Issue #165: a connection from the peer that arrived while the failed one
/// was still handshaking (RFC 4271 §6.8) has a state machine of its own
/// (§8.2.1: "Each FSM corresponds to exactly one TCP connection"), and the
/// session recovers over it rather than leaving it unanswered. It got our OPEN
/// when it arrived; its OPEN is answered with a KEEPALIVE (§8.2.2 `OpenSent`,
/// Event 19) and its KEEPALIVE establishes the session (`OpenConfirm`, Event
/// 26). That holds whichever the session reads first, the OPEN or the failure,
/// so nothing here orders them.
#[tokio::test]
async fn a_staged_incoming_connection_recovers_the_session() {
    let mut session = Session::start().await;
    let mut primary = session.accept().await;

    let inbound = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (from_peer, accepted) = tokio::join!(
        TcpStream::connect(inbound.local_addr().unwrap()),
        inbound.accept()
    );
    session
        .send_command(SessionCommand::IncomingConnection(accepted.unwrap().0))
        .await;
    let (r, writer) = from_peer.unwrap().into_split();
    let mut from_peer = Peer {
        reader: FramedRead::new(r, BgpCodec::new()),
        writer,
    };
    assert!(matches!(from_peer.recv().await, Some(BgpMessage::Open(_))));
    from_peer.send(BgpMessage::Open(good_open())).await;

    primary.send(BgpMessage::Keepalive).await;
    primary
        .rejected_with(NotificationError::FsmErrorOpenSent, &[4])
        .await;

    assert_eq!(from_peer.recv().await, Some(BgpMessage::Keepalive));
    from_peer.send(BgpMessage::Keepalive).await;
    let event = session.next_event().await;
    assert!(
        matches!(event, SessionEvent::Established(_)),
        "expected Established over the staged connection, got {event:?}"
    );

    // The session is the staged connection's: the stop's Cease goes there.
    session.send_command(SessionCommand::Stop).await;
    from_peer
        .rejected_with(
            NotificationError::Cease(CeaseError::AdministrativeShutdown),
            &[],
        )
        .await;
}
