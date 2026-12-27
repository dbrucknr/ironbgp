//! Issue #165: a staged collision candidate whose session's own connection
//! fails to Idle.
//!
//! Each expectation comes from RFC 4271 (fetched from
//! <https://www.rfc-editor.org/rfc/rfc4271.txt>) and the RFCs that amend the
//! clauses used, not from what the code did:
//!
//! - §8.2.1: "For each incoming connection, a state machine MUST be
//!   instantiated", "Each FSM corresponds to exactly one TCP connection", and
//!   §8.2.1.2: "There is one FSM per BGP connection." The candidate's machine
//!   sent our OPEN when the connection completed (§8.2.2 Connect/Active, Event
//!   16 or 17) and is in `OpenSent`. The failure of the other connection is an
//!   event of the other connection's machine, not of this one.
//! - §8.2.2 `OpenSent`, Event 19: on a valid OPEN the local system "sends a
//!   KEEPALIVE message ... changes its state to `OpenConfirm`". `OpenConfirm`,
//!   Event 26: on a KEEPALIVE it "changes its state to Established" (RFC 9687
//!   §4 adds starting the `SendHoldTimer` to this transition; nothing else).
//!   So the candidate is Established only once its OPEN has been answered with
//!   our KEEPALIVE and its own KEEPALIVE has arrived.
//! - §6.8: "a connection collision cannot be detected with connections that
//!   are in Idle, Connect, or Active states". Once the session's connection
//!   has failed there is nothing left for the candidate to collide with.
//!   RFC 6286 §2.3 amends §6.8 only for identical BGP Identifiers, which these
//!   tests do not use.
//! - §8.2.2 Idle: "Any other event (Events 9-12, 15-28) received in the Idle
//!   state does not cause change in the state of the local system." The
//!   session's single state machine cannot take the candidate's connection
//!   (Event 17) or OPEN (Event 19) while Idle; before #165 it installed the
//!   candidate anyway and left it unanswered. Idle is left without dialling by
//!   Event 5 (`AutomaticStart_with_PassiveTcpEstablishment`): "listens for a
//!   connection that may be initiated by the remote peer, and changes its
//!   state to Active."
//! - §8.2.2 Idle: "In this state, BGP FSM refuses all incoming BGP connections
//!   for this peer." When the session is to stay down (no automatic restart
//!   pending), the candidate is refused. RFC 4486 §4: "If a BGP speaker decides
//!   to disallow a BGP connection ... after the speaker accepts a transport
//!   protocol connection, then the BGP speaker SHOULD send a NOTIFICATION
//!   message with the Error Code Cease and the Error Subcode 'Connection
//!   Rejected'."
//! - §8.2.2 `OpenConfirm`, "any other event (Events 9, 12-13, 20, 27-28)":
//!   "sends a NOTIFICATION with a code of Finite State Machine Error", subcode
//!   "Receive Unexpected Message in `OpenConfirm` State" with the message type as
//!   data (RFC 6608 §4), and Idle.
//!
//! Local BGP Identifier is 10.0.0.1 throughout.

use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use super::link::FramedBgpTransport;
use super::{
    DEFAULT_CONNECT_RETRY_TIME, Session, SessionCommand, SessionConfig, SessionEvent,
    SessionHandle, SpawnedSessionHandle, TerminationReason,
};
use crate::fsm::{RequiredCapability, State};
use crate::message::{
    BgpMessage, Capability, CeaseError, MsgHeaderError, NotificationError, NotificationMessage,
    OpenMessage, OpenMsgError, UpdateMessage,
};
use crate::mutants::{Mutant, activate};

type Dial = oneshot::Sender<io::Result<TcpStream>>;

const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const HIGHER_PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const LOWER_PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 0);
/// Bounds a wait for something the session does at once.
const STEP: Duration = Duration::from_secs(2);
/// Bounds a wait for an automatic restart: the `IdleHoldTime` starts at 1 s
/// and doubles for a session that keeps failing.
const RESTART: Duration = Duration::from_secs(10);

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

fn open_with(bgp_id: Ipv4Addr, capabilities: Vec<Capability>) -> BgpMessage {
    BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id,
        capabilities,
    })
}

