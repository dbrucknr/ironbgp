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
//! - §8.2.1: "For each incoming connection, a state machine MUST be
//!   instantiated", and "Each FSM corresponds to exactly one TCP connection".
//!   Each connection's machine sends our OPEN on Event 16 or 17 (§8.2.2
//!   Connect/Active), and §6.8 resolves the collision "Upon receipt of an OPEN
//!   message". So a staged late dial gets our OPEN at once, and a losing one
//!   is closed with a NOTIFICATION, not silently (issue #364 review, #366).
//! - §8.2.2 Established: "the second connection SHALL be tracked until it
//!   sends an OPEN message". This implementation closes a dial that completes
//!   in Established at once instead, unchanged by #366: it has not sent our
//!   OPEN on it, so it is closed without a NOTIFICATION (§8.1.1
//!   `SendNOTIFICATIONwithoutOPEN` is not supported).
//! - The two-session tests at the end run two real sessions against each
//!   other over crossed loopback connections, so neither side's OPEN is
//!   supplied by the test.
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
        ttl: crate::transport::ttl::SessionTtl::OsDefault,
        close_drains: crate::transport::CloseDrains::default(),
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
        idle_hold: crate::fsm::IdleHoldPolicy::default(),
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

/// A staged candidate is sent our OPEN first: RFC 4271 §8.2.2 Connect/Active,
/// Event 16 or 17, the local system "sends an OPEN message to its peer".
async fn expect_our_open(peer: &mut FramedBgpTransport) {
    let msg = recv(peer).await;
    assert!(
        matches!(msg, Some(BgpMessage::Open(ref o)) if o.bgp_id == LOCAL_ID),
        "§8.2.2 Event 16/17: the late connection gets our OPEN, got {msg:?}"
    );
}

/// The next message on `peer` is a NOTIFICATION with `error`, and then the
/// connection closes.
async fn expect_closed_with(peer: &mut FramedBgpTransport, error: NotificationError) {
    let msg = recv(peer).await;
    assert!(
        matches!(msg, Some(BgpMessage::Notification(ref n)) if n.error == error),
        "expected a NOTIFICATION with {error:?}, got {msg:?}"
    );
    let closed = recv(peer).await;
    assert!(
        closed.is_none(),
        "the connection must close after its NOTIFICATION, got {closed:?}"
    );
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
            SessionEvent::Terminated(TerminationReason::OperatorStop(_))
        ),
        "the session must have stayed up until the stop, got {event:?}"
    );
}

/// RFC 4271 §8.2.2 `OpenSent` tracks a late Event 16 connection "until an OPEN
/// message is received". This one never sends an OPEN, so it is never more
/// than a candidate: the inbound connection stays the session's and reaches
/// Established. The late connection had our OPEN (§8.2.2 Connect, Event 16),
/// and when its wait for the peer's OPEN runs out it is closed like any
/// `OpenSent` connection whose `HoldTimer` expires: "sends a NOTIFICATION
/// message with the error code Hold Timer Expired" (§8.2.2 `OpenSent`,
/// Event 10).
#[tokio::test]
async fn late_dial_success_in_connect_keeps_the_inbound_connection() {
    let (mut handle, dial, mut inbound) =
        adopt_inbound_while_dialling(Duration::from_millis(300)).await;
    let (outbound, mut late) = pair().await;
    finish_dial(dial, Ok(outbound)).await;

    establish(&mut handle, &mut inbound, HIGHER_PEER_ID).await;

    expect_our_open(&mut late).await;
    expect_closed_with(&mut late, NotificationError::HoldTimerExpired).await;
    stop_and_expect_cease_on(&mut handle, &mut inbound).await;
}

/// §6.8 with a late dial that does send an OPEN, peer ID 10.0.0.2 > local
/// 10.0.0.1: "retain only the connection initiated by the BGP speaker with the
/// higher-valued BGP Identifier" — the peer initiated the inbound connection,
/// so it stays and reaches Established. The late outbound one (ours) had our
/// OPEN, so it is closed "by sending the NOTIFICATION message with the Error
/// Code Cease" (§6.8), subcode Connection Collision Resolution (RFC 4486 §4).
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

    expect_our_open(&mut late).await;
    expect_closed_with(
        &mut late,
        NotificationError::Cease(CeaseError::ConnectionCollisionResolution),
    )
    .await;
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

    // Our OPEN went out when the late dial was staged; adopting it does not
    // send a second one (RFC 6608 §4 would make that an unexpected message).
    expect_our_open(&mut late).await;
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

