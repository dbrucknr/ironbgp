//! Issue #624, ADR-096: a flood of connections to the daemon's own listeners
//! leaves BGP its file descriptors.
//!
//! The daemon runs with a low descriptor limit, set in the child process only,
//! and each flood opens more connections than that limit. What must hold is
//! taken from the issue, not from the daemon's numbers: a configured peer that
//! connects during the flood is accepted, and a controller that was connected
//! before it goes on working.
//!
//! Linux: the descriptors are counted in `/proc`.
#![cfg(target_os = "linux")]

mod common;

use std::time::Duration;

use common::*;
use ironbgp_client::{DaemonClient as _, IronbgpClient};
use tokio::net::TcpStream;

/// The daemon's descriptor limit.
const DESCRIPTORS: u32 = 220;
/// Connections of one flood: more than [`DESCRIPTORS`].
const FLOOD: usize = 260;

/// Opens [`FLOOD`] connections to `port` and sends nothing on them. At its
/// descriptor limit the daemon leaves connections in the listen queue, and
/// once that is full they do not complete: those count for nothing here.
async fn idle_flood(port: u16) -> Vec<TcpStream> {
    let dials = (0..FLOOD).map(|_| {
        tokio::time::timeout(Duration::from_secs(2), TcpStream::connect((LOOPBACK, port)))
    });
    futures::future::join_all(dials)
        .await
        .into_iter()
        .filter_map(|dial| dial.ok()?.ok())
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Listener {
    Management,
    Metrics,
    Health,
}

/// Floods `listeners`, then has a configured peer connect, and a controller
/// that was connected before originate a route to it.
async fn bgp_survives_a_flood_of(listeners: &[Listener]) {
    let peer = RoutePeer::bind().await;
    let mut site = peer.site("export_default = \"accept\"\nconnect_retry_time = 1\n");
    site.descriptors = Some(DESCRIPTORS);
    site.choose_metrics_port = true;
    site.choose_health_port = true;
    // `start` has the client call the API, so it is connected from here on.
    let mut daemon = site.start().await;
    let dialled = peer.dialled().await;

    let mut flood = Vec::new();
    for listener in listeners {
        flood.extend(
            idle_flood(match listener {
                Listener::Management => daemon.grpc_port,
                Listener::Metrics => daemon.metrics_port,
                Listener::Health => daemon.health_port,
            })
            .await,
        );
    }
    eprintln!(
        "{} connections open to {listeners:?}; the daemon has {} of {DESCRIPTORS} descriptors open",
        flood.len(),
        daemon.open_descriptors()
    );

    // A controller that has to connect now gets in, past the idle connections.
    if listeners.contains(&Listener::Management) {
        let mut late =
            IronbgpClient::connect(format!("http://127.0.0.1:{}", daemon.grpc_port)).unwrap();
        tokio::time::timeout(Duration::from_secs(5), late.list_peers())
            .await
            .expect("answered before the idle connections time out")
            .expect("a controller connects during the flood");
    }

    let mut session = peer.take_over(dialled, &daemon).await;
    session.initial_update().await;
    daemon
        .client
        .originate_route(route("198.18.0.0/24"))
        .await
        .expect("the controller that was connected still works");
    session.expect_announced(&["198.18.0.0/24"]).await;
    assert!(
        daemon.open_descriptors() < DESCRIPTORS as usize,
        "no descriptor is left:\n{}",
        daemon.log_text()
    );
    drop(flood);
}

#[tokio::test]
async fn a_peer_connects_during_a_flood_of_the_management_port() {
    bgp_survives_a_flood_of(&[Listener::Management]).await;
}

#[tokio::test]
async fn a_peer_connects_during_a_flood_of_the_metrics_port() {
    bgp_survives_a_flood_of(&[Listener::Metrics]).await;
}

#[tokio::test]
async fn a_peer_connects_during_a_flood_of_the_health_port() {
    bgp_survives_a_flood_of(&[Listener::Health]).await;
}

#[tokio::test]
async fn a_peer_connects_during_a_flood_of_every_port_at_once() {
    bgp_survives_a_flood_of(&[Listener::Management, Listener::Metrics, Listener::Health]).await;
}

/// A limit that is too low for the configuration, so a flood does reach it.
/// The daemon said so when it started; it tries `accept` again at a pace, not
/// in a loop; and it works again once the flood has gone.
#[tokio::test]
async fn at_the_descriptor_limit_the_daemon_does_not_spin_and_recovers() {
    let mut site = Site::new("");
    site.descriptors = Some(40);
    site.choose_metrics_port = true;
    let mut daemon = site.start().await;
    let log = daemon.log_text();
    assert!(
        log.contains(
            "the limit on open file descriptors is lower than this configuration can need"
        ) && log.contains("limit=40"),
        "{log}"
    );

    let began = std::time::Instant::now();
    let flood = idle_flood(daemon.grpc_port).await;
    // Long enough for a loop without a pause to fail many thousand times.
    tokio::time::sleep(Duration::from_secs(2)).await;
    drop(flood);

    daemon
        .client
        .list_peers()
        .await
        .expect("the controller that was connected still works");
    let mut late =
        IronbgpClient::connect(format!("http://127.0.0.1:{}", daemon.grpc_port)).unwrap();
    let deadline = std::time::Instant::now() + TIMEOUT;
    while let Err(e) = late.list_peers().await {
        assert!(std::time::Instant::now() < deadline, "never recovered: {e}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let errors = metric_value(
        LOOPBACK,
        daemon.metrics_port,
        "ironbgpd_management_accept_errors_total",
    )
    .await
    .unwrap_or_default();
    // One every 100 ms at most.
    let most = began.elapsed().as_secs_f64() * 10.0 + 1.0;
    assert!(
        (1.0..=most).contains(&errors),
        "{errors} failed accepts, expected 1 to {most}"
    );
    let lines = daemon
        .log_text()
        .matches("management listener accept error")
        .count();
    assert!(
        (1..=4).contains(&lines),
        "{lines} lines for {errors} errors"
    );
}
