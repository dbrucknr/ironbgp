//! A request that depends on a field an older daemon does not know is not
//! sent to that daemon.
//!
//! proto3 has a server skip a field it does not know: an ironbgpd from before
//! `next_hop_requirement` or `originated_next_hop_v4/_v6` would carry out the
//! request without them and report success. So the client asks
//! `DaemonService.GetFeatures` first; a daemon without that service answers
//! `UNIMPLEMENTED`. These servers record every mutating request they receive,
//! so "refused" here means "the daemon was never asked".

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use ironbgp_client::{
    DaemonClient, IronbgpClient,
    error::ClientError,
    types::{
        AddPeerParams, BgpRole, DaemonInstanceId, NextHopRequirement, Origin, OriginateRouteParams,
        OriginatedNextHop,
    },
};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Code, Request, Response, Status};

mod proto {
    // `dead_code`: a message that only a refusal carries is used by no RPC.
    #![allow(clippy::all, dead_code, unused_qualifications)]
    tonic::include_proto!("ironbgp.v1");
}

use proto::{
    daemon_service_server::{DaemonService, DaemonServiceServer},
    origination_service_server::{OriginationService, OriginationServiceServer},
    peer_service_server::{PeerService, PeerServiceServer},
};

/// How many mutating requests reached the daemon, and the process each
/// origination or withdrawal named; and what the urgent calls answer, if they
/// fail.
#[derive(Clone, Default)]
struct Received(
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<Option<String>>>>,
    Arc<Mutex<Option<Code>>>,
);

impl Received {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
    fn record(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    #[allow(clippy::result_large_err)]
    fn urgent(&self) -> Result<(), Status> {
        match *self.2.lock().unwrap() {
            Some(code) => Err(Status::new(code, "refused")),
            None => Ok(()),
        }
    }
    fn record_for(&self, expected: Option<String>) {
        self.record();
        self.1.lock().unwrap().push(expected);
    }
}

/// Answers like a pre-#280 daemon: success, and a response with none of the
/// new fields.
#[tonic::async_trait]
impl OriginationService for Received {
    async fn originate_route(
        &self,
        request: Request<proto::OriginateRouteRequest>,
    ) -> Result<Response<proto::OriginateRouteResponse>, Status> {
        self.record_for(request.into_inner().expect_daemon_instance_id);
        Ok(Response::new(proto::OriginateRouteResponse::default()))
    }

    async fn originate_routes(
        &self,
        request: Request<proto::OriginateRoutesRequest>,
    ) -> Result<Response<proto::OriginateRoutesResponse>, Status> {
        let request = request.into_inner();
        assert!(
            request
                .routes
                .iter()
                .all(|r| r.expect_daemon_instance_id.is_none()),
            "the schema has the field on the batch, not on an entry"
        );
        self.record_for(request.expect_daemon_instance_id);
        Ok(Response::new(proto::OriginateRoutesResponse {
            count: u32::try_from(request.routes.len()).unwrap(),
            ..Default::default()
        }))
    }

    async fn withdraw_originated_route(
        &self,
        request: Request<proto::WithdrawOriginatedRouteRequest>,
    ) -> Result<Response<proto::WithdrawOriginatedRouteResponse>, Status> {
        self.record_for(request.into_inner().expect_daemon_instance_id);
        Ok(Response::new(
            proto::WithdrawOriginatedRouteResponse::default(),
        ))
    }

    async fn withdraw_originated_routes(
        &self,
        request: Request<proto::WithdrawOriginatedRoutesRequest>,
    ) -> Result<Response<proto::WithdrawOriginatedRoutesResponse>, Status> {
        self.record_for(request.into_inner().expect_daemon_instance_id);
        Ok(Response::new(
            proto::WithdrawOriginatedRoutesResponse::default(),
        ))
    }

    async fn originate_urgent_routes(
        &self,
        request: Request<proto::OriginateRoutesRequest>,
    ) -> Result<Response<proto::OriginateRoutesResponse>, Status> {
        self.urgent()?;
        self.originate_routes(request).await
    }