/// A late dial while another connection is already staged as a candidate.
/// The session tracks one candidate at a time ("a candidate already staged
/// (only one at a time, as for inbound ones)"), so the dial is closed at
/// once, before any OPEN of ours. The staged candidate already had our OPEN,
/// so it may not be dropped silently in its place: it stays staged until
/// its own OPEN, and is then answered with a NOTIFICATION, Cease (§6.8, RFC
/// 4486 §4). Both it and the session's connection were opened by the peer,
/// so they are not a §6.8 pair and the candidate is refused, subcode
/// Connection Rejected.
#[tokio::test]
async fn late_dial_while_a_candidate_is_staged_is_closed_and_the_candidate_answered() {
    let (handle, dial, mut inbound) =
        adopt_inbound_while_dialling(super::COLLISION_CANDIDATE_OPEN_TIMEOUT).await;
    inbound.send(open(HIGHER_PEER_ID)).await.unwrap();
    let ka = recv(&mut inbound).await;
    assert!(
        matches!(ka, Some(BgpMessage::Keepalive)),
        "OpenConfirm, got {ka:?}"
    );

    let (incoming, mut staged) = pair().await;
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(incoming))
        .await
        .unwrap();
    expect_our_open(&mut staged).await;

    let (outbound, mut late) = pair().await;
    dial.send(Ok(outbound)).unwrap();
    let first = recv(&mut late).await;
    assert!(
        first.is_none(),
        "the late dial must be closed unused while a candidate is staged, got {first:?}"
    );

    staged.send(open(HIGHER_PEER_ID)).await.unwrap();
    expect_closed_with(
        &mut staged,
        NotificationError::Cease(CeaseError::ConnectionRejected),
    )
    .await;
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

