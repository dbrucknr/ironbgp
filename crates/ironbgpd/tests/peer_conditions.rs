//! `/readyz` and the metric for a peer that is down, whose sessions keep ending
//! that has stopped reading, or that urgent changes do not get out to (ADR-124,
//! ADR-125, ADR-126, #806), against the binary.
//!
//! The expectations are the issue's: each is a degradation that names the peer,
//! and the daemon stays ready with status 200, since a restart would cure
//! none and would drop every other session.
//!
//! They look only for reasons that name a peer. Others can come and go with what
//! else runs on the host: a container that starts changes its kernel routes, which
//! the daemon reports.

mod common;

use common::*;
#[cfg(target_os = "linux")]
use futures::StreamExt as _;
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
        assert!(!answer.contains("\"peer_"), "{ended}: {answer}");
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

/// A peer that stops reading is reported long before the `SendHoldTimer` ends
/// its session, and no longer once it reads again. While it only stops for less
/// than that, or reads slowly, nothing is.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_peer_that_stops_reading_is_said_to_until_it_reads_again() {
    const REASON: &str = "peer_not_taking_updates";
    // Each with a community of its own, so an UPDATE of its own: far more than
    // the 16 KiB the peer's socket holds and the 64 KiB the daemon's may.
    const ROUTES: u32 = 10_000;
    let series = format!("ironbgpd_peer_condition{{peer=\"{ROUTE_PEER}\",condition=\"{REASON}\"}}");
    let peer = RoutePeer::bind().await;
    let mut site = Site::new(peer.table("export_default = \"accept\"\nconnect_retry_time = 1\n"));
    RoutePeer::listen_for(&mut site);
    site.choose_metrics_port = true;
    site.choose_health_port = true;
    let mut daemon = site.start().await;
    let mut session = peer.accept_with_receive_buffer(&daemon, 16 * 1024).await;
    let routes = (0..ROUTES)
        .map(|i| {
            let mut route = route(&format!("198.18.{}.{}/32", i >> 8, i & 255));
            route.communities = vec![i];
            route
        })
        .collect();
    metric_until(&daemon, &series, 0.0).await;

    let stopped = std::time::Instant::now();
    daemon.client.originate_routes(routes).await.unwrap();
    let answer = readyz_until(&daemon, REASON, true).await;
    let after = stopped.elapsed().as_secs();
    assert!((10..20).contains(&after), "after {after} s");
    assert!(answer.contains("\"status\":\"degraded\""), "{answer}");
    assert!(
        answer.contains(&format!("{ROUTE_PEER} has acknowledged nothing")),
        "{answer}"
    );
    assert!(!answer.contains("peer_down"), "still up: {answer}");
    metric_until(&daemon, &series, 1.0).await;

    // Slowly: a message every 5 ms. The peer's kernel acknowledges again once
    // enough of its buffer is free, so the report may outlast the first reads.
    let reader = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            session.reader.next().await.unwrap().unwrap();
        }
    });
    readyz_until(&daemon, REASON, false).await;
    // It stays unreported for longer than the time to be reported, with far
    // more still to be sent than the peer has read.
    let slowly = std::time::Instant::now();
    while slowly.elapsed().as_secs() < 13 {
        let answer = readyz(&daemon).await;
        assert!(!answer.contains(REASON), "it reads: {answer}");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let owed = "ironbgpd_bgp_outbound_pending_prefixes{peer=\"127.0.0.2\",afi=\"ipv4\"}";
    let owed = metric_value(LOOPBACK, daemon.metrics_port, owed).await;
    assert!(owed > Some(0.0), "the load was still under way: {owed:?}");
    metric_until(&daemon, &series, 0.0).await;
    assert!(!reader.is_finished(), "the session stayed up");
    reader.abort();
}

