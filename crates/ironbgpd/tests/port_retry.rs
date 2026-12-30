//! A port chosen for the daemon can be taken before the daemon binds it. The
//! harness (`common::Site::start`) hears of that from the daemon and starts it
//! again on other ports, instead of leaving a test to fail on a collision that
//! says nothing about the daemon.
//!
//! Each test makes the collision certain by offering a port that is held.

mod common;

use std::net::{Ipv4Addr, TcpListener, TcpStream};

use common::*;
use ironbgp_client::DaemonClient as _;

fn hold(address: Ipv4Addr) -> (TcpListener, u16) {
    let listener = TcpListener::bind((address, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// A port that the daemon's wildcard bind (BGP) finds taken.
fn held() -> (TcpListener, u16) {
    hold(Ipv4Addr::UNSPECIFIED)
}

/// A port that a loopback bind (the management API, health and, by default,
/// metrics) finds taken. A wildcard holder would not do: macOS lets a loopback
/// bind succeed beside it.
fn held_on_loopback() -> (TcpListener, u16) {
    hold(Ipv4Addr::LOCALHOST)
}

#[tokio::test]
async fn a_taken_management_port_is_replaced() {
    let (_held, port) = held_on_loopback();
    let site = Site::new("");
    site.offer_first([port]);

    let mut daemon = site.start().await;

    assert_ne!(daemon.grpc_port, port);
    daemon.client.list_peers().await.unwrap();
    assert!(
        !daemon.log_text().contains("management_server_bind_failed"),
        "the log is the second start's"
    );
}

#[tokio::test]
async fn a_taken_bgp_port_is_replaced() {
    let (_held, port) = held();
    let mut site = Site::new("");
    site.choose_bgp_port = true;
    site.offer_first([free_port(), port]);

    let daemon = site.start().await;

    assert_ne!(daemon.bgp_port, port);
    // The daemon listens where it was told.
    TcpStream::connect((Ipv4Addr::LOCALHOST, daemon.bgp_port)).unwrap();
}

#[tokio::test]
async fn a_taken_metrics_port_is_replaced() {
    let (_held, port) = held_on_loopback();
    let mut site = Site::new("");
    site.choose_metrics_port = true;
    site.offer_first([free_port(), port]);

    let daemon = site.start().await;

    assert_ne!(daemon.metrics_port, port);
    TcpStream::connect((Ipv4Addr::LOCALHOST, daemon.metrics_port)).unwrap();
}

#[tokio::test]
async fn a_taken_health_port_is_replaced() {
    let (_held, port) = held_on_loopback();
    let mut site = Site::new("");
    site.choose_health_port = true;
    site.offer_first([free_port(), port]);

    let daemon = site.start().await;

    assert_ne!(daemon.health_port, port);
    TcpStream::connect((Ipv4Addr::LOCALHOST, daemon.health_port)).unwrap();
}

/// On macOS a daemon's wildcard bind (`metrics_address = "0.0.0.0"`) succeeds
/// beside a loopback listener on the same port (another daemon's management
/// API, say), and a scrape of `127.0.0.1` reaches that other listener: the
/// harness has to ask the port, not only the log.
#[tokio::test]
async fn a_metrics_port_that_another_listener_answers_on_is_replaced() {
    let (shadow, port) = held_on_loopback();
    let hang_up = std::thread::spawn(move || {
        // Closes what it accepts, as a management API does an HTTP/1 request.
        while let Ok((stream, _)) = shadow.accept() {
            drop(stream);
        }
    });
    let mut site = Site::new("");
    site.choose_metrics_port = true;
    site.metrics_address = Some(std::net::Ipv4Addr::UNSPECIFIED.into());
    site.offer_first([free_port(), port]);

    let daemon = site.start().await;

    assert_ne!(daemon.metrics_port, port);
    // The thread ends with the test process.
    drop(hang_up);
}

/// Taken on both families, the daemon has no BGP listener at all and exits
/// before its management API listens.
#[tokio::test]
async fn a_bgp_port_taken_on_both_families_is_replaced() {
    // Held on IPv4 from the moment it is chosen, and then on IPv6 if that is
    // free there too; otherwise another port. Never released in between.
    let (_v4, _v6, port) = std::iter::repeat_with(|| {
        let (v4, port) = held();
        let v6 = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).unwrap();
        v6.set_only_v6(true).unwrap();
        v6.bind(&std::net::SocketAddr::new(std::net::Ipv6Addr::UNSPECIFIED.into(), port).into())
            .ok()?;
        v6.listen(1).unwrap();
        Some((v4, v6, port))
    })
    .take(64)
    .flatten()
    .next()
    .expect("a port free on both families");
    let mut site = Site::new("");
    site.choose_bgp_port = true;
    site.offer_first([free_port(), port]);

    let daemon = site.start().await;

    assert_ne!(daemon.bgp_port, port);
    TcpStream::connect((Ipv4Addr::LOCALHOST, daemon.bgp_port)).unwrap();
}

/// The same collision on a port the test chose itself is the test's to see.
#[tokio::test]
#[should_panic(expected = "could not bind the BGP port")]
async fn a_bgp_port_the_test_chose_that_is_taken_on_both_families_is_reported() {
    // Held on IPv4 from the moment it is chosen, and then on IPv6 if that is
    // free there too; otherwise another port. Never released in between.
    let (_v4, _v6, port) = std::iter::repeat_with(|| {
        let (v4, port) = held();
        let v6 = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).unwrap();
        v6.set_only_v6(true).unwrap();
        v6.bind(&std::net::SocketAddr::new(std::net::Ipv6Addr::UNSPECIFIED.into(), port).into())
            .ok()?;
        v6.listen(1).unwrap();
        Some((v4, v6, port))
    })
    .take(64)
    .flatten()
    .next()
    .expect("a port free on both families");
    let mut site = Site::new("");
    site.bgp_port = port;
    let _daemon = site.start().await;
}

/// Each kind of collision in turn, on three starts in a row.
#[tokio::test]
async fn several_collisions_in_a_row_are_survived() {
    let (_a, grpc_taken) = held_on_loopback();
    let (_b, bgp_taken) = held();
    let (_c, metrics_taken) = held_on_loopback();
    let mut site = Site::new("");
    site.choose_bgp_port = true;
    site.choose_metrics_port = true;
    // Management, BGP and metrics ports of each start. The first cannot bind
    // its management port, the second its BGP port, the third its metrics
    // port; the fourth takes free ports. Chosen together, so that no two
    // offers repeat a port and fail a start for another reason.
    let [b1, m1, g2, m2, g3, b3] = free_ports();
    site.offer_first([grpc_taken, b1, m1, g2, bgp_taken, m2, g3, b3, metrics_taken]);

    let mut daemon = site.start().await;

    assert_ne!(daemon.grpc_port, grpc_taken);
    assert_ne!(daemon.bgp_port, bgp_taken);
    assert_ne!(daemon.metrics_port, metrics_taken);
    daemon.client.list_peers().await.unwrap();
    TcpStream::connect((Ipv4Addr::LOCALHOST, daemon.bgp_port)).unwrap();
}

/// The daemon dials its peers before it binds the management port, so the
/// start that fails may leave a connection at the peer, closed by the daemon
/// that has gone. `start` discards it, so the peer's first connection is the
/// second daemon's.
#[tokio::test]
async fn a_dead_daemons_connection_is_not_the_peers_session() {
    let (_held, port) = held_on_loopback();
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table("export_default = \"accept\"\nconnect_retry_time = 1"));
    site.offer_first([port]);

    let _daemon = site.start().await;

    let mut session = peer.accept().await;
    assert!(session.initial_update().await.is_empty());
    assert!(!peer.is_dialled_within(QUIET).await, "a third connection");
}

