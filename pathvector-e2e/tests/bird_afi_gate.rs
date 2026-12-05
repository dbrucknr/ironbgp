//! Issue #426 on the wire: a BIRD receiver whose session carries an `ipv6`
//! channel only is sent no IPv4 UPDATE and no IPv4 End-of-RIB.
//!
//! RFC 4760 §8: "To have a bi-directional exchange of routing information for
//! a particular <AFI, SAFI> between a pair of BGP speakers, each such speaker
//! MUST advertise to the other (via the Capability Advertisement mechanism)
//! the capability to support that particular <AFI, SAFI> route." BIRD's OPEN
//! lists `<2, 1>` only, so `<1, 1>`, which the base UPDATE fields and the
//! minimum-length End-of-RIB carry (RFC 4724 §2, §3), is not exchanged.
//!
//! BIRD traces the session's packets. For each UPDATE it receives it logs
//! `Got UPDATE`, for an End-of-RIB `Got END-OF-RIB`, and for an UPDATE of a
//! family the session did not negotiate `Unexpected AF <1/1> in UPDATE`. The
//! daemon before #426 makes BIRD log two `Got END-OF-RIB` lines and that
//! complaint right after the session comes up.

use std::time::Duration;

use pathvector_client::types::{NextHopRequirement, Origin, OriginateRouteParams};
use pathvector_e2e::{BirdHarness, container_logs_plain};

const UNEXPECTED_IPV4: &str = "Unexpected AF <1/1>";

fn params(prefix: &str, next_hop: &str) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: next_hop.to_owned(),
        origin: Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: NextHopRequirement::default(),
    }
}

fn count(log: &str, needle: &str) -> usize {
    log.lines().filter(|l| l.contains(needle)).count()
}

/// Polls BIRD's log until `done` holds, or panics with the log after `timeout`.
async fn wait_for_log(bird: &str, timeout: Duration, what: &str, done: impl Fn(&str) -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let log = container_logs_plain(bird);
        if done(&log) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}; BIRD log:\n{log}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn ipv6_only_bird_receives_no_ipv4_update_or_end_of_rib() {
    let mut h = BirdHarness::ipv6_only_channel().await;

    // Initial update: the IPv6 End-of-RIB arrives (positive control: the log
    // records what BIRD receives). The IPv4 dump and its End-of-RIB, which
    // pathvectord would send first, would be logged before it.
    wait_for_log(
        &h.bird_id,
        Duration::from_secs(15),
        "the IPv6 End-of-RIB",
        |log| count(log, "Got END-OF-RIB") >= 1,
    )
    .await;
    let log = container_logs_plain(&h.bird_id);
    assert_eq!(
        count(&log, "Got END-OF-RIB"),
        1,
        "one End-of-RIB, IPv6's:\n{log}"
    );
    assert_eq!(count(&log, "Got UPDATE"), 1, "{log}");
    assert_eq!(count(&log, UNEXPECTED_IPV4), 0, "{log}");

    // Incremental: an IPv4 origination, then an IPv6 one as a barrier. With
    // room on the session's queue, an origination is pumped onto it within
    // its own call, and the queue reaches the wire in order, so once the IPv6
    // UPDATE is logged an IPv4 one would have been logged before it.
    h.client
        .originate_route(params("203.0.113.0/24", "192.0.2.1"))
        .await
        .expect("originate IPv4");
    h.client
        .originate_route(params("2001:db8:4260::/48", "2001:db8:426::2"))
        .await
        .expect("originate IPv6");
    wait_for_log(
        &h.bird_id,
        Duration::from_secs(15),
        "the IPv6 UPDATE",
        |log| count(log, "Got UPDATE") >= 2,
    )
    .await;
    let log = container_logs_plain(&h.bird_id);
    assert_eq!(count(&log, "Got UPDATE"), 2, "only the IPv6 route:\n{log}");
    assert_eq!(count(&log, UNEXPECTED_IPV4), 0, "{log}");
}
