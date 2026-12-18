//! `[daemon] max_originated_routes_v4`/`_v6` (#621, ADR-093), against the
//! binary: what a controller, a monitor and a peer each see when the limit is
//! reached.
//!
//! The expectations are PR-13's: a change past the limit is refused whole with
//! `RESOURCE_EXHAUSTED` naming the limit and the count, the peer keeps every
//! route it had, a withdrawal is accepted, and the daemon stays *ready* and
//! says it is degraded, so that nothing restarts it (a restart would withdraw
//! every route).

mod common;

use common::*;
use ironbgp_client::error::ClientError;
use ironbgp_client::types::{ExceededOriginationLimit, OriginationLimit, OriginationLimitExceeded};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const LIMITS: &str = "max_originated_routes_v4 = 3\nmax_originated_routes_v6 = 1\n";
const REFUSED: &str = "ironbgpd_originated_routes_refused_total{afi=\"ipv4\"}";
/// What `forwarding_state_after_crash = "store"` needs.
const STORE: &str = "replay_timeout = 60\nfib_install = false\nshutdown_mode = \"retain\"\n\
                         forwarding_state_after_crash = \"store\"\n";

fn prefixes(range: std::ops::Range<u8>) -> Vec<String> {
    range.map(|i| format!("198.18.{i}.0/24")).collect()
}

async fn originate(daemon: &mut Daemon, prefixes: &[String]) -> Result<u32, ClientError> {
    daemon
        .client
        .originate_routes(prefixes.iter().map(|p| route(p)).collect())
        .await
        .map(|outcome| outcome.count)
}

#[track_caller]
fn assert_refused<T: std::fmt::Debug>(answer: Result<T, ClientError>, parts: &[&str]) {
    let Err(ClientError::Rpc(status)) = answer else {
        panic!("not refused: {answer:?}");
    };
    assert_eq!(status.code(), tonic::Code::ResourceExhausted, "{status:?}");
    for part in parts {
        assert!(status.message().contains(part), "{part:?}: {status:?}");
    }
}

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
    answer
}

async fn metric(daemon: &Daemon, series: &str) -> Option<f64> {
    metric_value(LOOPBACK, daemon.metrics_port, series).await
}

#[tokio::test]
async fn at_the_limit_the_peer_keeps_every_route_and_the_daemon_stays_ready() {
    let peer = RoutePeer::bind().await;
    let mut site = Site::new(peer.table("export_default = \"accept\"\nconnect_retry_time = 1\n"));
    RoutePeer::listen_for(&mut site);
    site.daemon_lines = LIMITS.to_owned();
    site.choose_metrics_port = true;
    site.choose_health_port = true;
    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;

    assert_eq!(
        metric(&daemon, "ironbgpd_originated_route_limit{afi=\"ipv4\"}").await,
        Some(3.0)
    );
    assert_eq!(
        metric(&daemon, "ironbgpd_originated_route_limit{afi=\"ipv6\"}").await,
        Some(1.0)
    );
    assert_eq!(metric(&daemon, REFUSED).await, Some(0.0));

    // Two of three: below 90 %.
    let held = prefixes(0..2);
    assert_eq!(originate(&mut daemon, &held).await.unwrap(), 2);
    let mut seen = Observed::default();
    session
        .observe_until_announced(&held.iter().cloned().collect(), &mut seen)
        .await;
    assert!(
        !readyz(&daemon)
            .await
            .contains("originated_routes_near_limit")
    );

    // Two more do not fit, so neither is originated.
    assert_refused(
        originate(&mut daemon, &prefixes(2..4)).await,
        &[
            "max_originated_routes_v4 is 3",
            "2 ipv4 routes are originated now",
            "would add 2",
        ],
    );
    assert_eq!(daemon.originated().await.1, held);
    assert_eq!(metric(&daemon, REFUSED).await, Some(2.0));

    // The last place, then a single change past it.
    daemon
        .client
        .originate_route(route("198.18.2.0/24"))
        .await
        .unwrap();
    assert_refused(
        daemon.client.originate_route(route("198.18.3.0/24")).await,
        &["3 ipv4 routes are originated now"],
    );
    let answer = readyz(&daemon).await;
    assert!(answer.starts_with("HTTP/1.1 200 "), "ready: {answer}");
    assert!(
        answer.contains("\"status\":\"degraded\"")
            && answer.contains("originated_routes_near_limit")
            && answer.contains("3 ipv4 routes of max_originated_routes_v4 = 3"),
        "{answer}"
    );

    // The peer was sent the third route and nothing was taken from it.
    session
        .observe_until_announced(&prefixes(0..3).into_iter().collect(), &mut seen)
        .await;
    seen.extend(session.observe(QUIET).await);
    assert_eq!(seen.withdrawn, Announced::new());
    assert!(!seen.announced.contains("198.18.3.0/24"), "{seen:?}");

    // A withdrawal is accepted, makes room and clears the reason.
    daemon
        .client
        .withdraw_originated_route("198.18.0.0/24")
        .await
        .unwrap();
    assert!(
        !readyz(&daemon)
            .await
            .contains("originated_routes_near_limit")
    );
    daemon
        .client
        .originate_route(route("198.18.3.0/24"))
        .await
        .unwrap();
    assert_eq!(daemon.originated().await.1, prefixes(1..4));
}

