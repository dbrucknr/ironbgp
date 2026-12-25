//! Issue #643: the connection of an adopted collision candidate fails as the
//! session writes to it.
//!
//! RFC 4271 §8.2.2 `OpenConfirm`, on `TcpConnectionFails` (Event 18): the local
//! system "releases all BGP resources, drops the TCP connection, increments
//! the `ConnectRetryCounter` by 1, (optionally) performs peer oscillation
//! damping if the `DampPeerOscillations` attribute is set to TRUE, and changes
//! its state to Idle." None of the RFCs that update RFC 4271 amends this. The
//! retry is then the `IdleHoldTimer`'s (§8.1.1): 1 s by default, and twice
//! that after another failure (ADR-023).
//!
//! Everything runs on a paused clock. The connections are [`MockTransport`]s;
//! the sockets they replace only give the session the addresses that it
//! compares (§6.8). So a delay is measured exactly, and a session that never
//! retries is found by the end of a day that takes no time.

use std::collections::VecDeque;
use std::sync::Mutex;

use tokio::time::Instant;

use super::*;
use crate::fsm::State;
use crate::message::GracefulRestartFamily;
use ironbgp_types::AfiSafi;

type Dial = tokio::sync::oneshot::Sender<io::Result<TcpStream>>;

pub(super) const SECOND: Duration = Duration::from_secs(1);
/// Longer than every timer of the session together.
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Both ends of a loopback connection. No `await`, so the paused clock cannot
/// move on meanwhile. The second end has to be kept: the first has no peer
/// address once the connection is reset.
fn sockets() -> (TcpStream, std::net::TcpStream) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ours = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let theirs = listener.accept().unwrap().0;
    ours.set_nonblocking(true).unwrap();
    (TcpStream::from_std(ours).unwrap(), theirs)
}

/// A session whose dials the test completes, and whose connections, dialled
/// or accepted, are mocks.
pub(super) struct Bench {
    pub(super) handle: SpawnedSessionHandle,
    dials: mpsc::UnboundedReceiver<Dial>,
    /// A dial seen by [`Self::dials_again`], for [`Self::dial`] to return.
    next_dial: Option<Dial>,
    states: mpsc::UnboundedReceiver<State>,
    validated: mpsc::UnboundedReceiver<State>,
    transports: Arc<Mutex<VecDeque<MockTransport>>>,
    far_ends: Vec<std::net::TcpStream>,
}

impl Bench {
    pub(super) async fn start(config: SessionConfig) -> Self {
        let (mut session, handle) = Session::<MockTransport>::new(config);
        let transports = Arc::new(Mutex::new(VecDeque::<MockTransport>::new()));
        let queue = Arc::clone(&transports);
        session.connect_factory = Some(Box::new(move |_| {
            queue.lock().unwrap().pop_front().expect("no mock queued")
        }));
        let (tx, dials) = mpsc::unbounded_channel();
        session.test_dials = Some(tx);
        let (tx, states) = mpsc::unbounded_channel();
        session.test_fsm_states = Some(tx);
        let (tx, validated) = mpsc::unbounded_channel();
        session.test_candidate_validated = Some(tx);
        tokio::spawn(session.run());
        handle.start().await;
        Self {
            handle,
            dials,
            next_dial: None,
            states,
            validated,
            transports,
            far_ends: vec![],
        }
    }

    /// A connection for the session, and the peer's end of it.
    pub(super) fn connection(&mut self) -> (TcpStream, MockPeer) {
        let (mock, peer) = MockTransport::pair();
        self.transports.lock().unwrap().push_back(mock);
        let (ours, theirs) = sockets();
        self.far_ends.push(theirs);
        (ours, peer)
    }

    /// The session's next dial, and when it was made. What the session
    /// reported before it belongs to an earlier attempt, and is dropped.
    pub(super) async fn dial(&mut self) -> (Dial, Instant) {
        assert!(self.dials_again().await, "the session never dialled again");
        let dial = self.next_dial.take().expect("just checked");
        while self.states.try_recv().is_ok() {}
        while self.validated.try_recv().is_ok() {}
        (dial, Instant::now())
    }