fn open(bgp_id: Ipv4Addr) -> BgpMessage {
    open_with(bgp_id, vec![Capability::FourByteAsn(65002)])
}

/// A real-TCP session whose dials are held by the test, with the session's
/// test hooks: the state after each input, and the state in which each
/// candidate OPEN was validated.
struct Observed {
    handle: SpawnedSessionHandle,
    dials: mpsc::UnboundedReceiver<Dial>,
    validated: mpsc::UnboundedReceiver<State>,
    states: mpsc::UnboundedReceiver<State>,
}

fn spawn_observed(config: SessionConfig) -> Observed {
    let (mut session, handle) = Session::<FramedBgpTransport>::new(config);
    session.connect_factory = Some(Box::new(FramedBgpTransport::from_stream));
    let (dials_tx, dials) = mpsc::unbounded_channel();
    session.test_dials = Some(dials_tx);
    let (validated_tx, validated) = mpsc::unbounded_channel();
    session.test_candidate_validated = Some(validated_tx);
    let (states_tx, states) = mpsc::unbounded_channel();
    session.test_fsm_states = Some(states_tx);
    tokio::spawn(session.run());
    Observed {
        handle,
        dials,
        validated,
        states,
    }
}

impl Observed {
    async fn next_dial(&mut self) -> Dial {
        tokio::time::timeout(RESTART, self.dials.recv())
            .await
            .expect("the session did not dial")
            .expect("session gone")
    }

    async fn wait_for_state(&mut self, target: State) {
        tokio::time::timeout(RESTART, async {
            while let Some(state) = self.states.recv().await {
                if state == target {
                    return;
                }
            }
            panic!("session gone before reaching {target:?}");
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {target:?}"));
    }

    async fn next_event(&mut self) -> SessionEvent {
        tokio::time::timeout(STEP, self.handle.next_event())
            .await
            .expect("timed out waiting for a session event")
            .expect("session ended")
    }

    /// No event is waiting. Checked right after an observation that the
    /// session has finished the step that could have produced one.
    fn no_event_yet(&mut self, context: &str) {
        let event = self.handle.event_rx.try_recv();
        assert!(event.is_err(), "{context}: got {event:?}");
    }

    async fn hand_over(&self, inbound: TcpStream) {
        self.handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(inbound))
            .await
            .unwrap();
    }
}

/// A loopback TCP pair: the session's end, and the test's raw end.
async fn raw_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (ours, theirs) = tokio::join!(TcpStream::connect(addr), listener.accept());
    (ours.unwrap(), theirs.unwrap().0)
}

/// A loopback TCP pair: the session's end, and the test's end as a peer.
async fn pair() -> (TcpStream, FramedBgpTransport) {
    let (ours, theirs) = raw_pair().await;
    (ours, FramedBgpTransport::from_stream(theirs))
}

/// A header with the all-ones Marker, the given Length and Type, then `body`.
fn raw_message(length: u16, message_type: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0xFF; 16];
    bytes.extend(length.to_be_bytes());
    bytes.push(message_type);
    bytes.extend(body);
    bytes
}

async fn recv(peer: &mut FramedBgpTransport) -> Option<BgpMessage> {
    tokio::time::timeout(STEP, peer.recv())
        .await
        .expect("timed out waiting on the connection")
        .map(|m| m.expect("decode error"))
}

/// What the session does next on a connection.
#[derive(Debug)]
enum Answer {
    Message(BgpMessage),
    Closed,
    /// Nothing within [`STEP`], the connection still open: the half-open
    /// connection of #165.
    Silent,
}

async fn answer(peer: &mut FramedBgpTransport) -> Answer {
    match tokio::time::timeout(STEP, peer.recv()).await {
        Err(_) => Answer::Silent,
        Ok(None) => Answer::Closed,
        Ok(Some(msg)) => Answer::Message(msg.expect("decode error")),
    }
}

/// Our OPEN, the first thing on a connection the session has.
async fn expect_our_open(peer: &mut FramedBgpTransport) {
    let msg = recv(peer).await;
    assert!(
        matches!(msg, Some(BgpMessage::Open(ref o)) if o.bgp_id == LOCAL_ID),
        "§8.2.2 Event 16/17: the connection gets our OPEN, got {msg:?}"
    );
}

