//! Issue #170, ADR-117: what a peer added with `AddPeer` does on the wire, with
//! the settings it was given, through the real `ironbgpd` binary and the
//! client crate. Every check is made twice: once on the daemon the peer was
//! added to, and once after a SIGKILL, on a daemon that has the peer from the
//! sidecar alone.
//!
//! Settings with nothing to see on the wire, or that need more than one peer,
//! are in `daemon::addpeer_settings_tests`.
//!
//! Negative controls, each run: the handler dropping the hold time, the role's
//! right number, confederation membership, multihop, GTSM, ConnectRetryTime,
//! the stale timer or the shutdown message fails that setting's test, and a
//! sidecar that never uses format version 3 fails the two TTL tests.
//!
//! Linux only: the tests that depend on the TTL a packet arrives with need
//! `IP_MINTTL` on the peer's socket, and a refused dial needs a reserved port.

#![cfg(target_os = "linux")]

mod common;

use std::{
    net::{IpAddr, SocketAddr},
    os::fd::AsFd as _,
    time::{Duration, Instant},
};

use common::*;
use ironbgp_client::{
    DaemonClient as _,
    types::{AddPeerParams, BgpRole},
};
use ironbgp_session::message::{
    Capability, CeaseError, NotificationError, OpenMessage, decode_shutdown_message,
};
use ironbgp_types::Role;
use tokio::net::TcpListener;

/// `peer`, as the daemon under test is asked to add it.
fn params(peer: &FakePeer) -> AddPeerParams {
    let at = peer.listener().local_addr().unwrap();
    AddPeerParams {
        port: Some(at.port()),
        ..AddPeerParams::new(at.ip(), u32::from(PEER_AS))
    }
}

/// Runs `check` on a daemon that `peer` was added to over the API, then on the
/// one that starts on the same files once that has been killed.
///
/// `listener` is the peer's end, if it has one. What the first daemon dialled
/// there and the check did not take (it dials again when a session ends) is
/// discarded once it is dead, or it would be taken for the second one's.
async fn as_added_and_after_a_restart(
    site: &Site,
    listener: Option<&FakePeer>,
    peer: AddPeerParams,
    mut check: impl AsyncFnMut(&mut Daemon, &str),
) {
    let mut daemon = site.start().await;
    daemon.client.add_peer(peer).await.expect("AddPeer");
    check(&mut daemon, "as added").await;
    // OK means it was saved (ADR-111), so there is nothing to wait for.
    daemon.kill();
    if let Some(listener) = listener {
        while listener.is_dialled_within(Duration::from_millis(100)).await {}
    }
    let mut daemon = site.start().await;
    check(&mut daemon, "after the restart").await;
}

fn roles(open: &OpenMessage) -> Vec<Role> {
    open.capabilities
        .iter()
        .filter_map(|c| match c {
            Capability::Role(role) => Some(*role),
            _ => None,
        })
        .collect()
}

/// RFC 4271 §4.2: the OPEN's Hold Time is what the sender proposes. RFC 9234
/// §4.1: "If the BGP Role is locally configured, the eBGP speaker MUST
/// advertise the BGP Role Capability in the BGP OPEN message."
///
/// The hold time of 0 is a value of its own ("either zero or at least three
/// seconds"), not the daemon's default.
#[tokio::test]
async fn the_open_has_the_hold_time_and_the_role() {
    for (hold_time, role, expected) in [
        (
            Some(30),
            Some(BgpRole::Customer),
            (30, vec![Role::Customer]),
        ),
        (Some(0), Some(BgpRole::Provider), (0, vec![Role::Provider])),
        (None, None, (90, vec![])),
    ] {
        let peer = FakePeer::bind().await;
        let request = AddPeerParams {
            hold_time,
            role,
            ..params(&peer)
        };
        as_added_and_after_a_restart(&Site::new(""), Some(&peer), request, async |_, when| {
            let open = peer.accept().await.daemon_open;
            assert_eq!((open.hold_time, roles(&open)), expected, "{when}");
        })
        .await;
    }
}