    /// Whether the session dials again by itself, given a day. The dial is
    /// left for [`Self::dial`].
    pub(super) async fn dials_again(&mut self) -> bool {
        if self.next_dial.is_none() {
            let dial = tokio::time::timeout(DAY, self.dials.recv()).await;
            self.next_dial = dial.ok().map(|d| d.expect("session gone"));
        }
        self.next_dial.is_some()
    }

    /// Completes `dial`. The peer's end, which has read our OPEN.
    pub(super) async fn connect(&mut self, dial: Dial) -> MockPeer {
        let (ours, mut peer) = self.connection();
        dial.send(Ok(ours)).unwrap();
        expect_open(&mut peer).await;
        peer
    }

    /// The peer connects to the session.
    pub(super) async fn incoming(&mut self) -> MockPeer {
        let (ours, peer) = self.connection();
        self.handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(ours))
            .await
            .unwrap();
        peer
    }

    /// A collision candidate from the peer. It has read our OPEN.
    pub(super) async fn candidate(&mut self) -> MockPeer {
        let mut peer = self.incoming().await;
        expect_open(&mut peer).await;
        peer
    }

    /// The candidate's OPEN has been accepted, in the state returned.
    pub(super) async fn validated(&mut self) -> State {
        tokio::time::timeout(SECOND, self.validated.recv())
            .await
            .expect("the candidate's OPEN was not accepted")
            .unwrap()
    }

    /// Waits until an input has taken the session to `target`.
    pub(super) async fn reaches(&mut self, target: State) {
        tokio::time::timeout(SECOND, async {
            while self.states.recv().await.expect("session gone") != target {}
        })
        .await
        .unwrap_or_else(|_| panic!("never in {target:?}"));
    }

    pub(super) async fn event(&mut self) -> SessionEvent {
        tokio::time::timeout(SECOND, self.handle.next_event())
            .await
            .expect("no event")
            .expect("session gone")
    }

    pub(super) async fn expect_established(&mut self) {
        let event = self.event().await;
        assert!(matches!(event, SessionEvent::Established(_)), "{event:?}");
    }

    pub(super) fn expect_no_event(&mut self) {
        let event = self.handle.event_rx.try_recv();
        assert!(event.is_err(), "{event:?}");
    }
}

pub(super) async fn next(peer: &mut MockPeer) -> Option<BgpMessage> {
    tokio::time::timeout(SECOND, peer.send_rx.recv())
        .await
        .expect("neither a message nor the close")
}

pub(super) async fn expect_open(peer: &mut MockPeer) {
    let got = next(peer).await;
    assert!(matches!(got, Some(BgpMessage::Open(_))), "{got:?}");
}

pub(super) async fn expect_keepalive(peer: &mut MockPeer) {
    let got = next(peer).await;
    assert!(matches!(got, Some(BgpMessage::Keepalive)), "{got:?}");
}

pub(super) async fn expect_cease(peer: &mut MockPeer, subcode: CeaseError) {
    let got = next(peer).await;
    assert!(
        matches!(&got, Some(BgpMessage::Notification(n))
            if n.error == NotificationError::Cease(subcode)),
        "expected {subcode:?}, got {got:?}"
    );
}

/// What a connection in `OpenSent` answers a NOTIFICATION with: RFC 4271
/// §8.2.2 `OpenSent`, Event 25 among "any other event", "sends the NOTIFICATION
/// with the Error Code Finite State Machine Error". Read, it shows that the
/// session has handled the peer's.
pub(super) async fn expect_fsm_error_in_open_sent(peer: &mut MockPeer) {
    let got = next(peer).await;
    assert!(
        matches!(&got, Some(BgpMessage::Notification(n))
            if n.error == NotificationError::FsmErrorOpenSent),
        "{got:?}"
    );
}