/// The next message on `peer` is a NOTIFICATION with `error`, then the close.
async fn expect_closed_with(peer: &mut FramedBgpTransport, error: &NotificationError) {
    let msg = recv(peer).await;
    assert!(
        matches!(msg, Some(BgpMessage::Notification(ref n)) if n.error == *error),
        "expected a NOTIFICATION with {error:?}, got {msg:?}"
    );
    let closed = recv(peer).await;
    assert!(closed.is_none(), "expected the close, got {closed:?}");
}

/// Reads what is left on a connection the session has dropped, to its close.
async fn drain_to_close(peer: &mut FramedBgpTransport) {
    tokio::time::timeout(STEP, async { while peer.recv().await.is_some() {} })
        .await
        .expect("the connection must be closed");
}

/// How the session's own connection fails.
#[derive(Debug, Clone, Copy)]
enum Failure {
    /// A message that does not decode (#397): a header whose Marker is not
    /// all ones. RFC 4271 §6.1: "Connection Not Synchronized"; §8.2.2
    /// `OpenSent`, Event 21: "changes its state to Idle".
    DecodeError,
    /// The peer closes it with Cease / Connection Collision Resolution, before
    /// any OPEN of its own on it: it resolved the collision early, from the
    /// BGP Identifier it knows "by means outside of the protocol" (§6.8), with
    /// `DelayOpen` and `SendNOTIFICATIONwithoutOPEN` (§8.1.1). §8.2.2
    /// `OpenSent`, Event 25, among "any other event": "changes its state to
    /// Idle".
    PeerResolvedCollision,
    /// The peer refuses the Capabilities parameter: OPEN Message Error /
    /// Unsupported Optional Parameter. RFC 5492 §3 has the *next* connection's
    /// OPEN omit it; the candidate already has an OPEN that carries it.
    CapabilitiesRefused,
}

impl Failure {
    async fn inflict(self, primary: &mut TcpStream) {
        let bytes = match self {
            Self::DecodeError => {
                let mut bytes = raw_message(19, 4, &[]);
                bytes[0] = 0;
                bytes
            }
            Self::PeerResolvedCollision => raw_message(21, 3, &[6, 7]),
            Self::CapabilitiesRefused => raw_message(21, 3, &[2, 4]),
        };
        primary.write_all(&bytes).await.unwrap();
    }
}

/// Which the session handles first: the candidate's OPEN, or the failure of
/// its own connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    CandidateOpenFirst,
    FailureFirst,
}

/// Starts the session, completes its dial (the session's connection, in
/// `OpenSent`), stages an inbound candidate, and fails the session's
/// connection with `failure`, the candidate's OPEN `candidate_open` going in
/// `order`. Returns the candidate's peer end, which has read our OPEN, once
/// the session has handled both. Waits only on observations.
///
/// With the candidate's OPEN first the session goes on over the candidate
/// (#791), so the failure does not take it to Idle.
async fn fail_primary_with_candidate_staged(
    obs: &mut Observed,
    failure: Failure,
    order: Order,
    candidate_open: BgpMessage,
) -> FramedBgpTransport {
    obs.handle.start().await;
    let dial = obs.next_dial().await;
    let (ours, mut primary) = raw_pair().await;
    dial.send(Ok(ours)).unwrap();
    obs.wait_for_state(State::OpenSent).await;

    let (incoming, mut candidate) = pair().await;
    obs.hand_over(incoming).await;
    expect_our_open(&mut candidate).await;

    match order {
        Order::CandidateOpenFirst => {
            candidate.send(candidate_open).await.unwrap();
            let state = tokio::time::timeout(STEP, obs.validated.recv())
                .await
                .expect("the candidate's OPEN was not validated")
                .unwrap();
            assert_eq!(state, State::OpenSent, "validated while the primary lives");
            failure.inflict(&mut primary).await;
        }
        Order::FailureFirst => {
            failure.inflict(&mut primary).await;
            obs.wait_for_state(State::Idle).await;
            candidate.send(candidate_open).await.unwrap();
            let state = tokio::time::timeout(STEP, obs.validated.recv())
                .await
                .expect("the candidate's OPEN was not validated")
                .unwrap();
            assert_eq!(state, State::Idle, "validated with the primary gone");
        }
    }

    // The session's connection is gone, with the answer §8.2.2 gives the
    // failure (nothing for a NOTIFICATION, §6.4).
    let mut primary = FramedBgpTransport::from_stream(primary);
    expect_our_open(&mut primary).await;
    if let Failure::DecodeError = failure {
        expect_closed_with(
            &mut primary,
            &NotificationError::MessageHeader(MsgHeaderError::ConnectionNotSynchronized),
        )
        .await;
    } else {
        drain_to_close(&mut primary).await;
    }
    candidate
}

