// daemon/addpeer_max_prefix_tests.rs — a peer added through the AddPeer RPC
// is held to the maximum-prefix limits the request gives it (issue #170).
//
// Each test goes from the gRPC handler through the real command processor
// (which registers the peer and saves it to the sidecar) and the event loop,
// over a session handle that records what it is told. The expectations come
// from the RFCs, not from the code:
//
// - RFC 4271 §6.7: "A BGP speaker MAY support the ability to impose a
//   locally-configured, upper bound on the number of address prefixes the
//   speaker is willing to accept from a neighbor. [...] If the BGP speaker
//   decides to terminate its BGP connection with a neighbor because the
//   number of address prefixes received from the neighbor exceeds the
//   locally-configured, upper bound, then the speaker MUST send the neighbor
//   a NOTIFICATION message with the Error Code Cease."
// - RFC 4486 §4 (the clause is not amended by RFC 8203 or RFC 9003, which
//   update only the Administrative Shutdown and Reset subcodes): "the speaker
//   MUST send to the neighbor a NOTIFICATION message with the Error Code
//   Cease and the Error Subcode "Maximum Number of Prefixes Reached"."
//
// "Exceeds" the bound: a peer at the bound keeps its session, one prefix more
// closes it. Each limit is per family (the config file's keys, which AddPeer
// mirrors). When the session comes back is local policy; the daemon's
// (`max_prefixes_restart`, else held down until StartPeer) is the one the
// config file documents.
//
// Negative controls, each run and failing as stated:
// - The handler writing `None` for the three limits again (the code before
//   the fix): the two `..._is_sent_the_cease` tests and
//   `the_restart_wait_from_the_request_is_honoured` time out waiting for the
//   Cease; `the_limits_are_saved_with_the_peer` finds none saved.
// - The handler swapping the two families: the IPv6 test is sent the Cease
//   at the third IPv4 prefix, the IPv4 test none; the saved limits are
//   swapped.
// - The handler giving an IPv4 limit of 2 when the request sets none:
//   `a_peer_added_without_limits_is_not_limited`, the control of the others
//   (the same UPDATEs, no limit in the request, and no Cease), never holds
//   its third IPv4 prefix.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironbgp_session::fsm::SessionInfo;
use ironbgp_session::message::{
    Capability, CeaseError, MpReachNlri, NotificationError, PathAttribute, Prefix,
    RouteRefreshMessage, UpdateMessage,
};
use ironbgp_session::transport::{SessionCommand, SessionConfig, SessionEvent, SessionHandle};
use ironbgp_types::{AfiSafi, AsPath, Asn, NextHop, Nlri, Origin, PeerType};
use tokio::sync::{RwLock, mpsc, oneshot};
use tonic::Request;

use super::{DaemonCommand, DaemonState, SpawnConfig, build_daemon, run_command_processor};
use crate::persistence::DynamicPeerStore;
use crate::proto::AddPeerRequest;
use crate::proto::peer_service_server::PeerService;
use crate::{config, grpc};

const LOCAL_AS: u32 = 64511;
const PEER_AS: u32 = 64496;
/// A documentation address (RFC 5737) that no other test here uses.
const PEER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
const TIMEOUT: Duration = Duration::from_secs(5);

fn peer_ip() -> IpAddr {
    IpAddr::V4(PEER)
}

/// What each spawned session has been told, by peer.
type Told = Arc<Mutex<HashMap<IpAddr, mpsc::Receiver<SessionCommand>>>>;

/// A session that never reports anything itself: the test sends its events.
struct Recording {
    commands: mpsc::Sender<SessionCommand>,
}

