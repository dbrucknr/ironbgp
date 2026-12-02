//! Issue #364: an outbound dial that ends after an inbound connection was
//! adopted in Connect.
//!
//! Each expectation below comes from RFC 4271 (fetched from
//! <https://www.rfc-editor.org/rfc/rfc4271.txt>), not from what the code did:
//!
//! - §8.2.2 Connect, Event 16 or 17: the local system "completes BGP
//!   initialization", "sends an OPEN message to its peer", and "changes its
//!   state to `OpenSent`". The adopted inbound connection is the session's
//!   connection; nothing in the RFC lets a later connection replace it
//!   silently.
//! - §8.2.2 `OpenSent`: "If a `TcpConnection_Valid` (Event 14), `Tcp_CR_Acked`
//!   (Event 16), or a `TcpConnectionConfirmed` event (Event 17) is received, a
//!   second TCP connection may be in progress. This second TCP connection is
//!   tracked per Connection Collision processing (Section 6.8) until an OPEN
//!   message is received." `OpenConfirm`: "the local system needs to track the
//!   second connection."
//! - §6.8: "retain only the connection initiated by the BGP speaker with the
//!   higher-valued BGP Identifier", the loser closed "by sending the
//!   NOTIFICATION message with the Error Code Cease"; and "a connection
//!   collision with an existing BGP connection that is in the Established
//!   state causes closing of the newly created connection."
//! - §8.1.1 `SendNOTIFICATIONwithoutOPEN` (not supported here): "Without this
//!   optional session attribute, the BGP connection assumes that an OPEN
//!   message must be sent by a peer prior to the peer sending a NOTIFICATION
//!   message." The late connection never had our OPEN, so when it loses it is
//!   closed without one.
//!
//! The Active state never holds a dial in flight: only Connect starts one
//! (Idle/Active Event 9 move to Connect first), Connect's Event 18 consumes
//! it, and every other way into Active (`OpenSent` Event 18, a collision) drops
//! the connection, which aborts any dial. So these tests cover Connect.
//!
//! Local BGP Identifier is 10.0.0.1 throughout.

use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use super::link::FramedBgpTransport;
use super::{
    ConnectionOrigin, DEFAULT_CONNECT_RETRY_TIME, MIN_CONNECT_RETRY_TIME, Session, SessionCommand,
    SessionConfig, SessionEvent, SessionHandle, SpawnedSessionHandle, TerminationReason,
    candidate_wins_collision,
};
use crate::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
};

type Dial = oneshot::Sender<io::Result<TcpStream>>;

const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const HIGHER_PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const LOWER_PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 0);
const STEP: Duration = Duration::from_secs(2);

fn config() -> SessionConfig {
    SessionConfig {
        local_as: 65001,
        local_bgp_id: LOCAL_ID,
        hold_time: 90,
        capabilities: vec![Capability::FourByteAsn(65001)],
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        // Never dialled: the test completes every dial itself.
        peer_addr: "127.0.0.1:179".parse().unwrap(),
        tcp_md5: None,
        connect_retry_time: DEFAULT_CONNECT_RETRY_TIME,
        send_hold_time: crate::fsm::SendHoldTime::default(),
    }
}

fn open(bgp_id: Ipv4Addr) -> BgpMessage {
    BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id,
        capabilities: vec![Capability::FourByteAsn(65002)],
    })
}

/// A real-TCP session whose outbound dials are held by the test: each dial
/// it starts arrives on the returned receiver, to be completed when and how
/// the test chooses.
fn spawn_held_dials(
    config: SessionConfig,
    candidate_open_timeout: Duration,
) -> (SpawnedSessionHandle, mpsc::UnboundedReceiver<Dial>) {
    let (mut session, handle) = Session::<FramedBgpTransport>::new(config);
    session.connect_factory = Some(Box::new(FramedBgpTransport::from_stream));
    session.collision_candidate_open_timeout = candidate_open_timeout;
    let (dials_tx, dials) = mpsc::unbounded_channel();
    session.test_dials = Some(dials_tx);
    tokio::spawn(session.run());
    (handle, dials)
}

