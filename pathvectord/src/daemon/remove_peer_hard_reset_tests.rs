// daemon/remove_peer_hard_reset_tests.rs — issues #217 and #226: what a peer is
// told when it is removed.
//
// `RemovePeer` deletes the peer's routes and keeps it down.
//
// RFC 4486 §4: "If a BGP speaker decides to de-configure a peer, then the
// speaker SHOULD send a NOTIFICATION message with the Error Code Cease and the
// Error Subcode "Peer De-configured"." (subcode 3, §3). RFC 9003 §2, which
// updates RFC 4486, allows a Shutdown Communication only with "2
// ("Administrative Shutdown") or 4 ("Administrative Reset")", so a configured
// shutdown message is not sent on removal (ADR-024).
//
// RFC 8538 §4: with the "N" bit exchanged, a NOTIFICATION other than a Hard
// Reset makes the peer "follow the rules for the Receiving Speaker", that is,
// retain our routes; "The BGP speaker generating the BGP NOTIFICATION message
// MUST also follow the rules for the Receiving Speaker."
//
// RFC 8538 §3.1: "When the "N" bit has been exchanged, a Hard Reset message is
// used to indicate to the peer that the session is to be fully terminated", its
// data being the error code, subcode and data of the encapsulated NOTIFICATION.
//
// RFC 8538 §4: "A BGP speaker SHOULD NOT send a Hard Reset to a peer from which
// it has not received the "N" bit."
//
// RFC 8538 §5.1 suggests a Hard Reset for Cease subcode 3 (Peer
// De-configured).
//
// RFC 8538 §2: "If a BGP speaker that previously advertised a given set of
// Graceful Restart parameters opens a new session with a different set of
// parameters, these new parameters apply once the session has transitioned into
// ESTABLISHED state." So a NOTIFICATION sent before the next session is
// established goes by the last established one.
//
// Every test drives `run_event_loop` and `run_command_processor` with a real
// session task over loopback TCP and a hand-driven peer.

use std::net::{IpAddr, Ipv4Addr};

use pathvector_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
};
use pathvector_types::Nlri;

use super::session_restart_tests::{Daemon, PeerConn, announce, wait_for};

const PEER_AS: u32 = 65002;
const PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const PREFIX: [u8; 4] = [192, 0, 2, 0];
const MESSAGE: &str = "going down for maintenance";

/// Cease, "Peer De-configured" (RFC 4486 §3).
const PEER_DECONFIGURED: u8 = 3;

fn capabilities(peer_gr: Option<(u8, u16)>) -> Vec<Capability> {
    let mut capabilities = vec![Capability::FourByteAsn(PEER_AS)];
    if let Some((restart_flags, restart_time)) = peer_gr {
        capabilities.push(Capability::GracefulRestart {
            restart_flags,
            restart_time,
            families: vec![],
        });
    }
    capabilities
}

const N: Option<(u8, u16)> = Some((0x04, 120));
const NO_N: Option<(u8, u16)> = Some((0, 120));

/// The NOTIFICATION owed to a removed peer, whether or not it has a shutdown
/// message: Cease / Peer De-configured with no data, inside a Hard Reset (RFC
/// 8538 §3.1: ErrCode, Subcode, Data) when `hard_reset`.
fn expected(hard_reset: bool) -> NotificationMessage {
    if hard_reset {
        NotificationMessage {
            error: NotificationError::Cease(CeaseError::HardReset),
            data: vec![6, PEER_DECONFIGURED],
        }
    } else {
        NotificationMessage {
            error: NotificationError::Cease(CeaseError::PeerDeconfigured),
            data: vec![],
        }
    }
}

/// A daemon with Graceful Restart on or off, the peer optionally having a
/// shutdown message configured.
async fn daemon(graceful_restart: bool, message: Option<&str>) -> Daemon {
    let daemon = if graceful_restart {
        Daemon::start_graceful(false).await
    } else {
        Daemon::start(None, None).await
    };
    if let Some(message) = message {
        daemon.state.write().await.shutdown_messages.insert(
            PEER,
            crate::shutdown::ShutdownMessage::try_from(message.to_owned()).unwrap(),
        );
    }
    daemon
}

async fn establish(daemon: &Daemon, peer_gr: Option<(u8, u16)>) -> PeerConn {
    let (stream, _) = daemon.listener.accept().await.unwrap();
    let conn = PeerConn::handshake_with(stream, capabilities(peer_gr)).await;
    daemon.wait_until_registered().await;
    conn
}

fn prefix() -> Nlri<Ipv4Addr> {
    "192.0.2.0/24".parse().unwrap()
}