impl SessionHandle for Recording {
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

fn spawner(told: &Told) -> impl Fn(SessionConfig) -> Recording + Clone + Send + Sync + use<> {
    let told = Arc::clone(told);
    move |cfg: SessionConfig| {
        let (commands, received) = mpsc::channel(16);
        told.lock().unwrap().insert(cfg.peer_addr.ip(), received);
        Recording { commands }
    }
}

/// The daemon as `run_with` wires it, with no peer in its config file, and
/// the AddPeer RPC in front of it.
struct Daemon {
    state: Arc<RwLock<DaemonState>>,
    commands: mpsc::Sender<DaemonCommand>,
    events: mpsc::Sender<(IpAddr, SessionEvent)>,
    told: Told,
    store: Arc<DynamicPeerStore>,
    _dir: tempfile::TempDir,
}

impl Daemon {
    async fn start() -> Self {
        let cfg: config::Config = toml::from_str(&format!(
            "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"192.0.2.1\"\nfib_install = false\n"
        ))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(DynamicPeerStore::new(dir.path().join("dynamic_peers.toml")));
        let told = Told::default();
        let spawn_fn = spawner(&told);
        let (state, event_rx, event_tx, stop_senders, incoming_senders, keys) =
            build_daemon(&cfg, spawn_fn.clone()).await;
        let (commands, command_rx) = mpsc::channel(8);
        tokio::spawn(run_command_processor(
            command_rx,
            Arc::clone(&state),
            Arc::clone(&stop_senders),
            incoming_senders,
            keys,
            event_tx.clone(),
            spawn_fn,
            SpawnConfig {
                close_drains: ironbgp_session::transport::CloseDrains::default(),
                local_as: LOCAL_AS,
                local_bgp_id: cfg.daemon.bgp_id,
                hold_time: 90,
                graceful_restart_time: cfg.daemon.graceful_restart_time,
                first_open_restart: SpawnConfig::first_open_restart(&cfg),
                first_open_forwarding: SpawnConfig::first_open_forwarding(&cfg),
                confederation_id: None,
                md5_enforcement: cfg.daemon.tcp_md5_enforcement.into(),
            },
            Some(Arc::clone(&store)),
        ));
        tokio::spawn(super::run_event_loop(
            event_rx,
            Arc::clone(&state),
            stop_senders,
            None,
        ));
        Self {
            state,
            commands,
            events: event_tx,
            told,
            store,
            _dir: dir,
        }
    }

    /// Calls AddPeer for [`PEER`], with `request`'s limits, and returns once
    /// the command processor has finished with it.
    async fn add_peer(&self, request: AddPeerRequest) {
        let service = grpc::peer_service_for_tests(
            Arc::clone(&self.state),
            self.commands.clone(),
            Arc::default(),
        );
        service
            .add_peer(Request::new(AddPeerRequest {
                address: PEER.to_string(),
                remote_as: PEER_AS,
                // Accept everything, so that every prefix counts.
                import_default: crate::proto::PolicyAction::Accept as i32,
                ..request
            }))
            .await
            .expect("AddPeer");
        self.processed().await;
    }

    /// Returns once the command processor has handled every command sent
    /// before: it handles them in order, and answers this one when it comes
    /// to it (`replay_timeout = 0`, so it changes nothing).
    async fn processed(&self) {
        let (reply, answered) = oneshot::channel();
        self.commands
            .send(DaemonCommand::CompleteReplay(reply))
            .await
            .unwrap();
        tokio::time::timeout(TIMEOUT, answered)
            .await
            .expect("the command processor answered")
            .unwrap();
    }

    async fn send(&self, event: SessionEvent) {
        self.events.send((peer_ip(), event)).await.unwrap();
    }

    /// The session comes up with both unicast families (RFC 4760).
    async fn establish(&self) {
        self.send(SessionEvent::Established(SessionInfo {
            peer_as: PEER_AS,
            peer_bgp_id: PEER,
            hold_time: 90,
            peer_capabilities: vec![
                Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
                Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            ],
            peer_type: PeerType::External,
            local_addr: Some(IpAddr::V4(super::tests::INJECTED_LOCAL_V4)),
            without_capabilities: false,
            updates: None,
            connection: None,
        }))
        .await;
    }

