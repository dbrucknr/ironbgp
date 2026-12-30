//! End-to-end tests for the route origination API (OriginationService).
//!
//! RFC 4271 §9.4 — locally originated routes pass through the Decision Process
//! into the Loc-RIB and are propagated to established peers via normal export policy.
//! Scenarios covered:
//!   - Originated route appears in ironbgpd's Loc-RIB
//!   - Originated route is propagated to a GoBGP peer
//!   - Withdrawn originated route is removed from Loc-RIB and from the peer's RIB
//!   - Batch origination: all prefixes propagate in a single pass
//!   - list_originated_routes reflects the current originated set
//!   - Re-originating the same prefix (idempotent update) replaces attributes

use std::{collections::BTreeSet, net::IpAddr, time::Duration};

use ironbgp_client::{
    DaemonClient,
    types::{LargeCommunity, Origin, OriginateRouteParams},
};
use ironbgp_e2e::{
    GobgpPath, Harness, gobgp_paths, wait_for_gobgp_rib_entry, wait_for_gobgp_rib_withdrawn,
    wait_for_only_gobgp_path, wait_for_route, wait_for_route_withdrawn,
};

fn basic_params(prefix: &str) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: "10.0.0.1".parse().unwrap(),
        origin: Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: ironbgp_client::types::NextHopRequirement::default(),
    }
}

/// How long a change may take to show at the peer.
const AT_PEER: Duration = Duration::from_secs(15);

// Path attribute type codes: RFC 4271 §5.1, RFC 1997, RFC 4760 §3, RFC 8092 §3.
const ORIGIN: u64 = 1;
const AS_PATH: u64 = 2;
const NEXT_HOP: u64 = 3;
const MED: u64 = 4;
const COMMUNITIES: u64 = 8;
const MP_REACH_NLRI: u64 = 14;
const LARGE_COMMUNITY: u64 = 32;

/// A host route to originate over [`Harness::new_v6`], which carries both
/// families over one external session.
struct OriginatedFamily {
    prefix: &'static str,
    requested_next_hop: &'static str,
    /// What the external peer is sent: our address, never the requested one.
    sent_next_hop: IpAddr,
}

impl OriginatedFamily {
    fn params(&self) -> OriginateRouteParams {
        OriginateRouteParams {
            next_hop: self.requested_next_hop.parse().unwrap(),
            ..basic_params(self.prefix)
        }
    }

    /// The attributes every route of this family has at an external peer
    /// (RFC 4271 §5, RFC 4760 §3), with `others`; sorted.
    fn attribute_types(&self, others: &[u64]) -> Vec<u64> {
        let next_hop = match self.sent_next_hop {
            IpAddr::V4(_) => NEXT_HOP,
            IpAddr::V6(_) => MP_REACH_NLRI,
        };
        let mut types = vec![ORIGIN, AS_PATH, next_hop];
        types.extend(others);
        types.sort_unstable();
        types
    }
}

fn originated_families(h: &Harness) -> [OriginatedFamily; 2] {
    let families = [
        OriginatedFamily {
            prefix: "192.0.2.128/32",
            requested_next_hop: "10.0.0.1",
            sent_next_hop: h.ironbgpd_ip.into(),
        },
        OriginatedFamily {
            prefix: "2001:db8:1::80/128",
            requested_next_hop: "::",
            // `local_ipv6` in the harness's configuration.
            sent_next_hop: "2001:db8::2".parse().unwrap(),
        },
    ];
    for family in &families {
        assert_ne!(
            family.requested_next_hop.parse::<IpAddr>().unwrap(),
            family.sent_next_hop,
            "the test could not tell the two next hops apart"
        );
    }
    families
}

/// An originated route must appear immediately in ironbgpd's own Loc-RIB.
/// RFC 4271 §9.4 — originated routes pass through the Decision Process; §9.1.2 — the only route is selected.
#[tokio::test]
async fn originated_route_appears_in_rib() {
    let mut h = Harness::new().await;

    h.client
        .originate_route(basic_params("198.51.100.0/24"))
        .await
        .expect("originate_route failed");

    let route = wait_for_route(&mut h.client, "198.51.100.0/24", Duration::from_secs(5))
        .await
        .expect("198.51.100.0/24 did not appear in Loc-RIB");

    assert_eq!(route.prefix, "198.51.100.0/24");
    assert_eq!(route.peer_address, None); // "local" sentinel → None
    assert_eq!(route.origin, Origin::Igp);
}

