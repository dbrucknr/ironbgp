//! The real daemon keeps to the response schema that `ironbgp-client`
//! enforces (#117): every watch event and route it sends converts, through
//! each kind of change.
//!
//! The client rejects what the schema rules out and ends a watch stream there,
//! so a daemon that broke a rule would cut off every consumer.

mod common;

use common::*;
use futures::{Stream, StreamExt as _};
use ironbgp_client::{
    DaemonClient as _, IronbgpClient,
    error::ClientError,
    types::{PeerEvent, RouteEvent, SessionState},
};
use std::net::IpAddr;

/// Reads until an event satisfies `done`, failing on the first error, which a
/// message the client cannot convert is.
async fn until<E: std::fmt::Debug>(
    events: &mut (impl Stream<Item = Result<E, ClientError>> + Unpin),
    what: &str,
    done: impl Fn(&E) -> bool,
) -> E {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let event = events
                .next()
                .await
                .unwrap_or_else(|| panic!("the stream ended before {what}"))
                .unwrap_or_else(|e| panic!("waiting for {what}: {e}"));
            if done(&event) {
                return event;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

#[tokio::test]
async fn every_event_the_daemon_sends_converts() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table("import_default = \"accept\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;

    // Present before the streams open, so that they arrive as `Current`: a
    // learned route and an originated one, which has no peer type.
    let learned = "198.51.100.0/24";
    let originated = "203.0.113.0/24";
    session.announce(learned).await;
    daemon
        .client
        .originate_route(route(originated))
        .await
        .unwrap();
    let url = format!("http://127.0.0.1:{}", daemon.grpc_port);
    let mut watcher = IronbgpClient::connect(url).unwrap();
    // The announcement is applied some time after it is sent.
    tokio::time::timeout(TIMEOUT, async {
        while watcher.get_best_route(learned).await.unwrap().is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the learned route");

    let mut routes = watcher.watch_routes(None).await.unwrap();
    let mut peers = watcher.watch_peers().await.unwrap();

    // Each names its process first, and once: below, `Instance` is unexpected.
    let instance = daemon.originated().await.0;
    assert_eq!(
        until(&mut routes, "the first route event", |_| true).await,
        RouteEvent::Instance(instance.clone())
    );
    assert_eq!(
        until(&mut peers, "the first peer event", |_| true).await,
        PeerEvent::Instance(instance)
    );

    // The snapshot.
    let mut current = Vec::new();
    loop {
        match until(&mut routes, "the route snapshot", |_| true).await {
            RouteEvent::Current(r) => {
                current.push((r.prefix.to_string(), r.peer_address.is_some()));
            }
            RouteEvent::EndInitial => break,
            other => assert!(matches!(other, RouteEvent::Announced(_)), "{other:?}"),
        }
    }
    current.sort();
    assert_eq!(
        current,
        [(learned.to_owned(), true), (originated.to_owned(), false)]
    );
    until(&mut peers, "a current peer", |e| {
        matches!(e, PeerEvent::Current(_))
    })
    .await;
    until(&mut peers, "the end of the peer snapshot", |e| {
        *e == PeerEvent::EndInitial
    })
    .await;

    // Changes after it: originate and withdraw, in each family.
    // Not a prefix covering `route()`'s next hop, 192.0.2.1: on Linux such a
    // route leaves the table again as unresolvable.
    for prefix in ["100.64.0.0/10", "2001:db8:117::/48"] {
        daemon.client.originate_route(route(prefix)).await.unwrap();
        until(&mut routes, "an announcement", |e| {
            matches!(e, RouteEvent::Announced(r) if r.prefix == prefix && r.peer_address.is_none())
        })
        .await;
        assert_eq!(
            watcher
                .get_best_route(prefix)
                .await
                .unwrap()
                .unwrap()
                .prefix,
            prefix
        );
        daemon
            .client
            .withdraw_originated_route(prefix)
            .await
            .unwrap();
        until(
            &mut routes,
            "a withdrawal",
            |e| matches!(e, RouteEvent::Withdrawn(p) if p == prefix),
        )
        .await;
        assert_eq!(watcher.get_best_route(prefix).await.unwrap(), None);
    }

    // A learned route arriving.
    let later = "198.18.0.0/15";
    session.announce(later).await;
    until(
        &mut routes,
        "a learned announcement",
        |e| matches!(e, RouteEvent::Announced(r) if r.prefix == later && r.peer_address.is_some()),
    )
    .await;

    // A session going down.
    drop(session);
    until(
        &mut peers,
        "the session going down",
        |e| matches!(e, PeerEvent::Changed(p) if p.session_state != SessionState::Established),
    )
    .await;

    // A peer added and removed. The removal carries identity fields only, with
    // `session_state` and `peer_type` UNSPECIFIED.
    let added: IpAddr = "192.0.2.99".parse().unwrap();
    daemon
        .client
        .add_peer(dynamic_peer("192.0.2.99", 65010))
        .await
        .unwrap();
    daemon.client.remove_peer(added).await.unwrap();
    let removed = until(
        &mut peers,
        "the removal",
        |e| matches!(e, PeerEvent::Removed(p) if p.address == added),
    )
    .await;
    let PeerEvent::Removed(removed) = removed else {
        unreachable!()
    };
    assert_eq!((removed.remote_as, removed.peer_type), (65010, None));

    // Every peer the daemon lists converts too.
    watcher.list_peers().await.unwrap();
    watcher.list_all_routes(None).await.unwrap();
}