    /// The prefixes held from the peer, IPv4 and IPv6.
    async fn held(&self) -> (usize, usize) {
        let s = self.state.read().await;
        (
            s.adj_ribs_in
                .get(&peer_ip())
                .map_or(0, ironbgp_rib::AdjRibIn::len),
            s.adj_ribs_in_v6
                .get(&peer_ip())
                .map_or(0, ironbgp_rib::AdjRibIn::len),
        )
    }

    /// Waits until the event loop has handled every event sent before: until
    /// the peer's Adj-RIB-In holds `expected`. Events are handled in order, a
    /// Cease included, so nothing sent earlier is still to come after this.
    async fn wait_for_held(&self, expected: (usize, usize)) {
        tokio::time::timeout(TIMEOUT, async {
            while self.held().await != expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("the Adj-RIB-In never held {expected:?}");
        });
    }

    /// What the peer's session has been sent so far, without waiting.
    fn sent(&self) -> Vec<SessionCommand> {
        let mut told = self.told.lock().unwrap();
        let received = told.get_mut(&peer_ip()).expect("a session was spawned");
        std::iter::from_fn(|| received.try_recv().ok()).collect()
    }

    /// Waits for the session to be sent the RFC 4486 §4 Cease.
    async fn expect_max_prefix_cease(&self) {
        let mut received = self
            .told
            .lock()
            .unwrap()
            .remove(&peer_ip())
            .expect("a session was spawned");
        let found = tokio::time::timeout(TIMEOUT, async {
            while let Some(command) = received.recv().await {
                if is_max_prefix_cease(&command) {
                    return;
                }
            }
            panic!("the session's command channel closed without a Cease");
        })
        .await;
        assert!(
            found.is_ok(),
            "no Cease/Maximum Number of Prefixes Reached was sent (RFC 4486 §4)"
        );
    }
}

fn is_max_prefix_cease(command: &SessionCommand) -> bool {
    matches!(
        command,
        SessionCommand::Notification(n)
            if n.error == NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached)
    )
}

fn v4_update(prefixes: &[&str]) -> SessionEvent {
    SessionEvent::RouteUpdate(UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(PEER_AS)])),
            PathAttribute::NextHop(PEER),
        ],
        announced: prefixes
            .iter()
            .map(|p| p.parse::<Nlri<Ipv4Addr>>().unwrap())
            .collect(),
    })
}

fn v6_update(prefixes: &[&str]) -> SessionEvent {
    SessionEvent::RouteUpdate(UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(PEER_AS)])),
            PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6("2001:db8::2".parse::<Ipv6Addr>().unwrap()),
                prefixes: prefixes
                    .iter()
                    .map(|p| Prefix::V6(p.parse().unwrap()))
                    .collect(),
            }),
        ],
        announced: vec![],
    })
}

const THREE_V4: [&str; 3] = ["198.51.100.0/24", "203.0.113.0/24", "192.0.2.128/25"];
const THREE_V6: [&str; 3] = ["2001:db8:1::/48", "2001:db8:2::/48", "2001:db8:3::/48"];

/// RFC 4486 §4: a limit of 2 from AddPeer lets 2 prefixes stay and sends
/// the Cease at the third; without `max_prefixes_restart` the session is held
/// down.
#[tokio::test]
async fn an_api_peer_over_its_ipv4_limit_is_sent_the_cease() {
    let daemon = Daemon::start().await;
    daemon
        .add_peer(AddPeerRequest {
            max_prefixes_v4: Some(2),
            ..Default::default()
        })
        .await;
    daemon.establish().await;

    // At the bound: nothing is sent.
    daemon.send(v4_update(&THREE_V4[..2])).await;
    daemon.wait_for_held((2, 0)).await;
    assert!(
        !daemon.sent().iter().any(is_max_prefix_cease),
        "a peer at its limit was sent the Cease"
    );

    daemon.send(v4_update(&THREE_V4[2..])).await;
    daemon.expect_max_prefix_cease().await;
    let s = daemon.state.read().await;
    assert!(
        s.max_prefix_latched.contains(&peer_ip()),
        "no max_prefixes_restart: held down until StartPeer"
    );
}

