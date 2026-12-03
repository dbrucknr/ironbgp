//! Which routes are eligible when installing them would change how their next
//! hop resolves, observed at a receiving peer.
//!
//! RFC 4271 §9.1.2: a route MUST be excluded from the Phase 2 decision
//! function if its NEXT_HOP is not resolvable, "or if it would become
//! unresolvable if the route was installed in the routing table". §9.1.2.1
//! names the case: a route resolved through itself. The routing table there is
//! the one next hops are resolved in (§3.2). Reading that as Linux's
//! `next_hop_table`, a route installed into another `fib_table` cannot change
//! the resolution, so the exclusion does not apply to it. The RFC does not
//! discuss several tables; that step is an interpretation.
//!
//! IPv4 only. `OriginateRoute` does not use the `next_hop` of an IPv6 request
//! (the originated route has none), so IPv6 origination cannot express this
//! case and is not covered.
//!
//! Nothing here asserts what an originated route does to the kernel table.

use std::{net::IpAddr, time::Duration};

use pathvector_client::{
    DaemonClient,
    types::{Origin, OriginateRouteParams},
};
use pathvector_e2e::{FibHarness, docker_output, wait_for_gobgp_rib_entry, wait_for_route};

/// Resolved only by `100.64.0.0/16`.
const NEXT_HOP: &str = "100.64.1.1";
/// Covers `NEXT_HOP`, more specifically than the route that resolves it.
const COVERING: &str = "100.64.1.0/24";
/// Routes with the same `NEXT_HOP` that do not cover it.
const BEFORE: &str = "198.51.100.0/24";
const AFTER: &str = "203.0.113.0/24";

/// Leaves `100.64.0.0/16`, by way of the peer, as the one route in `main` that
/// resolves `NEXT_HOP`: everything else under `100.64.0.0/10`, which the
/// default route would otherwise resolve, is discarded.
fn resolve_by_a_shorter_route(h: &FibHarness) {
    let daemon = &h.pathvectord_id;
    let via = h.gobgp_ip.to_string();
    for route in [
        &["blackhole", "100.64.0.0/10"][..],
        &["100.64.0.0/16", "via", &via],
    ] {
        let _ = docker_output(daemon, &[&["ip", "route", "add"][..], route].concat());
    }
    let resolved = docker_output(daemon, &["ip", "route", "get", NEXT_HOP]);
    assert!(resolved.contains(&format!("via {via} ")), "{resolved}");
}

async fn originate(h: &mut FibHarness, prefix: &str) {
    h.client
        .originate_route(OriginateRouteParams {
            prefix: prefix.to_owned(),
            next_hop: NEXT_HOP.parse().unwrap(),
            origin: Origin::Igp,
            communities: vec![],
            large_communities: vec![],
            extended_communities: vec![],
            local_pref: None,
            med: None,
            next_hop_requirement: pathvector_client::types::NextHopRequirement::default(),
        })
        .await
        .unwrap_or_else(|e| panic!("originating {prefix}: {e}"));
}

async fn wait_at_peer(h: &FibHarness, prefix: &str) {
    wait_for_gobgp_rib_entry(&h.gobgpd_id, prefix, Duration::from_secs(15))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
}

/// `prefix` is among the originated routes, as it was originated.
async fn assert_listed(h: &mut FibHarness, prefix: &str) {
    let listed = h
        .client
        .list_originated_routes()
        .await
        .expect("list_originated_routes");
    let route = listed
        .iter()
        .find(|route| route.prefix == prefix)
        .unwrap_or_else(|| panic!("{prefix} is not listed: {listed:?}"));
    assert_eq!(route.next_hop, Some(NEXT_HOP.parse::<IpAddr>().unwrap()));
}

/// The covering route is accepted and kept, but is not eligible: it is not the
/// best route and the peer is not told of it. Routes originated before and
/// after it, with the same next hop, reach the peer, so the next hop resolves
/// and the absence is not a matter of timing.
#[tokio::test]
async fn an_originated_route_that_would_resolve_itself_is_not_advertised() {
    let mut h = FibHarness::new().await;
    resolve_by_a_shorter_route(&h);

    originate(&mut h, BEFORE).await;
    wait_at_peer(&h, BEFORE).await;
    originate(&mut h, COVERING).await;
    originate(&mut h, AFTER).await;
    wait_at_peer(&h, AFTER).await;

    let at_peer = docker_output(&h.gobgpd_id, &["gobgp", "global", "rib"]);
    assert!(at_peer.contains(BEFORE), "{at_peer}");
    assert!(!at_peer.contains(COVERING), "advertised:\n{at_peer}");
    let best = h.client.get_best_route(COVERING).await.expect("best route");
    assert_eq!(best, None, "selected");
    assert_listed(&mut h, COVERING).await;
}

/// With the route installed into another table than the one resolving its next
/// hop, the same origination is selected and advertised.
#[tokio::test]
async fn an_originated_route_installed_beside_the_resolving_table_is_advertised() {
    let mut h = FibHarness::new_with_daemon_settings("fib_table = 100\nnext_hop_table = 254").await;
    resolve_by_a_shorter_route(&h);

    originate(&mut h, COVERING).await;
    wait_at_peer(&h, COVERING).await;
    let best = wait_for_route(&mut h.client, COVERING, Duration::from_secs(5))
        .await
        .expect("selected");
    assert_eq!(best.peer_address, None, "not the originated route");
    assert_listed(&mut h, COVERING).await;
}
