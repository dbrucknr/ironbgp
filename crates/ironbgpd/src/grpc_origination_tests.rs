//! Issue #120: originated IPv6 routes are reported as local, and the
//! origination inventory and the route watch agree with the table, across
//! families, replacement, withdrawal and an empty table.
//!
//! The expected values come from `proto/ironbgp/v1/management.proto`:
//!
//! - `Route.peer_address`: "\"local\" for routes injected via
//!   OriginationService"; `Route.peer_type`: "UNSPECIFIED exactly when
//!   peer_address is \"local\"".
//! - `WatchRoutesRequest.peer_address`: "use \"local\" for originated routes".
//! - `RibService.WatchRoutes`: "Streams Loc-RIB changes. Sends all current
//!   best routes first ... then streams live ROUTE_EVENT_ANNOUNCED /
//!   ROUTE_EVENT_WITHDRAWN deltas."
//! - `OriginationService.OriginateRoute`: "re-originating the same prefix
//!   replaces the previous route"; `WithdrawOriginatedRoute`: "No-op if the
//!   prefix was not previously originated."
//! - `ListOriginatedRoutesResponse.routes`: "Originated routes of both address
//!   families, IPv4 first ... the route as originated, with peer_address =
//!   \"local\", whether or not it is the best path"; `next_page_token`:
//!   "empty on the last one".

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use tokio::sync::{RwLock, mpsc};
use tokio_stream::StreamExt as _;
use tonic::Request;

use super::*;

/// A configured peer, for a learned route that competes with an originated one.
const PEER: &str = "10.0.0.2";

fn state() -> Arc<RwLock<DaemonState>> {
    let cfg: crate::config::Config = toml::from_str(&format!(
        "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\
         [[peers]]\naddress = \"{PEER}\"\nremote_as = 65002\n"
    ))
    .unwrap();
    let senders = cfg
        .peers
        .iter()
        .map(|p| (p.address, mpsc::channel(64).0))
        .collect();
    Arc::new(RwLock::new(DaemonState::new(
        65001,
        cfg.daemon.bgp_id,
        None,
        None,
        None,
        &cfg.peers,
        senders,
        vec![],
    )))
}

fn originate(prefix: &str, next_hop: &str, med: u32) -> OriginateRouteRequest {
    OriginateRouteRequest {
        prefix: prefix.into(),
        next_hop: next_hop.into(),
        med: Some(med),
        ..OriginateRouteRequest::default()
    }
}

async fn originate_all(service: &OriginationServiceImpl, routes: Vec<OriginateRouteRequest>) {
    service
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes,
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
}

async fn withdraw_all(service: &OriginationServiceImpl, prefixes: &[&str]) {
    service
        .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
            prefixes: prefixes.iter().map(|p| (*p).to_owned()).collect(),
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
}

/// Every originated route, following page tokens.
async fn listing(service: &OriginationServiceImpl, page_size: u32) -> Vec<proto::Route> {
    let mut routes = Vec::new();
    let mut page_token = String::new();
    loop {
        let page = service
            .list_originated_routes(Request::new(ListOriginatedRoutesRequest {
                page_size,
                page_token,
            }))
            .await
            .unwrap()
            .into_inner();
        routes.extend(page.routes);
        if page.next_page_token.is_empty() {
            return routes;
        }
        page_token = page.next_page_token;
    }
}

/// A WatchRoutes stream and the CURRENT routes of its snapshot, read up to
/// END_INITIAL.
async fn watch(
    state: &Arc<RwLock<DaemonState>>,
    peer_address: &str,
) -> (
    impl tokio_stream::Stream<Item = Result<RouteEvent, tonic::Status>> + use<>,
    Vec<proto::Route>,
) {
    let rib = RibServiceImpl {
        state: Arc::clone(state),
    };
    let mut stream = rib
        .watch_routes(Request::new(WatchRoutesRequest {
            peer_address: peer_address.into(),
        }))
        .await
        .unwrap()
        .into_inner();
    let mut current = Vec::new();
    loop {
        let event = stream.next().await.unwrap().unwrap();
        if event.r#type == RouteEventType::EndInitial as i32 {
            return (stream, current);
        }
        assert_eq!(event.r#type, RouteEventType::Current as i32);
        current.push(event.route.unwrap());
    }
}

