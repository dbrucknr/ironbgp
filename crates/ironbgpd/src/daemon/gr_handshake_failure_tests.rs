// daemon/gr_handshake_failure_tests.rs — issue #218: a connection that fails
// before Established, while a Graceful Restart peer's routes are retained.
//
// RFC 4724 §4.2 (Receiving Speaker):
// - "When the Receiving Speaker detects termination of the TCP session for a
//   BGP session with a peer that has advertised the Graceful Restart
//   Capability, it MUST retain the routes received from the peer [...] and
//   MUST mark them as stale routing information."
// - "If the session does not get re-established within the "Restart Time" that
//   the peer advertised previously, the Receiving Speaker MUST delete all the
//   stale routes from the peer that it is retaining."
//
// RFC 4724 §5 changes the RFC 4271 Idle state to initialize "all BGP resources
// for the peer connection, other than those resources required in order to
// retain routes according to section "Procedures for the Receiving Speaker"".
//
// RFC 8538 §2: "If a BGP speaker that previously advertised a given set of
// Graceful Restart parameters opens a new session with a different set of
// parameters, these new parameters apply once the session has transitioned
// into ESTABLISHED state."
//
// So a connection that dies in Connect, OpenSent or OpenConfirm has
// re-established nothing: under §4.2 it neither ends the Restart Time the peer
// advertised *previously* nor restarts or extends it. (Other things still end
// retained routes, such as the RFC 8538 §4.1 stale timer or removing the peer;
// none of them is a failed handshake.)
//
// RFC 4724 §4 ("the normal BGP procedures MUST be followed when the TCP session
// terminates due to the sending or receiving of a BGP NOTIFICATION message")
// and RFC 8538 §3.2 (on a Hard Reset, "terminate the BGP session following the
// standard procedures in [RFC4271]") govern a NOTIFICATION that ends a BGP
// session, and RFC 8538 §3.2 opens "Whenever a BGP speaker receives a Hard
// Reset". Neither RFC says whether a NOTIFICATION on a connection that never
// reached Established also ends routes retained from an earlier session. The
// RFC 4271 procedures act on the connection's own resources, and this
// connection has none (it carried no UPDATE). This implementation therefore
// keeps the retained routes for every handshake failure, Hard Reset included;
// the Restart Time and the RFC 8538 §4.1 stale timer still bound them. This is
// an interpretation, recorded as ADR-016 in DECISIONS.md, not an exemption the
// RFCs state.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use ironbgp_rib::{BestPathChange, Staleness};
use ironbgp_session::message::{
    BgpMessage, Capability, CeaseError, GracefulRestartFamily, NotificationError,
    NotificationMessage, OpenMessage,
};
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{AfiSafi, Nlri};

use super::handle_session_terminated;
use super::issue_81_82_tests::support::{a, drop_a, established_gr, p4, p6, v4_update, v6_update};
use super::last_feasible_tests::{PEER_B, sent_to};
use super::session_restart_tests::{Daemon, PeerConn, announce, wait_for};

const ROUTE_V4: &str = "10.0.0.0/8";
const ROUTE_V6: &str = "2001:db8:1::/48";

// ── The daemon's decision ───────────────────────────────────────────────────

