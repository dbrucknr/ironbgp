//! The RIB size gauges on `/metrics` follow routes originated and withdrawn
//! over the management API (#459).
//!
//! In an origination-only deployment the peer sends nothing, so the event
//! loop never runs a batch for it. The gauges used to be refreshed only at the
//! end of such a batch, so `ironbgpd_bgp_adj_rib_out_prefixes` read 0 while
//! the peer held every route it had been sent.
//!
//! The expected values are this test's own count of the prefixes it
//! originated and withdrew, and of what the peer received; never a number the
//! daemon reports.

mod common;

use common::*;
use ironbgp_client::{DaemonClient as _, types::SessionState};
use ironbgp_session::message::{PathAttribute, Prefix};
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::time::{Duration, Instant};

/// Prefixes originated: enough to span several UPDATE messages' worth of
/// coalescing, small enough to stay quick.
const ORIGINATED: usize = 40;
/// How many of them are withdrawn again.
const WITHDRAWN: usize = 15;

/// A route count as the exposition writes it.
fn as_sample(routes: usize) -> f64 {
    f64::from(u32::try_from(routes).unwrap())
}

fn prefixes() -> Vec<String> {
    // RFC 2544 benchmarking space.
    (0..ORIGINATED)
        .map(|i| format!("198.18.{i}.0/24"))
        .collect()
}

/// Waits until the daemon counts the session established.
async fn wait_established(daemon: &mut Daemon, address: IpAddr) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let peers = daemon.client.list_peers().await.unwrap();
        if peers
            .iter()
            .any(|p| p.address == address && p.session_state == SessionState::Established)
        {
            return;
        }
        assert!(Instant::now() < deadline, "{address} never established");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Reads UPDATEs until every one of `expected` has been withdrawn.
async fn expect_withdrawn(session: &mut Session, expected: &BTreeSet<String>) {
    let mut withdrawn = BTreeSet::new();
    while !expected.is_subset(&withdrawn) {
        let update = session.next_update().await;
        withdrawn.extend(update.withdrawn.iter().map(ToString::to_string));
        for attribute in &update.attributes {
            if let PathAttribute::MpUnreachNlri(unreach) = attribute {
                withdrawn.extend(unreach.prefixes.iter().map(|p| match p {
                    Prefix::V4(n) => n.to_string(),
                    Prefix::V6(n) => n.to_string(),
                }));
            }
        }
    }
}

/// The two gauges and the API's count, read after the management call that
/// changed them has returned: the call returns once the change is applied, so
/// no wait is needed or allowed here.
async fn reported(daemon: &mut Daemon) -> (Option<f64>, Option<f64>, u32) {
    let adj_rib_out = metric_value(
        LOOPBACK,
        daemon.metrics_port,
        &format!("ironbgpd_bgp_adj_rib_out_prefixes{{peer=\"{LOOPBACK}\"}}"),
    )
    .await;
    let loc_rib = metric_value(
        LOOPBACK,
        daemon.metrics_port,
        "ironbgpd_bgp_loc_rib_prefixes{afi=\"ipv4\"}",
    )
    .await;
    let api = daemon
        .client
        .get_peer(LOOPBACK)
        .await
        .unwrap()
        .prefixes_advertised;
    (adj_rib_out, loc_rib, api)
}

/// Originate N routes to a peer that sends nothing, then withdraw K of them:
/// after each step the Adj-RIB-Out gauge for the peer, the IPv4 Loc-RIB gauge
/// and the API's `prefixes_advertised` all equal the number of routes the peer
/// currently holds.
#[tokio::test]
async fn gauges_follow_origination_and_withdrawal_over_the_api() {
    let peer = FakePeer::bind().await;
    // `preserve`: the peer sits at the daemon's own address, so the default
    // rewrite would send it nothing (RFC 4271 section 5.1.3; see
    // `originated_next_hop.rs`).
    let mut site =
        Site::new(peer.table("export_default = \"accept\"\noriginated_next_hop_v4 = \"preserve\""));
    site.choose_metrics_port = true;
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    assert!(
        session.initial_update().await.is_empty(),
        "precondition: nothing to advertise yet"
    );
    wait_established(&mut daemon, LOOPBACK).await;

    let prefixes = prefixes();
    let outcome = daemon
        .client
        .originate_routes(prefixes.iter().map(|p| route(p)).collect())
        .await
        .unwrap();
    assert_eq!(outcome.count as usize, ORIGINATED, "every route accepted");
    let held = as_sample(ORIGINATED);
    let (adj_rib_out, loc_rib, api) = reported(&mut daemon).await;
    assert_eq!(
        adj_rib_out,
        Some(held),
        "Adj-RIB-Out gauge after originating {ORIGINATED} routes"
    );
    assert_eq!(loc_rib, Some(held), "Loc-RIB gauge after origination");
    assert_eq!(api as usize, ORIGINATED, "API prefixes_advertised");
    // What the gauge claims was advertised did reach the peer.
    let expected: Vec<&str> = prefixes.iter().map(String::as_str).collect();
    session.expect_announced(&expected).await;

    let withdrawn: BTreeSet<String> = prefixes[..WITHDRAWN].iter().cloned().collect();
    let count = daemon
        .client
        .withdraw_originated_routes(withdrawn.iter().cloned().collect())
        .await
        .unwrap();
    assert_eq!(count as usize, WITHDRAWN, "every route withdrawn");
    let held = as_sample(ORIGINATED - WITHDRAWN);
    let (adj_rib_out, loc_rib, api) = reported(&mut daemon).await;
    assert_eq!(
        adj_rib_out,
        Some(held),
        "Adj-RIB-Out gauge after withdrawing {WITHDRAWN} of {ORIGINATED}"
    );
    assert_eq!(loc_rib, Some(held), "Loc-RIB gauge after withdrawal");
    assert_eq!(
        api as usize,
        ORIGINATED - WITHDRAWN,
        "API prefixes_advertised"
    );
    expect_withdrawn(&mut session, &withdrawn).await;
}