pub(super) fn say(peer: &MockPeer, msg: BgpMessage) {
    peer.recv_tx.send(Ok(msg)).unwrap();
}

/// An OPEN from the peer, whose BGP Identifier (10.0.0.2) is the higher one:
/// the connection it initiates wins a collision.
pub(super) fn open(hold_time: u16, extra: &[Capability]) -> BgpMessage {
    let mut open = peer_open();
    if let BgpMessage::Open(o) = &mut open {
        o.hold_time = hold_time;
        o.capabilities.extend_from_slice(extra);
    }
    open
}

/// The session is in `OpenConfirm` on its next connection.
pub(super) async fn open_confirm(bench: &mut Bench, hold_time: u16) -> MockPeer {
    let (dial, _) = bench.dial().await;
    let mut peer = bench.connect(dial).await;
    say(&peer, open(hold_time, &[]));
    expect_keepalive(&mut peer).await;
    bench.reaches(State::OpenConfirm).await;
    peer
}

// ── A failed write on the adopted candidate ──────────────────────────────────

#[derive(Debug, Clone, Copy)]
enum Adopted {
    /// The session's connection failed in `OpenSent`, and the candidate, whose
    /// OPEN comes after that, carries on.
    InActive,
    /// The candidate's OPEN comes while the session's connection is still in
    /// `OpenSent`: the session goes on over the candidate (#791), and the
    /// other connection is closed after that.
    FromOpenSent,
    /// The candidate wins the collision in `OpenConfirm` (§6.8).
    FromOpenConfirm,
    /// RFC 4724 §5: the peer reconnects while the session is Established. Our
    /// OPEN goes out only at the adoption, so it is the OPEN that fails.
    FromEstablished,
}

/// Has the session adopt a candidate that takes no more writes.
async fn adopt_a_dead_candidate(bench: &mut Bench, route: Adopted, hold_time: u16) {
    match route {
        Adopted::InActive => {
            let (dial, _) = bench.dial().await;
            let primary = bench.connect(dial).await;
            let candidate = bench.candidate().await;
            drop(primary);
            bench.reaches(State::Active).await;
            candidate.fail_send.store(true, Ordering::SeqCst);
            say(&candidate, open(hold_time, &[]));
            assert_eq!(bench.validated().await, State::Active);
        }
        Adopted::FromOpenSent => {
            let (dial, _) = bench.dial().await;
            let primary = bench.connect(dial).await;
            let candidate = bench.candidate().await;
            candidate.fail_send.store(true, Ordering::SeqCst);
            say(&candidate, open(hold_time, &[]));
            assert_eq!(bench.validated().await, State::OpenSent);
            drop(primary);
        }
        Adopted::FromOpenConfirm => {
            let mut primary = open_confirm(bench, hold_time).await;
            let candidate = bench.candidate().await;
            candidate.fail_send.store(true, Ordering::SeqCst);
            say(&candidate, open(hold_time, &[]));
            expect_cease(&mut primary, CeaseError::ConnectionCollisionResolution).await;
        }
        Adopted::FromEstablished => {
            let gr = [Capability::GracefulRestart {
                restart_flags: 0,
                restart_time: 120,
                families: vec![GracefulRestartFamily {
                    afi_safi: AfiSafi::IPV4_UNICAST,
                    forwarding_preserved: false,
                }],
            }];
            let (dial, _) = bench.dial().await;
            let mut primary = bench.connect(dial).await;
            say(&primary, open(hold_time, &gr));
            expect_keepalive(&mut primary).await;
            say(&primary, BgpMessage::Keepalive);
            bench.expect_established().await;
            let candidate = bench.incoming().await;
            candidate.fail_send.store(true, Ordering::SeqCst);
            say(&candidate, open(hold_time, &gr));
            let ended = bench.event().await;
            assert!(matches!(ended, SessionEvent::Terminated(_)), "{ended:?}");
        }
    }
}

