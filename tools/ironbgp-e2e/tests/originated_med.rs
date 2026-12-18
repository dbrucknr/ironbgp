//! Which MEDs a real external peer receives (issue #530).
//!
//! RFC 4271 §5.1.4: "The MULTI_EXIT_DISC attribute received from a neighboring
//! AS MUST NOT be propagated to other neighboring ASes." A MED given to
//! `OriginateRoute` was not received from one, so the external peer is sent it.
//!
//! The MED is read from GoBGP's own RIB (`gobgp global rib -j`): what GoBGP
//! decoded from the UPDATE, not what ironbgpd says it sent.

use std::{process::Command, time::Duration};

use ironbgp_client::types::{NextHopRequirement, Origin, OriginateRouteParams};
use ironbgp_e2e::{Harness, TwoPeerHarness, wait_for_route};
use serde_json::Value;

const WAIT: Duration = Duration::from_secs(15);

fn params(prefix: &str, next_hop: &str, med: Option<u32>) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: next_hop.parse().unwrap(),
        origin: Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med,
        next_hop_requirement: NextHopRequirement::default(),
    }
}

/// What GoBGP holds for a prefix.
#[derive(Debug, PartialEq)]
enum Held {
    Nothing,
    /// A route, with its MED if it has one.
    Route {
        med: Option<u64>,
    },
}

/// What `container`'s RIB holds for `prefix`.
///
/// Panics if the RIB cannot be read, or holds other than one path for the
/// prefix: neither says anything about the MED.
fn rib_med(container: &str, prefix: &str) -> Held {
    let family = if prefix.contains(':') { "ipv6" } else { "ipv4" };
    let out = Command::new("docker")
        .args(["exec", container])
        .args(["gobgp", "global", "rib", "-j", "-a", family])
        .output()
        .expect("docker exec gobgp global rib");
    assert!(out.status.success(), "gobgp global rib failed: {out:?}");
    let rib: Value = serde_json::from_slice(&out.stdout).expect("gobgp prints JSON");
    let Some(paths) = rib.as_object().expect("a RIB object").get(prefix) else {
        return Held::Nothing;
    };
    let [path] = paths.as_array().expect("a list of paths").as_slice() else {
        panic!("expected one path for {prefix}: {paths}");
    };
    let attributes = path["attrs"].as_array().expect("path attributes");
    // ORIGIN (type 1) is mandatory: a list without it was misread.
    assert!(attributes.iter().any(|a| a["type"] == 1), "{path}");
    Held::Route {
        med: attributes
            .iter()
            .find(|a| a["type"] == 4)
            .map(|a| a["metric"].as_u64().expect("a MED has a metric")),
    }
}

/// Waits until `container` holds `prefix` with exactly `want` as its MED.
async fn wait_for_med(container: &str, prefix: &str, med: Option<u64>) {
    let want = Held::Route { med };
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let held = rib_med(container, prefix);
        if held == want {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{prefix}: GoBGP holds {held:?} after {WAIT:?}, expected {want:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// An originated route's MED reaches GoBGP, and so does each change to
/// nothing but the MED: to another value, to 0, and to none, which GoBGP
/// shows as different routes.
#[tokio::test]
async fn an_originated_med_and_its_changes_reach_gobgp() {
    let mut h = Harness::new_v6().await;
    for (prefix, next_hop) in [("198.51.100.0/24", "10.0.0.1"), ("2001:db8:1::/48", "::")] {
        for med in [Some(50), Some(60), Some(0), None, Some(50)] {
            h.client
                .originate_route(params(prefix, next_hop, med))
                .await
                .expect("originate_route failed");
            wait_for_med(&h.gobgpd_id, prefix, med.map(u64::from)).await;
        }
    }
}

/// A MED received from one AS is not passed to another, and the best path
/// moving to an originated route with the same MED, and back, adds and removes
/// it.
#[tokio::test]
async fn a_received_med_is_not_passed_to_another_as() {
    const PREFIX: &str = "198.51.100.0/24";
    let mut h = TwoPeerHarness::new().await;

    let status = Command::new("docker")
        .args(["exec", &h.source_id])
        .args(["gobgp", "global", "rib", "add", PREFIX])
        .args(["nexthop", "192.0.2.1", "origin", "igp", "med", "50"])
        .status()
        .expect("docker exec gobgp announce");
    assert!(status.success(), "gobgp announce failed: {status}");
    let learned = wait_for_route(&mut h.client, PREFIX, WAIT)
        .await
        .expect("the source's route did not reach ironbgpd");
    assert_eq!(learned.med, Some(50), "precondition: received with a MED");
    wait_for_med(&h.sink_id, PREFIX, None).await;

    h.client
        .originate_route(params(PREFIX, "10.0.0.1", Some(50)))
        .await
        .expect("originate_route failed");
    wait_for_med(&h.sink_id, PREFIX, Some(50)).await;

    h.client
        .withdraw_originated_route(PREFIX)
        .await
        .expect("withdraw failed");
    wait_for_med(&h.sink_id, PREFIX, None).await;
}