/// A healthy peer that is sent one route and then nothing is not reported: its
/// acknowledgement comes after the write, with no later write to notice it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_quiet_peer_that_took_its_last_route_is_not_said_to_have_stopped() {
    let peer = RoutePeer::bind().await;
    let mut site = Site::new(peer.table("export_default = \"accept\"\nconnect_retry_time = 1\n"));
    RoutePeer::listen_for(&mut site);
    site.choose_health_port = true;
    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    let prefix = "198.18.0.0/24".to_owned();
    daemon.client.originate_route(route(&prefix)).await.unwrap();
    let mut seen = Observed::default();
    session
        .observe_until_announced(&[prefix].into(), &mut seen)
        .await;

    let quiet = std::time::Instant::now();
    while quiet.elapsed().as_secs() < 14 {
        let answer = readyz(&daemon).await;
        assert!(!answer.contains("peer_not_taking_updates"), "{answer}");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// `n` routes that need an UPDATE each: every one has a community of its own.
fn bulk(n: u32) -> Vec<ironbgp_client::types::OriginateRouteParams> {
    (0..n)
        .map(|i| {
            let mut route = route(&format!("198.18.{}.{}/32", i >> 8, i & 255));
            route.communities = vec![i];
            route
        })
        .collect()
}

async fn still_owed(daemon: &Daemon) -> f64 {
    let series = "ironbgpd_bgp_outbound_pending_prefixes{peer=\"127.0.0.2\",afi=\"ipv4\"}";
    metric_value(LOOPBACK, daemon.metrics_port, series)
        .await
        .expect("the gauge")
}

const URGENT: &str = "peer_urgent_changes_waiting";

/// Behind a peer that has stopped reading, a large batch alone is not reported
/// as changes that wait too long; one single change is, until it has gone.
#[tokio::test]
async fn a_single_change_that_cannot_get_out_is_reported_and_a_batch_is_not() {
    let series = format!("ironbgpd_peer_condition{{peer=\"{ROUTE_PEER}\",condition=\"{URGENT}\"}}");
    let peer = RoutePeer::bind().await;
    let mut site = Site::new(peer.table("export_default = \"accept\"\nconnect_retry_time = 1\n"));
    RoutePeer::listen_for(&mut site);
    site.choose_metrics_port = true;
    site.choose_health_port = true;
    let mut daemon = site.start().await;
    let mut session = peer.accept_with_receive_buffer(&daemon, 16 * 1024).await;
    daemon.client.originate_routes(bulk(20_000)).await.unwrap();

    let batch_only = std::time::Instant::now();
    while batch_only.elapsed().as_secs() < 12 {
        let answer = readyz(&daemon).await;
        assert!(!answer.contains(URGENT), "only a batch waits: {answer}");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert!(still_owed(&daemon).await > 0.0, "the batch does wait");
    metric_until(&daemon, &series, 0.0).await;

    let asked = std::time::Instant::now();
    let single = "203.0.113.7/32";
    daemon.client.originate_route(route(single)).await.unwrap();
    let answer = readyz_until(&daemon, URGENT, true).await;
    let after = asked.elapsed().as_secs();
    assert!((5..18).contains(&after), "after {after} s");
    assert!(answer.contains("\"status\":\"degraded\""), "{answer}");
    assert!(answer.contains(&format!("{ROUTE_PEER}: a single or urgent")));
    metric_until(&daemon, &series, 1.0).await;

    let mut seen = Observed::default();
    session
        .observe_until_announced(&[single.to_owned()].into(), &mut seen)
        .await;
    readyz_until(&daemon, URGENT, false).await;
    metric_until(&daemon, &series, 0.0).await;
}

/// A load that a `send_rate_limit` makes last far longer than the time allowed
/// raises nothing, with single changes made all the while.
#[tokio::test]
async fn a_slow_load_with_single_changes_in_it_raises_nothing() {
    let peer = RoutePeer::bind().await;
    let mut site = Site::new(
        peer.table("export_default = \"accept\"\nconnect_retry_time = 1\nsend_rate_limit = 200\n"),
    );
    RoutePeer::listen_for(&mut site);
    site.choose_metrics_port = true;
    site.choose_health_port = true;
    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    let reader = tokio::spawn(async move {
        loop {
            session.next_update().await;
        }
    });
    daemon.client.originate_routes(bulk(5_000)).await.unwrap();
    let start = std::time::Instant::now();
    let mut n = 0;
    while start.elapsed().as_secs() < 14 {
        let single = format!("203.0.113.{}/32", n % 250);
        daemon.client.originate_route(route(&single)).await.unwrap();
        n += 1;
        let answer = readyz(&daemon).await;
        assert!(!answer.contains("\"peer_"), "{answer}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        still_owed(&daemon).await > 0.0,
        "the load was still under way"
    );
    assert!(!reader.is_finished(), "the session stayed up");
    reader.abort();
}