/// The candidate completes its own handshake: our KEEPALIVE answers its OPEN
/// (no second OPEN: one went out when it was staged), the session is not
/// Established until the candidate's KEEPALIVE arrives, and then it is,
/// over the candidate. Returns what the candidate got instead of the
/// KEEPALIVE, for the negative controls.
async fn candidate_completes(obs: &mut Observed, candidate: &mut FramedBgpTransport) -> Answer {
    let got = answer(candidate).await;
    if !matches!(got, Answer::Message(BgpMessage::Keepalive)) {
        return got;
    }
    // §8.2.2 OpenConfirm: Established only on Event 26.
    obs.no_event_yet("Established before the candidate's KEEPALIVE");
    candidate.send(BgpMessage::Keepalive).await.unwrap();
    let event = obs.next_event().await;
    assert!(
        matches!(event, SessionEvent::Established(_)),
        "expected Established over the candidate, got {event:?}"
    );
    got
}

/// Exactly one session, over `peer`'s connection: no further event is
/// waiting, and the stop's Cease goes out on `peer`.
async fn expect_session_held_over(obs: &mut Observed, peer: &mut FramedBgpTransport) {
    obs.no_event_yet("a second session event");
    obs.handle.stop().await;
    expect_closed_with(
        peer,
        &NotificationError::Cease(CeaseError::AdministrativeShutdown),
    )
    .await;
    let event = obs.next_event().await;
    assert!(
        matches!(
            event,
            SessionEvent::Terminated(TerminationReason::OperatorStop(_))
        ),
        "{event:?}"
    );
}

async fn expect_candidate_completes(failure: Failure, order: Order) {
    let mut obs = spawn_observed(config());
    let mut candidate =
        fail_primary_with_candidate_staged(&mut obs, failure, order, open(HIGHER_PEER_ID)).await;
    let got = candidate_completes(&mut obs, &mut candidate).await;
    assert!(
        matches!(got, Answer::Message(BgpMessage::Keepalive)),
        "{failure:?}, {order:?}: §8.2.2 OpenSent Event 19, the candidate's OPEN \
         is answered with a KEEPALIVE; got {got:?}"
    );
    expect_session_held_over(&mut obs, &mut candidate).await;
}

/// The #397 path: a decode error on the first connection once the candidate's
/// OPEN has been accepted. The candidate completes its handshake.
#[tokio::test]
async fn decode_error_after_the_candidates_open_lets_the_candidate_complete() {
    expect_candidate_completes(Failure::DecodeError, Order::CandidateOpenFirst).await;
}

/// The same, with the candidate's OPEN read after the session went Idle.
/// Before #165 this order rejected the candidate (it could not pair with a
/// connection that was gone), and the other order adopted it half-open.
#[tokio::test]
async fn decode_error_before_the_candidates_open_lets_the_candidate_complete() {
    expect_candidate_completes(Failure::DecodeError, Order::FailureFirst).await;
}

/// #224: what the refusal asks of the next OPEN must not change the one the
/// candidate has had, or it would get a second, "unexpected message" there
/// (RFC 6608 §4).
#[tokio::test]
async fn a_candidate_completes_after_the_peer_refuses_our_capabilities() {
    for order in [Order::CandidateOpenFirst, Order::FailureFirst] {
        expect_candidate_completes(Failure::CapabilitiesRefused, order).await;
    }
}