/// A loopback TCP pair: the session's end, and the test's end acting as the
/// peer.
async fn pair() -> (TcpStream, FramedBgpTransport) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (ours, theirs) = tokio::join!(TcpStream::connect(addr), listener.accept());
    (
        ours.unwrap(),
        FramedBgpTransport::from_stream(theirs.unwrap().0),
    )
}

async fn recv(peer: &mut FramedBgpTransport) -> Option<BgpMessage> {
    tokio::time::timeout(STEP, peer.recv())
        .await
        .expect("timed out waiting on the connection")
        .map(|m| m.expect("decode error"))
}

async fn next_event(handle: &mut SpawnedSessionHandle) -> SessionEvent {
    tokio::time::timeout(STEP, handle.next_event())
        .await
        .expect("timed out waiting for a session event")
        .expect("session ended")
}

/// Starts the session, waits until its dial is in flight (Connect), then
/// hands it an inbound connection, which it adopts and sends its OPEN on.
async fn adopt_inbound_while_dialling(
    candidate_open_timeout: Duration,
) -> (SpawnedSessionHandle, Dial, FramedBgpTransport) {
    let (handle, mut dials) = spawn_held_dials(config(), candidate_open_timeout);
    handle.start().await;
    let dial = tokio::time::timeout(STEP, dials.recv())
        .await
        .expect("the session never dialled")
        .unwrap();

    let (incoming, mut inbound) = pair().await;
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(incoming))
        .await
        .unwrap();
    let first = recv(&mut inbound).await;
    assert!(
        matches!(first, Some(BgpMessage::Open(_))),
        "RFC 4271 §8.2.2 Connect, Event 17: the session sends its OPEN on the \
         adopted inbound connection, got {first:?}"
    );
    (handle, dial, inbound)
}

