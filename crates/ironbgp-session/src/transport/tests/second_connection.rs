//! Issue #791: the peer's OPEN arrives on a second connection while the
//! session's first one is still without one.
//!
//! The expectations are RFC 4271's:
//!
//! - §8.2.1: "For each incoming connection, a state machine MUST be
//!   instantiated"; §8.2.1.2: "There is one FSM per BGP connection."
//! - §8.2.2 `OpenSent`, Event 19: a valid OPEN has the local system send "a
//!   KEEPALIVE message" and change "its state to `OpenConfirm`". Event 10
//!   (`HoldTimer_Expires`): it "sends a NOTIFICATION message with the error code
//!   Hold Timer Expired". The timer there is the "large value" set with our
//!   OPEN: 4 minutes.
//! - §6.8, "Upon receipt of an OPEN message": the connections in `OpenConfirm`
//!   are examined, and of two from the same BGP Identifier the one kept is
//!   "the connection initiated by the BGP speaker with the higher-valued BGP
//!   Identifier". Against one that is Established, the collision "causes
//!   closing of the newly created connection". The other is closed with a
//!   Cease, whose subcode is Connection Collision Resolution (RFC 4486 §4).
//!
//! The local BGP Identifier is 10.0.0.1. "First" is the connection the session
//! dialled, "second" the one the peer opened. The clock is paused, and the
//! connections are mocks (see `collision_failures`).

use tokio::time::Instant;

use super::collision_failures::{
    Bench, SECOND, expect_cease, expect_fsm_error_in_open_sent, expect_keepalive, next, open, say,
};
use super::*;
use crate::fsm::State;
use crate::mutants::{Mutant, activate};

const HIGHER: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const LOWER: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 0);

fn open_from(bgp_id: Ipv4Addr) -> BgpMessage {
    let mut open = open(90, &[]);
    if let BgpMessage::Open(o) = &mut open {
        o.bgp_id = bgp_id;
    }
    open
}

/// Both connections, our OPEN read on each, and the peer's sent on the second.
async fn open_on_the_second(bench: &mut Bench, bgp_id: Ipv4Addr) -> (MockPeer, MockPeer) {
    let (dial, _) = bench.dial().await;
    let first = bench.connect(dial).await;
    let second = bench.candidate().await;
    say(&second, open_from(bgp_id));
    assert_eq!(bench.validated().await, State::OpenSent);
    (first, second)
}

/// The session is Established once, over `kept`: the operator's stop goes out
/// there and nowhere else.
async fn expect_only_session_over(bench: &mut Bench, kept: &mut MockPeer, other: &mut MockPeer) {
    bench.expect_no_event();
    bench.handle.stop().await;
    expect_cease(kept, CeaseError::AdministrativeShutdown).await;
    let more = other.send_rx.try_recv();
    assert!(more.is_err(), "on the closed connection: {more:?}");
}

/// The peer is silent on our dial, and talks on its own connection.
#[tokio::test(start_paused = true)]
async fn a_valid_open_on_a_second_connection_is_answered_while_the_first_is_silent() {
    let mut bench = Bench::start(test_config()).await;
    let (dial, dialled) = bench.dial().await;
    let _first = bench.connect(dial).await;
    let mut second = bench.candidate().await;
    say(&second, open_from(HIGHER));
    expect_keepalive(&mut second).await;
    bench.expect_no_event();
    say(&second, BgpMessage::Keepalive);
    bench.expect_established().await;
    assert_eq!(Instant::now(), dialled, "no timer was waited for");
}

/// With the behaviour before #791 the check above sees no KEEPALIVE.
#[tokio::test(start_paused = true)]
async fn negative_control_a_waiting_second_connection_is_seen() {
    let _on = activate(Mutant::SecondConnectionWaitsInOpenSent);
    let mut bench = Bench::start(test_config()).await;
    let (_first, mut second) = open_on_the_second(&mut bench, HIGHER).await;
    let answer = tokio::time::timeout(SECOND, second.send_rx.recv()).await;
    assert!(answer.is_err(), "{answer:?}");
}