/// RFC 5065 §4: toward a member of its confederation a speaker is its
/// Member-AS (65001 here), toward anyone else the Confederation Identifier.
#[tokio::test]
async fn a_confederation_member_is_sent_the_member_as() {
    for (confederation_member, my_as) in [(true, 65001), (false, 64500)] {
        let peer = FakePeer::bind().await;
        let mut site = Site::new("");
        site.daemon_lines = "confederation_id = 64500".into();
        let request = AddPeerParams {
            confederation_member,
            ..params(&peer)
        };
        as_added_and_after_a_restart(&site, Some(&peer), request, async |_, when| {
            let open = peer.accept().await.daemon_open;
            assert_eq!(open.my_as, my_as, "{when}");
        })
        .await;
    }
}

/// A peer whose kernel drops what arrives with a TTL below `min`, and that
/// answers at 255.
fn peer_that_needs_ttl(min: u8) -> FakePeer {
    let listener = std::net::TcpListener::bind(SocketAddr::new(LOOPBACK, 0)).unwrap();
    listener.set_ttl(255).unwrap();
    ironbgp_sys::min_ttl::set_min_ttl(listener.as_fd(), ironbgp_sys::min_ttl::IpFamily::V4, min)
        .unwrap();
    listener.set_nonblocking(true).unwrap();
    FakePeer::new(TcpListener::from_std(listener).unwrap())
}

/// The daemon sends at the TTL the peer was given: 1 by default (RFC 4271's
/// directly connected peer, ADR-065), `ebgp_multihop`, or 255 with GTSM (RFC
/// 5082 §3: "The TTL field in all IP packets used for transmission of messages
/// associated with GTSM-enabled protocol sessions MUST be set to 255"). The
/// peer's kernel tells: it answers nothing that arrives with less.
#[tokio::test]
async fn packets_are_sent_with_the_ttl_the_peer_was_given() {
    let multihop = |hops| AddPeerParams {
        ebgp_multihop: Some(hops),
        ..AddPeerParams::new(LOOPBACK, u32::from(PEER_AS))
    };
    let gtsm = AddPeerParams {
        ttl_security_hops: Some(1),
        ..AddPeerParams::new(LOOPBACK, u32::from(PEER_AS))
    };
    let default = AddPeerParams::new(LOOPBACK, u32::from(PEER_AS));
    for (settings, needs, reached) in [
        (multihop(5), 5, true),
        (multihop(5), 6, false),
        (default.clone(), 1, true),
        (default, 2, false),
        (gtsm, 255, true),
    ] {
        let peer = peer_that_needs_ttl(needs);
        let request = AddPeerParams {
            port: params(&peer).port,
            ..settings
        };
        as_added_and_after_a_restart(
            &Site::new(""),
            Some(&peer),
            request.clone(),
            async |_, when| {
                if reached {
                    peer.accept().await;
                } else {
                    assert!(
                        !peer.is_dialled_within(QUIET).await,
                        "{when}: {request:?} reached a peer that needs a TTL of {needs}"
                    );
                }
            },
        )
        .await;
    }
}

/// RFC 5082 §3: the receiver "MAY drop packets classified as Dangerous", those
/// whose TTL is below what the hops allow. This peer sends at the system's
/// default, 64, which `ttl_security_hops = 1` (at least 255) does not take.
#[tokio::test]
async fn with_ttl_security_a_peer_at_a_low_ttl_is_not_heard() {
    let peer = FakePeer::bind().await;
    let request = AddPeerParams {
        ttl_security_hops: Some(1),
        ..params(&peer)
    };
    as_added_and_after_a_restart(&Site::new(""), Some(&peer), request, async |_, when| {
        assert!(!peer.is_dialled_within(QUIET).await, "{when}");
    })
    .await;
}

