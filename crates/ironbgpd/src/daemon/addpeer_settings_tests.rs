// daemon/addpeer_settings_tests.rs — each setting AddPeer carries is in effect
// for the peer it adds, and is again after a restart (issue #170, ADR-117).
//
// Each test goes from the gRPC handler through the real command processor,
// which saves the peer. It looks at what the peer's session was spawned with
// and at what the routing state does with the peer's UPDATEs. Then it starts a
// second daemon on the same files, through `preflight::prepare` as `main`
// does, and looks again. What reaches the wire is in
// `tests/addpeer_settings.rs`.
//
// Negative controls, each run and failing as stated:
// - `peer_from_request` dropping a setting, each in turn: the test that names
//   it fails.
// - `stale_route_time = 0` read as unset: the stale timer's test fails.
// - The sidecar without format version 3 (the encoder writing version 1 for
//   its keys): the restart in `the_session_has_the_settings` is refused.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironbgp_session::fsm::IdleHoldPolicy;
use ironbgp_session::message::{
    Capability, MpReachNlri, PathAttribute, Prefix, RouteRefreshMessage, UpdateMessage,
};
use ironbgp_session::transport::ttl::SessionTtl;
use ironbgp_session::transport::{SessionCommand, SessionConfig, SessionEvent, SessionHandle};
use ironbgp_types::{AfiSafi, AsPath, Asn, Community, NextHop, Nlri, Origin, PeerType, Role};
use tokio::sync::{RwLock, mpsc};
use tonic::Request;

use super::tests::{INJECTED_LOCAL_V4, RecordingFib, with_recording_fib};
use super::{DaemonState, SpawnConfig, build_daemon, run_command_processor};
use crate::config::StaleRouteTime;
use crate::grpc;
use crate::proto::peer_service_server::PeerService;
use crate::proto::{AddPeerRequest, BgpRole, PolicyAction};
use crate::validation::OsHost;

const LOCAL_AS: u32 = 64511;
const PEER_AS: u32 = 64496;
/// A documentation address (RFC 5737).
const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));

type Spawned = Arc<Mutex<HashMap<IpAddr, SessionConfig>>>;

/// A session that takes commands and reports nothing.
struct Quiet {
    commands: mpsc::Sender<SessionCommand>,
    _received: mpsc::Receiver<SessionCommand>,
}

impl SessionHandle for Quiet {
    async fn start(&self) {}
    async fn next_event(&mut self) -> Option<SessionEvent> {
        std::future::pending().await
    }
    fn stop_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.commands.clone()
    }
    fn incoming_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.commands.clone()
    }
    async fn send_route_refresh(&self, _: RouteRefreshMessage) {}
    async fn set_reconnect_capabilities(&self, _: Vec<Capability>) {}
}

/// The files a daemon is started on.
struct Files {
    dir: tempfile::TempDir,
}

impl Files {
    fn new(daemon_lines: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = format!(
            "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"192.0.2.1\"\nfib_install = false\n\
             {daemon_lines}\n"
        );
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        Self { dir }
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("config.toml")
    }

    /// Starts a daemon as `main` does: what `prepare` accepts, built.
    async fn start(&self) -> Life {
        let prepared = crate::preflight::prepare(&self.config(), &OsHost)
            .unwrap_or_else(|refused| panic!("the start is refused: {refused}"));
        let cfg = prepared.cfg;
        let spawned = Spawned::default();
        let spawn_fn = {
            let spawned = Arc::clone(&spawned);
            move |cfg: SessionConfig| {
                spawned.lock().unwrap().insert(cfg.peer_addr.ip(), cfg);
                let (commands, received) = mpsc::channel(16);
                Quiet {
                    commands,
                    _received: received,
                }
            }
        };
        let (state, _events, event_tx, stop_senders, incoming_senders, keys) =
            build_daemon(&cfg, spawn_fn.clone()).await;
        let (commands, command_rx) = mpsc::channel(8);
        tokio::spawn(run_command_processor(
            command_rx,
            Arc::clone(&state),
            stop_senders,
            incoming_senders,
            keys,
            event_tx,
            spawn_fn,
            SpawnConfig {
                close_drains: ironbgp_session::transport::CloseDrains::default(),
                local_as: LOCAL_AS,
                local_bgp_id: cfg.daemon.bgp_id,
                hold_time: cfg.daemon.hold_time,
                graceful_restart_time: cfg.daemon.graceful_restart_time,
                first_open_restart: SpawnConfig::first_open_restart(&cfg),
                first_open_forwarding: SpawnConfig::first_open_forwarding(&cfg),
                confederation_id: cfg.daemon.confederation_id,
                md5_enforcement: cfg.daemon.tcp_md5_enforcement.into(),
            },
            Some(Arc::new(prepared.store)),
        ));
        let fib = with_recording_fib(&mut *state.write().await);
        Life {
            state,
            commands,
            spawned,
            fib,
        }
    }

