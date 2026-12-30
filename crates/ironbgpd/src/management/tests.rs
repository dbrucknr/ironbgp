//! Issue #232: the management server as the daemon runs it, called over real
//! sockets.
//!
//! A denied call must not only return an error but leave routing alone, so
//! each negative test makes every mutating call and then compares everything
//! those calls could have touched: the daemon state, and the three channels a
//! mutation leaves by (peer commands, session commands and UPDATEs).
//! `permitted_mutations_are_visible` shows that comparison does see each of
//! them.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use ironbgp_client::{
    ClientTls, DaemonClient, IronbgpClient,
    error::ClientError,
    test_pki::{Issued, TestCa},
    types::{AddPeerParams, Origin as ClientOrigin, OriginateRouteParams, PolicyDirection},
};
use ironbgp_policy::DefaultAction;
use ironbgp_session::{
    message::{PathAttribute, UpdateMessage},
    transport::SessionCommand,
};
use ironbgp_types::{AsPath, Asn, NextHop, Origin, PeerType};
use tokio::sync::{RwLock, mpsc};
use tonic::Code;

mod limits;

use super::{ManagementError, ManagementListener, request_limits::Lane};
use crate::{DaemonState, config, daemon::DaemonCommand, grpc, persistence::DynamicPeerStore};

const PEER: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const PEER_ADDRESS: &str = "10.0.0.2";
/// Originated before the server starts, so a denied withdrawal has a target.
const ORIGINATED: &str = "203.0.113.0/24";
/// Announced by the peer, so a denied import-policy change has a target.
const LEARNED: &str = "198.51.100.0/24";

// ── Certificates and configuration ──────────────────────────────────────────

struct Pki {
    dir: tempfile::TempDir,
    ca: TestCa,
    operator: Issued,
    viewer: Issued,
}

impl Pki {
    fn new() -> Self {
        let ca = TestCa::new("management test CA");
        let server = ca.server(&["127.0.0.1"]);
        let operator = ca.client("operator.example");
        let viewer = ca.client("viewer.example");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ca.pem"), ca.certificate()).unwrap();
        std::fs::write(dir.path().join("server.pem"), &server.certificate).unwrap();
        std::fs::write(dir.path().join("server.key"), &server.private_key).unwrap();
        Self {
            dir,
            ca,
            operator,
            viewer,
        }
    }

    fn dir(&self) -> &Path {
        self.dir.path()
    }

    fn client_tls(&self, identity: &Issued) -> ClientTls {
        ClientTls::from_pem(
            self.ca.certificate(),
            identity.certificate.clone(),
            identity.private_key.clone(),
        )
    }
}

const TLS_TABLE: &str = r#"
[tls]
certificate   = "server.pem"
private_key   = "server.key"
client_ca     = "ca.pem"
read_clients  = ["dns:viewer.example"]
write_clients = ["dns:operator.example", "uri:spiffe://example/controller"]
"#;

fn management(toml: &str) -> config::ManagementConfig {
    toml::from_str(toml).expect("management table parses")
}

fn load(toml: &str, base: &Path) -> Result<ManagementListener, ManagementError> {
    ManagementListener::load(&management(toml), 50051, base)
}

fn load_error(toml: &str, base: &Path) -> ManagementError {
    match load(toml, base) {
        Ok(_) => panic!("accepted:\n{toml}"),
        Err(e) => e,
    }
}

/// A listener on a free port of loopback.
fn bind() -> tokio::net::TcpListener {
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    tokio::net::TcpListener::from_std(socket).unwrap()
}

// ── A daemon with something to mutate ───────────────────────────────────────

struct Daemon {
    url: String,
    state: Arc<RwLock<DaemonState>>,
    commands: mpsc::UnboundedReceiver<DaemonCommand>,
    /// Orders a look at `commands` behind what the RPCs have sent.
    processor: mpsc::Sender<DaemonCommand>,
    session_commands: mpsc::Receiver<SessionCommand>,
    updates: mpsc::Receiver<UpdateMessage>,
    /// Holds the sidecar, so that policy changes are stored (#237).
    _saved: tempfile::TempDir,
}

/// Everything a mutating RPC could change in [`DaemonState`].
#[derive(Debug, PartialEq, Eq)]
struct Routing {
    configured_peers: Vec<IpAddr>,
    originated: Vec<String>,
    loc_rib: Vec<String>,
    import_default: String,
    export_default: String,
    stored: Vec<String>,
}

/// What left the daemon core since the last look.
#[derive(Debug, Default, PartialEq, Eq)]
struct Emitted {
    peer_commands: usize,
    session_commands: usize,
    updates: usize,
}

fn drain<T>(receiver: &mut mpsc::Receiver<T>) -> usize {
    std::iter::from_fn(|| receiver.try_recv().ok()).count()
}