/// The same for a peer on a listener the test made, at another address, and a
/// metrics port that is taken. The daemon keeps running without its metrics
/// port, so the start that is given up on has always had time to dial.
#[tokio::test]
async fn a_dead_daemons_connection_is_not_the_session_of_a_peer_on_its_own_listener() {
    let (_held, port) = held_on_loopback();
    let address = Ipv4Addr::new(127, 0, 0, 31);
    let listener = tokio::net::TcpListener::bind((address, 0))
        .await
        .unwrap_or_else(|e| {
            panic!(
                "cannot listen on {address}: {e}\n\
                 On macOS add it first: sudo ifconfig lo0 alias {address} up"
            )
        });
    let peer = FakePeer::new(listener);
    let mut site = Site::new(peer.table("export_default = \"accept\"\nconnect_retry_time = 1"));
    site.choose_metrics_port = true;
    site.offer_first([free_port(), port]);

    let daemon = site.start().await;
    assert_ne!(daemon.metrics_port, port);

    let mut session = peer.accept().await;
    assert!(session.initial_update().await.is_empty());
}

/// What the daemon that is kept dials is never discarded, however soon it
/// closes the connection: a held peer that is dialled and hung up on is still
/// dialled.
#[tokio::test]
async fn a_dial_that_is_closed_at_once_is_still_a_dial() {
    let peer = FakePeer::bind().await;
    let port = peer.listener().local_addr().unwrap().port();
    let dialler = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        drop(tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await);
    });

    assert!(peer.is_dialled_within(QUIET).await);

    dialler.await.unwrap();
}

/// The daemon binds IPv4 and IPv6 listeners on the BGP port, and either can be
/// the one that finds it taken.
#[tokio::test]
async fn a_bgp_port_taken_on_ipv6_alone_is_replaced() {
    // Held on IPv6 from the moment it is chosen: a port chosen free and then
    // bound here could be taken in between.
    let v6 = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).unwrap();
    v6.set_only_v6(true).unwrap();
    v6.bind(&std::net::SocketAddr::new(std::net::Ipv6Addr::UNSPECIFIED.into(), 0).into())
        .unwrap();
    v6.listen(1).unwrap();
    let port = v6.local_addr().unwrap().as_socket().unwrap().port();
    // `free_port` passes over a port held on IPv6, so it cannot hand `port`
    // back as the gRPC port (the daemon would reject equal gRPC and BGP
    // ports). Checked here too, since that is what this test depends on.
    let grpc_port = free_port();
    assert_ne!(grpc_port, port);
    let mut site = Site::new("");
    site.choose_bgp_port = true;
    site.offer_first([grpc_port, port]);

    let daemon = site.start().await;

    assert_ne!(daemon.bgp_port, port);
    // Both of the daemon's listeners are up.
    assert!(!daemon.log_text().contains("BGP listener failed"));
}

/// A port the test chose itself is not the harness's to replace.
#[tokio::test]
#[should_panic(expected = "could not bind the BGP port")]
async fn a_taken_bgp_port_the_test_chose_is_reported() {
    let (_held, port) = held();
    let mut site = Site::new("");
    site.bgp_port = port;
    let _daemon = site.start().await;
}
