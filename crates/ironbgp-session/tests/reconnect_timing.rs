//! When a session that has ended starts again by itself, over real loopback
//! TCP and wall-clock time (issues #108 and #225).
//!
//! Expectations, from the RFCs:
//!
//! * RFC 4271 §8.1.1: "`IdleHoldTime` specifies the length of time the BGP peer
//!   is held in the Idle state prior to allowing the next automatic restart."
//!   "An example of `DampPeerOscillations` logic is an increase of the
//!   `IdleHoldTime` value if a BGP peer oscillates connectivity
//!   (connected/disconnected) repeatedly within a time period."
//! * RFC 4271 §8.2.2 Idle: "In this state, BGP FSM refuses all incoming BGP
//!   connections for this peer." On an `AutomaticStart` it "initiates a TCP
//!   connection to the other BGP peer".
//! * RFC 4486 §4: "It is RECOMMENDED that a BGP speaker behave as though the
//!   `DampPeerOscillations` attribute [BGP-4] were true for this peer when
//!   re-trying a BGP connection after the speaker receives a Cease
//!   NOTIFICATION message with a subcode of "Administrative Shutdown", "Peer
//!   De-configured", "Connection Rejected", or "Out of Resources". An
//!   implementation SHOULD impose an upper bound on the number of consecutive
//!   automatic retries. Once this bound is reached, the implementation would
//!   stop re-trying any BGP connections until some administrative
//!   intervention".
//! * RFC 4724 §4.2: "If the session does not get re-established within the
//!   "Restart Time" that the peer advertised previously, the Receiving Speaker
//!   MUST delete all the stale routes from the peer that it is retaining." The
//!   first restart after a loss must come well inside a Restart Time, which
//!   RFC 4724 §3 suggests be "less than or equal to the HOLDTIME carried in
//!   the OPEN" (90 s by default).
//!
//! The deadlines are this implementation's: the default `IdleHoldTime` is 1 s,
//! doubling for a peer that keeps failing.

use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use futures::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::codec::FramedRead;

use ironbgp_session::framing::BgpCodec;
use ironbgp_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
};
use ironbgp_session::transport::{
    DEFAULT_CONNECT_RETRY_TIME, IdleHoldPolicy, SessionCommand, SessionConfig, SessionEvent,
    SessionHandle, SpawnedSessionHandle, spawn,
};

const TIMEOUT: Duration = Duration::from_secs(5);
/// Scheduling slack allowed on top of a hold.
const SLACK: Duration = Duration::from_millis(800);
/// A wait in which no dial is due under the policies used below.
const QUIET: Duration = Duration::from_millis(2500);

fn config(peer_addr: SocketAddr, idle_hold: IdleHoldPolicy) -> SessionConfig {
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
        // The RFC 4271 §10 default: an automatic restart must not wait for it.
        connect_retry_time: DEFAULT_CONNECT_RETRY_TIME,
        idle_hold,
        send_hold_time: ironbgp_session::fsm::SendHoldTime::default(),
    }
}

fn good_open() -> OpenMessage {
    OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: vec![Capability::FourByteAsn(65002)],
    }
}

fn cease(subcode: CeaseError) -> BgpMessage {
    BgpMessage::Notification(NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    })
}

struct Session {
    handle: SpawnedSessionHandle,
    listener: TcpListener,
}

struct Peer {
    reader: FramedRead<OwnedReadHalf, BgpCodec>,
    writer: OwnedWriteHalf,
}