/// The first connection's OPEN comes with the second in `OpenConfirm`. The peer
/// has the higher identifier: the connection it initiated, the second, stays.
#[tokio::test(start_paused = true)]
async fn a_late_open_loses_to_the_connection_of_a_higher_peer() {
    let mut bench = Bench::start(test_config()).await;
    let (mut first, mut second) = open_on_the_second(&mut bench, HIGHER).await;
    expect_keepalive(&mut second).await;

    say(&first, open_from(HIGHER));
    expect_cease(&mut first, CeaseError::ConnectionCollisionResolution).await;

    say(&second, BgpMessage::Keepalive);
    bench.expect_established().await;
    expect_only_session_over(&mut bench, &mut second, &mut first).await;
}

/// The same with the peer's identifier the lower one: the connection the local
/// system initiated, the first, stays, though the second was ahead. It has had
/// our OPEN, so a KEEPALIVE is what comes next on it.
#[tokio::test(start_paused = true)]
async fn a_late_open_wins_against_the_connection_of_a_lower_peer() {
    let mut bench = Bench::start(test_config()).await;
    let (mut first, mut second) = open_on_the_second(&mut bench, LOWER).await;
    expect_keepalive(&mut second).await;

    say(&first, open_from(LOWER));
    expect_cease(&mut second, CeaseError::ConnectionCollisionResolution).await;
    expect_keepalive(&mut first).await;
    bench.expect_no_event();

    say(&first, BgpMessage::Keepalive);
    bench.expect_established().await;
    expect_only_session_over(&mut bench, &mut first, &mut second).await;
}

/// The first connection's OPEN comes with the session Established over the
/// second: the identifiers no longer matter.
#[tokio::test(start_paused = true)]
async fn a_late_open_is_refused_once_the_session_is_established() {
    for id in [HIGHER, LOWER] {
        let mut bench = Bench::start(test_config()).await;
        let (mut first, mut second) = open_on_the_second(&mut bench, id).await;
        expect_keepalive(&mut second).await;
        say(&second, BgpMessage::Keepalive);
        bench.expect_established().await;

        say(&first, open_from(id));
        expect_cease(&mut first, CeaseError::ConnectionCollisionResolution).await;
        expect_only_session_over(&mut bench, &mut second, &mut first).await;
    }
}

/// The first connection never gets an OPEN. Its own `HoldTimer` ends it, 4
/// minutes after our OPEN went out on it and not after it was overtaken. The
/// session is not touched.
#[tokio::test(start_paused = true)]
async fn the_connection_set_aside_times_out_and_the_session_stays_up() {
    const OPEN_SENT_HOLD: Duration = Duration::from_secs(240);
    let mut bench = Bench::start(test_config()).await;
    let (dial, dialled) = bench.dial().await;
    let mut first = bench.connect(dial).await;
    tokio::time::sleep(100 * SECOND).await;
    let second = bench.candidate().await;
    say(&second, open_from(HIGHER));
    say(&second, BgpMessage::Keepalive);
    bench.expect_established().await;

    while dialled.elapsed() + 20 * SECOND < OPEN_SENT_HOLD {
        tokio::time::sleep(20 * SECOND).await;
        say(&second, BgpMessage::Keepalive);
    }
    let early = first.send_rx.try_recv();
    assert!(early.is_err(), "{early:?}");
    let got = tokio::time::timeout(30 * SECOND, first.send_rx.recv())
        .await
        .expect("the silent connection was kept");
    assert!(
        matches!(&got, Some(BgpMessage::Notification(n))
            if n.error == NotificationError::HoldTimerExpired),
        "{got:?}"
    );
    assert_eq!(dialled.elapsed(), OPEN_SENT_HOLD);

    // Past the session's own HoldTime, with the peer still there.
    for _ in 0..6 {
        say(&second, BgpMessage::Keepalive);
        tokio::time::sleep(20 * SECOND).await;
    }
    bench.expect_no_event();
}

