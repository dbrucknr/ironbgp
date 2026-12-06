//! `GetExportStatus` against the daemon binary and a real TCP peer that stops
//! reading (#359, ADR-065).
//!
//! What `SENT` can mean (RFC 4271 §3.2: "The routing information stored in
//! the Adj-RIBs-Out will be carried in the local BGP speaker's UPDATE
//! messages"; §2: TCP "eliminates the need to implement explicit update
//! fragmentation, retransmission, acknowledgement, and sequencing"): handed
//! to the session, which writes in order over one TCP connection. So the
//! oracle here is the peer's own byte stream, read after the readback:
//! everything the readback said was SENT must arrive before anything it
//! said was still QUEUED, and once the peer has read everything, nothing is
//! QUEUED. A peer with no session is PENDING (ADR-018 item 6).
//!
//! Negative control: reverting `ExportDelivery::Queued` to `Sent` in
//! `export_status::status` (the unit-level `Mutant::ReadbackIgnoresQueue`)
//! leaves no QUEUED prefix while the peer stalls, and
//! `a_peer_that_stops_reading_has_routes_queued_behind_those_sent` fails on
//! its wait for one.

mod common;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use common::*;
use pathvector_client::types::{
    ExpectedScope, ExportDelivery, ExportEligibility, ExportPending, ExportQueue, ExportReadback,
};

const ROUTES: u32 = 16_000;
/// Every 16th route: 1,000 prefixes, inside the 1,024 a request may name.
const STRIDE: u32 = 16;

fn prefix(i: u32) -> String {
    let [_, _, a, b] = i.to_be_bytes();
    format!("10.{a}.{b}.0/24")
}

fn sample() -> Vec<String> {
    (0..ROUTES).step_by(STRIDE as usize).map(prefix).collect()
}

async fn readback(daemon: &mut Daemon, prefixes: Vec<String>) -> ExportReadback {
    daemon
        .client
        .get_export_status(ROUTE_PEER, prefixes, ExpectedScope::default())
        .await
        .unwrap()
}

/// Originates every route, in batches of 1,000, each with 300 communities so
/// that a few UPDATEs fill the peer's small receive buffer.
async fn originate_all(daemon: &mut Daemon) {
    let all: Vec<_> = (0..ROUTES)
        .map(|i| {
            let mut r = route(&prefix(i));
            r.med = Some(i);
            r.communities = (0..300).map(|k| (64_496 << 16) | k).collect();
            r
        })
        .collect();
    for batch in all.chunks(1_000) {
        daemon
            .client
            .originate_routes(batch.to_vec())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_peer_without_a_session_is_pending() {
    let peer = RoutePeer::bind().await;
    let mut daemon = peer
        .site("export_default = \"accept\"\nconnect_retry_time = 1\n")
        .start()
        .await;
    daemon
        .client
        .originate_routes(vec![route(&prefix(0))])
        .await
        .unwrap();
    let answer = readback(&mut daemon, vec![prefix(0)]).await;
    assert!(!answer.scope.established);
    assert_eq!(answer.scope.session_generation, 0);
    let status = &answer.statuses[0];
    assert_eq!(status.eligibility, ExportEligibility::Eligible);
    assert_eq!(
        status.delivery,
        ExportDelivery::Pending(ExportPending::NoSession)
    );

    // Once it has one, the route is sent: the peer receives it.
    let mut session = peer.accept(&daemon).await;
    session.expect_announced(&[&prefix(0)]).await;
    let answer = readback(&mut daemon, vec![prefix(0)]).await;
    assert!(answer.scope.established);
    assert_eq!(answer.statuses[0].delivery, ExportDelivery::Sent);
}

#[tokio::test]
async fn a_peer_that_stops_reading_has_routes_queued_behind_those_sent() {
    let peer = RoutePeer::bind().await;
    let mut daemon = peer
        .site("export_default = \"accept\"\nconnect_retry_time = 1\n")
        .start()
        .await;
    let mut session = peer.accept_with_receive_buffer(&daemon, 16 * 1024).await;
    // The initial update (an empty table) is over before anything is
    // originated.
    let _ = session.observe(QUIET).await;

    // The peer stops reading.
    originate_all(&mut daemon).await;
    let deadline = Instant::now() + TIMEOUT;
    let stalled = loop {
        let answer = readback(&mut daemon, sample()).await;
        let queued = answer
            .statuses
            .iter()
            .filter(|s| matches!(s.delivery, ExportDelivery::Queued { .. }))
            .count();
        let sent = answer
            .statuses
            .iter()
            .filter(|s| s.delivery == ExportDelivery::Sent)
            .count();
        if queued > 0 && sent > 0 {
            break answer;
        }
        assert!(
            Instant::now() < deadline,
            "never both sent and queued: {sent} sent, {queued} queued"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(stalled.scope.established);
    assert!(stalled.scope.session_generation > 0);
    for status in &stalled.statuses {
        assert_eq!(
            status.eligibility,
            ExportEligibility::Eligible,
            "{status:?}"
        );
        match status.delivery {
            ExportDelivery::Sent => {}
            ExportDelivery::Queued { queue, .. } => assert!(
                matches!(
                    queue,
                    ExportQueue::Changes | ExportQueue::Coalescing | ExportQueue::Mrai
                ),
                "{status:?}"
            ),
            _ => panic!("{status:?}"),
        }
    }

    // The peer reads everything. Its byte stream is the oracle: what was
    // handed to the session arrives before what was still queued.
    let mut arrival: BTreeMap<String, usize> = BTreeMap::new();
    let all: Announced = (0..ROUTES).map(prefix).collect();
    let mut n = 0;
    while !all.iter().all(|p| arrival.contains_key(p)) {
        let update = session.next_update().await;
        let mut announced = Announced::new();
        collect(&update, &mut announced);
        for p in announced {
            arrival.entry(p).or_insert(n);
        }
        n += 1;
    }
    let last_sent = stalled
        .statuses
        .iter()
        .filter(|s| s.delivery == ExportDelivery::Sent)
        .map(|s| arrival[&s.prefix.to_string()])
        .max()
        .unwrap();
    let first_queued = stalled
        .statuses
        .iter()
        .filter(|s| matches!(s.delivery, ExportDelivery::Queued { .. }))
        .map(|s| arrival[&s.prefix.to_string()])
        .min()
        .unwrap();
    assert!(
        last_sent < first_queued,
        "a prefix reported SENT arrived in UPDATE {last_sent}, after one reported QUEUED \
         (UPDATE {first_queued})"
    );

    let after = readback(&mut daemon, sample()).await;
    assert_eq!(
        after.scope.session_generation,
        stalled.scope.session_generation
    );
    assert!(
        after
            .statuses
            .iter()
            .all(|s| s.delivery == ExportDelivery::Sent),
        "{:?}",
        after
            .statuses
            .iter()
            .find(|s| s.delivery != ExportDelivery::Sent)
    );
}