impl Daemon {
    /// A daemon with one established eBGP peer that imports everything and
    /// exports nothing, one learned route and one originated route, serving
    /// the management API as `management` configures it.
    fn start(management: &str, base: &Path) -> Self {
        let cfg: config::Config = toml::from_str(&format!(
            r#"
[daemon]
local_as = 65001
bgp_id   = "10.0.0.1"

[[peers]]
address        = "{PEER_ADDRESS}"
remote_as      = 65002
import_default = "accept"
export_default = "reject"
"#
        ))
        .unwrap();
        let (update_tx, mut updates) = mpsc::channel(64);
        let (stop_tx, mut session_commands) = mpsc::channel(64);
        let mut state = DaemonState::new(
            cfg.daemon.local_as,
            cfg.daemon.bgp_id,
            None,
            None,
            None,
            &cfg.peers,
            HashMap::from([(IpAddr::V4(PEER), update_tx)]),
            vec![],
        );
        state.on_established(
            IpAddr::V4(PEER),
            PEER,
            PeerType::External,
            65002,
            90,
            &[],
            None,
        );
        state.route_refresh_peers.insert(IpAddr::V4(PEER));
        state.on_route_update(
            IpAddr::V4(PEER),
            UpdateMessage {
                withdrawn: vec![],
                attributes: vec![
                    PathAttribute::Origin(Origin::Igp),
                    PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                    PathAttribute::NextHop(PEER),
                ],
                announced: vec![LEARNED.parse().unwrap()],
            },
        );
        state.originate_route(
            ironbgp_rib::RouteBuilder::new(
                ORIGINATED.parse().unwrap(),
                Origin::Igp,
                AsPath::from_sequence(vec![]),
            )
            .next_hop(NextHop::V4(cfg.daemon.bgp_id))
            .peer_type(PeerType::Local)
            .build(),
        );
        let saved = tempfile::tempdir().unwrap();
        state.sidecar = Some(DynamicPeerStore::beside_config(
            &saved.path().join("config.toml"),
        ));
        let state = Arc::new(RwLock::new(state));

        let listener = load(management, base).expect("management config loads");
        let incoming = bind();
        let address = incoming.local_addr().unwrap();
        let scheme = if listener.tls.is_some() {
            "https"
        } else {
            "http"
        };
        let (cmd_tx, commands) = crate::daemon::accepting_processor();
        let processor = cmd_tx.clone();
        let stop_senders = Arc::new(Mutex::new(HashMap::from([(IpAddr::V4(PEER), stop_tx)])));
        tokio::spawn(grpc::serve_on(
            incoming,
            Arc::clone(&state),
            listener,
            cmd_tx,
            stop_senders,
        ));

        // Setup's own traffic is not part of any comparison.
        drain(&mut updates);
        drain(&mut session_commands);
        Self {
            url: format!("{scheme}://{address}"),
            state,
            commands,
            processor,
            session_commands,
            updates,
            _saved: saved,
        }
    }

    fn mutual_tls(pki: &Pki) -> Self {
        Self::start(TLS_TABLE, pki.dir())
    }

    async fn routing(&self) -> Routing {
        let state = self.state.read().await;
        let mut configured_peers: Vec<IpAddr> = state.rib.peer_remote_as.keys().copied().collect();
        configured_peers.sort();
        let mut originated: Vec<String> = state
            .rib
            .originated_routes
            .iter()
            .map(ToString::to_string)
            .collect();
        originated.sort();
        let mut loc_rib: Vec<String> = state
            .rib
            .loc_rib
            .best_routes()
            .map(|(nlri, _)| nlri.to_string())
            .collect();
        loc_rib.sort();
        let default = |action: DefaultAction| format!("{action:?}");
        Routing {
            configured_peers,
            originated,
            loc_rib,
            import_default: default(state.import_policies[&IpAddr::V4(PEER)].default_action()),
            export_default: default(state.export_policies[&IpAddr::V4(PEER)].default_action()),
            stored: state
                .stored_policies()
                .iter()
                .map(|view| format!("{:?}", view.stored))
                .collect(),
        }
    }

    async fn emitted(&mut self) -> Emitted {
        let (reply, reached) = tokio::sync::oneshot::channel();
        self.processor
            .send(DaemonCommand::Quiesce(reply))
            .await
            .unwrap();
        reached.await.unwrap();
        Emitted {
            peer_commands: std::iter::from_fn(|| self.commands.try_recv().ok()).count(),
            session_commands: drain(&mut self.session_commands),
            updates: drain(&mut self.updates),
        }
    }
}

// ── Calls ───────────────────────────────────────────────────────────────────

fn route(prefix: &str) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: "10.0.0.1".to_owned(),
        origin: ClientOrigin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: Default::default(),
    }
}