/// Completes the held dial, then gives the session time to take the result
/// before the test goes on.
async fn finish_dial(dial: Dial, result: io::Result<TcpStream>) {
    dial.send(result).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// Finishes the handshake on `peer` with `bgp_id` and expects Established.
async fn establish(handle: &mut SpawnedSessionHandle, peer: &mut FramedBgpTransport, id: Ipv4Addr) {
    peer.send(open(id)).await.unwrap();
    let ka = recv(peer).await;
    assert!(
        matches!(ka, Some(BgpMessage::Keepalive)),
        "expected KEEPALIVE after our OPEN was answered, got {ka:?}"
    );
    peer.send(BgpMessage::Keepalive).await.unwrap();
    let event = next_event(handle).await;
    assert!(
        matches!(event, SessionEvent::Established(_)),
        "expected Established, got {event:?}"
    );
}

/// Stops the session and expects the Cease to arrive on `peer`, which shows
/// `peer`'s connection is the one the session holds.
async fn stop_and_expect_cease_on(
    handle: &mut SpawnedSessionHandle,
    peer: &mut FramedBgpTransport,
) {
    handle.stop().await;
    let msg = recv(peer).await;
    assert!(
        matches!(
            msg,
            Some(BgpMessage::Notification(NotificationMessage {
                error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
                ..
            }))
        ),
        "the stop's Cease must go out on the session's connection, got {msg:?}"
    );
    let event = next_event(handle).await;
    assert!(
        matches!(
            event,
            SessionEvent::Terminated(TerminationReason::OperatorStop)
        ),
        "the session must have stayed up until the stop, got {event:?}"
    );
}

/// RFC 4271 §8.2.2 `OpenSent` tracks a late Event 16 connection "until an OPEN
/// message is received". This one never sends an OPEN, so it is never more
/// than a candidate: the inbound connection stays the session's and reaches
/// Established, and the late connection is closed with nothing sent on it
/// (no OPEN of ours, so no NOTIFICATION — §8.1.1 `SendNOTIFICATIONwithoutOPEN`).
#[tokio::test]
async fn late_dial_success_in_connect_keeps_the_inbound_connection() {
    let (mut handle, dial, mut inbound) =
        adopt_inbound_while_dialling(Duration::from_millis(300)).await;
    let (outbound, mut late) = pair().await;
    finish_dial(dial, Ok(outbound)).await;

    establish(&mut handle, &mut inbound, HIGHER_PEER_ID).await;

    let first = recv(&mut late).await;
    assert!(
        first.is_none(),
        "the late connection must be closed with nothing sent on it, got {first:?}"
    );
    stop_and_expect_cease_on(&mut handle, &mut inbound).await;
}

/// §6.8 with a late dial that does send an OPEN, peer ID 10.0.0.2 > local
/// 10.0.0.1: "retain only the connection initiated by the BGP speaker with the
/// higher-valued BGP Identifier" — the peer initiated the inbound connection,
/// so it stays and reaches Established; the late outbound one (ours) is
/// closed without a NOTIFICATION, as no OPEN of ours went out on it.
#[tokio::test]
async fn late_dial_loses_the_collision_to_a_higher_id_peer() {
    let (mut handle, dial, mut inbound) =
        adopt_inbound_while_dialling(super::COLLISION_CANDIDATE_OPEN_TIMEOUT).await;
    let (outbound, mut late) = pair().await;
    finish_dial(dial, Ok(outbound)).await;
    // §8.2.2 OpenSent: tracked "until an OPEN message is received"; the
    // decision waits for the inbound connection's own OPEN (§6.8 examines
    // OpenConfirm connections).
    late.send(open(HIGHER_PEER_ID)).await.unwrap();

    establish(&mut handle, &mut inbound, HIGHER_PEER_ID).await;

    let first = recv(&mut late).await;
    assert!(
        first.is_none(),
        "§6.8: the connection we initiated loses to a higher-ID peer and is \
         closed with nothing sent on it, got {first:?}"
    );
    stop_and_expect_cease_on(&mut handle, &mut inbound).await;
}

/// §6.8 with peer ID 10.0.0.0 < local 10.0.0.1: the convention retains the
/// connection initiated by the local system — the late outbound one. The
/// inbound connection is closed with Cease / Connection Collision Resolution
/// (§6.8: "accomplished by sending the NOTIFICATION message with the Error
/// Code Cease"; RFC 4486 subcode 7), never dropped silently, and the session
/// reaches Established over the outbound one.
#[tokio::test]
async fn late_dial_wins_the_collision_against_a_lower_id_peer() {
    let (mut handle, dial, mut inbound) =
        adopt_inbound_while_dialling(super::COLLISION_CANDIDATE_OPEN_TIMEOUT).await;
    let (outbound, mut late) = pair().await;
    finish_dial(dial, Ok(outbound)).await;
    late.send(open(LOWER_PEER_ID)).await.unwrap();

    inbound.send(open(LOWER_PEER_ID)).await.unwrap();
    let notification = loop {
        match recv(&mut inbound).await {
            Some(BgpMessage::Keepalive) => {}
            other => break other,
        }
    };
    assert!(
        matches!(
            notification,
            Some(BgpMessage::Notification(NotificationMessage {
                error: NotificationError::Cease(CeaseError::ConnectionCollisionResolution),
                ..
            }))
        ),
        "§6.8: the inbound connection loses and must get a Cease, got {notification:?}"
    );
    assert!(
        recv(&mut inbound).await.is_none(),
        "the losing connection must close"
    );

    let first = recv(&mut late).await;
    assert!(
        matches!(first, Some(BgpMessage::Open(_))),
        "the kept connection gets our OPEN, got {first:?}"
    );
    let ka = recv(&mut late).await;
    assert!(matches!(ka, Some(BgpMessage::Keepalive)), "got {ka:?}");
    late.send(BgpMessage::Keepalive).await.unwrap();
    let event = next_event(&mut handle).await;
    assert!(
        matches!(event, SessionEvent::Established(_)),
        "expected Established over the late outbound connection, got {event:?}"
    );
    stop_and_expect_cease_on(&mut handle, &mut late).await;
}

/// The dial fails after the inbound connection was adopted. That is not a
/// `TcpConnectionFails` (Event 18) of the session's connection: the session
/// stays in `OpenSent` on the inbound connection — not Active or Idle — and
/// reaches Established over it.
#[tokio::test]
async fn late_dial_failure_in_connect_keeps_the_inbound_connection() {
    let (mut handle, dial, mut inbound) =
        adopt_inbound_while_dialling(super::COLLISION_CANDIDATE_OPEN_TIMEOUT).await;
    finish_dial(dial, Err(io::Error::from(io::ErrorKind::ConnectionRefused))).await;

    establish(&mut handle, &mut inbound, HIGHER_PEER_ID).await;
    stop_and_expect_cease_on(&mut handle, &mut inbound).await;
}

/// The dial completes after the inbound connection reached Established. §6.8:
/// "a connection collision with an existing BGP connection that is in the
/// Established state causes closing of the newly created connection." It is
/// closed at once (not after the candidate timeout, which is 240 s here), and
/// the Established session is untouched.
#[tokio::test]
async fn late_dial_success_in_established_is_closed() {
    let (mut handle, dial, mut inbound) =
        adopt_inbound_while_dialling(super::COLLISION_CANDIDATE_OPEN_TIMEOUT).await;
    establish(&mut handle, &mut inbound, HIGHER_PEER_ID).await;

    let (outbound, mut late) = pair().await;
    finish_dial(dial, Ok(outbound)).await;

    let first = recv(&mut late).await;
    assert!(
        first.is_none(),
        "§6.8: the new connection is closed, with nothing sent on it, got {first:?}"
    );
    stop_and_expect_cease_on(&mut handle, &mut inbound).await;
}

/// The dial fails after Established: no Event 18 for the Established
/// connection, so no Terminated event; the session carries on.
#[tokio::test]
async fn late_dial_failure_in_established_is_ignored() {
    let (mut handle, dial, mut inbound) =
        adopt_inbound_while_dialling(super::COLLISION_CANDIDATE_OPEN_TIMEOUT).await;
    establish(&mut handle, &mut inbound, HIGHER_PEER_ID).await;

    finish_dial(dial, Err(io::Error::from(io::ErrorKind::TimedOut))).await;
    stop_and_expect_cease_on(&mut handle, &mut inbound).await;
}

/// RFC 4271 §8.2.2 Connect, Event 9: the local system "drops the TCP
/// connection" and "initiates a TCP connection". The previous dial is
/// abandoned when the new one starts, not left to complete unobserved.
#[tokio::test]
async fn connect_retry_abandons_the_previous_dial() {
    let mut config = config();
    config.connect_retry_time = MIN_CONNECT_RETRY_TIME;
    let (handle, mut dials) = spawn_held_dials(config, super::COLLISION_CANDIDATE_OPEN_TIMEOUT);
    handle.start().await;
    let wait = MIN_CONNECT_RETRY_TIME + STEP;
    let mut first = tokio::time::timeout(wait, dials.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(wait, dials.recv())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(STEP, first.closed())
        .await
        .expect("the first dial must be abandoned once the retry starts");
    assert!(!second.is_closed(), "the retry's own dial stays in flight");
}

/// RFC 4271 §6.8: "retain only the connection initiated by the BGP speaker
/// with the higher-valued BGP Identifier", compared as host-order unsigned
/// integers.
#[test]
fn collision_keeps_the_connection_initiated_by_the_higher_id() {
    let low = Ipv4Addr::new(9, 255, 255, 255);
    let high = Ipv4Addr::new(10, 0, 0, 0);
    // An inbound candidate was initiated by the remote speaker (§6.8 step 2).
    assert!(candidate_wins_collision(
        ConnectionOrigin::Inbound,
        low,
        high
    ));
    assert!(!candidate_wins_collision(
        ConnectionOrigin::Inbound,
        high,
        low
    ));
    // A late outbound candidate was initiated by the local speaker.
    assert!(candidate_wins_collision(
        ConnectionOrigin::Outbound,
        high,
        low
    ));
    assert!(!candidate_wins_collision(
        ConnectionOrigin::Outbound,
        low,
        high
    ));
    // Equal identifiers: the existing connection is kept.
    assert!(!candidate_wins_collision(
        ConnectionOrigin::Inbound,
        low,
        low
    ));
    assert!(!candidate_wins_collision(
        ConnectionOrigin::Outbound,
        low,
        low
    ));
}
