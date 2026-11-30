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
    let (cmd_tx, _cmd_rx) = mpsc::channel(8);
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
    let service = OriginationServiceImpl { state };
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
        }))
        .await
        .unwrap();
    assert_eq!(one.into_inner().persistence(), ephemeral);
    let many = service
        .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
            prefixes: vec!["198.51.100.0/24".into()],
        }))
        .await
        .unwrap();
    assert_eq!(many.into_inner().persistence(), ephemeral);
}

/// The inventory a controller compares against (issue #120): both families,
/// the route as originated with every attribute a request can set, whatever
/// won best-path, a page at a time.
#[tokio::test]
async fn the_inventory_returns_originated_routes_faithfully_in_pages() {
    let state = state();
    let service = OriginationServiceImpl {
        state: Arc::clone(&state),
    };
    let request = |prefix: &str| OriginateRouteRequest {
        prefix: prefix.into(),
        next_hop: "192.0.2.1".into(),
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
        }))
        .await
        .unwrap();
    // A peer's route for the same prefix that wins best-path: more preferred
    // than the originated one.
    {
        let mut s = state.write().await;
        let learned = pathvector_rib::RouteBuilder::new(
            "198.51.100.0/24".parse().unwrap(),
            pathvector_types::Origin::Igp,
            pathvector_types::AsPath::new(),
        )
        .next_hop(pathvector_types::NextHop::V4("10.9.9.9".parse().unwrap()))
        .local_pref(pathvector_types::LocalPref::new(1000))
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
        let next_hop = if route.prefix.contains(':') {
            ""
        } else {
            "192.0.2.1"
        };
        assert_eq!(route.next_hop, next_hop, "{}", route.prefix);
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

/// The same through a real server: a client that gives up resets its stream,
/// which drops the handler where it stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_gives_up_does_not_split_disk_from_running_policy() {
    use pathvector_client::{DaemonClient as _, PathvectorClient};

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
        let mut client = PathvectorClient::connect(format!("http://{address}")).unwrap();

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
