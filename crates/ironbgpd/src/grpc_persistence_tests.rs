//! Every mutating RPC says what a restart does to its change (the matrix in
//! `PERSISTENCE.md`), and `ListOriginatedRoutes` identifies the process.

use std::{collections::HashMap, time::Duration};

use tokio::sync::{RwLock, mpsc};
use tonic::Request;

use super::*;
use crate::persistence::PeerPersistence;
/// In the config file.
const STATIC: &str = "10.0.0.2";
/// Loaded from the sidecar.
const DYNAMIC: &str = "10.0.0.3";

fn state() -> Arc<RwLock<DaemonState>> {
    let cfg: crate::config::Config = toml::from_str(&format!(
        "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\
         [[peers]]\naddress = \"{STATIC}\"\nremote_as = 65002\n\
         [[peers]]\naddress = \"{DYNAMIC}\"\nremote_as = 65003\n"
    ))
    .unwrap();
    let senders = cfg
        .peers
        .iter()
        .map(|p| (p.address, mpsc::channel(64).0))
        .collect();
    let mut state = DaemonState::new(
        65001,
        cfg.daemon.bgp_id,
        None,
        None,
        None,
        &cfg.peers,
        senders,
        vec![],
    );
    state.peer_persistence =
        PeerPersistence::with_sidecar(&cfg.peers, &[DYNAMIC.parse().unwrap()].into());
    Arc::new(RwLock::new(state))
}