/// The IPv6 limit is its own: three IPv4 prefixes pass under an IPv6 limit
/// of 2, and the third IPv6 prefix is the one that sends the Cease.
#[tokio::test]
async fn an_api_peer_over_its_ipv6_limit_is_sent_the_cease() {
    let daemon = Daemon::start().await;
    daemon
        .add_peer(AddPeerRequest {
            max_prefixes_v6: Some(2),
            ..Default::default()
        })
        .await;
    daemon.establish().await;

    daemon.send(v4_update(&THREE_V4)).await;
    daemon.send(v6_update(&THREE_V6[..2])).await;
    daemon.wait_for_held((3, 2)).await;
    assert!(
        !daemon.sent().iter().any(is_max_prefix_cease),
        "IPv4 prefixes counted against the IPv6 limit, or 2 exceeded 2"
    );

    daemon.send(v6_update(&THREE_V6[2..])).await;
    daemon.expect_max_prefix_cease().await;
}

/// The control: the same UPDATEs to a peer whose request sets no limit.
#[tokio::test]
async fn a_peer_added_without_limits_is_not_limited() {
    let daemon = Daemon::start().await;
    daemon.add_peer(AddPeerRequest::default()).await;
    daemon.establish().await;

    daemon.send(v4_update(&THREE_V4)).await;
    daemon.send(v6_update(&THREE_V6)).await;
    daemon.wait_for_held((3, 3)).await;
    assert!(
        !daemon.sent().iter().any(is_max_prefix_cease),
        "a peer with no limit was sent the Cease"
    );
    let s = daemon.state.read().await;
    assert!(!s.max_prefix_latched.contains(&peer_ip()));
    assert!(!s.max_prefix_idle.contains_key(&peer_ip()));
}

/// `max_prefixes_restart` from the request: the session is to start again
/// after that wait instead of being held down. An hour, so that it cannot
/// come round while the test runs.
#[tokio::test]
async fn the_restart_wait_from_the_request_is_honoured() {
    let daemon = Daemon::start().await;
    daemon
        .add_peer(AddPeerRequest {
            max_prefixes_v4: Some(1),
            max_prefixes_restart: Some(3600),
            ..Default::default()
        })
        .await;
    daemon.establish().await;

    daemon.send(v4_update(&THREE_V4[..2])).await;
    daemon.expect_max_prefix_cease().await;
    let s = daemon.state.read().await;
    let restart_at = s
        .max_prefix_idle
        .get(&peer_ip())
        .copied()
        .expect("a restart is scheduled");
    let wait = restart_at.saturating_duration_since(std::time::Instant::now());
    assert!(
        wait > Duration::from_secs(3500) && wait <= Duration::from_secs(3600),
        "the restart is {wait:?} away, not the hour asked for"
    );
    assert!(!s.max_prefix_latched.contains(&peer_ip()));
}

/// A peer added through the API is saved with its limits, so that it has
/// them again after a restart (PERSISTENCE.md: AddPeer is DURABLE for an
/// address the config file does not name).
#[tokio::test]
async fn the_limits_are_saved_with_the_peer() {
    let daemon = Daemon::start().await;
    daemon
        .add_peer(AddPeerRequest {
            max_prefixes_v4: Some(10),
            max_prefixes_v6: Some(20),
            max_prefixes_restart: Some(30),
            ..Default::default()
        })
        .await;

    let saved = daemon.store.load().expect("the sidecar reads back");
    let peer = saved
        .peers
        .iter()
        .find(|p| p.address == peer_ip())
        .expect("the peer was saved");
    assert_eq!(
        (
            peer.max_prefixes_v4,
            peer.max_prefixes_v6,
            peer.max_prefixes_restart
        ),
        (Some(10), Some(20), Some(30))
    );
}