    /// Adds [`PEER`] with `request`'s settings and calls `check` on the daemon,
    /// then on a second one started on the same files.
    async fn before_and_after_a_restart(
        &self,
        request: AddPeerRequest,
        check: impl AsyncFn(&Life, &str),
    ) {
        let first = self.start().await;
        first.add(request).await;
        check(&first, "as added").await;
        drop(first);
        check(&self.start().await, "after the restart").await;
    }
}

struct Life {
    state: Arc<RwLock<DaemonState>>,
    commands: mpsc::Sender<super::DaemonCommand>,
    spawned: Spawned,
    fib: Arc<RecordingFib>,
}

impl Life {
    /// OK means the peer is registered (ADR-111).
    async fn add(&self, request: AddPeerRequest) {
        let service = grpc::peer_service_for_tests(
            Arc::clone(&self.state),
            self.commands.clone(),
            Arc::default(),
        );
        service
            .add_peer(Request::new(AddPeerRequest {
                address: PEER.to_string(),
                remote_as: if request.remote_as == 0 {
                    PEER_AS
                } else {
                    request.remote_as
                },
                ..request
            }))
            .await
            .expect("AddPeer");
    }

    fn session(&self) -> SessionConfig {
        self.spawned.lock().unwrap()[&PEER].clone()
    }

    /// The session comes up with both families, and the peer announces
    /// `prefixes`, each on its own.
    async fn announce(&self, prefixes: &[&str], communities: &[Community]) {
        let mut s = self.state.write().await;
        s.on_established(
            PEER,
            Ipv4Addr::new(192, 0, 2, 2),
            PeerType::External,
            PEER_AS,
            90,
            &[
                Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
                Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            ],
            Some(IpAddr::V4(INJECTED_LOCAL_V4)),
        );
        for prefix in prefixes {
            s.on_route_update(PEER, update(prefix, communities));
        }
    }
}

fn update(prefix: &str, communities: &[Community]) -> UpdateMessage {
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(PEER_AS)])),
    ];
    if !communities.is_empty() {
        attributes.push(PathAttribute::Communities(communities.to_vec()));
    }
    let mut announced = vec![];
    if let Ok(prefix) = prefix.parse::<Nlri<Ipv4Addr>>() {
        attributes.push(PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 2)));
        announced.push(prefix);
    } else {
        attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            next_hop: NextHop::V6("2001:db8::2".parse::<Ipv6Addr>().unwrap()),
            prefixes: vec![Prefix::V6(prefix.parse().unwrap())],
        }));
    }
    UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced,
    }
}

/// The session is spawned with what the request gives: the timers, the TTL
/// (ADR-065) and the Role capability (RFC 9234 §4.1: "If the BGP Role is
/// locally configured, the eBGP speaker MUST advertise the BGP Role
/// Capability").
#[tokio::test]
async fn the_session_has_the_settings() {
    let mut request = AddPeerRequest {
        hold_time: Some(30),
        connect_retry_time: Some(7),
        idle_hold_time: Some(3),
        max_idle_hold_time: Some(40),
        send_rate_limit: None,
        automatic_retry_limit: Some(0),
        ebgp_multihop: Some(5),
        ..Default::default()
    };
    request.set_role(BgpRole::Customer);
    Files::new("")
        .before_and_after_a_restart(request, async |daemon, when| {
            let session = daemon.session();
            assert_eq!(session.hold_time, 30, "{when}");
            assert_eq!(session.connect_retry_time, Duration::from_secs(7), "{when}");
            assert_eq!(
                session.idle_hold,
                IdleHoldPolicy {
                    initial: Duration::from_secs(3),
                    max: Duration::from_secs(40),
                    // 0 is no bound, not the default of 10.
                    cease_retry_limit: None,
                },
                "{when}"
            );
            assert_eq!(
                session.ttl,
                SessionTtl::Hops(5.try_into().unwrap()),
                "{when}"
            );
            let roles: Vec<_> = session
                .capabilities
                .iter()
                .filter_map(|c| match c {
                    Capability::Role(role) => Some(*role),
                    _ => None,
                })
                .collect();
            assert_eq!(roles, [Role::Customer], "{when}");
        })
        .await;
}

