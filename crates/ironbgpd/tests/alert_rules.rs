//! The alert rules shipped in `deploy/monitoring/ironbgp-alerts.yml` against a
//! daemon that has just started and has nothing to report (#806).
//!
//! `scripts/check-alert-rules.py` shows that each metric a rule reads is
//! somewhere in the source. That is not enough: a rule over a series that a
//! quiet daemon does not have never fires, and nobody is told. Here each one
//! is there from the start, or is named below with what brings it.

mod common;

use common::*;
use std::collections::BTreeSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RULES: &str = include_str!("../../../deploy/monitoring/ironbgp-alerts.yml");

/// Series a quiet daemon with one peer that has never been up does not have.
const APPEAR_LATER: &[&str] = &[
    // With the first failure. Their rules look for a new series too.
    "ironbgp_session_malformed_attributes_total",
    "ironbgpd_bgp_fib_write_failures_total",
    "ironbgpd_sidecar_write_failures_total",
    // With the peer's first session.
    "ironbgpd_bgp_ipv4_next_hop_missing",
    "ironbgpd_bgp_ipv6_next_hop_missing",
    "ironbgpd_bgp_outbound_oldest_pending_seconds",
    // The daemon reads the kernel's routes on Linux only.
    #[cfg(not(target_os = "linux"))]
    "ironbgpd_fib_snapshot_checks_total{result=\"diverged\"",
    // With the setting they are about: a BMP station, RPKI.
    "ironbgpd_bmp_station_connected",
    "ironbgpd_rpki_answer_records",
    "ironbgpd_rpki_answer_records_limit",
];

/// What the rules' expressions select of the daemon's metrics: a name, and the
/// label it must have if there is one (`name{label="value"`, as the exposition
/// writes a series with that label first or alone).
fn series_read() -> BTreeSet<String> {
    let mut read = BTreeSet::new();
    let expressions = RULES
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter(|line| !line.contains("summary:") && !line.contains("description:"));
    for line in expressions {
        for (at, _) in line.match_indices("ironbgp") {
            let rest = &line[at..];
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            let (name, rest) = rest.split_at(end);
            if !name.starts_with("ironbgpd_") && !name.starts_with("ironbgp_session_") {
                continue;
            }
            let label = rest
                .strip_prefix('{')
                .and_then(|rest| rest.split_once('}'))
                .map(|(matchers, _)| matchers)
                .filter(|matcher| !matcher.contains("=~") && !matcher.contains('!'));
            read.insert(label.map_or_else(|| name.to_owned(), |l| format!("{name}{{{l}")));
        }
    }
    read
}

/// Whether the exposition has a series that `selector` ([`series_read`]) selects.
fn has(exposition: &str, selector: &str) -> bool {
    let (name, label) = selector.split_once('{').unwrap_or((selector, ""));
    exposition.lines().any(|line| {
        line.strip_prefix(name)
            .is_some_and(|rest| rest.starts_with(['{', ' ']) && rest.contains(label))
    })
}

async fn start_time(daemon: &Daemon) -> f64 {
    metric_value(LOOPBACK, daemon.metrics_port, "ironbgpd_start_time_seconds")
        .await
        .expect("the start time is there from the start")
}

#[tokio::test]
async fn the_metrics_the_alert_rules_read_are_there_from_the_start() {
    // Bound, and never answered: the peer stays down.
    let peer = FakePeer::bind().await;
    let mut site = Site::new(peer.table(""));
    site.choose_metrics_port = true;
    site.daemon_lines = "max_originated_routes_v4 = 10\n".into();
    let daemon = site.start().await;

    let read = series_read();
    assert!(read.len() > 10, "the rules were not understood: {read:?}");

    // The health and peer gauges come with the first heartbeat.
    let deadline = std::time::Instant::now() + TIMEOUT;
    let expected: BTreeSet<_> = APPEAR_LATER.iter().copied().collect();
    loop {
        let text = scrape(LOOPBACK, daemon.metrics_port).await.unwrap();
        let absent: BTreeSet<_> = read
            .iter()
            .map(String::as_str)
            .filter(|selector| !has(&text, selector))
            .collect();
        if absent == expected {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "absent: {absent:?}\nexpected to be absent: {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// `IronbgpdRestarted` reads a change of the start time, so it must be the
/// time of this start, stay as it is, and be another after a restart.
#[tokio::test]
async fn the_start_time_changes_with_a_restart_only() {
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    };
    // Bound, and never answered: the peer stays down.
    let peer = FakePeer::bind().await;
    let mut site = Site::new(peer.table(""));
    site.choose_metrics_port = true;

    let before = now();
    let daemon = site.start().await;
    let first = start_time(&daemon).await;
    assert!(before <= first && first <= now(), "{before} {first}");
    // More than a heartbeat, which refreshes other gauges.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!((start_time(&daemon).await - first).abs() < f64::EPSILON);
    daemon.kill();

    let again = now();
    let daemon = site.start().await;
    let second = start_time(&daemon).await;
    assert!(again <= second && second <= now(), "{again} {second}");
}