/// Whatever reason a `Terminated` carries while the restart window is open and
/// no session has been Established since, the retained routes stay, stale, in
/// the Adj-RIB-In, Loc-RIB and FIB, nothing is withdrawn from other peers, and
/// the deadline is the one the loss set.
///
/// The session no longer sends this event before Established; this pins the
/// daemon's side on its own, including reasons a stale field could carry
/// (`OperatorStop`, a Hard Reset) and the reason the old session event used.
#[test]
fn terminated_during_the_restart_window_keeps_routes_and_deadline() {
    let reasons = [
        TerminationReason::Unclean,
        TerminationReason::Notification(NotificationMessage {
            error: NotificationError::Cease(CeaseError::ConnectionRejected),
            data: vec![],
        }),
        TerminationReason::Notification(NotificationMessage {
            error: NotificationError::Cease(CeaseError::HardReset),
            data: vec![6, 2],
        }),
        TerminationReason::NotificationSent(NotificationMessage {
            error: NotificationError::HoldTimerExpired,
            data: vec![],
        }),
        TerminationReason::SendHoldTimerExpired,
        TerminationReason::OperatorStop(None),
    ];
    for reason in reasons {
        let (mut state, mut receivers, fib) = established_gr();
        state.on_route_update(a(), v4_update(ROUTE_V4, &[]));
        state.on_route_update(a(), v6_update(ROUTE_V6, &[]));
        drop_a(&mut state);
        let deadline = state.gr.deadlines[&a()];
        let _ = sent_to(&mut state, &mut receivers, PEER_B);
        fib.v4.lock().unwrap().clear();
        fib.v6.lock().unwrap().clear();
        // Distinct from the loss, so a re-armed deadline would differ.
        std::thread::sleep(Duration::from_millis(5));

        handle_session_terminated(&mut state, a(), reason.clone());

        assert_eq!(
            state.gr.deadlines.get(&a()),
            Some(&deadline),
            "{reason:?}: the deadline must be the one the loss set"
        );
        assert_eq!(
            state.adj_ribs_in[&a()]
                .get(&p4(ROUTE_V4))
                .map(ironbgp_rib::RouteRef::staleness),
            Some(Staleness::GrStale),
            "{reason:?}: IPv4 Adj-RIB-In"
        );
        assert_eq!(
            state.adj_ribs_in_v6[&a()]
                .get(&p6(ROUTE_V6))
                .map(ironbgp_rib::RouteRef::staleness),
            Some(Staleness::GrStale),
            "{reason:?}: IPv6 Adj-RIB-In"
        );
        assert!(
            state.rib.loc_rib.best(&p4(ROUTE_V4)).is_some(),
            "{reason:?}: IPv4 Loc-RIB"
        );
        assert!(
            state.rib.loc_rib_v6.best(&p6(ROUTE_V6)).is_some(),
            "{reason:?}: IPv6 Loc-RIB"
        );
        assert!(
            !fib.v4
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, BestPathChange::Withdrawn(_))),
            "{reason:?}: IPv4 FIB"
        );
        assert!(
            !fib.v6
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, BestPathChange::Withdrawn(_))),
            "{reason:?}: IPv6 FIB"
        );
        assert_eq!(
            sent_to(&mut state, &mut receivers, PEER_B),
            vec![],
            "{reason:?}: nothing sent to peer B"
        );
    }
}

/// The guard is only for the restart window: with no window open, a
/// `Terminated` for a live session still tears it down as before.
#[test]
fn terminated_for_an_established_session_still_tears_it_down() {
    let (mut state, _receivers, _fib) = established_gr();
    state.on_route_update(a(), v4_update(ROUTE_V4, &[]));

    handle_session_terminated(
        &mut state,
        a(),
        TerminationReason::Notification(NotificationMessage {
            error: NotificationError::Cease(CeaseError::HardReset),
            data: vec![6, 2],
        }),
    );

    assert!(state.adj_ribs_in[&a()].get(&p4(ROUTE_V4)).is_none());
    assert!(!state.gr.deadlines.contains_key(&a()));
}

// ── A real session ──────────────────────────────────────────────────────────

const PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const PEER_AS: u32 = 65002;
const PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const TIMEOUT: Duration = Duration::from_secs(5);

/// How the connection after the loss fails.
#[derive(Debug, Clone, Copy)]
enum Failure {
    /// The peer closes TCP after our OPEN, before sending its own (OpenSent).
    TcpInOpenSent,
    /// The peer answers our OPEN with a NOTIFICATION (OpenSent).
    NotificationInOpenSent,
    /// The peer closes TCP after the OPEN exchange (OpenConfirm).
    TcpInOpenConfirm,
    /// The peer sends a Cease after the OPEN exchange (OpenConfirm).
    CeaseInOpenConfirm,
    /// The peer sends a Hard Reset after the OPEN exchange (OpenConfirm).
    HardResetInOpenConfirm,
}

/// The peer's Graceful Restart capability: IPv4 unicast, forwarding preserved,
/// no "N" bit — so a NOTIFICATION that ended an Established session would
/// flush (RFC 4724 §4), which makes keeping the routes here a real decision.
fn capabilities() -> Vec<Capability> {
    vec![
        Capability::FourByteAsn(PEER_AS),
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::GracefulRestart {
            restart_flags: 0,
            restart_time: 120,
            families: vec![GracefulRestartFamily {
                afi_safi: AfiSafi::IPV4_UNICAST,
                forwarding_preserved: true,
            }],
        },
    ]
}

fn open() -> BgpMessage {
    BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: u16::try_from(PEER_AS).unwrap(),
        hold_time: 90,
        bgp_id: PEER_ID,
        capabilities: capabilities(),
    })
}

async fn next_dial(daemon: &Daemon) -> PeerConn {
    let (stream, _) = tokio::time::timeout(TIMEOUT, daemon.listener.accept())
        .await
        .expect("the session never dialled the peer again")
        .unwrap();
    PeerConn::receive_open(stream).await
}