/// An originated route must be advertised to the established GoBGP peer.
/// RFC 4271 §9.2 — newly installed routes "SHALL be advertised to its peers by means of an UPDATE message".
#[tokio::test]
async fn originated_route_propagates_to_gobgp() {
    let mut h = Harness::new().await;

    h.client
        .originate_route(basic_params("203.0.113.0/24"))
        .await
        .expect("originate_route failed");

    wait_for_gobgp_rib_entry(&h.gobgpd_id, "203.0.113.0/24", Duration::from_secs(10))
        .await
        .expect("203.0.113.0/24 did not appear in GoBGP RIB within 10 s");
}

/// Withdrawing an originated route must remove it from the Loc-RIB.
/// RFC 4271 §9.2 — "Any routes in the Loc-RIB marked as unfeasible SHALL be removed."
#[tokio::test]
async fn withdrawn_originated_route_removed_from_rib() {
    let mut h = Harness::new().await;

    h.client
        .originate_route(basic_params("192.0.2.0/24"))
        .await
        .expect("originate_route failed");
    wait_for_route(&mut h.client, "192.0.2.0/24", Duration::from_secs(5))
        .await
        .expect("192.0.2.0/24 did not appear in Loc-RIB before withdrawal test");

    h.client
        .withdraw_originated_route("192.0.2.0/24")
        .await
        .expect("withdraw_originated_route failed");

    wait_for_route_withdrawn(&mut h.client, "192.0.2.0/24", Duration::from_secs(5))
        .await
        .expect("192.0.2.0/24 was not removed from Loc-RIB after withdrawal");
}

/// Withdrawing an originated route must remove it from the GoBGP peer's RIB.
/// RFC 4271 §9.2 — newly unfeasible routes with no replacement "SHALL be advertised" as withdrawn.
#[tokio::test]
async fn withdrawn_originated_route_removed_from_gobgp() {
    let mut h = Harness::new().await;

    h.client
        .originate_route(basic_params("198.51.100.128/25"))
        .await
        .expect("originate_route failed");
    wait_for_gobgp_rib_entry(&h.gobgpd_id, "198.51.100.128/25", Duration::from_secs(10))
        .await
        .expect("198.51.100.128/25 did not appear in GoBGP RIB before withdrawal test");

    h.client
        .withdraw_originated_route("198.51.100.128/25")
        .await
        .expect("withdraw_originated_route failed");

    wait_for_gobgp_rib_withdrawn(&h.gobgpd_id, "198.51.100.128/25", Duration::from_secs(10))
        .await
        .expect("198.51.100.128/25 was not withdrawn from GoBGP RIB within 10 s");
}

/// Batch origination: all prefixes in a single OriginateRoutes call must
/// appear in both the Loc-RIB and the GoBGP peer's RIB.
/// RFC 4271 §9.2 — "All newly installed routes" are advertised.
#[tokio::test]
async fn batch_originate_all_propagate() {
    let mut h = Harness::new().await;

    let prefixes = [
        "10.10.0.0/24",
        "10.10.1.0/24",
        "10.10.2.0/24",
        "10.10.3.0/24",
        "10.10.4.0/24",
    ];

    h.client
        .originate_routes(prefixes.iter().map(|p| basic_params(p)).collect())
        .await
        .expect("originate_routes failed");

    for prefix in prefixes {
        wait_for_gobgp_rib_entry(&h.gobgpd_id, prefix, Duration::from_secs(10))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
    }

    let listed = h
        .client
        .list_originated_routes()
        .await
        .expect("list_originated_routes failed");
    assert_eq!(listed.len(), prefixes.len());
}

/// list_originated_routes must reflect the current originated set:
/// prefixes appear after origination and disappear after withdrawal.
#[tokio::test]
async fn list_originated_routes_tracks_state() {
    let mut h = Harness::new().await;

    let empty = h
        .client
        .list_originated_routes()
        .await
        .expect("list_originated_routes failed");
    assert!(
        empty.is_empty(),
        "expected empty list before any origination"
    );

    h.client
        .originate_route(basic_params("10.20.0.0/24"))
        .await
        .expect("originate_route failed");
    h.client
        .originate_route(basic_params("10.20.1.0/24"))
        .await
        .expect("originate_route failed");

    let after_originate = h
        .client
        .list_originated_routes()
        .await
        .expect("list_originated_routes failed");
    assert_eq!(after_originate.len(), 2);
    let prefixes: Vec<&str> = after_originate.iter().map(|r| r.prefix.as_str()).collect();
    assert!(prefixes.contains(&"10.20.0.0/24"));
    assert!(prefixes.contains(&"10.20.1.0/24"));

    h.client
        .withdraw_originated_route("10.20.0.0/24")
        .await
        .expect("withdraw_originated_route failed");

    let after_withdraw = h
        .client
        .list_originated_routes()
        .await
        .expect("list_originated_routes failed");
    assert_eq!(after_withdraw.len(), 1);
    assert_eq!(after_withdraw[0].prefix, "10.20.1.0/24");
}