    async fn withdraw_urgent_routes(
        &self,
        request: Request<proto::WithdrawOriginatedRoutesRequest>,
    ) -> Result<Response<proto::WithdrawOriginatedRoutesResponse>, Status> {
        self.urgent()?;
        self.withdraw_originated_routes(request).await
    }

    async fn list_originated_routes(
        &self,
        _: Request<proto::ListOriginatedRoutesRequest>,
    ) -> Result<Response<proto::ListOriginatedRoutesResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_origination_limits(
        &self,
        _: Request<proto::GetOriginationLimitsRequest>,
    ) -> Result<Response<proto::GetOriginationLimitsResponse>, Status> {
        self.record();
        let limit = proto::OriginationLimit {
            max_routes: Some(10),
            originated: 4,
            in_progress: 2,
        };
        Ok(Response::new(proto::GetOriginationLimitsResponse {
            daemon_instance_id: "one".to_owned(),
            ipv4: Some(limit),
            ipv6: Some(proto::OriginationLimit::default()),
        }))
    }

    async fn get_export_status(
        &self,
        _: Request<proto::GetExportStatusRequest>,
    ) -> Result<Response<proto::GetExportStatusResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

#[tonic::async_trait]
impl PeerService for Received {
    async fn add_peer(
        &self,
        _: Request<proto::AddPeerRequest>,
    ) -> Result<Response<proto::AddPeerResponse>, Status> {
        self.record();
        Ok(Response::new(proto::AddPeerResponse::default()))
    }

    async fn list_peers(
        &self,
        _: Request<proto::ListPeersRequest>,
    ) -> Result<Response<proto::ListPeersResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_peer(
        &self,
        _: Request<proto::GetPeerRequest>,
    ) -> Result<Response<proto::PeerState>, Status> {
        Err(Status::unimplemented("not used"))
    }

    type WatchPeersStream = futures::stream::Empty<Result<proto::PeerEvent, Status>>;