/// #224: the peer refuses the Capabilities parameter on the candidate only, and
/// the session's own connection then fails for another reason. RFC 5492 §3's
/// next OPEN, without the parameter, is owed all the same.
#[tokio::test]
async fn a_refusal_on_the_candidate_alone_gets_the_open_without_capabilities() {
    let mut obs = spawn_observed(config());
    obs.handle.start().await;
    let dial = obs.next_dial().await;
    let (ours, mut primary) = raw_pair().await;
    dial.send(Ok(ours)).unwrap();
    obs.wait_for_state(State::OpenSent).await;

    let (incoming, mut candidate) = pair().await;
    obs.hand_over(incoming).await;
    expect_our_open(&mut candidate).await;
    candidate
        .send(BgpMessage::Notification(NotificationMessage {
            error: NotificationError::OpenMessage(OpenMsgError::UnsupportedOptionalParameter),
            data: vec![],
        }))
        .await
        .unwrap();
    // §8.2.2 OpenSent, Event 25. Read here, so the refusal has been handled.
    expect_closed_with(&mut candidate, &NotificationError::FsmErrorOpenSent).await;

    Failure::DecodeError.inflict(&mut primary).await;
    obs.wait_for_state(State::Idle).await;
    let dial = obs.next_dial().await;
    let (ours, mut next) = pair().await;
    dial.send(Ok(ours)).unwrap();
    let msg = recv(&mut next).await;
    assert!(
        matches!(msg, Some(BgpMessage::Open(ref o)) if o.capabilities.is_empty()),
        "{msg:?}"
    );
}

/// A candidate that cannot complete: after our KEEPALIVE it sends an UPDATE.
/// §8.2.2 `OpenConfirm`, Event 27 among "any other event": FSM Error, subcode
/// 2 (RFC 6608 §4) with the UPDATE type as data, and Idle. The session then
/// starts again by itself and is established normally over a new dial.
#[tokio::test]
async fn candidate_that_cannot_complete_is_closed_and_the_session_restarts() {
    for order in [Order::CandidateOpenFirst, Order::FailureFirst] {
        candidate_that_cannot_complete(order).await;
    }
}

async fn candidate_that_cannot_complete(order: Order) {
    let mut obs = spawn_observed(config());
    let mut candidate = fail_primary_with_candidate_staged(
        &mut obs,
        Failure::DecodeError,
        order,
        open(HIGHER_PEER_ID),
    )
    .await;
    let ka = recv(&mut candidate).await;
    assert!(matches!(ka, Some(BgpMessage::Keepalive)), "got {ka:?}");
    obs.no_event_yet("Established before the candidate's KEEPALIVE");

    candidate
        .send(BgpMessage::Update(UpdateMessage {
            withdrawn: vec![],
            attributes: vec![],
            announced: vec![],
        }))
        .await
        .unwrap();
    let msg = recv(&mut candidate).await;
    assert!(
        matches!(
            msg,
            Some(BgpMessage::Notification(NotificationMessage {
                error: NotificationError::FsmErrorOpenConfirm,
                ref data,
            })) if data == &[2]
        ),
        "RFC 6608 §4: FSM Error / unexpected message in OpenConfirm, data the type; got {msg:?}"
    );
    assert!(recv(&mut candidate).await.is_none(), "then the close");
    obs.no_event_yet("no session was established");

    // Re-established normally: the IdleHoldTimer restarts the session, which
    // dials (§8.2.2 Idle, Event 13 as Event 3).
    let dial = obs.next_dial().await;
    let (ours, mut peer) = pair().await;
    dial.send(Ok(ours)).unwrap();
    expect_our_open(&mut peer).await;
    peer.send(open(HIGHER_PEER_ID)).await.unwrap();
    let ka = recv(&mut peer).await;
    assert!(matches!(ka, Some(BgpMessage::Keepalive)), "got {ka:?}");
    peer.send(BgpMessage::Keepalive).await.unwrap();
    let event = obs.next_event().await;
    assert!(matches!(event, SessionEvent::Established(_)), "{event:?}");
    expect_session_held_over(&mut obs, &mut peer).await;
}