/// Re-originating a prefix with other attributes leaves the peer with one path,
/// which has the new attributes and nothing of the old.
///
/// RFC 4271 §3.1: "Changing the attribute(s) of a route is accomplished by
/// advertising a replacement route. The replacement route carries new (changed)
/// attributes and has the same address prefix as the original route." §9: the
/// new route "SHALL replace the older route in the Adj-RIB-In". So what only the
/// first route had (its MED, its community, its large communities) has to go.
///
/// Our own Loc-RIB has the new route too, and `ListOriginatedRoutes` lists it once.
#[tokio::test]
async fn re_originate_same_prefix_replaces_route() {
    const OLD_COMMUNITY: u32 = 0xFBF0_0001; // 64496:1
    const NEW_COMMUNITY: u32 = 0xFBF0_0002; // 64496:2
    let mut h = Harness::new_v6().await;

    for family in originated_families(&h) {
        let prefix = family.prefix;
        let mut old = family.params();
        old.origin = Origin::Igp;
        old.med = Some(50);
        old.communities = vec![OLD_COMMUNITY];
        old.large_communities = vec![LargeCommunity {
            global_admin: 64496,
            local_data1: 1,
            local_data2: 1,
        }];
        h.client
            .originate_route(old)
            .await
            .expect("first originate failed");
        let old_path = GobgpPath {
            attribute_types: family.attribute_types(&[MED, COMMUNITIES, LARGE_COMMUNITY]),
            origin: 0,
            next_hop: family.sent_next_hop,
            med: Some(50),
            communities: vec![OLD_COMMUNITY.into()],
        };
        wait_for_only_gobgp_path(&h.gobgpd_id, prefix, &old_path, AT_PEER).await;

        let mut new = family.params();
        new.origin = Origin::Egp;
        new.communities = vec![NEW_COMMUNITY];
        h.client
            .originate_route(new)
            .await
            .expect("second originate failed");
        let new_path = GobgpPath {
            attribute_types: family.attribute_types(&[COMMUNITIES]),
            origin: 1,
            next_hop: family.sent_next_hop,
            med: None,
            communities: vec![NEW_COMMUNITY.into()],
        };
        wait_for_only_gobgp_path(&h.gobgpd_id, prefix, &new_path, AT_PEER).await;

        let route = h
            .client
            .get_best_route(prefix)
            .await
            .expect("get_best_route failed")
            .expect("the route is in the Loc-RIB");
        assert_eq!(route.origin, Origin::Egp);
        assert_eq!(route.peer_address, None, "locally originated");
        let listed = h
            .client
            .list_originated_routes()
            .await
            .expect("list_originated_routes failed");
        assert_eq!(listed.iter().filter(|r| r.prefix == prefix).count(), 1);
    }
}

/// An originated route carries the communities it was created with.
/// No RFC clause: this reads back from the Loc-RIB what the API was given, not what a peer is sent.
#[tokio::test]
async fn originated_route_has_correct_attributes() {
    let mut h = Harness::new().await;

    let params = OriginateRouteParams {
        prefix: "10.40.0.0/24".to_owned(),
        next_hop: "10.0.0.1".parse().unwrap(),
        origin: Origin::Incomplete,
        communities: vec![0x0000_FFF1],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: Some(150),
        med: Some(100),
        next_hop_requirement: ironbgp_client::types::NextHopRequirement::default(),
    };
    h.client
        .originate_route(params)
        .await
        .expect("originate_route failed");

    let route = wait_for_route(&mut h.client, "10.40.0.0/24", Duration::from_secs(5))
        .await
        .expect("10.40.0.0/24 did not appear in Loc-RIB");

    assert_eq!(route.origin, Origin::Incomplete);
    assert!(
        route.communities.contains(&0x0000_FFF1),
        "community 0x0000FFF1 should be present"
    );

    // local_pref and med are stored. eBGP strips local_pref on the wire but
    // it is visible in the Loc-RIB via gRPC; med is sent (originated_med.rs).
    assert_eq!(route.local_pref, Some(150));
    assert_eq!(route.med, Some(100));
}

