//! RFC 8893 egress origin validation over a real BGP session, with the RTR
//! client synced against the mock RTR server (`src/bin/mock_rtr_server.rs`),
//! issue #552.
//!
//! The mock serves `203.0.113.0/24` for AS 65099 and `198.51.100.0/24` for
//! AS 65001. ironbgpd is AS 65002, so a route it originates for either prefix
//! has an effective origin of 65002 (RFC 8893 §1: the origin of the UPDATE
//! as sent) and is Invalid (RFC 6811 §2: Covered, not Matched).
//! `192.0.2.0/24` is covered by no ROA: NotFound.
//!
//! RFC 8893 §3: with egress validation configured, the Invalid routes are
//! not announced to the peer; RFC 8481 §5: without it, every route is.

use std::process::Command;
use std::time::Duration;

use ironbgp_client::types::{NextHopRequirement, Origin, OriginateRouteParams};
use ironbgp_e2e::{RpkiHarness, gobgp_rib_holds, wait_for_gobgp_rib_entry};

const INVALID: [&str; 2] = ["203.0.113.0/24", "198.51.100.0/24"];
const NOT_FOUND: &str = "192.0.2.0/24";

fn params(prefix: &str) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: "10.0.0.2".to_owned(),
        origin: Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: NextHopRequirement::default(),
    }
}

/// One observation of GoBGP's IPv4 RIB: whether it holds `prefix`.
fn gobgp_holds(gobgpd: &str, prefix: &str) -> bool {
    let out = Command::new("docker")
        .args(["exec", gobgpd, "gobgp", "global", "rib", "-j"])
        .output()
        .expect("docker exec gobgp");
    gobgp_rib_holds(out.status.success(), &out.stdout, &out.stderr, prefix)
        .unwrap_or_else(|e| panic!("no observation of GoBGP's RIB: {e}"))
}

/// Originates the two Invalid prefixes, then the NotFound one, and returns
/// which of the Invalid ones GoBGP holds once the NotFound one has arrived.
///
/// An origination is put on the session's queue within its own call, and
/// the queue reaches the wire in order, so once the last one has arrived an
/// earlier one that was sent has arrived too: the NotFound route is the
/// barrier.
async fn invalid_routes_gobgp_holds(h: &mut RpkiHarness) -> Vec<&'static str> {
    for prefix in INVALID.into_iter().chain([NOT_FOUND]) {
        h.client
            .originate_route(params(prefix))
            .await
            .unwrap_or_else(|e| panic!("originate {prefix}: {e}"));
    }
    wait_for_gobgp_rib_entry(&h.gobgpd_id, NOT_FOUND, Duration::from_secs(20))
        .await
        .expect("the NotFound route reaches GoBGP");
    INVALID
        .into_iter()
        .filter(|prefix| gobgp_holds(&h.gobgpd_id, prefix))
        .collect()
}

#[tokio::test]
async fn egress_validation_withholds_invalid_originated_routes() {
    let mut h =
        RpkiHarness::with_policy("reject_invalid = false\nreject_invalid_on_export = true").await;
    assert_eq!(
        invalid_routes_gobgp_holds(&mut h).await,
        Vec::<&str>::new(),
        "RFC 8893 §3: a route Invalid for the origin it would be sent with is not announced"
    );
}

/// The control: the same routes, egress validation not configured. Every
/// route is announced, so the absence above is the term's doing, and the
/// barrier would have seen them.
#[tokio::test]
async fn without_egress_validation_every_originated_route_is_announced() {
    let mut h = RpkiHarness::with_policy("reject_invalid = false").await;
    assert_eq!(invalid_routes_gobgp_holds(&mut h).await, INVALID.to_vec());
}