/// The session's connection fails in a way that is not retried: the peer's
/// OPEN lacks a required capability (RFC 5492 §3: "such peering SHOULD NOT be
/// re-established automatically"). The session stays in Idle, which "refuses
/// all incoming BGP connections for this peer", so the candidate, whose OPEN
/// comes after that, gets Cease / Connection Rejected (RFC 4486 §4) and does
/// not start the session.
async fn expect_held_down_session_rejects_the_candidate() {
    let mut cfg = config();
    cfg.required_capabilities = vec![RequiredCapability::RouteRefresh];
    let mut obs = spawn_observed(cfg);
    obs.handle.start().await;
    let dial = obs.next_dial().await;
    let (ours, mut primary) = pair().await;
    dial.send(Ok(ours)).unwrap();
    expect_our_open(&mut primary).await;

    let (incoming, mut candidate) = pair().await;
    obs.hand_over(incoming).await;
    expect_our_open(&mut candidate).await;

    primary.send(open(HIGHER_PEER_ID)).await.unwrap();
    expect_closed_with(
        &mut primary,
        &NotificationError::OpenMessage(crate::message::OpenMsgError::UnsupportedCapability),
    )
    .await;
    obs.wait_for_state(State::Idle).await;

    candidate
        .send(open_with(
            HIGHER_PEER_ID,
            vec![Capability::FourByteAsn(65002), Capability::RouteRefresh],
        ))
        .await
        .unwrap();
    let state = tokio::time::timeout(STEP, obs.validated.recv())
        .await
        .expect("the candidate's OPEN was not validated")
        .unwrap();
    assert_eq!(state, State::Idle);
    expect_closed_with(
        &mut candidate,
        &NotificationError::Cease(CeaseError::ConnectionRejected),
    )
    .await;
    obs.no_event_yet("the held-down session must not be established");
}

#[tokio::test]
async fn session_held_down_after_its_connection_fails_rejects_the_candidate() {
    expect_held_down_session_rejects_the_candidate().await;
}

/// The same two OPENs, the acceptable one first. The candidate's machine is in
/// `OpenConfirm` (§8.2.2 `OpenSent`, Event 19) when the other connection's OPEN
/// is refused, which is an event of that connection's machine alone
/// (§8.2.1.2: "There is one FSM per BGP connection"). So the session is not
/// held down, and is Established over the candidate.
#[tokio::test]
async fn a_refused_open_on_the_connection_set_aside_does_not_hold_the_session_down() {
    let mut cfg = config();
    cfg.required_capabilities = vec![RequiredCapability::RouteRefresh];
    let mut obs = spawn_observed(cfg);
    obs.handle.start().await;
    let dial = obs.next_dial().await;
    let (ours, mut primary) = pair().await;
    dial.send(Ok(ours)).unwrap();
    expect_our_open(&mut primary).await;

    let (incoming, mut candidate) = pair().await;
    obs.hand_over(incoming).await;
    expect_our_open(&mut candidate).await;
    candidate
        .send(open_with(
            HIGHER_PEER_ID,
            vec![Capability::FourByteAsn(65002), Capability::RouteRefresh],
        ))
        .await
        .unwrap();
    let ka = recv(&mut candidate).await;
    assert!(matches!(ka, Some(BgpMessage::Keepalive)), "got {ka:?}");

    primary.send(open(HIGHER_PEER_ID)).await.unwrap();
    expect_closed_with(
        &mut primary,
        &NotificationError::OpenMessage(OpenMsgError::UnsupportedCapability),
    )
    .await;

    candidate.send(BgpMessage::Keepalive).await.unwrap();
    let event = obs.next_event().await;
    assert!(matches!(event, SessionEvent::Established(_)), "{event:?}");
    expect_session_held_over(&mut obs, &mut candidate).await;
}