/// The live events already sent, without waiting for more: every one the
/// calls before this made was sent before they returned.
fn drain(
    stream: &mut (impl tokio_stream::Stream<Item = Result<RouteEvent, tonic::Status>> + Unpin),
) -> Vec<RouteEvent> {
    let mut events = Vec::new();
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    while let std::task::Poll::Ready(Some(event)) =
        std::pin::Pin::new(&mut *stream).poll_next(&mut cx)
    {
        events.push(event.unwrap());
    }
    events
}

/// Applies `events` to a table keyed by prefix, as a WatchRoutes subscriber
/// does.
fn apply(table: &mut Vec<proto::Route>, events: &[RouteEvent]) {
    for event in events {
        if event.r#type == RouteEventType::Announced as i32 {
            let route = event.route.clone().unwrap();
            table.retain(|r| r.prefix != route.prefix);
            table.push(route);
        } else if event.r#type == RouteEventType::Withdrawn as i32 {
            let prefix = event.withdrawn_prefix.as_deref().unwrap();
            table.retain(|r| r.prefix != prefix);
        } else {
            panic!("unexpected live event {event:?}");
        }
    }
    table.sort_by(|a, b| a.prefix.cmp(&b.prefix));
}

fn assert_local(route: &proto::Route) {
    assert_eq!(route.peer_address, "local", "{}", route.prefix);
    assert_eq!(
        route.peer_type,
        proto::PeerType::Unspecified as i32,
        "{}",
        route.prefix
    );
}

/// An originated IPv6 route is reported by WatchRoutes as local, in the
/// snapshot (with and without the "local" filter) and as a live
/// announcement, and never with an address such as "0.0.0.0".
#[tokio::test]
async fn watch_routes_reports_an_originated_ipv6_route_as_local() {
    let state = state();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    originate_all(
        &service,
        vec![originate("2001:db8:1::/48", "2001:db8::9", 10)],
    )
    .await;

    for filter in ["", "local"] {
        let (_, current) = watch(&state, filter).await;
        assert_eq!(current.len(), 1, "filter {filter:?}: {current:?}");
        assert_eq!(current[0].prefix, "2001:db8:1::/48");
        assert_eq!(current[0].next_hop, "2001:db8::9");
        assert_local(&current[0]);
    }

    // The peer filter excludes it: it was not learned from that peer.
    let (_, current) = watch(&state, PEER).await;
    assert!(current.is_empty(), "{current:?}");

    let (mut stream, _) = watch(&state, "").await;
    originate_all(
        &service,
        vec![originate("2001:db8:2::/48", "2001:db8::9", 20)],
    )
    .await;
    let events = drain(&mut stream);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].r#type, RouteEventType::Announced as i32);
    let route = events[0].route.as_ref().unwrap();
    assert_eq!(route.prefix, "2001:db8:2::/48");
    assert_eq!(route.med, Some(20));
    assert_local(route);
}

/// With nothing originated, the inventory is empty and complete: no routes and
/// no next page, whether paged or not. The same after everything originated
/// has been withdrawn, of both families.
#[tokio::test]
async fn an_empty_originated_listing_has_no_routes_and_no_next_page() {
    let state = state();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    let empty = |service: &OriginationServiceImpl| {
        let service = OriginationServiceImpl::new(Arc::clone(&service.state));
        async move {
            for page_size in [0, 1, 100] {
                let page = service
                    .list_originated_routes(Request::new(ListOriginatedRoutesRequest {
                        page_size,
                        page_token: String::new(),
                    }))
                    .await
                    .unwrap()
                    .into_inner();
                assert!(page.routes.is_empty(), "{page_size}: {:?}", page.routes);
                assert!(page.next_page_token.is_empty(), "{page_size}");
                assert!(!page.daemon_instance_id.is_empty());
            }
        }
    };
    empty(&service).await;

    originate_all(
        &service,
        vec![
            originate("198.51.100.0/24", "192.0.2.1", 1),
            originate("2001:db8:1::/48", "2001:db8::9", 1),
        ],
    )
    .await;
    assert_eq!(listing(&service, 1).await.len(), 2);
    withdraw_all(&service, &["198.51.100.0/24", "2001:db8:1::/48"]).await;
    empty(&service).await;
}