/// Withdraw-then-re-originate cycle: route must reappear in the peer's RIB.
/// RFC 4271 §9.2 — both the withdrawal and the newly installed route are advertised.
#[tokio::test]
async fn withdraw_then_reoriginate_reappears_in_gobgp() {
    let mut h = Harness::new().await;

    h.client
        .originate_route(basic_params("10.50.0.0/24"))
        .await
        .expect("originate failed");
    wait_for_gobgp_rib_entry(&h.gobgpd_id, "10.50.0.0/24", Duration::from_secs(10))
        .await
        .expect("initial route did not reach GoBGP");

    h.client
        .withdraw_originated_route("10.50.0.0/24")
        .await
        .expect("withdraw failed");
    wait_for_gobgp_rib_withdrawn(&h.gobgpd_id, "10.50.0.0/24", Duration::from_secs(10))
        .await
        .expect("route was not withdrawn from GoBGP");

    h.client
        .originate_route(basic_params("10.50.0.0/24"))
        .await
        .expect("re-originate failed");
    wait_for_gobgp_rib_entry(&h.gobgpd_id, "10.50.0.0/24", Duration::from_secs(10))
        .await
        .expect("re-originated route did not reappear in GoBGP");
}

/// Withdrawing a prefix that was never originated is a no-op (does not panic
/// or return an error).
#[tokio::test]
async fn withdraw_nonexistent_is_noop() {
    let mut h = Harness::new().await;

    h.client
        .withdraw_originated_route("10.60.0.0/24")
        .await
        .expect("withdraw of non-existent prefix should be a no-op, not an error");

    // Confirm the RIB is still empty.
    let routes = h
        .client
        .list_routes(None)
        .await
        .expect("list_routes failed");
    let originated = h
        .client
        .list_originated_routes()
        .await
        .expect("list_originated_routes failed");
    assert!(routes.is_empty());
    assert!(originated.is_empty());
}

/// Unblocking a batch takes exactly the named prefixes away, here and at the
/// peer, in both families. At the peer the block would otherwise go on.
///
/// RFC 4271 §9.2: "all newly unfeasible routes for which there is no
/// replacement route SHALL be advertised to its peers by means of an UPDATE
/// message"; §4.3 and RFC 4760 §4: the withdrawal names the prefix. The routes
/// still originated stay feasible, so nothing withdraws them.
#[tokio::test]
async fn batch_withdraw_removes_specified_prefixes() {
    const UNBLOCKED: [&str; 4] = [
        "192.0.2.10/32",
        "192.0.2.11/32",
        "2001:db8:1::10/128",
        "2001:db8:1::11/128",
    ];
    const KEPT: [&str; 2] = ["192.0.2.12/32", "2001:db8:1::12/128"];
    const AFTER: [&str; 2] = ["192.0.2.13/32", "2001:db8:1::13/128"];
    let mut h = Harness::new_v6().await;
    let [_, v6] = originated_families(&h);
    let params = |prefix: &&str| {
        let next_hop = if prefix.contains(':') {
            v6.requested_next_hop
        } else {
            "10.0.0.1"
        };
        OriginateRouteParams {
            next_hop: next_hop.parse().unwrap(),
            ..basic_params(prefix)
        }
    };

    h.client
        .originate_routes(UNBLOCKED.iter().chain(&KEPT).map(params).collect())
        .await
        .expect("originate_routes failed");
    for prefix in UNBLOCKED.iter().chain(&KEPT) {
        wait_for_gobgp_paths(&h.gobgpd_id, prefix, 1).await;
    }

    h.client
        .withdraw_originated_routes(UNBLOCKED.map(str::to_owned).to_vec())
        .await
        .expect("withdraw_originated_routes failed");
    for prefix in UNBLOCKED {
        wait_for_gobgp_paths(&h.gobgpd_id, prefix, 0).await;
        let held = h.client.get_best_route(prefix).await;
        assert!(held.expect("get_best_route").is_none(), "{prefix}");
    }

    // Routes sent later have arrived, so a withdrawal of the kept ones is not
    // merely late.
    h.client
        .originate_routes(AFTER.iter().map(params).collect())
        .await
        .expect("originate_routes failed");
    for prefix in AFTER {
        wait_for_gobgp_paths(&h.gobgpd_id, prefix, 1).await;
    }
    for prefix in KEPT {
        assert_eq!(gobgp_paths(&h.gobgpd_id, prefix).len(), 1, "{prefix}");
        let held = h.client.get_best_route(prefix).await;
        assert!(held.expect("get_best_route").is_some(), "{prefix}");
    }
    let listed = h.client.list_originated_routes().await;
    let listed: BTreeSet<String> = listed
        .expect("list_originated_routes failed")
        .into_iter()
        .map(|route| route.prefix.to_string())
        .collect();
    let want = KEPT.iter().chain(&AFTER).map(|p| (*p).to_owned());
    assert_eq!(listed, want.collect());
}

