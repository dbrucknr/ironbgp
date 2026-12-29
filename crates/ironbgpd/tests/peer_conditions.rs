//! `/readyz` and the metric for a peer that is down or whose sessions keep
//! ending (ADR-124, #806), against the binary.
//!
//! The expectations are the issue's: each is a degradation that names the peer,
//! and the daemon stays ready with status 200, since a restart would cure
//! neither and would drop every other session.

mod common;

use common::*;
use ironbgp_client::DaemonClient as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const DOWN: &str = "ironbgpd_peer_condition{peer=\"127.0.0.1\",condition=\"peer_down\"}";
const FLAPPING: &str = "ironbgpd_peer_condition{peer=\"127.0.0.1\",condition=\"peer_flapping\"}";

/// The whole answer; it must be a 200 in every state these tests make.
async fn readyz(daemon: &Daemon) -> String {
    let mut stream = tokio::net::TcpStream::connect((LOOPBACK, daemon.health_port))
        .await
        .unwrap();
    stream
        .write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200 "), "ready: {answer}");
    answer
}

/// Polls `/readyz` until it names `reason`, or no longer does, and returns that
/// answer.
async fn readyz_until(daemon: &Daemon, reason: &str, named: bool) -> String {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let answer = readyz(daemon).await;
            if answer.contains(reason) == named {
                return answer;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{reason} still {}named", if named { "not " } else { "" }))
}

async fn metric_until(daemon: &Daemon, series: &str, value: f64) {
    tokio::time::timeout(TIMEOUT, async {
        while metric_value(LOOPBACK, daemon.metrics_port, series).await != Some(value) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{series} never {value}"));
}

fn site(peer: &FakePeer, daemon_lines: &str) -> Site {
    let mut site = Site::new(peer.table("connect_retry_time = 1\n"));
    daemon_lines.clone_into(&mut site.daemon_lines);
    site.choose_metrics_port = true;
    site.choose_health_port = true;
    site
}

#[tokio::test]
async fn a_peer_that_is_down_or_flaps_degrades_a_daemon_that_stays_ready() {
    let peer = FakePeer::bind().await;
    let site = site(&peer, "peer_down_after = 1\n");
    let daemon = site.start().await;

    // The peer takes the connection and never answers: it has never been up.
    let answer = readyz_until(&daemon, "peer_down", true).await;
    assert!(answer.contains("\"status\":\"degraded\""), "{answer}");
    assert!(answer.contains("127.0.0.1 for "), "{answer}");
    metric_until(&daemon, DOWN, 1.0).await;

    for ended in 0..3 {
        let answer = readyz(&daemon).await;
        assert!(!answer.contains("peer_flapping"), "{ended}: {answer}");
        let session = peer.accept().await;
        let answer = readyz_until(&daemon, "peer_down", false).await;
        assert!(answer.contains("\"status\":\"ok\""), "{ended}: {answer}");
        drop(session);
        readyz_until(&daemon, "peer_down", true).await;
    }
    let answer = readyz_until(&daemon, "peer_flapping", true).await;
    assert!(
        answer.contains("127.0.0.1: 3 sessions ended in the last "),
        "{answer}"
    );
    metric_until(&daemon, FLAPPING, 1.0).await;

    // Back up: no longer down, and still said to be flapping.
    let _session = peer.accept().await;
    let answer = readyz_until(&daemon, "peer_down", false).await;
    assert!(answer.contains("peer_flapping"), "{answer}");
    metric_until(&daemon, DOWN, 0.0).await;

    let log = daemon.log_text();
    for line in ["peer condition raised", "peer condition cleared"] {
        assert!(log.contains(line), "{line}: {log}");
    }
}

/// Sessions held for a controller's replay (ADR-062) are not down until they
/// are released, and a removed peer is not down at all.
#[tokio::test]
async fn a_held_or_removed_peer_is_not_down() {
    let peer = FakePeer::bind().await;
    let site = site(&peer, "peer_down_after = 1\nreplay_timeout = 100\n");
    let mut daemon = site.start().await;
    metric_until(&daemon, DOWN, 0.0).await;
    // Well past the time: a wrong report would be there by now.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let answer = readyz(&daemon).await;
    assert!(!answer.contains("peer_down"), "{answer}");

    let (instance, _) = daemon.originated().await;
    daemon.client.complete_replay(&instance).await.unwrap();
    readyz_until(&daemon, "peer_down", true).await;
    daemon.client.remove_peer(LOOPBACK).await.unwrap();
    readyz_until(&daemon, "peer_down", false).await;
}