type Outcomes = Vec<(&'static str, Result<(), ClientError>)>;

/// Every mutating RPC, each with arguments that would change something.
async fn every_mutation(client: &mut IronbgpClient) -> Outcomes {
    vec![
        (
            "OriginateRoute",
            client
                .originate_route(route("192.0.2.0/24"))
                .await
                .map(drop),
        ),
        (
            "OriginateRoutes",
            client
                .originate_routes(vec![route("192.0.2.128/25")])
                .await
                .map(drop),
        ),
        (
            "OriginateUrgentRoutes",
            client
                .originate_urgent_routes(vec![route("192.0.2.64/26")])
                .await
                .map(drop),
        ),
        (
            "WithdrawUrgentRoutes",
            client
                .withdraw_urgent_routes(vec!["192.0.2.64/26".to_owned()])
                .await
                .map(drop),
        ),
        (
            "SetImportDefault",
            client.set_import_default(PEER_ADDRESS, false).await,
        ),
        (
            "ClearStoredPolicy",
            client
                .clear_stored_policy(IpAddr::V4(PEER), PolicyDirection::Import)
                .await,
        ),
        (
            "SetImportDefault again",
            client.set_import_default(PEER_ADDRESS, false).await,
        ),
        (
            "SetExportDefault",
            client.set_export_default(PEER_ADDRESS, true).await,
        ),
        (
            "SoftReset",
            client.soft_reset(IpAddr::V4(PEER), "ipv4").await,
        ),
        ("StartPeer", client.start_peer(IpAddr::V4(PEER)).await),
        (
            "AddPeer",
            DaemonClient::add_peer(
                client,
                AddPeerParams::new("10.0.0.9".parse().unwrap(), 65009),
            )
            .await
            .map(drop),
        ),
        ("RemovePeer", client.remove_peer(IpAddr::V4(PEER)).await),
        // The batch first: the single withdrawal then repeats it harmlessly.
        (
            "WithdrawOriginatedRoutes",
            client
                .withdraw_originated_routes(vec![ORIGINATED.to_owned()])
                .await
                .map(drop),
        ),
        (
            "WithdrawOriginatedRoute",
            client.withdraw_originated_route(ORIGINATED).await,
        ),
    ]
}

/// A read-only call of every kind, streams included.
async fn every_read(client: &mut IronbgpClient) -> Outcomes {
    vec![
        ("ListPeers", client.list_peers().await.map(drop)),
        ("GetPeer", client.get_peer(IpAddr::V4(PEER)).await.map(drop)),
        ("ListRoutes", client.list_routes(None).await.map(drop)),
        (
            "GetBestRoute",
            client.get_best_route(LEARNED).await.map(drop),
        ),
        (
            "ListCandidates",
            client.list_candidates(LEARNED).await.map(drop),
        ),
        (
            "ListOriginatedRoutes",
            client.list_originated_routes().await.map(drop),
        ),
        ("GetRpkiStatus", client.get_rpki_status().await.map(drop)),
        (
            "ListStoredPolicies",
            client.list_stored_policies().await.map(drop),
        ),
        ("WatchPeers", client.watch_peers().await.map(drop)),
        ("WatchRoutes", client.watch_routes(None).await.map(drop)),
    ]
}

fn code(result: &Result<(), ClientError>) -> Option<Code> {
    match result {
        Err(ClientError::Rpc(status)) => Some(status.code()),
        _ => None,
    }
}

fn assert_all_denied(outcomes: &Outcomes, expected: Code) {
    for (method, result) in outcomes {
        assert_eq!(code(result), Some(expected), "{method}: {result:?}");
    }
}

/// For callers TLS turns away: the server never reads a request, so there is
/// no status of ours to check.
fn assert_all_fail(outcomes: &Outcomes) {
    for (method, result) in outcomes {
        assert!(result.is_err(), "{method} succeeded");
    }
}

fn assert_all_succeed(outcomes: &Outcomes) {
    for (method, result) in outcomes {
        assert!(result.is_ok(), "{method}: {result:?}");
    }
}

/// Makes every mutating call as `client`; the daemon must be left untouched.
async fn assert_leaves_routing_alone(
    daemon: &mut Daemon,
    mut client: IronbgpClient,
    check: fn(&Outcomes),
) {
    let before = daemon.routing().await;
    let outcomes = tokio::time::timeout(Duration::from_secs(60), every_mutation(&mut client))
        .await
        .expect("calls return");
    check(&outcomes);
    assert_eq!(daemon.routing().await, before, "routing state changed");
    assert_eq!(
        daemon.emitted().await,
        Emitted::default(),
        "something left the daemon core"
    );
}

// ── Negative cases ──────────────────────────────────────────────────────────

#[tokio::test]
async fn permitted_mutations_are_visible() {
    let pki = Pki::new();
    let mut daemon = Daemon::mutual_tls(&pki);
    let mut client =
        IronbgpClient::connect_tls(daemon.url.clone(), &pki.client_tls(&pki.operator)).unwrap();
    let before = daemon.routing().await;
    assert_eq!(before.originated, [ORIGINATED]);
    assert_eq!(before.loc_rib, [LEARNED, ORIGINATED]);

    assert_all_succeed(&every_mutation(&mut client).await);

    let after = daemon.routing().await;
    assert_eq!(after.originated, ["192.0.2.0/24", "192.0.2.128/25"]);
    assert_eq!(after.loc_rib, ["192.0.2.0/24", "192.0.2.128/25"]);
    assert_eq!(after.import_default, "Reject");
    assert_eq!(after.export_default, "Accept");
    let emitted = daemon.emitted().await;
    // AddPeer and RemovePeer.
    assert_eq!(emitted.peer_commands, 2);
    // SoftReset and StartPeer.
    assert_eq!(emitted.session_commands, 2);
    assert!(emitted.updates > 0, "export accept advertises routes");
}

#[tokio::test]
async fn a_read_only_client_can_read_and_cannot_mutate() {
    let pki = Pki::new();
    let mut daemon = Daemon::mutual_tls(&pki);
    let tls = pki.client_tls(&pki.viewer);
    let mut client = IronbgpClient::connect_tls(daemon.url.clone(), &tls).unwrap();

    assert_all_succeed(&every_read(&mut client).await);
    assert_leaves_routing_alone(&mut daemon, client, |outcomes| {
        assert_all_denied(outcomes, Code::PermissionDenied);
    })
    .await;
}

/// #232 with #237: forgetting a stored restriction widens what the daemon
/// accepts, so it takes write access; looking at it does not.
#[tokio::test]
async fn a_read_only_client_cannot_clear_a_stored_policy() {
    let pki = Pki::new();
    let mut daemon = Daemon::mutual_tls(&pki);
    let connect = |identity: &Issued| {
        IronbgpClient::connect_tls(daemon.url.clone(), &pki.client_tls(identity)).unwrap()
    };
    let (mut operator, mut viewer) = (connect(&pki.operator), connect(&pki.viewer));
    operator
        .set_import_default(PEER_ADDRESS, false)
        .await
        .unwrap();
    let restricted = daemon.routing().await;
    assert_eq!(restricted.import_default, "Reject");
    assert_eq!(restricted.stored.len(), 1, "{restricted:?}");
    daemon.emitted().await;

    assert_eq!(viewer.list_stored_policies().await.unwrap().len(), 1);
    let denied = viewer
        .clear_stored_policy(IpAddr::V4(PEER), PolicyDirection::Import)
        .await;
    assert_eq!(code(&denied), Some(Code::PermissionDenied), "{denied:?}");
    assert_eq!(daemon.routing().await, restricted, "state changed");
    assert_eq!(daemon.emitted().await, Emitted::default());

    // The same call changes both when it is allowed.
    operator
        .clear_stored_policy(IpAddr::V4(PEER), PolicyDirection::Import)
        .await
        .unwrap();
    let cleared = daemon.routing().await;
    assert_eq!(cleared.import_default, "Accept");
    assert!(cleared.stored.is_empty(), "{cleared:?}");
}

#[tokio::test]
async fn a_certificate_with_no_listed_name_gets_nothing() {
    let pki = Pki::new();
    let mut daemon = Daemon::mutual_tls(&pki);
    // Signed by the right CA. The second has the operator's name only as a
    // Common Name, which is not an identity.
    for stranger in [
        pki.ca.client("stranger.example"),
        pki.ca.client_with_common_name_only("operator.example"),
        pki.ca.client_uri("spiffe://example/other"),
    ] {
        let tls = pki.client_tls(&stranger);
        let mut client = IronbgpClient::connect_tls(daemon.url.clone(), &tls).unwrap();
        assert_all_denied(&every_read(&mut client).await, Code::PermissionDenied);
        assert_leaves_routing_alone(&mut daemon, client, |outcomes| {
            assert_all_denied(outcomes, Code::PermissionDenied);
        })
        .await;
    }
}

#[tokio::test]
async fn a_uri_identity_is_authorized() {
    let pki = Pki::new();
    let daemon = Daemon::mutual_tls(&pki);
    let controller = pki.ca.client_uri("spiffe://example/controller");
    let mut client =
        IronbgpClient::connect_tls(daemon.url.clone(), &pki.client_tls(&controller)).unwrap();
    client.originate_route(route("192.0.2.0/24")).await.unwrap();
}

#[tokio::test]
async fn a_certificate_from_another_ca_cannot_mutate() {
    let pki = Pki::new();
    let mut daemon = Daemon::mutual_tls(&pki);
    // Carries the operator's name, signed by a CA the daemon does not trust.
    let forged = TestCa::new("another CA").client("operator.example");
    let mut client =
        IronbgpClient::connect_tls(daemon.url.clone(), &pki.client_tls(&forged)).unwrap();
    assert_all_fail(&every_read(&mut client).await);
    assert_leaves_routing_alone(&mut daemon, client, assert_all_fail).await;
}

/// A channel that trusts the daemon and presents `identity`, or no
/// certificate. `ClientTls` cannot express the latter.
fn channel(url: &str, pki: &Pki, identity: Option<&Issued>) -> tonic::transport::Channel {
    let mut tls = tonic::transport::ClientTlsConfig::new().ca_certificate(
        tonic::transport::Certificate::from_pem(pki.ca.certificate()),
    );
    if let Some(identity) = identity {
        tls = tls.identity(tonic::transport::Identity::from_pem(
            &identity.certificate,
            &identity.private_key,
        ));
    }
    tonic::transport::Channel::from_shared(url.to_owned())
        .unwrap()
        .tls_config(tls)
        .unwrap()
        .connect_lazy()
}

/// One unary call, discarding the response.
async fn raw_call<M>(
    channel: tonic::transport::Channel,
    path: &'static str,
    message: M,
) -> Result<(), tonic::Status>
where
    M: prost::Message + 'static,
{
    let mut client = tonic::client::Grpc::new(channel);
    client
        .ready()
        .await
        .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
    client
        .unary::<M, (), _>(
            tonic::Request::new(message),
            http::uri::PathAndQuery::from_static(path),
            tonic_prost::ProstCodec::default(),
        )
        .await
        .map(drop)
}

/// Every mutating RPC over a bare channel, with arguments that would change
/// something. Returns each path with what came back.
async fn every_raw_mutation(
    channel: &tonic::transport::Channel,
) -> Vec<(&'static str, Result<(), tonic::Status>)> {
    use crate::proto::{
        AddPeerRequest, ClearStoredPolicyRequest, CompleteReplayRequest, OriginateRouteRequest,
        OriginateRoutesRequest, PolicyAction, PolicyDirection, RemovePeerRequest,
        SetExportDefaultRequest, SetImportDefaultRequest, SoftResetRequest, StartPeerRequest,
        WithdrawOriginatedRouteRequest, WithdrawOriginatedRoutesRequest,
    };

    let originate = |prefix: &str| OriginateRouteRequest {
        prefix: prefix.into(),
        next_hop: "10.0.0.1".into(),
        ..Default::default()
    };
    let mut outcomes = Vec::new();
    macro_rules! call {
        ($path:literal, $message:expr) => {
            outcomes.push(($path, raw_call(channel.clone(), $path, $message).await));
        };
    }
    call!(
        "/ironbgp.v1.OriginationService/OriginateRoute",
        originate("192.0.2.0/24")
    );
    call!(
        "/ironbgp.v1.OriginationService/OriginateRoutes",
        OriginateRoutesRequest {
            routes: vec![originate("192.0.2.128/25")],
            expect_daemon_instance_id: None
        }
    );
    call!(
        "/ironbgp.v1.OriginationService/OriginateUrgentRoutes",
        OriginateRoutesRequest {
            routes: vec![originate("192.0.2.64/26")],
            expect_daemon_instance_id: None
        }
    );
    call!(
        "/ironbgp.v1.OriginationService/WithdrawUrgentRoutes",
        WithdrawOriginatedRoutesRequest {
            prefixes: vec!["192.0.2.64/26".into()],
            expect_daemon_instance_id: None
        }
    );
    call!(
        "/ironbgp.v1.PolicyService/SetImportDefault",
        SetImportDefaultRequest {
            peer_address: PEER_ADDRESS.into(),
            action: PolicyAction::Reject as i32,
        }
    );
    call!(
        "/ironbgp.v1.PolicyService/SetExportDefault",
        SetExportDefaultRequest {
            peer_address: PEER_ADDRESS.into(),
            action: PolicyAction::Accept as i32,
        }
    );
    call!(
        "/ironbgp.v1.PolicyService/ClearStoredPolicy",
        ClearStoredPolicyRequest {
            peer_address: PEER_ADDRESS.into(),
            direction: PolicyDirection::Import as i32,
        }
    );
    call!(
        "/ironbgp.v1.PeerService/SoftReset",
        SoftResetRequest {
            address: PEER_ADDRESS.into(),
            afi_safi: "ipv4".into(),
        }
    );
    call!(
        "/ironbgp.v1.PeerService/StartPeer",
        StartPeerRequest {
            address: PEER_ADDRESS.into(),
        }
    );
    // Not this process's ID: a caller let through is told so, and nothing
    // else in this harness has to answer.
    call!(
        "/ironbgp.v1.PeerService/CompleteReplay",
        CompleteReplayRequest {
            daemon_instance_id: "another process".into(),
        }
    );
    call!(
        "/ironbgp.v1.PeerService/AddPeer",
        AddPeerRequest {
            address: "10.0.0.9".into(),
            remote_as: 65009,
            ..Default::default()
        }
    );
    call!(
        "/ironbgp.v1.PeerService/RemovePeer",
        RemovePeerRequest {
            address: PEER_ADDRESS.into(),
        }
    );
    call!(
        "/ironbgp.v1.OriginationService/WithdrawOriginatedRoutes",
        WithdrawOriginatedRoutesRequest {
            prefixes: vec![ORIGINATED.into()],
            expect_daemon_instance_id: None
        }
    );
    call!(
        "/ironbgp.v1.OriginationService/WithdrawOriginatedRoute",
        WithdrawOriginatedRouteRequest {
            prefix: ORIGINATED.into(),
            expect_daemon_instance_id: None
        }
    );
    outcomes
}

#[tokio::test]
async fn a_client_without_a_certificate_cannot_mutate() {
    let pki = Pki::new();
    let mut daemon = Daemon::mutual_tls(&pki);

    let before = daemon.routing().await;
    let outcomes = every_raw_mutation(&channel(&daemon.url, &pki, None)).await;
    for (path, result) in &outcomes {
        assert!(
            result.is_err(),
            "{path} answered a client with no certificate"
        );
    }
    assert_eq!(daemon.routing().await, before);
    assert_eq!(daemon.emitted().await, Emitted::default());

    // The same calls with a certificate do change things, so what stopped
    // them above was the missing certificate.
    for (path, result) in every_raw_mutation(&channel(&daemon.url, &pki, Some(&pki.operator))).await
    {
        if path.ends_with("/CompleteReplay") {
            let code = result.map_err(|status| status.code());
            assert_eq!(code, Err(Code::FailedPrecondition), "{path}");
            continue;
        }
        assert!(result.is_ok(), "{path}: {result:?}");
    }
    assert_ne!(daemon.routing().await, before);
    assert_eq!(daemon.emitted().await.peer_commands, 2);

    // Every write RPC in the table is among the calls above.
    let mut called: Vec<&str> = outcomes.iter().map(|&(path, _)| path).collect();
    called.sort_unstable();
    let mut writes: Vec<&str> = super::access::RPC_ACCESS
        .iter()
        .filter(|(_, access)| *access == super::access::RpcAccess::Write)
        .map(|&(path, _)| path)
        .collect();
    writes.sort_unstable();
    assert_eq!(called, writes);
}

/// Plaintext against the TLS listener.
#[tokio::test]
async fn a_plaintext_client_cannot_mutate_a_tls_daemon() {
    let pki = Pki::new();
    let mut daemon = Daemon::mutual_tls(&pki);
    let plaintext = IronbgpClient::connect(daemon.url.replacen("https", "http", 1)).unwrap();
    assert_leaves_routing_alone(&mut daemon, plaintext, assert_all_fail).await;
}

/// The gate fails closed: a method that is not classified needs write access.
#[tokio::test]
async fn an_unclassified_method_is_refused_to_a_read_only_client() {
    let pki = Pki::new();
    let daemon = Daemon::mutual_tls(&pki);
    let status = raw_call(
        channel(&daemon.url, &pki, Some(&pki.viewer)),
        "/ironbgp.v1.PeerService/NotYetWritten",
        (),
    )
    .await
    .unwrap_err();
    assert_eq!(status.code(), Code::PermissionDenied, "{status:?}");
}

/// The default listener stays as it was for a local operator.
#[tokio::test]
async fn plaintext_on_loopback_keeps_working() {
    let mut daemon = Daemon::start("", Path::new("."));
    let mut client = IronbgpClient::connect(daemon.url.clone()).unwrap();
    assert_all_succeed(&every_read(&mut client).await);
    assert_all_succeed(&every_mutation(&mut client).await);
    assert_eq!(daemon.emitted().await.peer_commands, 2);
}

/// Issue #532: a session that takes no commands does not use up the places of
/// other changes. With its queue full, more refreshes at once than those
/// places are each refused, `ABORTED` (which, by the API's contract, means
/// that nothing was applied and the call can be repeated), and a change to
/// something else is served. None of the refused ones reaches the session
/// later, and once it takes commands again a refresh is accepted.
#[tokio::test]
async fn refreshes_for_a_stuck_session_are_refused_and_hold_up_nothing() {
    let mut daemon = Daemon::start("", Path::new("."));
    let client = IronbgpClient::connect(daemon.url.clone()).unwrap();
    let peer = IpAddr::V4(PEER);
    let room = daemon.session_commands.capacity();
    let mut filling = client.clone();
    for _ in 0..room {
        filling.soft_reset(peer, "ipv4").await.unwrap();
    }

    let calls: Vec<_> = (0..Lane::OtherWrite.places() * 2)
        .map(|_| {
            let mut client = client.clone();
            tokio::spawn(async move { client.soft_reset(peer, "ipv4").await })
        })
        .collect();
    // While they are all under way, or answered.
    let mut other = client.clone();
    let mut refused_for_the_queue = 0;
    let served = async {
        for call in calls {
            let ClientError::Rpc(status) = call.await.unwrap().unwrap_err() else {
                panic!("not refused by the daemon");
            };
            assert_eq!(status.code(), Code::Aborted, "{status:?}");
            // The rest found every place taken for a moment.
            refused_for_the_queue += usize::from(status.message().contains("queue is full"));
        }
        other.remove_peer(peer).await
    };
    tokio::time::timeout(Duration::from_secs(20), served)
        .await
        .expect("calls for the stuck session hold up others")
        .expect("another change is served");
    assert!(refused_for_the_queue > 0);

    assert_eq!(daemon.emitted().await.session_commands, room);
    filling.soft_reset(peer, "ipv4").await.unwrap();
    assert_eq!(daemon.emitted().await.session_commands, 1);
}

/// The served daemon lists the features a client checks for, so a current
/// client sends it EXACT originations and PRESERVE or prefix-limited peers
/// instead of refusing them as it does for an older daemon. Read-only access is enough to ask.
#[tokio::test]
async fn the_daemon_lists_the_features_the_client_checks_for() {
    let pki = Pki::new();
    let mut daemon = Daemon::mutual_tls(&pki);
    let mut client =
        IronbgpClient::connect_tls(daemon.url.clone(), &pki.client_tls(&pki.operator)).unwrap();

    let exact = OriginateRouteParams {
        next_hop_requirement: ironbgp_client::types::NextHopRequirement::Exact,
        ..route("192.0.2.0/24")
    };
    client.originate_route(exact.clone()).await.expect("EXACT");
    client
        .originate_routes(vec![exact])
        .await
        .expect("batch EXACT");
    DaemonClient::add_peer(
        &mut client,
        AddPeerParams {
            originated_next_hop_v4: ironbgp_client::types::OriginatedNextHop::Preserve,
            originated_next_hop_v6: ironbgp_client::types::OriginatedNextHop::Preserve,
            // Refused by the client unless FEATURE_PEER_MAX_PREFIXES is listed.
            max_prefixes_v4: Some(1_000),
            // And this one unless FEATURE_PEER_SETTINGS is.
            hold_time: Some(30),
            ..AddPeerParams::new("10.0.0.9".parse().unwrap(), 65009)
        },
    )
    .await
    .expect("PRESERVE and a prefix limit");
    assert_eq!(
        daemon.emitted().await.peer_commands,
        1,
        "AddPeer reached the daemon"
    );

    // A viewer gets past the feature query and is stopped by the gate.
    let mut viewer =
        IronbgpClient::connect_tls(daemon.url.clone(), &pki.client_tls(&pki.viewer)).unwrap();
    let denied = viewer
        .originate_route(OriginateRouteParams {
            next_hop_requirement: ironbgp_client::types::NextHopRequirement::Exact,
            ..route("192.0.2.64/26")
        })
        .await
        .map(drop);
    assert_eq!(code(&denied), Some(Code::PermissionDenied), "{denied:?}");
}

// ── Reflection ──────────────────────────────────────────────────────────────

async fn reflection_code(url: &str) -> Code {
    let channel = tonic::transport::Channel::from_shared(url.to_owned())
        .unwrap()
        .connect_lazy();
    match raw_call(
        channel,
        "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
        (),
    )
    .await
    {
        Ok(()) => Code::Ok,
        Err(status) => status.code(),
    }
}

#[tokio::test]
async fn reflection_is_served_only_when_enabled() {
    let off = Daemon::start("", Path::new("."));
    assert_eq!(reflection_code(&off.url).await, Code::Unimplemented);

    let on = Daemon::start("reflection = true", Path::new("."));
    assert_ne!(reflection_code(&on.url).await, Code::Unimplemented);
}

// ── Startup validation ──────────────────────────────────────────────────────

#[test]
fn the_connection_cap_is_64_unless_set_and_never_0() {
    let cap = |toml: &str| load(toml, Path::new("")).unwrap().max_connections;
    assert_eq!(cap(""), 64);
    assert_eq!(
        usize::from(config::ManagementConfig::default().max_connections.get()),
        64
    );
    assert_eq!(cap("max_connections = 200"), 200);
    assert!(toml::from_str::<config::ManagementConfig>("max_connections = 0").is_err());
}

#[test]
fn the_default_is_plaintext_on_loopback_without_reflection() {
    let listener = load("", Path::new(".")).unwrap();
    assert_eq!(listener.address, "127.0.0.1:50051".parse().unwrap());
    assert!(listener.tls.is_none());
    assert!(!listener.reflection);
    assert!(!listener.is_exposed_without_authentication());

    // Omitting the whole table gives the same.
    let cfg: config::Config =
        toml::from_str("[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n").unwrap();
    let listener = ManagementListener::load(&cfg.daemon.management, 50051, Path::new(".")).unwrap();
    assert_eq!(listener.address, "127.0.0.1:50051".parse().unwrap());
}

#[test]
fn a_non_loopback_address_needs_tls_or_an_opt_in() {
    for address in [
        "0.0.0.0",
        "192.0.2.1",
        "::",
        "2001:db8::1",
        "::ffff:127.0.0.1",
    ] {
        let error = load_error(&format!("address = \"{address}\""), Path::new("."));
        assert!(
            matches!(error, ManagementError::Exposed(_)),
            "{address}: {error}"
        );

        let listener = load(
            &format!("address = \"{address}\"\nallow_insecure = true"),
            Path::new("."),
        )
        .unwrap();
        assert!(listener.is_exposed_without_authentication(), "{address}");
    }
    for address in ["127.0.0.2", "::1"] {
        assert!(load(&format!("address = \"{address}\""), Path::new(".")).is_ok());
    }

    let pki = Pki::new();
    let listener = load(&format!("address = \"0.0.0.0\"\n{TLS_TABLE}"), pki.dir()).unwrap();
    assert!(listener.tls.is_some());
    assert!(!listener.is_exposed_without_authentication());
}

#[test]
fn a_misspelled_key_is_refused() {
    for toml in [
        "adress = \"127.0.0.1\"",
        "[tsl]\ncertificate = \"server.pem\"",
        &TLS_TABLE.replace("write_clients", "write_client"),
        &TLS_TABLE.replace("dns:viewer.example", "viewer.example"),
    ] {
        assert!(
            toml::from_str::<config::ManagementConfig>(toml).is_err(),
            "accepted:\n{toml}"
        );
    }
}

#[test]
fn unusable_tls_settings_stop_startup() {
    let pki = Pki::new();
    let dir = pki.dir();
    let error = |toml: &str| load_error(toml, dir);

    assert!(matches!(
        error(&format!("allow_insecure = true\n{TLS_TABLE}")),
        ManagementError::InsecureWithTls
    ));
    assert!(matches!(
        error(&TLS_TABLE.replace("server.pem", "missing.pem")),
        ManagementError::Read(..)
    ));
    let no_clients =
        "[tls]\ncertificate=\"server.pem\"\nprivate_key=\"server.key\"\nclient_ca=\"ca.pem\"";
    assert!(matches!(error(no_clients), ManagementError::Policy(_)));
    assert!(matches!(
        error(&TLS_TABLE.replace("dns:viewer.example", "dns:operator.example")),
        ManagementError::Policy(_)
    ));

    std::fs::write(dir.join("garbage.pem"), "not a certificate").unwrap();
    assert!(matches!(
        error(&TLS_TABLE.replace("\"ca.pem\"", "\"garbage.pem\"")),
        ManagementError::ClientCa(..)
    ));
    // One good certificate does not excuse a broken one beside it.
    std::fs::write(
        dir.join("half.pem"),
        format!(
            "{}-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
            pki.ca.certificate()
        ),
    )
    .unwrap();
    assert!(matches!(
        error(&TLS_TABLE.replace("\"ca.pem\"", "\"half.pem\"")),
        ManagementError::ClientCa(..)
    ));
    // A key that does not belong to the certificate.
    std::fs::write(dir.join("other.key"), &pki.operator.private_key).unwrap();
    assert!(matches!(
        error(&TLS_TABLE.replace("server.key", "other.key")),
        ManagementError::Tls(_)
    ));
    assert!(matches!(
        error(&TLS_TABLE.replace("server.key", "garbage.pem")),
        ManagementError::Tls(_)
    ));
}

/// A CA rotation: both the old and the new CA in one bundle.
#[tokio::test]
async fn a_ca_bundle_accepts_clients_of_either_ca() {
    let pki = Pki::new();
    let next = TestCa::new("next CA");
    std::fs::write(
        pki.dir().join("ca.pem"),
        format!("{}{}", pki.ca.certificate(), next.certificate()),
    )
    .unwrap();
    let daemon = Daemon::mutual_tls(&pki);
    for identity in [&pki.operator, &next.client("operator.example")] {
        let mut client =
            IronbgpClient::connect_tls(daemon.url.clone(), &pki.client_tls(identity)).unwrap();
        client.list_peers().await.unwrap();
    }
}

/// Not run by default: the per-request cost of the gate, for the PR's
/// measured results. `cargo test --release -p ironbgpd gate_cost -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, not a check"]
fn gate_cost() {
    use super::access::{AccessPolicy, required_access};
    use rustls::pki_types::{CertificateDer, pem::PemObject as _};

    let pki = Pki::new();
    let der = CertificateDer::from_pem_slice(pki.operator.certificate.as_bytes()).unwrap();
    let policy = AccessPolicy::new([], ["dns:operator.example".parse().unwrap()]).unwrap();
    let rounds = 200_000;
    let start = std::time::Instant::now();
    // Read once for each connection, when it starts.
    let identities = super::gate::certificate_identities(&der);
    for _ in 0..rounds {
        let access = required_access(std::hint::black_box(
            "/ironbgp.v1.OriginationService/OriginateRoute",
        ));
        policy
            .authorize(std::hint::black_box(&identities), access)
            .unwrap();
    }
    println!("gate: {:?} per request", start.elapsed() / rounds);
}