/// One batch of both families replaces an IPv4 and an IPv6 route and adds
/// another; a second withdraws one of each. The inventory, the Loc-RIB and a
/// watch all show the replacement in place of the original (not beside it),
/// and only the withdrawn routes gone.
#[tokio::test]
async fn ipv6_replacement_and_withdrawal_in_a_mixed_batch() {
    let state = state();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    originate_all(
        &service,
        vec![
            originate("198.51.100.0/24", "192.0.2.1", 1),
            originate("2001:db8:1::/48", "2001:db8::9", 1),
            originate("2001:db8:2::/48", "2001:db8::9", 1),
        ],
    )
    .await;
    let (mut stream, mut watched) = watch(&state, "").await;

    // Replacements of one route of each family, and a new IPv6 route.
    originate_all(
        &service,
        vec![
            originate("2001:db8:1::/48", "2001:db8::a", 2),
            originate("198.51.100.0/24", "192.0.2.2", 2),
            originate("2001:db8:3::/48", "2001:db8::9", 2),
        ],
    )
    .await;
    let listed = listing(&service, 2).await;
    let summary: Vec<(&str, &str, Option<u32>)> = listed
        .iter()
        .map(|r| (r.prefix.as_str(), r.next_hop.as_str(), r.med))
        .collect();
    assert_eq!(
        summary,
        [
            ("198.51.100.0/24", "192.0.2.2", Some(2)),
            ("2001:db8:1::/48", "2001:db8::a", Some(2)),
            ("2001:db8:2::/48", "2001:db8::9", Some(1)),
            ("2001:db8:3::/48", "2001:db8::9", Some(2)),
        ]
    );
    listed.iter().for_each(assert_local);
    {
        let s = state.read().await;
        let n: ironbgp_types::Nlri<Ipv6Addr> = "2001:db8:1::/48".parse().unwrap();
        assert_eq!(
            s.rib.loc_rib_v6.candidates(&n).map_or(0, |c| c.len()),
            1,
            "the replacement is the only candidate"
        );
        assert_eq!(s.rib.originated_routes_v6.len(), 3);
        assert_eq!(s.rib.originated_routes.len(), 1);
    }
    apply(&mut watched, &drain(&mut stream));
    assert_eq!(watched, listed, "the watch agrees with the inventory");

    // One of each family withdrawn in one batch.
    withdraw_all(&service, &["2001:db8:1::/48", "198.51.100.0/24"]).await;
    let listed = listing(&service, 0).await;
    let prefixes: Vec<&str> = listed.iter().map(|r| r.prefix.as_str()).collect();
    assert_eq!(prefixes, ["2001:db8:2::/48", "2001:db8:3::/48"]);
    {
        let s = state.read().await;
        let v6: ironbgp_types::Nlri<Ipv6Addr> = "2001:db8:1::/48".parse().unwrap();
        let v4: ironbgp_types::Nlri<Ipv4Addr> = "198.51.100.0/24".parse().unwrap();
        assert!(s.rib.loc_rib_v6.best(&v6).is_none());
        assert!(s.rib.loc_rib.best(&v4).is_none());
    }
    apply(&mut watched, &drain(&mut stream));
    assert_eq!(watched, listed, "the watch agrees with the inventory");
}