/// A coordinated shutdown (issue #233: `HardStop`, then `Retire`) while a late
/// dial is staged. The candidate had our OPEN, so it is a connection in
/// `OpenSent` of its own, and §8.2.2 `OpenSent`, Event 2 applies to it as to
/// the session's connection: the local system "sends the NOTIFICATION with a
/// Cease". Both connections get the shutdown's Cease, and only then does the
/// session report `Retired`, with the NOTIFICATION written.
#[tokio::test]
async fn shutdown_closes_a_staged_late_dial_with_the_cease_before_retiring() {
    let (mut handle, dial, mut inbound) =
        adopt_inbound_while_dialling(super::COLLISION_CANDIDATE_OPEN_TIMEOUT).await;
    let (outbound, mut late) = pair().await;
    finish_dial(dial, Ok(outbound)).await;
    expect_our_open(&mut late).await;

    let commands = handle.stop_sender();
    commands
        .send(SessionCommand::HardStop(super::cease(
            CeaseError::AdministrativeShutdown,
        )))
        .await
        .unwrap();
    commands.send(SessionCommand::Retire).await.unwrap();

    let shutdown = NotificationError::Cease(CeaseError::AdministrativeShutdown);
    expect_closed_with(&mut late, shutdown.clone()).await;
    expect_closed_with(&mut inbound, shutdown).await;
    let retired = loop {
        if let SessionEvent::Retired(delivery) = next_event(&mut handle).await {
            break delivery;
        }
    };
    assert_eq!(retired, super::NotificationDelivery::Written);
    let after = tokio::time::timeout(STEP, handle.next_event())
        .await
        .expect("the event stream must end after Retired");
    assert!(after.is_none(), "nothing follows Retired, got {after:?}");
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
/// integers. The AS numbers do not matter while the identifiers differ.
#[test]
fn collision_keeps_the_connection_initiated_by_the_higher_id() {
    let low = Ipv4Addr::new(9, 255, 255, 255);
    let high = Ipv4Addr::new(10, 0, 0, 0);
    // The lower identifier is given the larger AS, which must not count.
    let (low, high) = ((low, 65002), (high, 65001));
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
}

/// RFC 6286 §2.3: "If the BGP Identifiers of the peers involved in the
/// connection collision are identical, then the connection initiated by the
/// BGP speaker with the larger AS number is preserved." Issue #367: a higher
/// and a lower local AS, for inbound and outbound candidates. These cases kept
/// the existing connection before the tie-break was implemented.
#[test]
fn equal_identifiers_keep_the_connection_initiated_by_the_larger_as() {
    let id = Ipv4Addr::new(10, 0, 0, 1);
    let (smaller, larger) = ((id, 65001), (id, 4_200_000_000));
    // Inbound: the remote speaker initiated the candidate.
    assert!(candidate_wins_collision(
        ConnectionOrigin::Inbound,
        smaller,
        larger
    ));
    assert!(!candidate_wins_collision(
        ConnectionOrigin::Inbound,
        larger,
        smaller
    ));
    // Outbound: we initiated the candidate.
    assert!(candidate_wins_collision(
        ConnectionOrigin::Outbound,
        larger,
        smaller
    ));
    assert!(!candidate_wins_collision(
        ConnectionOrigin::Outbound,
        smaller,
        larger
    ));
    // Identical identifier and AS: RFC 6286 §2.2 has `validate_open` refuse
    // the peer as internal, so this is never reached; §6.8 step 3
    // ("Otherwise") keeps the existing connection.
    for origin in [ConnectionOrigin::Inbound, ConnectionOrigin::Outbound] {
        assert!(
            !candidate_wins_collision(origin, smaller, smaller),
            "{origin:?}"
        );
    }
}

// ── Two sessions against each other (issue #364 review, issue #366) ─────────
//
// RFC 4271 §6.8 resolves a collision "Upon receipt of an OPEN message", and
// §8.2.2 has the local system send an OPEN on every connection that completes
// (Connect/Active, Event 16 or 17; one FSM per connection, §8.2.1). So when
// two speakers dial each other at once, each tracks the other's connection
// and both connections carry both OPENs, whichever one each speaker happened
// to adopt first. The speakers then agree on one connection: "retain only the
// connection initiated by the BGP speaker with the higher-valued BGP
// Identifier". Both must reach Established promptly, not after the 240 s
// hold timer.

// Speaker A is `config()`: BGP Identifier 10.0.0.1, AS 65001.

/// Speaker B: BGP Identifier 10.0.0.2, AS 65002. B's is the higher one.
const B_ID: Ipv4Addr = HIGHER_PEER_ID;
/// Far below the 240 s `OpenSent` hold timer and candidate timeout.
const PROMPTLY: Duration = Duration::from_secs(5);

fn speaker_b_config() -> SessionConfig {
    SessionConfig {
        close_drains: crate::transport::CloseDrains::default(),
        local_as: 65002,
        local_bgp_id: B_ID,
        capabilities: vec![Capability::FourByteAsn(65002)],
        peer_as: Some(65001),
        public_as: 65002,
        ..config()
    }
}

/// One TCP connection between the two sessions, relayed by the test so that
/// it can tell when the connection has been closed.
struct Crossed {
    /// The end of the speaker that initiated it (its dial).
    initiator: TcpStream,
    /// The end of the speaker that accepted it.
    acceptor: TcpStream,
    /// Finishes once both directions have ended.
    relay: tokio::task::JoinHandle<()>,
}

async fn crossed() -> Crossed {
    let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let back = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (initiator, front_side) = tokio::join!(
        TcpStream::connect(front.local_addr().unwrap()),
        front.accept()
    );
    let (back_side, acceptor) = tokio::join!(
        TcpStream::connect(back.local_addr().unwrap()),
        back.accept()
    );
    let (mut front_side, mut back_side) = (front_side.unwrap().0, back_side.unwrap());
    let relay = tokio::spawn(async move {
        let _ = tokio::io::copy_bidirectional(&mut front_side, &mut back_side).await;
    });
    Crossed {
        initiator: initiator.unwrap(),
        acceptor: acceptor.unwrap().0,
        relay,
    }
}

async fn established(handle: &mut SpawnedSessionHandle, who: &str) {
    let event = tokio::time::timeout(PROMPTLY, handle.next_event())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{who} did not reach Established within {PROMPTLY:?}: the sessions \
                 are waiting on each other's OPEN (RFC 4271 §6.8 needs an OPEN on \
                 both connections)"
            )
        })
        .expect("session ended");
    assert!(
        matches!(event, SessionEvent::Established(_)),
        "{who}: expected Established, got {event:?}"
    );
}