    async fn watch_peers(
        &self,
        _: Request<proto::WatchPeersRequest>,
    ) -> Result<Response<Self::WatchPeersStream>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn remove_peer(
        &self,
        _: Request<proto::RemovePeerRequest>,
    ) -> Result<Response<proto::RemovePeerResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn complete_replay(
        &self,
        _: Request<proto::CompleteReplayRequest>,
    ) -> Result<Response<proto::CompleteReplayResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn soft_reset(
        &self,
        _: Request<proto::SoftResetRequest>,
    ) -> Result<Response<proto::SoftResetResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn start_peer(
        &self,
        _: Request<proto::StartPeerRequest>,
    ) -> Result<Response<proto::StartPeerResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

/// What `GetFeatures` answers.
struct Features(Result<Vec<proto::Feature>, Code>);

#[tonic::async_trait]
impl DaemonService for Features {
    async fn get_features(
        &self,
        _: Request<proto::GetFeaturesRequest>,
    ) -> Result<Response<proto::GetFeaturesResponse>, Status> {
        match &self.0 {
            Ok(features) => Ok(Response::new(proto::GetFeaturesResponse {
                features: features.iter().map(|&f| f as i32).collect(),
            })),
            Err(code) => Err(Status::new(*code, "refused")),
        }
    }
}

/// `features: None` is a daemon from before `DaemonService`.
async fn daemon(features: Option<Features>) -> (IronbgpClient, Received) {
    let received = Received::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr: SocketAddr = listener.local_addr().expect("local addr");
    let router = tonic::transport::Server::builder()
        .add_service(PeerServiceServer::new(received.clone()))
        .add_service(OriginationServiceServer::new(received.clone()))
        .add_optional_service(features.map(DaemonServiceServer::new));
    tokio::spawn(router.serve_with_incoming(TcpListenerStream::new(listener)));
    tokio::time::sleep(Duration::from_millis(10)).await;
    let client = IronbgpClient::connect(format!("http://{addr}")).expect("connect");
    (client, received)
}

fn route(requirement: NextHopRequirement) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: "198.51.100.0/24".into(),
        next_hop: "192.0.2.99".into(),
        origin: Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: requirement,
    }
}

fn peer(v4: OriginatedNextHop, v6: OriginatedNextHop) -> AddPeerParams {
    AddPeerParams {
        originated_next_hop_v4: v4,
        originated_next_hop_v6: v6,
        ..AddPeerParams::new("10.0.0.1".parse().unwrap(), 65001)
    }
}

const EXACT: NextHopRequirement = NextHopRequirement::Exact;
const POLICY: NextHopRequirement = NextHopRequirement::ExportPolicy;
const REWRITE: OriginatedNextHop = OriginatedNextHop::Rewrite;
const PRESERVE: OriginatedNextHop = OriginatedNextHop::Preserve;

/// Every request that depends on a feature, each on its own client, so one
/// refusal cannot hide another. Returns the outcome and whether the daemon was
/// asked to change anything.
async fn each_dependent_request(features: impl Fn() -> Option<Features>) -> Vec<(String, bool)> {
    let mut outcomes = Vec::new();

    let (mut client, received) = daemon(features()).await;
    let result = client.originate_route(route(EXACT)).await.map(drop);
    outcomes.push((format!("single EXACT: {result:?}"), received.count() > 0));

    let (mut client, received) = daemon(features()).await;
    let result = client
        .originate_routes(vec![route(POLICY), route(EXACT)])
        .await
        .map(drop);
    outcomes.push((
        format!("batch with EXACT: {result:?}"),
        received.count() > 0,
    ));

    for (v4, v6) in [(PRESERVE, REWRITE), (REWRITE, PRESERVE)] {
        let (mut client, received) = daemon(features()).await;
        let result = client.add_peer(peer(v4, v6)).await.map(drop);
        outcomes.push((
            format!("AddPeer {v4:?}/{v6:?}: {result:?}"),
            received.count() > 0,
        ));
    }

    // Any interval, 0 included: an older daemon would ignore it and keep its
    // fixed 30 s toward eBGP.
    for interval in [0, 30] {
        let (mut client, received) = daemon(features()).await;
        let mut params = peer(REWRITE, REWRITE);
        params.advertisement_interval = Some(interval);
        let result = client.add_peer(params).await.map(drop);
        outcomes.push((
            format!("AddPeer advertisement_interval {interval}: {result:?}"),
            received.count() > 0,
        ));
    }

    // Each maximum-prefix setting on its own (RFC 4486 §4): an older daemon
    // would ignore it and add the peer with no limit at all. A restart of 0
    // too, which on its own changes nothing, so that the rule stays simple.
    let limits: [(Option<u32>, Option<u32>, Option<u16>); 4] = [
        (Some(100), None, None),
        (None, Some(100), None),
        (None, None, Some(30)),
        (None, None, Some(0)),
    ];
    for (v4, v6, restart) in limits {
        let (mut client, received) = daemon(features()).await;
        let mut params = peer(REWRITE, REWRITE);
        params.max_prefixes_v4 = v4;
        params.max_prefixes_v6 = v6;
        params.max_prefixes_restart = restart;
        let result = client.add_peer(params).await.map(drop);
        outcomes.push((
            format!("AddPeer max_prefixes {v4:?}/{v6:?}/{restart:?}: {result:?}"),
            received.count() > 0,
        ));
    }

    for (setting, params) in each_peer_setting() {
        let (mut client, received) = daemon(features()).await;
        let result = client.add_peer(params).await.map(drop);
        outcomes.push((
            format!("AddPeer {setting}: {result:?}"),
            received.count() > 0,
        ));
    }
    outcomes
}

/// Each `FEATURE_PEER_SETTINGS` setting on its own (issue #170), at a value
/// that is easily taken for unset where there is one: 0 and "" mean something
/// for these.
fn each_peer_setting() -> Vec<(&'static str, AddPeerParams)> {
    fn with(set: impl FnOnce(&mut AddPeerParams)) -> AddPeerParams {
        let mut params = peer(REWRITE, REWRITE);
        set(&mut params);
        params
    }
    vec![
        ("hold_time", with(|p| p.hold_time = Some(0))),
        (
            "connect_retry_time",
            with(|p| p.connect_retry_time = Some(5)),
        ),
        ("stale_route_time", with(|p| p.stale_route_time = Some(0))),
        ("role", with(|p| p.role = Some(BgpRole::Provider))),
        (
            "confederation_member",
            with(|p| p.confederation_member = true),
        ),
        (
            "blackhole_authorized_prefixes",
            with(|p| p.blackhole_authorized_prefixes = vec!["192.0.2.0/24".into()]),
        ),
        ("ebgp_multihop", with(|p| p.ebgp_multihop = Some(2))),
        ("ttl_security_hops", with(|p| p.ttl_security_hops = Some(1))),
        (
            "import_default_v6",
            with(|p| p.import_default_v6 = Some(false)),
        ),
        ("next_hop_self", with(|p| p.next_hop_self = true)),
        (
            "shutdown_message",
            with(|p| p.shutdown_message = Some(String::new())),
        ),
        ("idle_hold_time", with(|p| p.idle_hold_time = Some(2))),
        (
            "max_idle_hold_time",
            with(|p| p.max_idle_hold_time = Some(2)),
        ),
        (
            "automatic_retry_limit",
            with(|p| p.automatic_retry_limit = Some(0)),
        ),
    ]
}

fn is_unsupported(outcome: &str) -> bool {
    outcome.contains("Err(Unsupported(")
}

/// The finding this guards against: an older daemon, which has no
/// `GetFeatures`, would drop the requirement and report success. Not one of
/// these requests is sent to it.
#[tokio::test]
async fn an_older_daemon_is_never_sent_a_request_it_would_misread() {
    for (outcome, sent) in each_dependent_request(|| None).await {
        assert!(is_unsupported(&outcome), "{outcome}");
        assert!(!sent, "{outcome}: the daemon was asked anyway");
    }
}

/// A daemon that has `GetFeatures` but does not list the feature is treated
/// the same.
#[tokio::test]
async fn a_daemon_that_does_not_list_the_feature_is_not_sent_the_request() {
    for (outcome, sent) in each_dependent_request(|| Some(Features(Ok(vec![])))).await {
        assert!(is_unsupported(&outcome), "{outcome}");
        assert!(!sent, "{outcome}");
    }
}

/// A daemon that lists the features is sent the requests.
#[tokio::test]
async fn a_daemon_that_lists_the_features_is_sent_the_requests() {
    let all = || {
        Some(Features(Ok(vec![
            proto::Feature::OriginateExactNextHop,
            proto::Feature::PeerOriginatedNextHop,
            proto::Feature::PeerAdvertisementInterval,
            proto::Feature::PeerMaxPrefixes,
            proto::Feature::PeerSettings,
            proto::Feature::PeerSendRateLimit,
        ])))
    };
    for (outcome, sent) in each_dependent_request(all).await {
        assert!(outcome.contains("Ok(())"), "{outcome}");
        assert!(sent, "{outcome}");
    }
}

/// A daemon from just before `FEATURE_PEER_SETTINGS` lists everything else. It
/// is sent none of the settings, and still a peer without them.
#[tokio::test]
async fn a_daemon_without_the_peer_settings_is_sent_only_peers_without_them() {
    let before = || {
        Some(Features(Ok(vec![
            proto::Feature::PeerOriginatedNextHop,
            proto::Feature::PeerAdvertisementInterval,
            proto::Feature::PeerMaxPrefixes,
            proto::Feature::PeerAddConfirmed,
        ])))
    };
    for (setting, params) in each_peer_setting() {
        let (mut client, received) = daemon(before()).await;
        let error = client.add_peer(params).await.expect_err(setting);
        assert!(
            matches!(error, ClientError::Unsupported(_)),
            "{setting}: {error:?}"
        );
        assert_eq!(received.count(), 0, "{setting}");
    }
    let (mut client, received) = daemon(before()).await;
    let mut params = peer(PRESERVE, REWRITE);
    params.advertisement_interval = Some(5);
    params.max_prefixes_v4 = Some(10);
    client.add_peer(params).await.expect("an older setting");
    assert_eq!(received.count(), 1);
}

/// ADR-123: a daemon from before `send_rate_limit` would add the peer without the
/// limit and report success. It is not asked; one that lists it is.
#[tokio::test]
async fn a_send_rate_limit_is_sent_only_to_a_daemon_that_honours_it() {
    let mut params = peer(REWRITE, REWRITE);
    params.send_rate_limit = Some(10_000);

    let before = || Some(Features(Ok(vec![proto::Feature::PeerSettings])));
    let (mut client, received) = daemon(before()).await;
    let error = client.add_peer(params.clone()).await.expect_err("before");
    assert!(matches!(error, ClientError::Unsupported(_)), "{error:?}");
    assert_eq!(received.count(), 0);

    let with = || Some(Features(Ok(vec![proto::Feature::PeerSendRateLimit])));
    let (mut client, received) = daemon(with()).await;
    client.add_peer(params).await.expect("listed");
    assert_eq!(received.count(), 1);
}

/// Each feature covers only its own requests.
#[tokio::test]
async fn one_feature_does_not_stand_for_the_other() {
    let exact_only = || Some(Features(Ok(vec![proto::Feature::OriginateExactNextHop])));
    let (mut client, received) = daemon(exact_only()).await;
    let error = client
        .add_peer(peer(PRESERVE, PRESERVE))
        .await
        .expect_err("PRESERVE is not listed");
    assert!(matches!(error, ClientError::Unsupported(_)), "{error:?}");
    assert_eq!(received.count(), 0);

    let preserve_only = || Some(Features(Ok(vec![proto::Feature::PeerOriginatedNextHop])));
    let (mut client, received) = daemon(preserve_only()).await;
    let error = client
        .originate_route(route(EXACT))
        .await
        .expect_err("EXACT is not listed");
    assert!(matches!(error, ClientError::Unsupported(_)), "{error:?}");
    assert_eq!(received.count(), 0);
}

/// Every originating or withdrawing call, with the outcome of each. Through the
/// trait, as an application makes them.
async fn each_write(client: &mut impl DaemonClient) -> [Result<(), ClientError>; 6] {
    let prefix = "198.51.100.0/24";
    [
        client.originate_route(route(POLICY)).await.map(drop),
        client.originate_routes(vec![route(POLICY)]).await.map(drop),
        client.withdraw_originated_route(prefix).await,
        client
            .withdraw_originated_routes(vec![prefix.to_owned()])
            .await
            .map(drop),
        client
            .originate_urgent_routes(vec![route(POLICY)])
            .await
            .map(drop),
        client
            .withdraw_urgent_routes(vec![prefix.to_owned()])
            .await
            .map(drop),
    ]
}

/// An expected daemon process (#644): named in each of the six writes to a
/// daemon that honours it, and none of them sent to one that does not, which
/// would apply them whatever process it is.
#[tokio::test]
async fn an_expected_process_is_sent_with_every_write_or_the_write_is_not_sent() {
    let one = || Some(DaemonInstanceId("one".to_owned()));
    for features in [
        None,
        Some(Features(Ok(vec![]))),
        // Another feature does not stand for this one.
        Some(Features(Ok(vec![
            proto::Feature::OriginateExactNextHop,
            proto::Feature::OriginationLimits,
        ]))),
    ] {
        let (mut client, received) = daemon(features).await;
        DaemonClient::expect_daemon_instance(&mut client, one());
        for outcome in each_write(&mut client).await {
            assert!(
                matches!(outcome, Err(ClientError::Unsupported(_))),
                "{outcome:?}"
            );
        }
        assert_eq!(received.count(), 0, "the daemon was asked anyway");

        // Without it, the writes mean the same to any daemon.
        DaemonClient::expect_daemon_instance(&mut client, None);
        for outcome in each_write(&mut client).await {
            outcome.unwrap();
        }
        assert_eq!(*received.1.lock().unwrap(), vec![None; 6]);
    }

    let listed = Features(Ok(vec![proto::Feature::ExpectDaemonInstance]));
    let (mut client, received) = daemon(Some(listed)).await;
    DaemonClient::expect_daemon_instance(&mut client, one());
    for outcome in each_write(&mut client).await {
        outcome.unwrap();
    }
    assert_eq!(*received.1.lock().unwrap(), vec![Some("one".to_owned()); 6]);
}

/// The urgent calls (#789) on a daemon from before them, which answers
/// `UNIMPLEMENTED` as gRPC has it for a method a server does not know:
/// `Unsupported`, naming the call, which a controller can tell from a failure
/// and fall back from. Any other failure is returned as it is.
#[tokio::test]
async fn the_urgent_calls_are_unsupported_by_a_daemon_without_them() {
    let (mut client, received) = daemon(Some(Features(Ok(vec![])))).await;
    *received.2.lock().unwrap() = Some(Code::Unimplemented);
    let [.., originated, withdrawn] = each_write(&mut client).await;
    assert!(
        matches!(
            originated,
            Err(ClientError::Unsupported("OriginateUrgentRoutes"))
        ),
        "{originated:?}"
    );
    assert!(
        matches!(
            withdrawn,
            Err(ClientError::Unsupported("WithdrawUrgentRoutes"))
        ),
        "{withdrawn:?}"
    );

    *received.2.lock().unwrap() = Some(Code::OutOfRange);
    let [.., originated, withdrawn] = each_write(&mut client).await;
    for outcome in [originated, withdrawn] {
        assert!(
            matches!(&outcome, Err(ClientError::Rpc(s)) if s.code() == Code::OutOfRange),
            "{outcome:?}"
        );
    }
}

/// The limits on originated routes: from a daemon that serves them, as it gave
/// them; from an older one, `Unsupported`, which a controller can tell from
/// "no limit".
#[tokio::test]
async fn the_origination_limits_need_their_feature() {
    for features in [None, Some(Features(Ok(vec![])))] {
        let (mut client, received) = daemon(features).await;
        let error = client.origination_limits().await.unwrap_err();
        assert!(matches!(error, ClientError::Unsupported(_)), "{error:?}");
        assert_eq!(received.count(), 0);
    }
    let listed = Features(Ok(vec![proto::Feature::OriginationLimits]));
    let (mut client, _) = daemon(Some(listed)).await;
    let limits = client.origination_limits().await.unwrap();
    assert_eq!(limits.daemon_instance_id.0, "one");
    assert_eq!(
        (
            limits.ipv4.max_routes,
            limits.ipv4.originated,
            limits.ipv4.in_progress
        ),
        (Some(10), 4, 2)
    );
    assert_eq!(limits.ipv6.max_routes, None);
}

/// A failure other than UNIMPLEMENTED says nothing about the daemon's
/// features: it is returned as it is, and nothing is sent.
#[tokio::test]
async fn a_failed_feature_query_is_returned_not_read_as_unsupported() {
    let (mut client, received) = daemon(Some(Features(Err(Code::PermissionDenied)))).await;
    let error = client.originate_route(route(EXACT)).await.unwrap_err();
    assert!(
        matches!(&error, ClientError::Rpc(status) if status.code() == Code::PermissionDenied),
        "{error:?}"
    );
    assert_eq!(received.count(), 0);
}

/// Requests that ask for nothing new go to an older daemon as before: they
/// mean the same to it, and no feature query stands in the way.
#[tokio::test]
async fn default_requests_still_reach_an_older_daemon() {
    let (mut client, received) = daemon(None).await;
    client.originate_route(route(POLICY)).await.unwrap();
    client
        .originate_routes(vec![route(POLICY), route(NextHopRequirement::default())])
        .await
        .unwrap();
    client.add_peer(peer(REWRITE, REWRITE)).await.unwrap();
    assert_eq!(received.count(), 3);
}
