//! Every mutating RPC says what a restart does to its change (the matrix in
//! `PERSISTENCE.md`), and `ListOriginatedRoutes` identifies the process.

use std::collections::HashMap;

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
async fn policy_changes_are_ephemeral() {
    let policy = PolicyServiceImpl { state: state() };
    let import = policy
        .set_import_default(Request::new(SetImportDefaultRequest {
            peer_address: DYNAMIC.into(),
            action: PolicyAction::Accept as i32,
        }))
        .await
        .unwrap();
    assert_eq!(
        import.into_inner().persistence(),
        proto::Persistence::Ephemeral
    );
    let export = policy
        .set_export_default(Request::new(SetExportDefaultRequest {
            peer_address: DYNAMIC.into(),
            action: PolicyAction::Accept as i32,
        }))
        .await
        .unwrap();
    assert_eq!(
        export.into_inner().persistence(),
        proto::Persistence::Ephemeral
    );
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
        .list_originated_routes(Request::new(ListOriginatedRoutesRequest {}))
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