// ── Simultaneous dial on reconnect ──────────────────────────────────────────
//
// A session was established; the peer restarts, and the session's automatic
// restart dials it while the restarted peer dials the session. The peer
// resolves the collision itself as early as §6.8 allows: it knows our BGP
// Identifier by configuration ("A BGP speaker MAY also examine connections in
// an OpenSent state if it knows the BGP Identifier of the peer by means
// outside of the protocol"), delays its OPEN (§8.1.1 `DelayOpen`) on the
// connection it will close, and closes that one with a Cease
// (`OpenCollisionDump`, Event 23, "sends a NOTIFICATION with a Cease") before
// any OPEN on it (`SendNOTIFICATIONwithoutOPEN`). It keeps "the connection
// initiated by the BGP speaker with the higher-valued BGP Identifier".
//
// The session sees the closed connection fail either after it has gone on over
// that survivor (its OPEN came first, #791) or before the survivor's OPEN, and
// then from Idle. The final state must be one Established session over the
// survivor. (Two of this implementation's sessions resolve on OPEN receipt
// and never reach this state; they are covered by `late_dial_tests`.)

/// Establishes the session, then has the peer restart: its connection
/// closes, and the session's automatic restart dials again. Returns that
/// dial, held.
async fn established_then_peer_restarts(obs: &mut Observed, peer_id: Ipv4Addr) -> Dial {
    obs.handle.start().await;
    let dial = obs.next_dial().await;
    let (ours, mut before) = pair().await;
    dial.send(Ok(ours)).unwrap();
    expect_our_open(&mut before).await;
    before.send(open(peer_id)).await.unwrap();
    let ka = recv(&mut before).await;
    assert!(matches!(ka, Some(BgpMessage::Keepalive)), "got {ka:?}");
    before.send(BgpMessage::Keepalive).await.unwrap();
    let event = obs.next_event().await;
    assert!(matches!(event, SessionEvent::Established(_)), "{event:?}");

    drop(before);
    let event = obs.next_event().await;
    assert!(matches!(event, SessionEvent::Terminated(_)), "{event:?}");
    let dial = obs.next_dial().await;
    // Past the states of the first session, to the restart's Connect.
    obs.wait_for_state(State::Idle).await;
    obs.wait_for_state(State::Connect).await;
    dial
}

/// The peer closes `loser`, the session's connection, and sends its OPEN on
/// `survivor`, the candidate, in `order`.
async fn fail_and_open(
    obs: &mut Observed,
    order: Order,
    loser: &mut TcpStream,
    survivor: &mut FramedBgpTransport,
    peer_id: Ipv4Addr,
) {
    let expected = match order {
        Order::CandidateOpenFirst => State::OpenSent,
        Order::FailureFirst => {
            Failure::PeerResolvedCollision.inflict(loser).await;
            obs.wait_for_state(State::Idle).await;
            State::Idle
        }
    };
    survivor.send(open(peer_id)).await.unwrap();
    let state = tokio::time::timeout(STEP, obs.validated.recv())
        .await
        .expect("the candidate's OPEN was not validated")
        .unwrap();
    assert_eq!(state, expected);
    if order == Order::CandidateOpenFirst {
        Failure::PeerResolvedCollision.inflict(loser).await;
    }
}

/// The peer has the higher identifier: its dial (inbound here) survives. The
/// session's dial completes first and is its connection; the peer's arrives
/// as a candidate.
async fn reconnect_collision_peer_higher(
    obs: &mut Observed,
    order: Order,
) -> (Answer, FramedBgpTransport) {
    let dial = established_then_peer_restarts(obs, HIGHER_PEER_ID).await;
    let (ours, mut by_us) = raw_pair().await;
    dial.send(Ok(ours)).unwrap();
    obs.wait_for_state(State::OpenSent).await;

    let (incoming, mut by_peer) = pair().await;
    obs.hand_over(incoming).await;
    expect_our_open(&mut by_peer).await;
    fail_and_open(obs, order, &mut by_us, &mut by_peer, HIGHER_PEER_ID).await;
    let mut by_us = FramedBgpTransport::from_stream(by_us);
    expect_our_open(&mut by_us).await;
    drain_to_close(&mut by_us).await;

    (candidate_completes(obs, &mut by_peer).await, by_peer)
}