/// The control for the test above: a request without the settings gives the
/// daemon's defaults, as it did before there were any.
#[tokio::test]
async fn a_request_without_the_settings_gives_the_defaults() {
    Files::new("hold_time = 45")
        .before_and_after_a_restart(AddPeerRequest::default(), async |daemon, when| {
            let session = daemon.session();
            assert_eq!(session.hold_time, 45, "the daemon's, {when}");
            assert_eq!(session.connect_retry_time, Duration::from_secs(120));
            assert_eq!(session.idle_hold, IdleHoldPolicy::default());
            assert_eq!(session.ttl, SessionTtl::SINGLE_HOP);
            assert!(!session.confederation_member);
            assert!(
                !session
                    .capabilities
                    .iter()
                    .any(|c| matches!(c, Capability::Role(_)))
            );
            let s = daemon.state.read().await;
            assert_eq!(
                s.stale_route_times[&PEER].limit(),
                Some(Duration::from_secs(180)),
                "RFC 8538 §4.1: \"A suggested default value for the stale timer is 180 seconds\""
            );
            assert!(!s.shutdown_messages.contains_key(&PEER));
        })
        .await;
}

/// `stale_route_time = 0` is RFC 8538 §4.1's "option to disable the timer",
/// not the default; and the peer's own shutdown message is kept.
#[tokio::test]
async fn the_stale_timer_and_the_shutdown_message_are_the_peers() {
    let request = AddPeerRequest {
        stale_route_time: Some(0),
        shutdown_message: Some("moving".into()),
        ..Default::default()
    };
    Files::new("shutdown_message = \"the daemon's\"")
        .before_and_after_a_restart(request, async |daemon, when| {
            let s = daemon.state.read().await;
            assert_eq!(s.stale_route_times[&PEER], StaleRouteTime::from(0));
            assert_eq!(s.stale_route_times[&PEER].limit(), None, "{when}");
            assert_eq!(s.shutdown_messages[&PEER].as_str(), "moving", "{when}");
        })
        .await;
}

/// The peer's sessions have the limit it was added with (ADR-123), and its state
/// says so.
#[tokio::test]
async fn the_send_rate_limit_is_the_peers() {
    for limit in [None, Some(10_000)] {
        let request = AddPeerRequest {
            send_rate_limit: limit,
            ..Default::default()
        };
        Files::new("")
            .before_and_after_a_restart(request, async |daemon, when| {
                daemon.announce(&[], &[]).await;
                let s = daemon.state.read().await;
                assert_eq!(s.outbound[&PEER].limit.is_some(), limit.is_some(), "{when}");
                let reported = s.rib.send_rate_limits.get(&PEER).map(|n| n.get());
                assert_eq!(reported, limit, "{when}");
            })
            .await;
    }
}

/// RFC 5065 §4: with a member of the confederation the speaker uses its
/// Member-AS Number, with anyone else the Confederation Identifier.
#[tokio::test]
async fn a_confederation_member_is_one() {
    for (member, presented, peer_type) in [
        (true, LOCAL_AS, PeerType::ConfedMember),
        (false, 64500, PeerType::External),
    ] {
        let request = AddPeerRequest {
            confederation_member: member,
            ..Default::default()
        };
        Files::new("confederation_id = 64500")
            .before_and_after_a_restart(request, async |daemon, when| {
                let session = daemon.session();
                assert_eq!(session.confederation_member, member, "{when}");
                assert_eq!(session.public_as, presented, "{when}");
                let s = daemon.state.read().await;
                assert_eq!(s.peer_config_types[&PEER], peer_type, "{when}");
                assert_eq!(s.rib.confederation_members.contains(&PEER_AS), member);
            })
            .await;
    }
}