/// Both sessions are Established. RFC 4271 §6.8: "In the event of connection
/// collision, one of the connections MUST be closed", and the one kept is
/// "the connection initiated by the BGP speaker with the higher-valued BGP
/// Identifier" (or, with equal identifiers, the larger AS number: RFC 6286
/// §2.3) — the winner's dial. A stop on the loser then reaches the winner over
/// it, which shows both sessions hold that same connection.
async fn expect_only_the_winners_connection_survives(
    mut loser: SpawnedSessionHandle,
    mut winner: SpawnedSessionHandle,
    initiated_by_loser: tokio::task::JoinHandle<()>,
    initiated_by_winner: tokio::task::JoinHandle<()>,
) {
    established(&mut loser, "the losing speaker").await;
    established(&mut winner, "the winning speaker").await;

    tokio::time::timeout(STEP, initiated_by_loser)
        .await
        .expect("the connection the losing speaker initiated must be closed")
        .unwrap();
    assert!(
        !initiated_by_winner.is_finished(),
        "the connection the winning speaker initiated must be kept"
    );

    // That the winner's connection is kept, and not closed a moment later,
    // is shown by what crosses it: the loser's stop reaches the winner, and
    // the loser's own connection is already gone. (A fixed wait here proved
    // nothing on a loaded machine: #253.)
    loser.stop().await;
    let event = next_event(&mut winner).await;
    assert!(
        matches!(
            event,
            SessionEvent::Terminated(TerminationReason::Notification(NotificationMessage {
                error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
                ..
            }))
        ),
        "the loser's stop must reach the winner over the connection both kept, got {event:?}"
    );
}

/// Starts A and B with their dials held, and returns each one's dial.
async fn start_both() -> (SpawnedSessionHandle, Dial, SpawnedSessionHandle, Dial) {
    start_pair(config(), speaker_b_config()).await
}

/// Starts the two sessions with their dials held, and returns each one's dial.
async fn start_pair(
    a_config: SessionConfig,
    b_config: SessionConfig,
) -> (SpawnedSessionHandle, Dial, SpawnedSessionHandle, Dial) {
    let timeout = super::COLLISION_CANDIDATE_OPEN_TIMEOUT;
    let (a, mut a_dials) = spawn_held_dials(a_config, timeout);
    let (b, mut b_dials) = spawn_held_dials(b_config, timeout);
    a.start().await;
    b.start().await;
    let a_dial = tokio::time::timeout(STEP, a_dials.recv())
        .await
        .expect("A never dialled")
        .unwrap();
    let b_dial = tokio::time::timeout(STEP, b_dials.recv())
        .await
        .expect("B never dialled")
        .unwrap();
    (a, a_dial, b, b_dial)
}

async fn hand_over(handle: &SpawnedSessionHandle, inbound: TcpStream) {
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(inbound))
        .await
        .unwrap();
}

/// Codex's review of #365: both speakers adopt their inbound connection
/// first (§8.2.2 Connect, Event 17: "sends an OPEN message to its peer"), and
/// only then does each one's own dial complete (Event 16 in `OpenSent`,
/// "tracked per Connection Collision processing (Section 6.8) until an OPEN
/// message is received"). Each primary's OPEN goes to the other speaker's
/// late-dial candidate; each primary waits for an OPEN only the other's
/// candidate can send.
#[tokio::test]
async fn two_sessions_that_adopt_inbound_first_both_establish() {
    let (a, a_dial, b, b_dial) = start_both().await;
    let by_a = crossed().await;
    let by_b = crossed().await;

    hand_over(&a, by_b.acceptor).await;
    hand_over(&b, by_a.acceptor).await;
    // Both adopt and send their OPEN before either dial completes.
    tokio::time::sleep(Duration::from_millis(100)).await;
    a_dial.send(Ok(by_a.initiator)).unwrap();
    b_dial.send(Ok(by_b.initiator)).unwrap();

    expect_only_the_winners_connection_survives(a, b, by_a.relay, by_b.relay).await;
}