/// The session has the higher identifier: its dial survives. The peer's dial
/// arrives first and is adopted (Connect, Event 17); the session's own dial
/// then completes as a candidate (§8.2.2 `OpenSent`, Event 16, "tracked per
/// Connection Collision processing").
async fn reconnect_collision_peer_lower(
    obs: &mut Observed,
    order: Order,
) -> (Answer, FramedBgpTransport) {
    let dial = established_then_peer_restarts(obs, LOWER_PEER_ID).await;
    let (incoming, mut by_peer) = raw_pair().await;
    obs.hand_over(incoming).await;
    obs.wait_for_state(State::OpenSent).await;

    let (ours, mut by_us) = pair().await;
    dial.send(Ok(ours)).unwrap();
    expect_our_open(&mut by_us).await;
    fail_and_open(obs, order, &mut by_peer, &mut by_us, LOWER_PEER_ID).await;
    let mut by_peer = FramedBgpTransport::from_stream(by_peer);
    expect_our_open(&mut by_peer).await;
    drain_to_close(&mut by_peer).await;

    (candidate_completes(obs, &mut by_us).await, by_us)
}

/// Peer 10.0.0.2 > local 10.0.0.1: one Established session, over the
/// connection the peer initiated.
#[tokio::test]
async fn reconnect_collision_keeps_the_higher_peers_connection() {
    for order in [Order::CandidateOpenFirst, Order::FailureFirst] {
        let mut obs = spawn_observed(config());
        let (got, mut survivor) = reconnect_collision_peer_higher(&mut obs, order).await;
        assert!(
            matches!(got, Answer::Message(BgpMessage::Keepalive)),
            "{order:?}: §6.8's survivor must complete its handshake, got {got:?}"
        );
        expect_session_held_over(&mut obs, &mut survivor).await;
    }
}

/// Peer 10.0.0.0 < local 10.0.0.1: one Established session, over the
/// connection the session initiated.
#[tokio::test]
async fn reconnect_collision_keeps_the_local_speakers_connection() {
    for order in [Order::CandidateOpenFirst, Order::FailureFirst] {
        let mut obs = spawn_observed(config());
        let (got, mut survivor) = reconnect_collision_peer_lower(&mut obs, order).await;
        assert!(
            matches!(got, Answer::Message(BgpMessage::Keepalive)),
            "{order:?}: §6.8's survivor must complete its handshake, got {got:?}"
        );
        expect_session_held_over(&mut obs, &mut survivor).await;
    }
}

// ── Negative controls ───────────────────────────────────────────────────────

/// With the pre-#165 behaviour switched on (the candidate installed while the
/// session stays Idle), the check above sees the half-open connection: open,
/// and never answered. Only a candidate whose OPEN comes after the failure is
/// adopted from Idle.
#[tokio::test]
async fn negative_control_decode_error_path_catches_half_open_adoption() {
    let _on = activate(Mutant::HalfOpenAdoptionInIdle);
    let mut obs = spawn_observed(config());
    let mut candidate = fail_primary_with_candidate_staged(
        &mut obs,
        Failure::DecodeError,
        Order::FailureFirst,
        open(HIGHER_PEER_ID),
    )
    .await;
    let got = candidate_completes(&mut obs, &mut candidate).await;
    assert!(matches!(got, Answer::Silent), "got {got:?}");
}

/// As above, for both reconnect collisions.
#[tokio::test]
async fn negative_control_reconnect_collisions_catch_half_open_adoption() {
    let _on = activate(Mutant::HalfOpenAdoptionInIdle);
    let mut obs = spawn_observed(config());
    let (got, _) = reconnect_collision_peer_higher(&mut obs, Order::FailureFirst).await;
    assert!(matches!(got, Answer::Silent), "peer higher: got {got:?}");

    let mut obs = spawn_observed(config());
    let (got, _) = reconnect_collision_peer_lower(&mut obs, Order::FailureFirst).await;
    assert!(matches!(got, Answer::Silent), "peer lower: got {got:?}");
}

/// With no check that an automatic restart is pending, a session held down
/// is started again by the candidate: it is answered with a KEEPALIVE
/// instead of the Cease the held-down test expects.
#[tokio::test]
#[should_panic(
    expected = "expected a NOTIFICATION with Cease(ConnectionRejected), got Some(Keepalive)"
)]
async fn negative_control_held_down_session_catches_revival() {
    let _on = activate(Mutant::HeldDownSessionRevived);
    expect_held_down_session_rejects_the_candidate().await;
}