impl Session {
    async fn start(idle_hold: IdleHoldPolicy) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let handle = spawn(config(listener.local_addr().unwrap(), idle_hold));
        handle.start().await;
        Self { handle, listener }
    }

    /// Accepts the session's next dial and reads its OPEN. Returns when the
    /// dial was accepted, as well.
    async fn accept(&self) -> (Peer, Instant) {
        let (stream, _) = tokio::time::timeout(TIMEOUT, self.listener.accept())
            .await
            .expect("the session did not dial the peer")
            .unwrap();
        let at = Instant::now();
        let mut peer = Peer::new(stream);
        assert!(matches!(peer.recv().await, Some(BgpMessage::Open(_))));
        (peer, at)
    }

    async fn established(&mut self) -> Peer {
        let (mut peer, _) = self.accept().await;
        peer.send(BgpMessage::Open(good_open())).await;
        assert_eq!(peer.recv().await, Some(BgpMessage::Keepalive));
        peer.send(BgpMessage::Keepalive).await;
        let event = tokio::time::timeout(TIMEOUT, self.handle.next_event())
            .await
            .expect("timed out waiting for a session event");
        assert!(
            matches!(event, Some(SessionEvent::Established(_))),
            "expected Established, got {event:?}"
        );
        peer
    }

    /// The peer answers the next dial's OPEN with `refusal` and closes.
    /// Returns when the dial was accepted.
    ///
    /// A refusal here is a Cease, so RFC 4271 §8.2.2 `OpenSent`, Event 25:
    /// the session "sends the NOTIFICATION with the Error Code Finite State
    /// Machine Error" (RFC 6608 §4 subcode 1, Data 3) and drops the
    /// connection (issue #391).
    async fn refuse_next(&self, refusal: BgpMessage) -> Instant {
        let (mut peer, at) = self.accept().await;
        peer.send(refusal).await;
        assert_eq!(
            peer.recv().await,
            Some(BgpMessage::Notification(NotificationMessage {
                error: NotificationError::FsmErrorOpenSent,
                data: vec![3],
            })),
            "RFC 4271 §8.2.2 OpenSent, Event 25"
        );
        assert_eq!(peer.recv().await, None, "the session left it open");
        at
    }

    async fn assert_no_dial(&self) {
        assert!(
            tokio::time::timeout(QUIET, self.listener.accept())
                .await
                .is_err(),
            "the session dialled again"
        );
    }
}

impl Peer {
    fn new(stream: TcpStream) -> Self {
        let (r, writer) = stream.into_split();
        Self {
            reader: FramedRead::new(r, BgpCodec::new()),
            writer,
        }
    }

    async fn recv(&mut self) -> Option<BgpMessage> {
        tokio::time::timeout(TIMEOUT, self.reader.next())
            .await
            .expect("timed out waiting for the session")
            .map(|m| m.expect("decode error"))
    }

    async fn send(&mut self, msg: BgpMessage) {
        self.writer.write_all(&msg.encode()).await.unwrap();
    }
}

fn assert_waited(label: &str, waited: Duration, hold: Duration) {
    assert!(
        waited + Duration::from_millis(50) >= hold && waited <= hold + SLACK,
        "{label}: waited {waited:?}, expected {hold:?}"
    );
}

/// Issue #108: the peer drops an Established session. With every timer at
/// its default (a 120 s `ConnectRetryTime`), the session dials again after
/// the 1 s `IdleHoldTime` (RFC 4271 §8.1.1), well inside any RFC 4724 Restart
/// Time.
///
/// Negative control: before the `IdleHoldTimer`, the restart waited the
/// `ConnectRetryTime`, 120 s, and this test timed out.
#[tokio::test]
async fn lost_session_redials_after_the_idle_hold_with_default_timers() {
    let mut session = Session::start(IdleHoldPolicy::default()).await;
    let peer = session.established().await;

    let dropped = Instant::now();
    drop(peer);
    let (_peer, redialled) = session.accept().await;
    assert_waited(
        "redial after the loss",
        redialled - dropped,
        IdleHoldPolicy::DEFAULT_INITIAL,
    );
}

