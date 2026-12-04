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

use pathvector_types::AfiSafi;

use pathvector_session::framing::BgpCodec;
use pathvector_session::message::{
    BgpMessage, Capability, CeaseError, MsgHeaderError, NotificationError, NotificationMessage,
    OpenMessage, OpenMsgError, RouteRefreshMessage, UpdateMessage,
};
use pathvector_session::transport::{
    SessionCommand, SessionConfig, SessionEvent, SessionHandle, SpawnedSessionHandle,
    TerminationReason, spawn,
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
        idle_hold: pathvector_session::transport::IdleHoldPolicy::default(),
        connect_retry_time,
        send_hold_time: pathvector_session::fsm::SendHoldTime::default(),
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

/// An OPEN the decoder refuses without a NOTIFICATION mapping (here version 3,
/// see `TODO.md`) still leaves the session retrying.
#[tokio::test]
async fn undecodable_open_without_a_notification_is_retried() {
    let mut session = Session::start().await;
    let mut peer = session.accept().await;
    let mut open = BgpMessage::Open(good_open()).encode();
    open[19] = 3;
    peer.send_bytes(&open).await;
    assert_eq!(peer.recv().await, None);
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
/// recovery either.
#[tokio::test]
async fn automatic_stop_does_not_cancel_a_pending_retry() {
    let session = Session::start().await;
    rejected_open(&session).await;
    session
        .send_command(SessionCommand::AutomaticStop(cease(
            CeaseError::OutOfResources,
        )))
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

/// A connection from the peer that arrived while the failed one was still
/// handshaking (RFC 4271 §6.8) must not keep the session from dialling again.
#[tokio::test]
async fn a_staged_incoming_connection_does_not_block_recovery() {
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
    let mut from_peer = from_peer.unwrap();
    from_peer
        .write_all(&BgpMessage::Open(good_open()).encode())
        .await
        .unwrap();
    // Let the session read that OPEN before the primary fails.
    tokio::time::sleep(Duration::from_millis(200)).await;

    primary.send(BgpMessage::Keepalive).await;
    primary
        .rejected_with(NotificationError::FsmErrorOpenSent, &[4])
        .await;

    let _peer = session.established().await;

    // Nor is it left open.
    let mut seen = Vec::new();
    tokio::time::timeout(TIMEOUT, from_peer.read_to_end(&mut seen))
        .await
        .expect("the staged connection was never closed")
        .unwrap();
}
