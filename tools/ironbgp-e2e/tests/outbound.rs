//! End-to-end tests for outbound BGP advertisement (ironbgpd → peer).
//!
//! RFC 4271 §9.1.3 — route advertisement to peers.
//! Topology used in every test:
//!
//! ```text
//! GoBGP-source (AS 65003) ──BGP──► ironbgpd (AS 65002) ──BGP──► GoBGP-sink (AS 65001)
//! ```
//!
//! All three run as Docker containers on an isolated bridge network.
//! `source_announce` injects a route at AS 65003; `wait_for_gobgp_rib_entry`
//! polls the sink's global RIB until the prefix arrives (or times out).
//!
//! Because the AS path is `[65002, 65003]` by the time the sink sees it,
//! GoBGP (AS 65001) detects no loop and installs the route — giving us a clean
//! end-to-end signal that ironbgpd forwarded the UPDATE correctly.
//!
//! NEXT_HOP is outside every announced prefix: a route that covers its own next
//! hop, resolved only by the container's default route, would resolve itself once
//! installed and is not selected (RFC 4271 §9.1.2).

use std::time::Duration;

use ironbgp_client::types::Origin;
use ironbgp_e2e::{TwoPeerHarness, wait_for_gobgp_rib_entry, wait_for_gobgp_rib_withdrawn};

/// A route announced at the source must propagate through ironbgpd and
/// appear in the sink's global RIB.
/// RFC 4271 §9.2 — newly installed routes "SHALL be advertised to its peers by means of an UPDATE message".
#[tokio::test]
async fn announced_route_propagates_to_sink() {
    let h = TwoPeerHarness::new().await;

    h.source_announce("10.0.0.0/8", "192.0.2.1");

    wait_for_gobgp_rib_entry(&h.sink_id, "10.0.0.0/8", Duration::from_secs(15))
        .await
        .expect("10.0.0.0/8 did not appear in GoBGP-sink's RIB within 15 s");
}

/// Multiple prefixes announced at the source must all appear in the sink's RIB.
/// RFC 4271 §9.2 — "All newly installed routes" are advertised.
#[tokio::test]
async fn multiple_routes_all_propagate_to_sink() {
    let h = TwoPeerHarness::new().await;

    let prefixes = ["172.16.0.0/12", "192.168.0.0/16", "10.128.0.0/9"];
    for prefix in prefixes {
        h.source_announce(prefix, "192.0.2.1");
    }

    for prefix in prefixes {
        wait_for_gobgp_rib_entry(&h.sink_id, prefix, Duration::from_secs(15))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
    }
}

/// When the source withdraws a prefix, ironbgpd must propagate the
/// withdrawal and the route must disappear from the sink's RIB.
/// RFC 4271 §9.2 — newly unfeasible routes with no replacement "SHALL be advertised" as withdrawn.
#[tokio::test]
async fn withdrawn_route_removed_from_sink() {
    let h = TwoPeerHarness::new().await;

    h.source_announce("203.0.113.0/24", "10.0.0.1");
    wait_for_gobgp_rib_entry(&h.sink_id, "203.0.113.0/24", Duration::from_secs(15))
        .await
        .expect("203.0.113.0/24 did not appear in sink before withdrawal test");

    h.source_withdraw("203.0.113.0/24");

    wait_for_gobgp_rib_withdrawn(&h.sink_id, "203.0.113.0/24", Duration::from_secs(15))
        .await
        .expect("203.0.113.0/24 was not withdrawn from sink within 15 s");
}

/// A route announced by the source is also visible in ironbgpd's own
/// Loc-RIB via the management API.  This is an invariant — if ironbgpd
/// can't see the route itself it certainly can't advertise it.
/// RFC 4271 §9.1.2 — the only route to a destination is installed in the Loc-RIB.
#[tokio::test]
async fn source_route_visible_in_ironbgpd_rib() {
    let mut h = TwoPeerHarness::new().await;

    h.source_announce("198.51.100.0/24", "10.0.0.1");

    ironbgp_e2e::wait_for_route(&mut h.client, "198.51.100.0/24", Duration::from_secs(10))
        .await
        .expect("198.51.100.0/24 did not appear in ironbgpd's RIB within 10 s");
}

// ── IPv6 outbound ─────────────────────────────────────────────────────────────

use ironbgp_client::types::OriginateRouteParams;
use ironbgp_e2e::{Harness, wait_for_gobgp_rib_entry_v6};

/// RFC 4760 §3 — ironbgpd originates an IPv6 prefix and advertises it to a
/// GoBGP eBGP peer via MP_REACH_NLRI.  GoBGP must install it in its IPv6 RIB.
///
/// ironbgpd rewrites the NEXT_HOP to `local_ipv6` (2001:db8::2) before
/// sending — confirmed by GoBGP showing the prefix in `gobgp global rib -a ipv6`.
#[tokio::test]
async fn originated_v6_route_propagates_to_gobgp() {
    let mut h = Harness::new_v6().await;

    h.client
        .originate_route(OriginateRouteParams {
            prefix: "2001:db8:1::/48".to_owned(),
            next_hop: "::".parse().unwrap(),
            origin: Origin::Igp,
            communities: vec![],
            large_communities: vec![],
            extended_communities: vec![],
            local_pref: None,
            med: None,
            next_hop_requirement: ironbgp_client::types::NextHopRequirement::default(),
        })
        .await
        .expect("originate_route RPC failed");

    wait_for_gobgp_rib_entry_v6(&h.gobgpd_id, "2001:db8:1::", Duration::from_secs(15))
        .await
        .expect("originated IPv6 route did not appear in GoBGP RIB within 15 s");
}
