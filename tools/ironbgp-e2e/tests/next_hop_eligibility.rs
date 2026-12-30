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
//! An originated route is not installed at all (ADR-109), so it may cover its
//! own next hop: that nothing is installed is what makes it safe, and is
//! checked here too. That a learned route is excluded is checked against a real
//! kernel by `fib::kernel_tests` in ironbgpd.
//!
//! IPv4 only. `OriginateRoute` does not use the `next_hop` of an IPv6 request
//! (the originated route has none), so IPv6 origination cannot express this
//! case and is not covered.

use std::{net::IpAddr, time::Duration};

use ironbgp_client::types::{Origin, OriginateRouteParams};
use ironbgp_e2e::{
    FibHarness, docker_output, docker_output_as_root, wait_for_gobgp_rib_entry,
    wait_for_gobgp_rib_withdrawn, wait_for_route,
};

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
    let daemon = &h.ironbgpd_id;
    let via = h.gobgp_ip.to_string();
    for route in [
        &["blackhole", "100.64.0.0/10"][..],
        &["100.64.0.0/16", "via", &via],
    ] {
        let _ = docker_output_as_root(daemon, &[&["ip", "route", "add"][..], route].concat());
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
            next_hop_requirement: ironbgp_client::types::NextHopRequirement::default(),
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

/// The covering route is selected and reaches the peer, as routes before and
/// after it with the same next hop do. Nothing is installed for it, so the next
/// hop resolves as it did: by the shorter route, by way of the peer.
#[tokio::test]
async fn an_originated_route_covering_its_next_hop_is_advertised() {
    let mut h = FibHarness::new().await;
    resolve_by_a_shorter_route(&h);

    for prefix in [BEFORE, COVERING, AFTER] {
        originate(&mut h, prefix).await;
        wait_at_peer(&h, prefix).await;
    }
    let best = wait_for_route(&mut h.client, COVERING, Duration::from_secs(5))
        .await
        .expect("selected");
    assert_eq!(best.peer_address, None, "not the originated route");
    assert_listed(&mut h, COVERING).await;

    let installed = docker_output(&h.ironbgpd_id, &["ip", "route", "show", "exact", COVERING]);
    assert!(installed.trim().is_empty(), "installed: {installed}");
    let resolved = docker_output(&h.ironbgpd_id, &["ip", "route", "get", NEXT_HOP]);
    assert!(
        resolved.contains(&format!("via {} ", h.gobgp_ip)),
        "{resolved}"
    );
}

/// The same with another `fib_table` than the one resolving next hops.
#[tokio::test]
async fn an_originated_route_covering_its_next_hop_is_advertised_with_two_tables() {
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

fn ip_route(h: &FibHarness, args: &[&str]) {
    let out = docker_output_as_root(&h.ironbgpd_id, &[&["ip", "route"][..], args].concat());
    assert!(!out.contains("Error"), "ip route {args:?}: {out}");
}

/// A kernel change re-runs selection for the routes whose next hop it
/// re-resolves (#421, RFC 4271 §9.1.2: a route whose `NEXT_HOP` "is not
/// resolvable [...] MUST be excluded", and selection "MUST be performed again"
/// when the next hop's resolution changes), and a change elsewhere leaves them
/// alone.
///
/// - A route elsewhere comes and goes: `BEFORE` stays at the peer.
/// - A reject route more specific than `100.64.0.0/16` covers `NEXT_HOP`:
///   `BEFORE` is withdrawn. It goes: `BEFORE` is sent again.
/// - The resolving `100.64.0.0/16` goes, leaving the `100.64.0.0/10`
///   blackhole: withdrawn. It comes back: sent again.
#[tokio::test]
async fn kernel_route_changes_withdraw_and_resend_the_routes_whose_next_hop_they_touch() {
    let mut h = FibHarness::new().await;
    resolve_by_a_shorter_route(&h);
    let via = h.gobgp_ip.to_string();
    originate(&mut h, BEFORE).await;
    wait_at_peer(&h, BEFORE).await;
    let gone = |h: &FibHarness| {
        let id = h.gobgpd_id.clone();
        async move {
            wait_for_gobgp_rib_withdrawn(&id, BEFORE, Duration::from_secs(15))
                .await
                .unwrap_or_else(|e| panic!("{e}"));
        }
    };

    ip_route(&h, &["add", "198.18.0.0/15", "via", &via]);
    ip_route(&h, &["del", "198.18.0.0/15", "via", &via]);
    // Withdrawal would follow at once; give it time to show.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let at_peer = docker_output(&h.gobgpd_id, &["gobgp", "global", "rib"]);
    assert!(
        at_peer.contains(BEFORE),
        "withdrawn after an unrelated change:\n{at_peer}"
    );

    ip_route(&h, &["add", "blackhole", "100.64.1.0/24"]);
    gone(&h).await;
    ip_route(&h, &["del", "blackhole", "100.64.1.0/24"]);
    wait_at_peer(&h, BEFORE).await;

    ip_route(&h, &["del", "100.64.0.0/16", "via", &via]);
    gone(&h).await;
    ip_route(&h, &["add", "100.64.0.0/16", "via", &via]);
    wait_at_peer(&h, BEFORE).await;
}
