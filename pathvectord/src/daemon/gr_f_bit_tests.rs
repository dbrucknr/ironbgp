// daemon/gr_f_bit_tests.rs — the Forwarding State (F) bit pathvectord sends.
//
// RFC 4724 §3: the F bit says "whether the forwarding state for routes that
// were advertised with the given AFI and SAFI has indeed been preserved during
// the previous BGP restart".
// §4.1: "To re-establish the session with its peer, the Restarting Speaker
// MUST set the "Restart State" bit [...]. Unless allowed via configuration,
// the "Forwarding State" bit for an address family in the capability can be
// set only if the forwarding state has indeed been preserved for that address
// family during the restart."
// §4.2: "The presence and the setting of the "Forwarding State" bit for an
// address family depend upon the actual forwarding state and configuration."
// RFC 8538 §4: "Once the session is re-established, both BGP speakers SHOULD
// set their Forwarding State bit to 1."
//
// pathvectord removes the RTPROT_BGP kernel routes of a previous run when it
// starts, so across a restart nothing is preserved: until a session with a peer
// has been Established, whatever that peer retains for us predates this
// process, and F is 0. A session lost after that leaves the kernel routes in
// place, and F is 1. These tests run with `forwarding_state_after_restart`
// off; with it on, after a planned restart, the first OPEN sets F too
// (ADR-027, `tests/forwarding_state_after_restart.rs`).
//
// The tests drive `run_event_loop` and `run_command_processor` with a real
// session task over loopback TCP and read the OPEN off the wire.

use std::net::IpAddr;
use std::time::Duration;

use pathvector_session::message::{
    BgpMessage, Capability, CeaseError, GracefulRestartFamily, NotificationError,
    NotificationMessage, OpenMessage,
};
use pathvector_session::transport::SessionCommand;
use pathvector_types::AfiSafi;
use tokio::net::{TcpListener, TcpStream};

use super::session_restart_tests::{Daemon, PeerConn};

const PEER_IP: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
const PEER_AS: u16 = 65002;
const TIMEOUT: Duration = Duration::from_secs(5);

/// A peer that does Graceful Restart with the RFC 8538 "N" bit.
fn peer_capabilities() -> Vec<Capability> {
    vec![
        Capability::FourByteAsn(u32::from(PEER_AS)),
        Capability::GracefulRestart {
            restart_flags: 0x04,
            restart_time: 120,
            families: [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST]
                .into_iter()
                .map(|afi_safi| GracefulRestartFamily {
                    afi_safi,
                    forwarding_preserved: true,
                })
                .collect(),
        },
    ]
}

fn peer_open() -> BgpMessage {
    BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: PEER_AS,
        hold_time: 90,
        bgp_id: std::net::Ipv4Addr::new(10, 0, 0, 2),
        capabilities: peer_capabilities(),
    })
}