/// An originated IPv6 route that loses best-path selection to a learned one:
/// the inventory still lists it as originated, but WatchRoutes streams
/// Loc-RIB best routes, so neither its origination nor its withdrawal may
/// tell a subscriber that the learned route was replaced or is gone.
#[tokio::test]
async fn an_originated_ipv6_route_that_loses_best_path_does_not_hide_the_winner() {
    let state = state();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    let prefix = "2001:db8:1::/48";
    let peer = PeerId::from(PEER.parse::<IpAddr>().unwrap());
    {
        let mut s = state.write().await;
        let learned = ironbgp_rib::RouteBuilder::new(
            prefix.parse().unwrap(),
            ironbgp_types::Origin::Igp,
            ironbgp_types::AsPath::new(),
        )
        .next_hop(ironbgp_types::NextHop::V6("2001:db8::77".parse().unwrap()))
        .local_pref(ironbgp_types::LocalPref::new(1000))
        .build();
        s.rib_insert_v6(peer, learned);
    }
    let (mut stream, mut watched) = watch(&state, "").await;
    assert_eq!(watched.len(), 1);
    assert_eq!(watched[0].peer_address, PEER);

    originate_all(&service, vec![originate(prefix, "2001:db8::9", 1)]).await;
    {
        let s = state.read().await;
        let n: ironbgp_types::Nlri<Ipv6Addr> = prefix.parse().unwrap();
        assert_eq!(s.rib.loc_rib_v6.best_peer(&n), Some(peer), "learned wins");
    }
    let listed = listing(&service, 0).await;
    assert_eq!(listed.len(), 1);
    assert_local(&listed[0]);
    assert_eq!(listed[0].next_hop, "2001:db8::9");
    apply(&mut watched, &drain(&mut stream));
    assert_eq!(watched.len(), 1);
    assert_eq!(
        watched[0].peer_address, PEER,
        "the watch must still show the learned best route"
    );

    withdraw_all(&service, &[prefix]).await;
    assert!(listing(&service, 0).await.is_empty());
    apply(&mut watched, &drain(&mut stream));
    assert_eq!(
        watched
            .iter()
            .map(|r| r.peer_address.as_str())
            .collect::<Vec<_>>(),
        [PEER],
        "withdrawing the losing originated route must not withdraw the learned one"
    );
    let rib = RibServiceImpl {
        state: Arc::clone(&state),
    };
    let best = rib
        .get_best_route(Request::new(GetBestRouteRequest {
            prefix: prefix.into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(best.route.unwrap().peer_address, PEER);
}

/// The IPv4 counterpart: its events were built the same way, and a watch
/// must keep the learned winner through the origination and the withdrawal
/// of a losing originated route.
#[tokio::test]
async fn an_originated_ipv4_route_that_loses_best_path_does_not_hide_the_winner() {
    let state = state();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    let prefix = "198.51.100.0/24";
    let peer = PeerId::from(PEER.parse::<IpAddr>().unwrap());
    {
        let mut s = state.write().await;
        let learned = ironbgp_rib::RouteBuilder::new(
            prefix.parse().unwrap(),
            ironbgp_types::Origin::Igp,
            ironbgp_types::AsPath::new(),
        )
        .next_hop(ironbgp_types::NextHop::V4("10.9.9.9".parse().unwrap()))
        .local_pref(ironbgp_types::LocalPref::new(1000))
        .build();
        s.rib_insert_v4(peer, learned);
    }
    let (mut stream, mut watched) = watch(&state, "").await;

    originate_all(&service, vec![originate(prefix, "192.0.2.1", 1)]).await;
    let n: ironbgp_types::Nlri<Ipv4Addr> = prefix.parse().unwrap();
    assert_eq!(state.read().await.rib.loc_rib.best_peer(&n), Some(peer));
    apply(&mut watched, &drain(&mut stream));
    assert_eq!(
        watched
            .iter()
            .map(|r| r.peer_address.as_str())
            .collect::<Vec<_>>(),
        [PEER]
    );

    withdraw_all(&service, &[prefix]).await;
    apply(&mut watched, &drain(&mut stream));
    assert_eq!(
        watched
            .iter()
            .map(|r| r.peer_address.as_str())
            .collect::<Vec<_>>(),
        [PEER]
    );
}

/// Withdrawing a prefix that was never originated is a no-op
/// (WithdrawOriginatedRoute), so a watch hears nothing of it, even where a
/// learned route is best.
#[tokio::test]
async fn withdrawing_what_was_not_originated_tells_a_watch_nothing() {
    let state = state();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    {
        let mut s = state.write().await;
        let learned = ironbgp_rib::RouteBuilder::new(
            "2001:db8:1::/48".parse().unwrap(),
            ironbgp_types::Origin::Igp,
            ironbgp_types::AsPath::new(),
        )
        .next_hop(ironbgp_types::NextHop::V6("2001:db8::77".parse().unwrap()))
        .build();
        s.rib_insert_v6(PeerId::from(PEER.parse::<IpAddr>().unwrap()), learned);
    }
    let (mut stream, watched) = watch(&state, "").await;
    withdraw_all(&service, &["2001:db8:1::/48", "198.51.100.0/24"]).await;
    assert!(drain(&mut stream).is_empty());
    assert_eq!(watched.len(), 1);
}

/// Issue #686. RFC 4271 §6.3: "Syntactic correctness means that the NEXT_HOP
/// attribute represents a valid IP host address", and RFC 7606 §3(e) makes the
/// receiver treat-as-withdraw the whole UPDATE otherwise. So `OriginateRoute`
/// and `OriginateRoutes` refuse, with INVALID_ARGUMENT, every IPv4 address
/// that is not one, and a batch holding one originates nothing, whichever
/// family its other entries are. The classes, at both ends of their blocks:
/// RFC 1122 §3.2.1.3 (a), (b) this network; (g) loopback; (c) the limited
/// broadcast; RFC 1112 §4 class D (multicast) and class E (reserved).
#[tokio::test]
async fn an_ipv4_next_hop_that_is_not_a_host_address_is_refused_by_both_rpcs() {
    let state = state();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    // Every class is tried before the verdict, so a failure lists them all.
    let mut wrong = Vec::new();
    for (bad, why) in [
        ("0.0.0.0", "0.0.0.0/8"),
        ("0.0.0.1", "0.0.0.0/8"),
        ("0.255.255.255", "0.0.0.0/8"),
        ("127.0.0.1", "loopback"),
        ("127.255.255.254", "loopback"),
        ("224.0.0.1", "multicast"),
        ("239.255.255.255", "multicast"),
        ("255.255.255.255", "limited broadcast"),
        ("240.0.0.1", "240.0.0.0/4"),
        ("255.255.255.254", "240.0.0.0/4"),
    ] {
        match service
            .originate_route(Request::new(originate("198.51.100.0/24", bad, 1)))
            .await
        {
            Err(e)
                if e.code() == tonic::Code::InvalidArgument
                    && e.message().contains(bad)
                    && e.message().contains(why) => {}
            other => wrong.push(format!("OriginateRoute {bad}: {other:?}")),
        }

        let batch = service
            .originate_routes(Request::new(OriginateRoutesRequest {
                routes: vec![
                    originate("203.0.113.0/24", "192.0.2.1", 1),
                    originate("2001:db8:1::/48", "2001:db8::9", 1),
                    originate("198.51.100.0/24", bad, 1),
                ],
                expect_daemon_instance_id: None,
            }))
            .await;
        match batch {
            Err(e) if e.code() == tonic::Code::InvalidArgument && e.message().contains(bad) => {}
            other => wrong.push(format!("OriginateRoutes {bad}: {other:?}")),
        }
        withdraw_all(
            &service,
            &["198.51.100.0/24", "203.0.113.0/24", "2001:db8:1::/48"],
        )
        .await;
    }
    assert_eq!(wrong, Vec::<String>::new(), "accepted or wrongly refused");
    assert_eq!(listing(&service, 0).await, vec![], "nothing was originated");
    let state = state.read().await;
    assert!(state.rib.originated_routes.is_empty());
    assert!(state.rib.originated_routes_v6.is_empty());
}

/// Issue #686, the other side: unicast host addresses next to each refused
/// block, and unicast blocks that are special only in where they may be routed
/// (shared, link-local, documentation; the labs' next hops are
/// documentation addresses), are originated by both RPCs as given.
#[tokio::test]
async fn ipv4_unicast_next_hops_are_originated_by_both_rpcs() {
    let state = state();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    let accepted = [
        ("10.1.0.0/24", "1.0.0.0"),
        ("10.2.0.0/24", "126.255.255.255"),
        ("10.3.0.0/24", "128.0.0.0"),
        ("10.4.0.0/24", "223.255.255.255"),
        ("10.5.0.0/24", "100.64.1.1"),
        ("10.6.0.0/24", "169.254.0.1"),
        ("10.7.0.0/24", "192.0.2.1"),
        ("10.8.0.0/24", "198.51.100.2"),
        ("10.9.0.0/24", "203.0.113.10"),
    ];
    let (single, batch) = accepted.split_at(4);
    for (prefix, next_hop) in single {
        service
            .originate_route(Request::new(originate(prefix, next_hop, 1)))
            .await
            .unwrap_or_else(|e| panic!("{next_hop}: {e}"));
    }
    originate_all(
        &service,
        batch
            .iter()
            .map(|(prefix, next_hop)| originate(prefix, next_hop, 1))
            .collect(),
    )
    .await;

    let mut listed: Vec<(String, String)> = listing(&service, 0)
        .await
        .into_iter()
        .map(|r| (r.prefix, r.next_hop))
        .collect();
    listed.sort();
    let expected: Vec<(String, String)> = accepted
        .iter()
        .map(|(p, n)| ((*p).to_owned(), (*n).to_owned()))
        .collect();
    assert_eq!(listed, expected);
}