#[tokio::test]
async fn peer_changes_are_durable_unless_the_config_file_names_the_peer() {
    let (cmd_tx, _cmd_rx) = crate::daemon::accepting_processor();
    let peers = PeerServiceImpl {
        state: state(),
        cmd_tx,
        stop_senders: Arc::new(Mutex::new(HashMap::new())),
    };
    for (address, expected) in [
        (STATIC, proto::Persistence::Ephemeral),
        (DYNAMIC, proto::Persistence::Durable),
    ] {
        let added = peers
            .add_peer(Request::new(AddPeerRequest {
                address: address.into(),
                remote_as: 65009,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_eq!(added.into_inner().persistence(), expected, "add {address}");
        let removed = peers
            .remove_peer(Request::new(RemovePeerRequest {
                address: address.into(),
            }))
            .await
            .unwrap();
        assert_eq!(
            removed.into_inner().persistence(),
            expected,
            "remove {address}"
        );
    }
}

#[tokio::test]
async fn policy_changes_are_saved_listed_and_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let state = state();
    state.write().await.sidecar = Some(crate::persistence::DynamicPeerStore::new(
        dir.path().join("dynamic_peers.toml"),
    ));
    let policy = PolicyServiceImpl { state };
    let durable = proto::Persistence::Durable;
    let list = || async {
        policy
            .list_stored_policies(Request::new(ListStoredPoliciesRequest {}))
            .await
            .unwrap()
            .into_inner()
            .policies
    };
    let clear = |address: &str, direction: i32| {
        policy.clear_stored_policy(Request::new(ClearStoredPolicyRequest {
            peer_address: address.into(),
            direction,
        }))
    };

    let import = policy
        .set_import_default(Request::new(SetImportDefaultRequest {
            peer_address: DYNAMIC.into(),
            action: PolicyAction::Accept as i32,
        }))
        .await
        .unwrap();
    assert_eq!(import.into_inner().persistence(), durable);
    let export = policy
        .set_export_default(Request::new(SetExportDefaultRequest {
            peer_address: STATIC.into(),
            action: PolicyAction::Reject as i32,
        }))
        .await
        .unwrap();
    assert_eq!(export.into_inner().persistence(), durable);

    let listed = list().await;
    let summary: Vec<_> = listed
        .iter()
        .map(|p| (p.peer_address.as_str(), p.direction(), p.action()))
        .collect();
    assert_eq!(
        summary,
        [
            (STATIC, proto::PolicyDirection::Export, PolicyAction::Reject),
            (
                DYNAMIC,
                proto::PolicyDirection::Import,
                PolicyAction::Accept
            ),
        ]
    );
    assert_eq!(listed[0].effective_ipv4(), PolicyAction::Reject);
    assert!(!listed[0].definition_changed);

    let export = proto::PolicyDirection::Export as i32;
    let cleared = clear(STATIC, export).await.unwrap().into_inner();
    assert_eq!(cleared.persistence(), durable);
    assert_eq!(list().await.len(), 1);
    let again = clear(STATIC, export).await.unwrap_err();
    assert_eq!(again.code(), tonic::Code::NotFound);
    let unspecified = clear(STATIC, 0).await.unwrap_err();
    assert_eq!(unspecified.code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn originations_are_ephemeral_and_the_listing_identifies_the_process() {
    let state = state();
    let expected = state.read().await.instance_id.to_string();
    let service = OriginationServiceImpl::new(state);
    let route = || OriginateRouteRequest {
        prefix: "198.51.100.0/24".into(),
        next_hop: "192.0.2.1".into(),
        ..Default::default()
    };
    let ephemeral = proto::Persistence::Ephemeral;

    let one = service
        .originate_route(Request::new(route()))
        .await
        .unwrap();
    assert_eq!(one.into_inner().persistence(), ephemeral);
    let many = service
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: vec![route()],
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    assert_eq!(many.into_inner().persistence(), ephemeral);

    let listed = service
        .list_originated_routes(Request::new(ListOriginatedRoutesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.daemon_instance_id, expected);
    assert_eq!(listed.routes.len(), 1);

    let one = service
        .withdraw_originated_route(Request::new(WithdrawOriginatedRouteRequest {
            prefix: "198.51.100.0/24".into(),
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    assert_eq!(one.into_inner().persistence(), ephemeral);
    let many = service
        .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
            prefixes: vec!["198.51.100.0/24".into()],
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    assert_eq!(many.into_inner().persistence(), ephemeral);
}

/// RFC 8092 §3: large communities are a set, and a duplicate must never be
/// sent. An originate request that repeats one is accepted, and the route holds
/// it once: the inventory is what a controller compares against, so it must
/// show what is advertised.
#[tokio::test]
async fn originating_a_duplicate_large_community_keeps_one() {
    let service = OriginationServiceImpl::new(state());
    let large = |local_data2| proto::LargeCommunity {
        global_admin: 1,
        local_data1: 2,
        local_data2,
    };
    let request = |prefix: &str, next_hop: &str| OriginateRouteRequest {
        prefix: prefix.into(),
        next_hop: next_hop.into(),
        large_communities: vec![large(3), large(4), large(3)],
        ..OriginateRouteRequest::default()
    };
    service
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: vec![
                request("198.51.100.0/24", "192.0.2.1"),
                request("2001:db8::/48", "2001:db8::9"),
            ],
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    let listed = service
        .list_originated_routes(Request::new(ListOriginatedRoutesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.routes.len(), 2);
    for route in listed.routes {
        assert_eq!(
            route.large_communities,
            [large(3), large(4)],
            "{}",
            route.prefix
        );
    }
}

/// The inventory a controller compares against (issue #120): both families,
/// the route as originated with every attribute a request can set, whatever
/// won best-path, a page at a time.
#[tokio::test]
async fn the_inventory_returns_originated_routes_faithfully_in_pages() {
    let state = state();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    // An IPv6 route is listed with the next hop it was given, or with none when
    // it asked for this speaker.
    let next_hops = |prefix: &str| match prefix {
        "2001:db8:1::/48" => ("2001:db8::9", "2001:db8::9"),
        "2001:db8:2::/48" => ("::", ""),
        _ => ("192.0.2.1", "192.0.2.1"),
    };
    let request = |prefix: &str| OriginateRouteRequest {
        prefix: prefix.into(),
        next_hop: next_hops(prefix).0.into(),
        origin: proto::Origin::Egp as i32,
        communities: vec![0x0001_0002, 0x0001_0001],
        large_communities: vec![proto::LargeCommunity {
            global_admin: 1,
            local_data1: 2,
            local_data2: 3,
        }],
        extended_communities: vec![vec![0, 2, 0, 1, 0, 0, 0, 7]],
        local_pref: Some(200),
        med: Some(30),
        next_hop_requirement: Default::default(),
        expect_daemon_instance_id: None,
    };
    let prefixes = [
        "198.51.100.0/24",
        "203.0.113.0/24",
        "203.0.113.0/25",
        "2001:db8:1::/48",
        "2001:db8:2::/48",
    ];
    service
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: prefixes.iter().map(|p| request(p)).collect(),
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    // A peer's route for the same prefix that wins best-path: more preferred
    // than the originated one.
    {
        let mut s = state.write().await;
        let learned = ironbgp_rib::RouteBuilder::new(
            "198.51.100.0/24".parse().unwrap(),
            ironbgp_types::Origin::Igp,
            ironbgp_types::AsPath::new(),
        )
        .next_hop(ironbgp_types::NextHop::V4("10.9.9.9".parse().unwrap()))
        .local_pref(ironbgp_types::LocalPref::new(1000))
        .build();
        let peer = PeerId::from(STATIC.parse::<IpAddr>().unwrap());
        s.rib_insert_v4(peer, learned);
        let best = s.rib.loc_rib.best_peer(&"198.51.100.0/24".parse().unwrap());
        assert_eq!(best, Some(peer), "the learned route must be best");
    }

    let mut listed = Vec::new();
    let mut page_token = String::new();
    loop {
        let page = service
            .list_originated_routes(Request::new(ListOriginatedRoutesRequest {
                page_size: 2,
                page_token,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(page.routes.len() <= 2);
        listed.extend(page.routes);
        if page.next_page_token.is_empty() {
            break;
        }
        page_token = page.next_page_token;
    }

    let listed_prefixes: Vec<&str> = listed.iter().map(|r| r.prefix.as_str()).collect();
    assert_eq!(listed_prefixes, prefixes);
    for route in &listed {
        let sent = request(&route.prefix);
        assert_eq!(route.peer_address, "local", "{}", route.prefix);
        assert_eq!(
            route.next_hop,
            next_hops(&route.prefix).1,
            "{}",
            route.prefix
        );
        assert_eq!(route.origin, sent.origin);
        assert_eq!(route.communities, sent.communities);
        assert_eq!(route.large_communities, sent.large_communities);
        assert_eq!(route.extended_communities, sent.extended_communities);
        assert_eq!((route.local_pref, route.med), (sent.local_pref, sent.med));
    }

    // Issue #120: the same IPv6 route is local wherever it is reported.
    let rib = RibServiceImpl {
        state: Arc::clone(&state),
    };
    let best = rib
        .get_best_route(Request::new(GetBestRouteRequest {
            prefix: "2001:db8:1::/48".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(best.route.unwrap().peer_address, "local");

    let everything = service
        .list_originated_routes(Request::new(ListOriginatedRoutesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(everything.routes, listed);
    assert!(everything.next_page_token.is_empty());

    let bad = service
        .list_originated_routes(Request::new(ListOriginatedRoutesRequest {
            page_size: 2,
            page_token: "nonsense".into(),
        }))
        .await;
    assert_eq!(bad.unwrap_err().code(), tonic::Code::InvalidArgument);
}

/// The RPC waits for a write rather than answer from between the sidecar and
/// the running daemon.
#[tokio::test(flavor = "multi_thread")]
async fn the_listing_rpc_waits_for_a_write_in_progress() {
    let dir = tempfile::tempdir().unwrap();
    let (disk, held) = crate::persistence::held_disk::gate_after_rename();
    let state = state();
    state.write().await.sidecar = Some(crate::persistence::DynamicPeerStore::on(
        crate::owner_only_file::OwnerOnlyFile::on(dir.path().join("dynamic_peers.toml"), disk),
    ));
    let writing = Arc::clone(&state);
    let change = tokio::spawn(async move {
        PolicyServiceImpl { state: writing }
            .set_export_default(Request::new(SetExportDefaultRequest {
                peer_address: STATIC.into(),
                action: PolicyAction::Reject as i32,
            }))
            .await
    });
    held.reached().await;

    let policy = PolicyServiceImpl { state };
    let mut listing =
        std::pin::pin!(policy.list_stored_policies(Request::new(ListStoredPoliciesRequest {})));
    let early = tokio::time::timeout(Duration::from_millis(200), &mut listing).await;
    held.release();
    let listed = match early {
        Ok(listed) => listed,
        Err(_) => listing.await,
    };
    change.await.unwrap().unwrap();
    assert_eq!(listed.unwrap().into_inner().policies.len(), 1);
}

/// The same through a real server: a client that gives up resets its stream,
/// which drops the handler where it stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_gives_up_does_not_split_disk_from_running_policy() {
    use ironbgp_client::{DaemonClient as _, IronbgpClient};

    // Given up on while writing, then while waiting for the daemon state.
    for state_is_busy in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        let (disk, held) = crate::persistence::held_disk::gate();
        let state = state();
        state.write().await.sidecar = Some(crate::persistence::DynamicPeerStore::on(
            crate::owner_only_file::OwnerOnlyFile::on(path.clone(), disk),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(proto::policy_service_server::PolicyServiceServer::new(
                    PolicyServiceImpl {
                        state: Arc::clone(&state),
                    },
                ))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let mut client = IronbgpClient::connect(format!("http://{address}")).unwrap();

        let mut call = Box::pin(client.set_export_default(STATIC, false));
        tokio::select! {
            _ = &mut call => panic!("the write is held"),
            () = held.reached() => {}
        }
        let busy = if state_is_busy {
            let busy = state.write().await;
            held.release();
            tokio::time::sleep(Duration::from_millis(300)).await;
            Some(busy)
        } else {
            None
        };
        // The client's deadline passes. Give the server time to hear of it.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), call)
                .await
                .is_err()
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        match busy {
            Some(busy) => drop(busy),
            None => held.release(),
        }
        // Wait for whatever is still making the change.
        let store = state.read().await.sidecar.clone().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(store.writer().await);

        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("reject"), "{saved}");
        assert_eq!(
            state.read().await.stored_policies().len(),
            1,
            "saved but not in force (state busy: {state_is_busy})"
        );
    }
}

/// A real server with the origination service, and the library's client.
async fn originations_over_tcp() -> ironbgp_client::IronbgpClient {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(
                proto::origination_service_server::OriginationServiceServer::new(
                    OriginationServiceImpl::new(state()),
                ),
            )
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    ironbgp_client::IronbgpClient::connect(format!("http://{address}")).unwrap()
}

/// `count` standard communities, each five bytes on the gRPC wire.
fn communities(count: u32) -> Vec<u32> {
    (0..count).map(|i| 0xFDE8_0000 + i).collect()
}

fn with_communities(prefix: String, count: u32) -> ironbgp_client::types::OriginateRouteParams {
    ironbgp_client::types::OriginateRouteParams {
        next_hop: if prefix.contains(':') {
            String::new()
        } else {
            "192.0.2.1".into()
        },
        prefix,
        origin: ironbgp_client::types::Origin::Igp,
        communities: communities(count),
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: Default::default(),
    }
}

/// A page is bounded by its encoded size, not only by its route count, so
/// large attribute sets can still be read.
#[tokio::test]
async fn an_inventory_with_large_attribute_sets_can_be_read() {
    let mut client = originations_over_tcp().await;
    let v4 = (0..2000_u32).map(|i| format!("10.{}.{}.0/24", i / 256, i % 256));
    let v6 = (1..=500_u32).map(|i| format!("2001:db8:{i:x}::/48"));
    let wanted: Vec<_> = v4.chain(v6).collect();
    for batch in wanted.chunks(100) {
        let routes = batch.iter().map(|p| with_communities(p.clone(), 600));
        client.originate_routes(routes.collect()).await.unwrap();
    }

    let listed = client.originated_routes().await.unwrap().routes;

    assert_eq!(listed.len(), wanted.len());
    for (route, prefix) in listed.iter().zip(&wanted) {
        assert_eq!(&route.prefix, prefix);
        assert_eq!(route.communities, communities(600), "{prefix}");
    }
}

/// Pages of at most the daemon's budget, whatever page size is asked for; a
/// route larger than the budget travels alone. Both families, and the boundary
/// between them.
#[tokio::test]
async fn pages_end_at_the_byte_budget_and_still_make_progress() {
    use prost::Message as _;

    let service = OriginationServiceImpl::new(state());
    // (prefix, communities): about 1 MB, small, over the budget, small, in
    // each family.
    let routes: [(&str, u32); 9] = [
        ("10.0.0.0/24", 200_000),
        ("10.0.1.0/24", 200_000),
        ("10.0.2.0/24", 200_000),
        ("10.0.3.0/24", 700_000),
        ("10.0.4.0/24", 1),
        ("2001:db8:0::/48", 1),
        ("2001:db8:1::/48", 700_000),
        ("2001:db8:2::/48", 700_000),
        ("2001:db8:3::/48", 1),
    ];
    for (prefix, count) in routes {
        let next_hop = if prefix.contains(':') {
            "::"
        } else {
            "192.0.2.1"
        };
        service
            .originate_route(Request::new(OriginateRouteRequest {
                prefix: prefix.into(),
                next_hop: next_hop.into(),
                communities: communities(count),
                ..Default::default()
            }))
            .await
            .unwrap();
    }

    let mut pages = Vec::new();
    let mut page_token = String::new();
    loop {
        let page = service
            .list_originated_routes(Request::new(ListOriginatedRoutesRequest {
                page_size: u32::MAX,
                page_token,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(
            page.routes.len() == 1 || page.encoded_len() < 4 << 20,
            "{} routes in {} bytes",
            page.routes.len(),
            page.encoded_len()
        );
        pages.push(
            page.routes
                .iter()
                .map(|r| r.prefix.clone())
                .collect::<Vec<_>>(),
        );
        if page.next_page_token.is_empty() {
            break;
        }
        page_token = page.next_page_token;
    }

    let expected: [&[&str]; 6] = [
        &["10.0.0.0/24", "10.0.1.0/24", "10.0.2.0/24"],
        &["10.0.3.0/24"],
        &["10.0.4.0/24", "2001:db8::/48"],
        &["2001:db8:1::/48"],
        &["2001:db8:2::/48"],
        &["2001:db8:3::/48"],
    ];
    assert_eq!(pages, expected);
}

/// A route accepted close to the daemon's 4 MiB request limit lists as a little
/// more than that request, past the 4 MiB a gRPC client takes by default.
#[tokio::test]
async fn the_largest_route_the_daemon_accepts_can_be_read_back() {
    // Fills all but a few bytes of one request.
    const MOST: u32 = 838_850;
    for prefix in ["192.0.2.0/24", "2001:db8::/48"] {
        let mut client = originations_over_tcp().await;
        client
            .originate_routes(vec![with_communities(prefix.into(), MOST)])
            .await
            .unwrap();

        let listed = client.originated_routes().await.unwrap().routes;

        assert_eq!(listed.len(), 1, "{prefix}");
        assert_eq!(listed[0].communities.len(), MOST as usize, "{prefix}");
    }
}