/// Event 18 reaches the FSM: the session leaves `OpenConfirm` at once and dials
/// again after the `IdleHoldTime` of one failure, 1 s. The attempt after that
/// is an ordinary one, and its failure waits 2 s: damping counted one.
async fn a_dead_candidate_is_one_failed_attempt(route: Adopted, hold_time: u16) {
    let mut config = test_config();
    config.hold_time = hold_time;
    let mut bench = Bench::start(config).await;
    adopt_a_dead_candidate(&mut bench, route, hold_time).await;
    let failed = Instant::now();

    let (dial, at) = bench.dial().await;
    assert_eq!(at - failed, SECOND, "the IdleHoldTime of one failure");
    bench.expect_no_event();

    let mut peer = bench.connect(dial).await;
    say(&peer, open(hold_time, &[]));
    expect_keepalive(&mut peer).await;
    drop(peer);
    let failed = Instant::now();
    let (dial, at) = bench.dial().await;
    assert_eq!(at - failed, 2 * SECOND, "damping counted one failure");

    let mut peer = bench.connect(dial).await;
    say(&peer, open(hold_time, &[]));
    expect_keepalive(&mut peer).await;
    say(&peer, BgpMessage::Keepalive);
    bench.expect_established().await;
}

#[tokio::test(start_paused = true)]
async fn a_keepalive_that_fails_after_the_connection_was_lost_is_a_failed_attempt() {
    a_dead_candidate_is_one_failed_attempt(Adopted::InActive, 90).await;
}

/// Hold time 0 (§4.2): no `HoldTimer` runs, so nothing else would end the state.
#[tokio::test(start_paused = true)]
async fn a_keepalive_that_fails_after_the_connection_was_lost_with_hold_time_0() {
    a_dead_candidate_is_one_failed_attempt(Adopted::InActive, 0).await;
}

#[tokio::test(start_paused = true)]
async fn a_keepalive_that_fails_on_a_second_connection_is_a_failed_attempt() {
    a_dead_candidate_is_one_failed_attempt(Adopted::FromOpenSent, 90).await;
}

#[tokio::test(start_paused = true)]
async fn a_keepalive_that_fails_on_a_second_connection_with_hold_time_0() {
    a_dead_candidate_is_one_failed_attempt(Adopted::FromOpenSent, 0).await;
}

#[tokio::test(start_paused = true)]
async fn a_keepalive_that_fails_after_a_collision_is_a_failed_attempt() {
    a_dead_candidate_is_one_failed_attempt(Adopted::FromOpenConfirm, 90).await;
}

#[tokio::test(start_paused = true)]
async fn a_keepalive_that_fails_after_a_collision_with_hold_time_0() {
    a_dead_candidate_is_one_failed_attempt(Adopted::FromOpenConfirm, 0).await;
}

#[tokio::test(start_paused = true)]
async fn an_open_that_fails_on_an_adopted_candidate_is_a_failed_attempt() {
    a_dead_candidate_is_one_failed_attempt(Adopted::FromEstablished, 90).await;
}

#[tokio::test(start_paused = true)]
async fn an_open_that_fails_on_an_adopted_candidate_with_hold_time_0() {
    a_dead_candidate_is_one_failed_attempt(Adopted::FromEstablished, 0).await;
}

/// The other write of an adoption: the Cease on the connection that lost. It
/// cannot be written, but that connection is being closed anyway, and the
/// candidate must not pay for it.
#[tokio::test(start_paused = true)]
async fn a_cease_that_fails_on_the_losing_connection_leaves_the_candidate() {
    let mut bench = Bench::start(test_config()).await;
    let primary = open_confirm(&mut bench, 90).await;
    let mut candidate = bench.candidate().await;
    primary.fail_send.store(true, Ordering::SeqCst);
    say(&candidate, open(90, &[]));
    expect_keepalive(&mut candidate).await;
    say(&candidate, BgpMessage::Keepalive);
    bench.expect_established().await;
}