/// The R bit and the F bit of each family our OPEN lists.
#[track_caller]
fn assert_bits(open: &OpenMessage, r_bit: bool, f_bit: bool, context: &str) {
    let (flags, families) = open
        .capabilities
        .iter()
        .find_map(|c| match c {
            Capability::GracefulRestart {
                restart_flags,
                families,
                ..
            } => Some((*restart_flags, families)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{context}: no Graceful Restart capability in {open:?}"));
    let families: Vec<_> = families
        .iter()
        .map(|f| (f.afi_safi, f.forwarding_preserved))
        .collect();
    assert_eq!(
        (flags & 0x08 != 0, families),
        (
            r_bit,
            vec![
                (AfiSafi::IPV4_UNICAST, f_bit),
                (AfiSafi::IPV6_UNICAST, f_bit)
            ]
        ),
        "{context}: (R bit, F bit per family)"
    );
}

async fn next_dial(daemon: &Daemon) -> TcpStream {
    tokio::time::timeout(TIMEOUT, daemon.listener.accept())
        .await
        .expect("the session never dialled the peer")
        .unwrap()
        .0
}

/// Accepts the next dial, completes the handshake and waits until the daemon
/// has registered the session.
async fn establish(daemon: &Daemon) -> PeerConn {
    let conn = PeerConn::handshake_with(next_dial(daemon).await, peer_capabilities()).await;
    daemon.wait_until_registered().await;
    conn
}

/// §4.1: a process that has just started has preserved nothing. `restarting`
/// governs only the R bit.
#[tokio::test]
async fn first_open_after_start_does_not_claim_preserved_forwarding() {
    for restarting in [false, true] {
        let daemon = Daemon::start_graceful(restarting).await;
        let conn = PeerConn::receive_open(next_dial(&daemon).await).await;
        assert_bits(
            &conn.open,
            restarting,
            false,
            &format!("restarting = {restarting}"),
        );
    }
}

/// RFC 8538 §4, RFC 4724 §4.2: a session lost while the process kept running
/// disturbs no forwarding state, so F is 1; and this speaker has not restarted
/// since the peer last had a session with it, so R is 0.
#[tokio::test]
async fn reconnect_of_a_running_daemon_claims_preserved_forwarding() {
    for restarting in [false, true] {
        let daemon = Daemon::start_graceful(restarting).await;
        let conn = establish(&daemon).await;
        drop(conn);
        // Twice: the answer must not depend on which reconnect this is.
        for attempt in 1..=2 {
            let conn = establish(&daemon).await;
            assert_bits(
                &conn.open,
                false,
                true,
                &format!("restarting = {restarting}, reconnect {attempt}"),
            );
            drop(conn);
            daemon.wait_until_unregistered().await;
        }
    }
}

/// A session that failed before Established re-established nothing: the peer may
/// still hold what the previous process sent, so the next OPEN must say what
/// the first one said.
#[tokio::test]
async fn attempt_that_never_established_leaves_the_bits_unchanged() {
    for restarting in [false, true] {
        let daemon = Daemon::start_graceful(restarting).await;
        let mut conn = PeerConn::receive_open(next_dial(&daemon).await).await;
        conn.send(peer_open()).await;
        assert!(matches!(conn.recv().await, BgpMessage::Keepalive));
        // Refused in OpenConfirm.
        conn.send(BgpMessage::Notification(NotificationMessage {
            error: NotificationError::Cease(CeaseError::ConnectionRejected),
            data: vec![],
        }))
        .await;

        let conn = PeerConn::receive_open(next_dial(&daemon).await).await;
        assert_bits(
            &conn.open,
            restarting,
            false,
            &format!("restarting = {restarting}"),
        );
    }
}

/// RFC 4724 §4.2: a new connection from a Graceful Restart peer replaces the
/// Established one, and our OPEN goes out on it before the daemon has seen the
/// old session end. It is still a reconnect of a running process.
#[tokio::test]
async fn connection_replacing_an_established_session_claims_preserved_forwarding() {
    for restarting in [false, true] {
        let daemon = Daemon::start_graceful(restarting).await;
        let _old = establish(&daemon).await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (peer, accepted) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let session = daemon.incoming.read().await[&PEER_IP].clone();
        session
            .send(SessionCommand::IncomingConnection(accepted.unwrap().0))
            .await
            .unwrap();
        // The session waits for the newcomer's OPEN before answering.
        let (read, write) = peer.unwrap().into_split();
        let mut writer = tokio_util::codec::FramedWrite::new(
            write,
            pathvector_session::framing::BgpCodec::new(),
        );
        futures::SinkExt::send(&mut writer, peer_open())
            .await
            .unwrap();
        let stream = read.reunite(writer.into_inner()).unwrap();
        let conn = PeerConn::receive_open(stream).await;

        assert_bits(
            &conn.open,
            false,
            true,
            &format!("restarting = {restarting}"),
        );
    }
}

/// The `AddPeer` path advertises what the static path does.
#[tokio::test]
async fn added_peer_not_yet_established_does_not_claim_preserved_forwarding() {
    for restarting in [false, true] {
        let daemon = Daemon::start_graceful(restarting).await;
        // Take the static session away before it can establish.
        let _unanswered = next_dial(&daemon).await;
        daemon.remove_peer().await;
        daemon.add_peer().await;

        let conn = PeerConn::receive_open(next_dial(&daemon).await).await;
        assert_bits(
            &conn.open,
            restarting,
            false,
            &format!("restarting = {restarting}"),
        );
    }
}

/// `RemovePeer` then `AddPeer` (the way to rotate a TCP MD5 key) is not a
/// restart: the process has kept its kernel routes, and the peer may have
/// retained ours.
#[tokio::test]
async fn peer_added_again_after_being_established_claims_preserved_forwarding() {
    for restarting in [false, true] {
        let daemon = Daemon::start_graceful(restarting).await;
        let conn = establish(&daemon).await;
        daemon.remove_peer().await;
        drop(conn);
        daemon.add_peer().await;

        let conn = PeerConn::receive_open(next_dial(&daemon).await).await;
        assert_bits(
            &conn.open,
            false,
            true,
            &format!("restarting = {restarting}"),
        );
    }
}