/// #656, against the binary and over the wire: what a controller reads when it
/// starts, what a refusal tells it, and that a limit belongs to one process:
/// after a restart with another limit it reads the new one, under a new ID.
#[tokio::test]
async fn a_controller_reads_the_limits_and_learns_them_from_a_refusal() {
    let limits = |max_v4, originated_v4| {
        let limit = |max_routes, originated| OriginationLimit {
            max_routes,
            originated,
            in_progress: 0,
        };
        (limit(max_v4, originated_v4), limit(None, 1))
    };
    let peer = FakePeer::bind().await;
    let mut site = Site::new(peer.table(""));
    site.daemon_lines = "max_originated_routes_v4 = 3\n".to_owned();
    let mut daemon = site.start().await;
    originate(&mut daemon, &["2001:db8::/32".to_owned()])
        .await
        .unwrap();
    let first = daemon.client.origination_limits().await.unwrap();
    assert_eq!((first.ipv4, first.ipv6), limits(Some(3), 0));
    assert_eq!(first.daemon_instance_id, daemon.originated().await.0);

    // Nothing is held, and the batch is refused: only the limit explains it.
    let refused = originate(&mut daemon, &prefixes(0..4)).await.unwrap_err();
    assert_eq!(
        refused.origination_limit_exceeded(),
        Some(OriginationLimitExceeded {
            daemon_instance_id: first.daemon_instance_id.clone(),
            ipv4: Some(ExceededOriginationLimit {
                max_routes: 3,
                originated: 0,
                in_progress: 0,
                would_add: 4,
            }),
            ipv6: None,
        })
    );
    originate(&mut daemon, &prefixes(0..2)).await.unwrap();
    let held = daemon.client.origination_limits().await.unwrap();
    assert_eq!((held.ipv4, held.ipv6), limits(Some(3), 2));
    // Another refusal of the same daemon is not taken for the limit.
    let malformed = originate(&mut daemon, &["not a prefix".to_owned()]).await;
    assert_eq!(malformed.unwrap_err().origination_limit_exceeded(), None);
    daemon.kill();

    site.daemon_lines = "max_originated_routes_v4 = 5\n".to_owned();
    let mut daemon = site.start().await;
    originate(&mut daemon, &["2001:db8::/32".to_owned()])
        .await
        .unwrap();
    let second = daemon.client.origination_limits().await.unwrap();
    assert_eq!((second.ipv4, second.ipv6), limits(Some(5), 0));
    assert_eq!(second.daemon_instance_id, daemon.originated().await.0);
    assert_ne!(second.daemon_instance_id, first.daemon_instance_id);
}

/// A limit lowered below the table and a restart: the store (ADR-073) holds
/// more routes than the new limit allows, and none of them is originated from
/// it, so the process starts, empty and ready. The controller's replay past
/// the limit is refused like any change, and says so; one that fits is taken.
#[tokio::test]
async fn a_limit_lowered_below_the_stored_table_refuses_the_replay_and_not_the_start() {
    let peer = FakePeer::bind().await;
    let mut site = Site::new(peer.table(""));
    site.choose_health_port = true;
    site.daemon_lines = format!("{STORE}max_originated_routes_v4 = 3\n");
    let mut daemon = site.start().await;
    originate(&mut daemon, &prefixes(0..3)).await.unwrap();
    daemon.kill();
    let stored = std::fs::read(site.originated_store()).unwrap();

    site.daemon_lines = format!("{STORE}max_originated_routes_v4 = 2\n");
    let mut daemon = site.start().await;

    assert_eq!(daemon.originated().await.1, Vec::<String>::new());
    let answer = readyz(&daemon).await;
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    assert!(
        std::fs::read(site.originated_store())
            .unwrap()
            .starts_with(&stored),
        "what the store held is kept until CompleteReplay"
    );
    assert_refused(
        originate(&mut daemon, &prefixes(0..3)).await,
        &[
            "max_originated_routes_v4 is 2",
            ": 0 ipv4 routes",
            "would add 3",
        ],
    );
    assert_eq!(originate(&mut daemon, &prefixes(0..2)).await.unwrap(), 2);
}