async fn fail(failure: Failure, mut conn: PeerConn) {
    let notification = |error| {
        BgpMessage::Notification(NotificationMessage {
            error,
            data: vec![],
        })
    };
    match failure {
        Failure::TcpInOpenSent => {}
        Failure::NotificationInOpenSent => {
            conn.send(notification(NotificationError::Cease(
                CeaseError::ConnectionRejected,
            )))
            .await;
        }
        Failure::TcpInOpenConfirm
        | Failure::CeaseInOpenConfirm
        | Failure::HardResetInOpenConfirm => {
            conn.send(open()).await;
            assert!(matches!(conn.recv().await, BgpMessage::Keepalive));
            match failure {
                Failure::CeaseInOpenConfirm => {
                    conn.send(notification(NotificationError::Cease(
                        CeaseError::OutOfResources,
                    )))
                    .await;
                }
                Failure::HardResetInOpenConfirm => {
                    conn.send(BgpMessage::Notification(NotificationMessage {
                        error: NotificationError::Cease(CeaseError::HardReset),
                        data: vec![6, 4],
                    }))
                    .await;
                }
                _ => {}
            }
        }
    }
    drop(conn);
}

/// Runs a real session task and `run_event_loop` over loopback TCP: the peer
/// establishes, announces a route, drops TCP (the routes are retained), then
/// fails the next handshake as `failure` says and re-establishes.
///
/// Before re-establishment the deadline must be the one the loss set (RFC 4724
/// §4.2, the Restart Time "that the peer advertised previously"). After it, the
/// route must still be held and stale: the new capability sets the F bit, so
/// §4.2 keeps it until End-of-RIB, and the failed handshake must not have
/// deleted it in between.
///
/// The deadline is checked with the next session's `Established` held back
/// from the event loop and after the loop has handled everything queued
/// before it. Whatever the session emitted for the failure precedes that
/// `Established` in its event stream, so it has been handled by then, however
/// late; and the `Established`, which removes the deadline, has not.
async fn failed_handshake_keeps_retained_routes(failure: Failure) {
    let daemon = Daemon::start_graceful_holding_established().await;
    let prefix: Nlri<Ipv4Addr> = "192.0.2.0/24".parse().unwrap();
    let route = async || {
        daemon
            .state
            .read()
            .await
            .adj_ribs_in
            .get(&PEER)
            .and_then(|rib| rib.get(&prefix))
            .map(ironbgp_rib::RouteRef::staleness)
    };

    let mut conn = next_dial(&daemon).await;
    conn.send(open()).await;
    assert!(matches!(conn.recv().await, BgpMessage::Keepalive));
    conn.send(BgpMessage::Keepalive).await;
    daemon.held_established().await.send(()).unwrap();
    daemon.wait_until_registered().await;
    conn.send(announce(&[[192, 0, 2, 0]])).await;
    wait_for("the route to be held", async || route().await.is_some()).await;

    drop(conn);
    daemon.wait_until_unregistered().await;
    assert_eq!(
        route().await,
        Some(Staleness::GrStale),
        "retained at the loss"
    );
    let deadline = daemon.state.read().await.gr.deadlines[&PEER];

    fail(failure, next_dial(&daemon).await).await;
    let mut conn = next_dial(&daemon).await;
    conn.send(open()).await;
    assert!(matches!(conn.recv().await, BgpMessage::Keepalive));
    conn.send(BgpMessage::Keepalive).await;
    let established = daemon.held_established().await;
    daemon.event_loop_caught_up().await;
    assert_eq!(
        daemon.state.read().await.gr.deadlines.get(&PEER),
        Some(&deadline),
        "{failure:?}: the Restart Time must not be restarted or extended"
    );
    assert_eq!(
        route().await,
        Some(Staleness::GrStale),
        "{failure:?}: retained routes kept"
    );

    established.send(()).unwrap();
    daemon.wait_until_registered().await;
    assert_eq!(
        route().await,
        Some(Staleness::GrStale),
        "{failure:?}: still retained after re-establishment, awaiting End-of-RIB"
    );
}

#[tokio::test]
async fn tcp_failure_in_open_sent_keeps_retained_routes() {
    failed_handshake_keeps_retained_routes(Failure::TcpInOpenSent).await;
}

#[tokio::test]
async fn notification_in_open_sent_keeps_retained_routes() {
    failed_handshake_keeps_retained_routes(Failure::NotificationInOpenSent).await;
}

#[tokio::test]
async fn tcp_failure_in_open_confirm_keeps_retained_routes() {
    failed_handshake_keeps_retained_routes(Failure::TcpInOpenConfirm).await;
}

#[tokio::test]
async fn cease_in_open_confirm_keeps_retained_routes() {
    failed_handshake_keeps_retained_routes(Failure::CeaseInOpenConfirm).await;
}

/// RFC 8538 §3.2 applies "standard procedures in [RFC4271]" to a Hard Reset.
/// This connection never reached Established and carried no UPDATE; whether a
/// Hard Reset on it also ends routes retained from an earlier session is not
/// stated. Keeping them is ADR-016's interpretation; see the file comment. The
/// "N" bit was not exchanged in the last Established session either.
#[tokio::test]
async fn hard_reset_in_open_confirm_keeps_retained_routes() {
    failed_handshake_keeps_retained_routes(Failure::HardResetInOpenConfirm).await;
}