/// RFC 4271 §10: the ConnectRetryTime, times a factor from 0.75 to 1.0, is the
/// wait after a refused connection. The daemon logs the wait it chose.
#[tokio::test]
async fn a_refused_dial_is_repeated_after_the_peers_connect_retry_time() {
    let closed = ClosedPort::bind();
    let request = AddPeerParams {
        port: Some(closed.port()),
        connect_retry_time: Some(33),
        ..AddPeerParams::new(LOOPBACK, u32::from(PEER_AS))
    };
    as_added_and_after_a_restart(&Site::new(""), None, request, async |daemon, when| {
        let deadline = Instant::now() + TIMEOUT;
        let wait: f64 = loop {
            let log = daemon.log_text();
            let found = log
                .lines()
                .filter(|line| line.contains("connection to the peer failed"))
                .find_map(|line| {
                    line.split_once("\"in ")?
                        .1
                        .split_once("s\"")?
                        .0
                        .parse()
                        .ok()
                });
            if let Some(wait) = found {
                break wait;
            }
            assert!(Instant::now() < deadline, "{when}: no failed dial:\n{log}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        // Shown to a tenth of a second.
        assert!((24.7..=33.0).contains(&wait), "{when}: {wait} s");
    })
    .await;
}

/// RFC 8538 §4.1: the stale timer bounds how long routes are kept, whatever
/// Restart Time the peer advertised, 120 s here.
#[tokio::test]
async fn stale_routes_go_when_the_peers_stale_route_time_is_over() {
    const STALE: Duration = Duration::from_secs(3);
    const PREFIX: &str = "198.51.100.0/24";
    async fn holds(daemon: &mut Daemon, peer: IpAddr) -> bool {
        let routes = daemon.client.list_routes(Some(peer)).await.unwrap();
        routes.iter().any(|r| r.prefix == *PREFIX)
    }
    async fn until(daemon: &mut Daemon, held: bool, within: Duration, when: &str) {
        let deadline = Instant::now() + within;
        while holds(daemon, LOOPBACK).await != held {
            assert!(Instant::now() < deadline, "{when}: held is still {}", !held);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    let peer = FakePeer::bind().await;
    let request = AddPeerParams {
        stale_route_time: Some(3),
        import_default: Some(true),
        ..params(&peer)
    };
    as_added_and_after_a_restart(
        &Site::new(""),
        Some(&peer),
        request,
        async |daemon, when| {
            let mut session = peer.accept_graceful(0, 120).await;
            session.announce(PREFIX).await;
            until(daemon, true, TIMEOUT, when).await;
            // Before the close, so that a removal at the deadline is never early.
            let closing = Instant::now();
            session.close_without_notification().await;
            until(daemon, false, TIMEOUT, when).await;
            let kept = closing.elapsed();
            assert!(kept >= STALE, "{when}: removed after {kept:?}");
        },
    )
    .await;
}

/// RFC 9003 §2: the Shutdown Communication in an Administrative Shutdown is
/// the peer's own, not `[daemon] shutdown_message`, and an empty one is none.
#[tokio::test]
async fn a_stop_tells_the_peer_its_own_shutdown_message() {
    for (message, expected) in [
        (Some("moving"), Some("moving")),
        (Some(""), None),
        (None, Some("the daemon's")),
    ] {
        let peer = FakePeer::bind().await;
        let mut site = Site::new("");
        // Without Graceful Restart a stop is a plain Administrative Shutdown.
        site.graceful_restart_time = 0;
        site.daemon_lines = "shutdown_message = \"the daemon's\"".into();
        let request = AddPeerParams {
            shutdown_message: message.map(str::to_owned),
            ..params(&peer)
        };
        as_added_and_after_a_restart(&site, Some(&peer), request, async |daemon, when| {
            let mut session = peer.accept().await;
            daemon.signal("TERM");
            let notification = session.notification().await;
            assert_eq!(
                notification.error,
                NotificationError::Cease(CeaseError::AdministrativeShutdown)
            );
            assert_eq!(
                decode_shutdown_message(&notification.data)
                    .filter(|m| !m.is_empty())
                    .as_deref(),
                expected,
                "{when}, {message:?}"
            );
            assert!(session.closed_by_daemon().await);
            daemon.exit_status(TIMEOUT).await;
        })
        .await;
    }
}