/// Waits, for the heartbeat that refreshes them, until the stored-route gauges
/// and the attribute-record gauge read `expected`: routes in the Adj-RIBs-In,
/// candidates in the Loc-RIB, records.
async fn expect_records(daemon: &Daemon, expected: [usize; 3], when: &str) {
    let expected = expected.map(|n| Some(as_sample(n)));
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let mut read = [None; 3];
        for (value, series) in read.iter_mut().zip([
            "ironbgpd_rib_stored_routes{table=\"adj_rib_in\"}",
            "ironbgpd_rib_stored_routes{table=\"loc_rib\"}",
            "ironbgpd_rib_attribute_records",
        ]) {
            *value = metric_value(LOOPBACK, daemon.metrics_port, series).await;
        }
        if read == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{when}: {read:?}, not {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// ADR-113, gate 3: the count of attribute records follows how many distinct
/// ones the routes need, and comes back once they are replaced, withdrawn or
/// lost with their session. The numbers are what the routes sent call for.
#[tokio::test]
async fn attribute_records_come_back_once_their_routes_are_gone() {
    let peer = FakePeer::bind().await;
    let mut site = Site::new(peer.table(
        "import_default = \"accept\"\nexport_default = \"accept\"\n\
         originated_next_hop_v4 = \"preserve\"",
    ));
    site.choose_metrics_port = true;
    let mut daemon = site.start().await;
    // Without Graceful Restart, its routes go with the session.
    let mut session = peer.accept_without_graceful_restart().await;
    wait_established(&mut daemon, LOOPBACK).await;
    expect_records(&daemon, [0, 0, 0], "nothing yet").await;

    let prefixes = prefixes();
    let with_med = |prefixes: &[String], med: u32| {
        prefixes
            .iter()
            .map(|p| ironbgp_client::types::OriginateRouteParams {
                med: Some(med),
                ..route(p)
            })
            .collect::<Vec<_>>()
    };
    daemon
        .client
        .originate_routes(with_med(&prefixes, 1))
        .await
        .unwrap();
    expect_records(&daemon, [0, ORIGINATED, 1], "originated alike").await;
    daemon
        .client
        .originate_routes(with_med(&prefixes[..WITHDRAWN], 2))
        .await
        .unwrap();
    expect_records(&daemon, [0, ORIGINATED, 2], "some replaced").await;

    // Two UPDATEs: no record is shared between them, and each serves both
    // tables.
    session.announce("198.51.100.0/24").await;
    session.announce("203.0.113.0/24").await;
    expect_records(&daemon, [2, ORIGINATED + 2, 4], "received").await;

    daemon
        .client
        .withdraw_originated_routes(prefixes[..WITHDRAWN].to_vec())
        .await
        .unwrap();
    let left = ORIGINATED - WITHDRAWN;
    expect_records(&daemon, [2, left + 2, 3], "the replaced withdrawn").await;
    drop(session);
    expect_records(&daemon, [0, left, 1], "the session lost").await;
    daemon
        .client
        .withdraw_originated_routes(prefixes[WITHDRAWN..].to_vec())
        .await
        .unwrap();
    expect_records(&daemon, [0, 0, 0], "all withdrawn").await;
}

/// Routes originated before the session comes up reach the peer in its
/// initial table walk, which the outbound pump paces over many turns of the
/// event loop, each of which grows the Adj-RIB-Out. Once the peer has the
/// whole table (its End-of-RIB), the gauge equals the number originated.
#[tokio::test]
async fn gauge_follows_the_initial_table_walk() {
    // Several walk turns' worth, so that the table is not all sent while the
    // session's Established event is still being handled.
    const TABLE: usize = 20_000;
    let peer = FakePeer::bind().await;
    let mut site =
        Site::new(peer.table("export_default = \"accept\"\noriginated_next_hop_v4 = \"preserve\""));
    site.choose_metrics_port = true;
    let mut daemon = site.start().await;
    let table: Vec<String> = (0..TABLE)
        .map(|i| format!("10.{}.{}.0/24", i / 256, i % 256))
        .collect();
    let outcome = daemon
        .client
        .originate_routes(table.iter().map(|p| route(p)).collect())
        .await
        .unwrap();
    assert_eq!(outcome.count as usize, TABLE, "every route accepted");

    let mut session = peer.accept().await;
    let received = session.initial_update().await;
    assert_eq!(received.len(), TABLE, "the peer received the whole table");
    wait_established(&mut daemon, LOOPBACK).await;
    let (adj_rib_out, loc_rib, api) = reported(&mut daemon).await;
    assert_eq!(
        adj_rib_out,
        Some(as_sample(TABLE)),
        "Adj-RIB-Out gauge after the initial walk"
    );
    assert_eq!(loc_rib, Some(as_sample(TABLE)), "Loc-RIB gauge");
    assert_eq!(api as usize, TABLE, "API prefixes_advertised");
}
