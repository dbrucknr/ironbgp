//! Issue #243: `RemovePeer` takes the peer's metric series with it, whichever
//! part of the daemon recorded them, and a peer added again starts from
//! nothing.
//!
//! The daemon's own `/metrics` is read, over a real session, so the series are
//! those a peer really has, not a list kept here. That a late event does not
//! bring one back is tested in `src/metrics/peer_series.rs`.

mod common;

use common::*;
use ironbgp_client::{DaemonClient as _, types::AddPeerParams};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

const OTHER: &str = "192.0.2.77";

/// The samples labelled with `peer`.
async fn series(daemon: &Daemon, peer: IpAddr) -> BTreeMap<String, f64> {
    let label = format!("peer=\"{peer}\"");
    scrape(LOOPBACK, daemon.metrics_port)
        .await
        .expect("a scrape")
        .lines()
        .filter(|line| line.contains(&label))
        .map(|line| {
            let (name, value) = line.rsplit_once(' ').unwrap();
            (name.to_owned(), value.parse().unwrap())
        })
        .collect()
}

/// Waits until the peer's `name` is `value`.
async fn wait_for(daemon: &Daemon, name: &str, value: f64) -> BTreeMap<String, f64> {
    let name = format!("{name}{{peer=\"{LOOPBACK}\"}}");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let series = series(daemon, LOOPBACK).await;
        if series.get(&name) == Some(&value) {
            return series;
        }
        assert!(Instant::now() < deadline, "{name}: {series:#?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_removed_peer_leaves_no_series_and_comes_back_without_old_values() {
    let peer = FakePeer::bind().await;
    let mut site = Site::new(format!(
        "{}{}",
        peer.table("import_default = \"accept\""),
        // Never answers; its series are not the removed peer's.
        static_peer(OTHER, 64999)
    ));
    site.choose_metrics_port = true;
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    session.announce("198.51.100.0/24").await;
    let before = wait_for(&daemon, "ironbgpd_bgp_adj_rib_in_prefixes", 1.0).await;
    assert_eq!(
        before[&format!("ironbgpd_bgp_sessions_established_total{{peer=\"{LOOPBACK}\"}}")],
        1.0
    );
    assert!(
        before.keys().any(|name| name.contains("_bucket")),
        "precondition: a histogram among them: {before:#?}"
    );
    let other = series(&daemon, ip(OTHER)).await;
    assert!(!other.is_empty(), "precondition");

    daemon.client.remove_peer(LOOPBACK).await.unwrap();
    daemon.wait_for_peer(LOOPBACK, false).await;
    assert_eq!(series(&daemon, LOOPBACK).await, BTreeMap::new());
    let still: Vec<_> = series(&daemon, ip(OTHER)).await.into_keys().collect();
    for name in other.keys() {
        assert!(still.contains(name), "{name} of the other peer has gone");
    }

    daemon
        .client
        .add_peer(AddPeerParams {
            port: Some(peer.listener().local_addr().unwrap().port()),
            ..dynamic_peer(&LOOPBACK.to_string(), u32::from(PEER_AS))
        })
        .await
        .unwrap();
    let _session = peer.accept().await;
    let after = wait_for(&daemon, "ironbgpd_bgp_session_up", 1.0).await;
    let value = |name: &str| {
        after
            .get(&format!("{name}{{peer=\"{LOOPBACK}\"}}"))
            .copied()
    };
    assert_eq!(
        value("ironbgpd_bgp_sessions_established_total"),
        Some(1.0),
        "one session since it was added, not two"
    );
    assert_eq!(value("ironbgpd_bgp_adj_rib_in_prefixes"), Some(0.0));
    assert!(
        !after
            .keys()
            .any(|n| n.contains("sessions_terminated_total")),
        "the removal's own termination is the removed peer's: {after:#?}"
    );
}