/// `import_default_v6` decides for IPv6 alone.
#[tokio::test]
async fn ipv6_has_its_own_import_default() {
    let mut request = AddPeerRequest::default();
    request.set_import_default(PolicyAction::Accept);
    request.set_import_default_v6(PolicyAction::Reject);
    Files::new("")
        .before_and_after_a_restart(request, async |daemon, when| {
            daemon
                .announce(&["198.51.100.0/24", "2001:db8:1::/48"], &[])
                .await;
            let s = daemon.state.read().await;
            assert_eq!(s.rib.loc_rib.len(), 1, "IPv4 is accepted, {when}");
            assert_eq!(s.rib.loc_rib_v6.len(), 0, "IPv6 is not, {when}");
        })
        .await;
}

/// RFC 7999 §3.3: an announcement tagged BLACKHOLE is honoured only if the
/// session agreed to, and only for a prefix "covered by an equal or shorter
/// prefix that the neighboring network is authorized to advertise".
#[tokio::test]
async fn only_an_authorized_prefix_is_blackholed() {
    const AUTHORIZED: &str = "203.0.113.7/32";
    const NOT_COVERED: &str = "198.51.100.7/32";
    for (scope, expected) in [
        (vec!["203.0.113.0/24".to_owned()], vec![AUTHORIZED]),
        (vec![], vec![]),
    ] {
        let request = AddPeerRequest {
            blackhole_authorized_prefixes: scope,
            ..Default::default()
        };
        let expected: Vec<(Nlri<Ipv4Addr>, bool)> = expected
            .iter()
            .map(|p| (p.parse().unwrap(), true))
            .collect();
        Files::new("")
            .before_and_after_a_restart(request, async |daemon, when| {
                daemon
                    .announce(&[AUTHORIZED, NOT_COVERED], &[Community::BLACKHOLE])
                    .await;
                assert_eq!(*daemon.fib.blackhole_v4.lock().unwrap(), expected, "{when}");
            })
            .await;
    }
}

/// `next_hop_self`, for an iBGP peer.
#[tokio::test]
async fn next_hop_self_is_set() {
    let request = AddPeerRequest {
        remote_as: LOCAL_AS,
        next_hop_self: true,
        ..Default::default()
    };
    Files::new("")
        .before_and_after_a_restart(request, async |daemon, when| {
            let s = daemon.state.read().await;
            assert!(s.rib.next_hop_self_peers.contains(&PEER), "{when}");
        })
        .await;
}

/// ADR-117: nothing comes from the config file. A peer it names, removed and
/// added again without a setting the file gives, has the default until the
/// next start, which goes back to the file.
#[tokio::test]
async fn an_address_in_the_config_file_does_not_lend_its_settings() {
    let files = Files::new(&format!(
        "[[peers]]\naddress = \"{PEER}\"\nremote_as = {PEER_AS}\nhold_time = 33\n\
         role = \"customer\"\nstale_route_time = 7"
    ));
    let first = files.start().await;
    assert_eq!(first.session().hold_time, 33);
    // What the end of a RemovePeer does to the routing state.
    assert!(first.state.write().await.remove_peer(PEER));
    first.add(AddPeerRequest::default()).await;
    let session = first.session();
    assert_eq!(session.hold_time, 90);
    assert!(
        !session
            .capabilities
            .iter()
            .any(|c| matches!(c, Capability::Role(_)))
    );
    {
        let s = first.state.read().await;
        assert_eq!(s.stale_route_times[&PEER], StaleRouteTime::default());
        assert!(!s.rib.peer_roles.contains_key(&PEER));
    }
    drop(first);
    let second = files.start().await;
    assert_eq!(second.session().hold_time, 33, "the file's again");
    assert_eq!(
        second.state.read().await.stale_route_times[&PEER],
        StaleRouteTime::from(7)
    );
}