async fn announce_route(daemon: &Daemon, conn: &mut PeerConn) {
    conn.send(announce(&[PREFIX])).await;
    wait_for("the route to be installed", async || {
        daemon
            .state
            .read()
            .await
            .rib
            .loc_rib
            .best(&prefix())
            .is_some()
    })
    .await;
}

async fn assert_routes_deleted(daemon: &Daemon) {
    let state = daemon.state.read().await;
    assert!(state.rib.loc_rib.best(&prefix()).is_none(), "Loc-RIB");
    assert!(!state.adj_ribs_in.contains_key(&PEER), "Adj-RIB-In");
    assert!(state.gr.deadlines.is_empty(), "a restart window is open");
}

/// Both ends with and without the bit, with and without a shutdown message. The
/// routes are deleted here in every case; the peer is told to delete ours too
/// exactly when it would otherwise keep them. The subcode is Peer De-configured
/// either way, and a configured shutdown message is not sent (RFC 4486 §4, RFC
/// 9003 §2).
#[tokio::test]
async fn removal_is_a_hard_reset_exactly_when_the_n_bit_was_exchanged() {
    let cases = [
        // (our Graceful Restart, the peer's capability, Hard Reset)
        (true, N, true),
        (true, NO_N, false),
        (true, None, false),
        (false, N, false),
        // A peer with Restart Time 0 still retains our routes by its "N" bit.
        (true, Some((0x04, 0)), true),
    ];
    for (ours, peers, hard_reset) in cases {
        for message in [None, Some(MESSAGE)] {
            let daemon = daemon(ours, message).await;
            let mut conn = establish(&daemon, peers).await;
            announce_route(&daemon, &mut conn).await;

            daemon.remove_peer().await;

            assert_eq!(
                conn.notification().await,
                expected(hard_reset),
                "ours={ours} peer={peers:?} message={message:?}"
            );
            assert_routes_deleted(&daemon).await;
        }
    }
}

/// How far the connection after a lost session has got when the peer is removed.
#[derive(Debug, Clone, Copy)]
enum Reconnect {
    OpenSent,
    OpenConfirm,
}

/// The peer is retaining our routes through its restart window when it is
/// removed, with a new connection not yet established: RFC 8538 §2 keeps the
/// established session's parameters in force.
#[tokio::test]
async fn removal_during_reconnection_goes_by_the_last_established_session() {
    for stage in [Reconnect::OpenSent, Reconnect::OpenConfirm] {
        for (peers, hard_reset) in [(N, true), (NO_N, false)] {
            let daemon = daemon(true, Some(MESSAGE)).await;
            let mut conn = establish(&daemon, peers).await;
            announce_route(&daemon, &mut conn).await;
            drop(conn);
            daemon.wait_until_unregistered().await;

            let (stream, _) = daemon.listener.accept().await.unwrap();
            let mut conn = PeerConn::receive_open(stream).await;
            if let Reconnect::OpenConfirm = stage {
                conn.send(BgpMessage::Open(OpenMessage {
                    version: 4,
                    my_as: u16::try_from(PEER_AS).unwrap(),
                    hold_time: 90,
                    bgp_id: PEER_ID,
                    capabilities: capabilities(peers),
                }))
                .await;
                assert!(matches!(conn.recv().await, BgpMessage::Keepalive));
            }

            daemon.remove_peer().await;

            assert_eq!(
                conn.notification().await,
                expected(hard_reset),
                "{stage:?} peer={peers:?}"
            );
            assert_routes_deleted(&daemon).await;
        }
    }
}

/// The latest established session decides, not an earlier one.
#[tokio::test]
async fn a_later_session_without_the_n_bit_is_not_hard_reset() {
    let daemon = daemon(true, None).await;
    let conn = establish(&daemon, N).await;
    drop(conn);
    daemon.wait_until_unregistered().await;
    let mut conn = establish(&daemon, NO_N).await;

    daemon.remove_peer().await;

    assert_eq!(conn.notification().await, expected(false));
}

/// No session was ever established, so no parameters apply and the peer holds
/// nothing of ours.
#[tokio::test]
async fn removal_before_any_session_is_established_is_not_hard_reset() {
    let daemon = daemon(true, None).await;
    let (stream, _) = daemon.listener.accept().await.unwrap();
    let mut conn = PeerConn::receive_open(stream).await;
    conn.send(BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: u16::try_from(PEER_AS).unwrap(),
        hold_time: 90,
        bgp_id: PEER_ID,
        capabilities: capabilities(N),
    }))
    .await;
    assert!(matches!(conn.recv().await, BgpMessage::Keepalive));

    daemon.remove_peer().await;

    assert_eq!(conn.notification().await, expected(false));
}