/// Issue #108: the peer redials at once, while the session is still Idle.
/// RFC 4271 §8.2.2 Idle: "In this state, BGP FSM refuses all incoming BGP
/// connections for this peer." The connection is closed promptly, not held
/// open unanswered, and the session then reaches the peer itself after the
/// `IdleHoldTime`.
#[tokio::test]
async fn a_redial_during_the_idle_hold_is_refused_promptly() {
    let mut session = Session::start(IdleHoldPolicy::default()).await;
    let peer = session.established().await;
    drop(peer);

    // The peer's redial, delivered as the daemon's listener would.
    let ours = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let theirs = TcpStream::connect(ours.local_addr().unwrap())
        .await
        .unwrap();
    let (accepted, _) = ours.accept().await.unwrap();
    // Let the session see the loss first.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let sent = Instant::now();
    session
        .handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(accepted))
        .await
        .unwrap();
    let mut redial = Peer::new(theirs);
    assert_eq!(redial.recv().await, None, "an Idle session answered");
    assert!(
        sent.elapsed() < Duration::from_millis(500),
        "refused after {:?}",
        sent.elapsed()
    );

    let (_peer, _) = session.accept().await;
}

/// RFC 4271 §8.1.1 `DampPeerOscillations`: a peer that fails every session
/// gets a hold that doubles each time, up to the maximum. A Cease the RFC
/// 4486 §4 bound does not cover (Administrative Reset) is retried without
/// end.
#[tokio::test]
async fn a_peer_that_keeps_failing_is_damped() {
    let session = Session::start(IdleHoldPolicy {
        initial: Duration::from_secs(1),
        max: Duration::from_secs(2),
        cease_retry_limit: NonZeroU32::new(1),
    })
    .await;
    let reset = || cease(CeaseError::AdministrativeReset);
    let mut at = session.refuse_next(reset()).await;
    for (n, hold) in [1, 2, 2].into_iter().enumerate() {
        let next = session.refuse_next(reset()).await;
        assert_waited(
            &format!("retry {}", n + 1),
            next - at,
            Duration::from_secs(hold),
        );
        at = next;
    }
}

/// RFC 4486 §4: after a Cease "Connection Rejected", retries are damped and
/// bounded. With a limit of 2, the session retries twice, then stops dialling
/// "until some administrative intervention": a `ManualStart` dials at once.
///
/// Negative control: before the bound, the session retried for ever.
#[tokio::test]
async fn rfc4486_4_refused_sessions_stop_at_the_retry_bound_until_started() {
    let session = Session::start(IdleHoldPolicy {
        initial: Duration::from_secs(1),
        max: Duration::from_secs(1),
        cease_retry_limit: NonZeroU32::new(2),
    })
    .await;
    let rejected = || cease(CeaseError::ConnectionRejected);
    session.refuse_next(rejected()).await;
    session.refuse_next(rejected()).await;
    session.refuse_next(rejected()).await;
    session.assert_no_dial().await;

    let started = Instant::now();
    session.handle.start().await;
    let at = session.refuse_next(rejected()).await;
    assert!(
        at - started < Duration::from_millis(500),
        "{:?}",
        at - started
    );

    // The intervention ends the bound: counting starts over, so the
    // refusal of the started session is retried twice again, and only then
    // does the session stop. Negative control: a start that left the count
    // at the bound stopped after the first refusal here.
    session.refuse_next(rejected()).await;
    session.refuse_next(rejected()).await;
    session.assert_no_dial().await;
}

/// RFC 8538 §3.1: a Hard Reset carries the code and subcode of the
/// NOTIFICATION it wraps, so a Hard Reset of an Administrative Shutdown is
/// bounded like the Administrative Shutdown.
#[tokio::test]
async fn rfc4486_4_a_hard_reset_of_an_administrative_shutdown_is_bounded() {
    let session = Session::start(IdleHoldPolicy {
        initial: Duration::from_secs(1),
        max: Duration::from_secs(1),
        cease_retry_limit: NonZeroU32::new(1),
    })
    .await;
    let shutdown = || {
        BgpMessage::Notification(
            NotificationMessage {
                error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
                data: vec![],
            }
            .into_hard_reset(),
        )
    };
    session.refuse_next(shutdown()).await;
    session.refuse_next(shutdown()).await;
    session.assert_no_dial().await;
}