/// The second connection fails in `OpenConfirm`, and the first, whose machine
/// that does not concern, then gets its OPEN and completes. No second OPEN of
/// ours goes out on it.
#[tokio::test(start_paused = true)]
async fn the_first_connection_completes_after_the_second_fails() {
    let mut bench = Bench::start(test_config()).await;
    let (mut first, mut second) = open_on_the_second(&mut bench, HIGHER).await;
    expect_keepalive(&mut second).await;
    drop(second);
    bench.reaches(State::Idle).await;

    say(&first, open_from(HIGHER));
    expect_keepalive(&mut first).await;
    say(&first, BgpMessage::Keepalive);
    bench.expect_established().await;
    bench.handle.stop().await;
    expect_cease(&mut first, CeaseError::AdministrativeShutdown).await;
}

/// The two connections can have had different OPENs: the peer refused the
/// Capabilities parameter on an earlier connection, so the next one's OPEN is
/// without it (RFC 5492 §3), while the second connection had its OPEN before
/// that. What the session may use follows the OPEN sent on the connection it is
/// Established over: a capability has to be "advertised by both peers".
#[tokio::test(start_paused = true)]
async fn the_session_follows_the_open_sent_on_the_second_connection() {
    let mut bench = Bench::start(test_config()).await;
    let (dial, _) = bench.dial().await;
    let mut refused = bench.connect(dial).await;
    let mut second = bench.candidate().await;
    say(
        &refused,
        BgpMessage::Notification(NotificationMessage {
            error: NotificationError::OpenMessage(OpenMsgError::UnsupportedOptionalParameter),
            data: vec![],
        }),
    );
    expect_fsm_error_in_open_sent(&mut refused).await;
    drop(refused);

    let (dial, _) = bench.dial().await;
    let (ours, mut first) = bench.connection();
    dial.send(Ok(ours)).unwrap();
    let sent = next(&mut first).await;
    assert!(
        matches!(&sent, Some(BgpMessage::Open(o)) if o.capabilities.is_empty()),
        "{sent:?}"
    );

    say(&second, open_from(HIGHER));
    assert_eq!(bench.validated().await, State::OpenSent);
    expect_keepalive(&mut second).await;
    say(&second, BgpMessage::Keepalive);
    let event = bench.event().await;
    let SessionEvent::Established(info) = event else {
        panic!("{event:?}");
    };
    assert!(!info.without_capabilities);
    assert_eq!(info.peer_capabilities, [Capability::FourByteAsn(65002)]);
}

/// The capabilities change once the session has been Established: the Restart
/// State bit goes, for one (RFC 4724 §4.1). The first connection, still
/// without the peer's OPEN, had ours with the earlier set. When the session
/// over the second is lost and the first then gets its OPEN, the answer is a
/// KEEPALIVE. Another OPEN of ours would be an "Unexpected Message in
/// `OpenConfirm` State" to the peer (RFC 6608 §4).
#[tokio::test(start_paused = true)]
async fn no_second_open_follows_a_change_of_capabilities() {
    let mut bench = Bench::start(test_config()).await;
    bench
        .handle
        .set_reconnect_capabilities(vec![
            Capability::FourByteAsn(65001),
            Capability::RouteRefresh,
        ])
        .await;
    let (mut first, mut second) = open_on_the_second(&mut bench, HIGHER).await;
    expect_keepalive(&mut second).await;
    say(&second, BgpMessage::Keepalive);
    bench.expect_established().await;
    drop(second);
    let ended = bench.event().await;
    assert!(matches!(ended, SessionEvent::Terminated(_)), "{ended:?}");

    say(&first, open_from(HIGHER));
    expect_keepalive(&mut first).await;
    say(&first, BgpMessage::Keepalive);
    bench.expect_established().await;
}