/// Waits until GoBGP holds `count` paths for `prefix`.
async fn wait_for_gobgp_paths(container: &str, prefix: &str, count: usize) {
    let deadline = tokio::time::Instant::now() + AT_PEER;
    loop {
        let held = gobgp_paths(container, prefix);
        if held.len() == count {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{prefix}: expected {count} path(s) at GoBGP within {AT_PEER:?}, it has {held:#?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The peer gets a block as it was asked for: a host route with the BLACKHOLE
/// community and no other, and our address as its next hop. Without the
/// community, a peer that blocks by community would not discard anything.
///
/// - RFC 7999 §5: BLACKHOLE is `0xFFFF029A`. §3.3: "The blackhole prefix length is
///   typically as specific as possible, /32 for IPv4 or /128 for IPv6."
/// - RFC 1997: COMMUNITIES is transitive, and "All routes with this attribute
///   belong to the communities listed in the attribute." ironbgpd has no policy
///   here that would change the list.
/// - RFC 4271 §5.1.3: by default an external peer gets "the IP address of the
///   interface that the speaker uses to establish the BGP connection". The
///   session is over IPv4, so for IPv6 it is the configured `local_ipv6`
///   (RFC 4760 §3 has the same rules for that next hop).
#[tokio::test]
async fn originated_route_with_blackhole_community_propagates() {
    const BLACKHOLE: u32 = 0xFFFF_029A;
    let mut h = Harness::new_v6().await;

    for family in originated_families(&h) {
        let mut block = family.params();
        block.communities = vec![BLACKHOLE];
        h.client
            .originate_route(block)
            .await
            .expect("originate_route failed");

        let want = GobgpPath {
            attribute_types: family.attribute_types(&[COMMUNITIES]),
            origin: 0,
            next_hop: family.sent_next_hop,
            med: None,
            communities: vec![BLACKHOLE.into()],
        };
        wait_for_only_gobgp_path(&h.gobgpd_id, family.prefix, &want, AT_PEER).await;
    }
}

/// Originated routes coexist with peer-learned routes: both appear in
/// list_routes and are independent — withdrawing one does not affect the other.
/// RFC 4271 §9.1.2 — a route is selected for each set of destinations separately.
#[tokio::test]
async fn originated_and_peer_routes_coexist() {
    let mut h = Harness::new().await;

    // Inject a route from GoBGP (peer-learned side).
    h.gobgp_announce("172.16.0.0/12", "10.0.0.1");
    wait_for_route(&mut h.client, "172.16.0.0/12", Duration::from_secs(10))
        .await
        .expect("peer route did not appear");

    // Originate a local route.
    h.client
        .originate_route(basic_params("10.80.0.0/24"))
        .await
        .expect("originate_route failed");
    wait_for_route(&mut h.client, "10.80.0.0/24", Duration::from_secs(5))
        .await
        .expect("originated route did not appear");

    // Both present.
    let all = h
        .client
        .list_routes(None)
        .await
        .expect("list_routes failed");
    assert_eq!(all.len(), 2);

    // Withdrawing the originated route must not disturb the peer route.
    h.client
        .withdraw_originated_route("10.80.0.0/24")
        .await
        .expect("withdraw failed");
    wait_for_route_withdrawn(&mut h.client, "10.80.0.0/24", Duration::from_secs(5))
        .await
        .expect("originated route was not withdrawn");

    let after = h
        .client
        .list_routes(None)
        .await
        .expect("list_routes failed");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].prefix, "172.16.0.0/12");

    // Peer address for the remaining route must be the GoBGP container's IP.
    assert_eq!(
        after[0].peer_address,
        Some(IpAddr::V4(h.peer)),
        "remaining route must still be attributed to the GoBGP peer"
    );
}