/// Issue #366, the mirror case: both speakers' dials complete first and
/// become their connections (§8.2.2 Connect, Event 16), and only then does
/// each accept the other's connection (Event 17 in `OpenSent`), which it
/// tracks per §6.8. Each primary's OPEN goes to the other speaker's inbound
/// candidate; each primary waits for an OPEN only the other's candidate can
/// send.
#[tokio::test]
async fn two_sessions_whose_dials_complete_first_both_establish() {
    let (a, a_dial, b, b_dial) = start_both().await;
    let by_a = crossed().await;
    let by_b = crossed().await;

    a_dial.send(Ok(by_a.initiator)).unwrap();
    b_dial.send(Ok(by_b.initiator)).unwrap();
    // Both adopt their dial and send their OPEN before either accepts.
    tokio::time::sleep(Duration::from_millis(100)).await;
    hand_over(&a, by_b.acceptor).await;
    hand_over(&b, by_a.acceptor).await;

    expect_only_the_winners_connection_survives(a, b, by_a.relay, by_b.relay).await;
}

// ── RFC 6286 §2.3: equal identifiers (issues #99, #367) ─────────────────────
//
// RFC 6286 §2.2 lets external peers share a BGP Identifier, and §2.3: "If the
// BGP Identifiers of the peers involved in the connection collision are
// identical, then the connection initiated by the BGP speaker with the larger
// AS number is preserved. This extension covers cases in which the 4-octet AS
// numbers are involved." Both speakers below have identifier 10.0.0.1. Each
// pair runs in both arrival orders, so each speaker resolves one inbound and
// one outbound candidate; the two must agree on one connection.

/// A speaker with identifier [`LOCAL_ID`] in `asn`, peering with `peer_asn`.
fn equal_id_config(asn: u32, peer_asn: u32) -> SessionConfig {
    SessionConfig {
        close_drains: crate::transport::CloseDrains::default(),
        local_as: asn,
        local_bgp_id: LOCAL_ID,
        capabilities: vec![Capability::FourByteAsn(asn)],
        peer_as: Some(peer_asn),
        public_as: asn,
        ..config()
    }
}

#[derive(Debug, Clone, Copy)]
enum Arrival {
    /// Each adopts the other's connection, then its own dial completes.
    InboundFirst,
    /// Each one's dial completes, then it accepts the other's connection.
    DialFirst,
}

/// Runs the collision between `winner` and `loser` (equal identifiers) and
/// expects only the connection `winner` initiated to survive.
async fn equal_id_collision(winner: SessionConfig, loser: SessionConfig, arrival: Arrival) {
    let (w, w_dial, l, l_dial) = start_pair(winner, loser).await;
    let by_w = crossed().await;
    let by_l = crossed().await;
    match arrival {
        Arrival::InboundFirst => {
            hand_over(&w, by_l.acceptor).await;
            hand_over(&l, by_w.acceptor).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            w_dial.send(Ok(by_w.initiator)).unwrap();
            l_dial.send(Ok(by_l.initiator)).unwrap();
        }
        Arrival::DialFirst => {
            w_dial.send(Ok(by_w.initiator)).unwrap();
            l_dial.send(Ok(by_l.initiator)).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            hand_over(&w, by_l.acceptor).await;
            hand_over(&l, by_w.acceptor).await;
        }
    }
    expect_only_the_winners_connection_survives(l, w, by_l.relay, by_w.relay).await;
}

/// Two-octet ASes 65002 > 65001: AS 65002's connection is kept.
#[tokio::test]
async fn equal_identifiers_keep_the_larger_as_connection_inbound_first() {
    equal_id_collision(
        equal_id_config(65002, 65001),
        equal_id_config(65001, 65002),
        Arrival::InboundFirst,
    )
    .await;
}

#[tokio::test]
async fn equal_identifiers_keep_the_larger_as_connection_dial_first() {
    equal_id_collision(
        equal_id_config(65002, 65001),
        equal_id_config(65001, 65002),
        Arrival::DialFirst,
    )
    .await;
}

/// Four-octet ASes, both sent as `AS_TRANS` in `my_as`: only the capability
/// values (RFC 6793 §4.1) can break the tie. 4200000002 > 4200000001.
#[tokio::test]
async fn equal_identifiers_compare_four_octet_ases_inbound_first() {
    equal_id_collision(
        equal_id_config(4_200_000_002, 4_200_000_001),
        equal_id_config(4_200_000_001, 4_200_000_002),
        Arrival::InboundFirst,
    )
    .await;
}

#[tokio::test]
async fn equal_identifiers_compare_four_octet_ases_dial_first() {
    equal_id_collision(
        equal_id_config(4_200_000_002, 4_200_000_001),
        equal_id_config(4_200_000_001, 4_200_000_002),
        Arrival::DialFirst,
    )
    .await;
}
