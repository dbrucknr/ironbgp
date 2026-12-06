// daemon/stalled_peer_tests.rs — a peer whose outbound queue is full gets the
// change once there is room, on the same session, whatever made the daemon
// send to it (#281).
//
// RFC 4271 has no rule that closes a session because the local queue toward
// the peer is full, and RFC 4486 §4's Cease / "Out of Resources" is for a
// speaker that has run out of resources, which a peer that is reading does not
// cause. The SendHoldTimer (RFC 9687 §4) closes a session whose peer reads
// nothing. So a full queue only delays: the change waits, owed, and is sent
// once there is room, built from the Adj-RIB-Out at that time. RFC 4271 §3.1:
// the peer's table is what the UPDATEs leave it holding, so the oracle is that
// table, on the session that was up all along.
//
// Before #281 such a change was dropped and the session reset; these tests
// then checked that the reset came promptly. They now check it does not come.
//
// Each test runs the gRPC server, its client, the event loop, the command
// processor and real sessions to two hand-driven peers on loopback:
//
// - `constrained` (127.0.0.1): its outbound queue has no free slot while the
//   request is made, as if it had stopped reading.
// - `healthy` (::1): reads normally. A route reflector client, so that the
//   routes it announces are advertised to `constrained`.
//
// Both are iBGP, so no advertisement is held back by the MinRouteAdvertisement
// interval and its timer has nothing to do. After the request the peers send
// nothing and no further request is made, so nothing but the room returning
// can bring the change. The queue is filled by reserving its slots, so this
// does not depend on how fast anything runs.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use pathvector_client::types::{Origin as ApiOrigin, OriginateRouteParams, SessionState};
use pathvector_client::{DaemonClient, PathvectorClient};
use pathvector_session::message::{
    BgpMessage, Capability, OpenMessage, PathAttribute, UpdateMessage,
};
use pathvector_session::transport::{
    self, SessionCommand, SessionConfig, SessionEvent, SpawnedSessionHandle, TerminationReason,
};
use pathvector_types::{AsPath, Asn, Community, Nlri, Origin, PeerType};
use tokio::net::TcpListener;
use tokio::sync::{RwLock, mpsc};

use super::peer::run_command_processor;
use super::session_restart_tests::PeerConn;
use super::{DaemonCommand, DaemonState, SpawnConfig, build_daemon, run_event_loop};
use crate::{config, grpc, management::ManagementListener};

/// The AS in originated routes' communities. The daemon's own AS differs per
/// test, see [`Harness::start`].
const LOCAL_AS: u32 = 65001;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const CONSTRAINED: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const CONSTRAINED_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const HEALTHY: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);
const HEALTHY_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 3);
/// The shortest wait before a redial that the session allows.
const CONNECT_RETRY: Duration = transport::MIN_CONNECT_RETRY_TIME;
/// How long any one step may take. Shorter than the MRAI tick (15 s).
const TIMEOUT: Duration = Duration::from_secs(5);
const NEXT_HOP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

fn nlri(s: &str) -> Nlri<Ipv4Addr> {
    s.parse().unwrap()
}

// ── Routes and tables ────────────────────────────────────────────────────

/// The attributes of one route, in a fixed order.
type Attributes = Vec<String>;

/// What a peer holds from its current session.
type Table = BTreeMap<Nlri<Ipv4Addr>, Attributes>;

fn attributes(list: &[PathAttribute]) -> Attributes {
    let mut list: Vec<String> = list.iter().map(|a| format!("{a:?}")).collect();
    list.sort();
    list
}

fn apply(table: &mut Table, update: &UpdateMessage) {
    for prefix in &update.withdrawn {
        table.remove(prefix);
    }
    for &prefix in &update.announced {
        table.insert(prefix, attributes(&update.attributes));
    }
}

/// A route this daemon originates, as a request and as an iBGP peer must see it.
#[derive(Clone, Copy)]
struct Originated {
    prefix: &'static str,
    community: u16,
    local_pref: u32,
    med: u32,
}

const fn originated(prefix: &'static str, community: u16) -> Originated {
    Originated {
        prefix,
        community,
        local_pref: 150,
        med: 20,
    }
}

const FIRST: Originated = originated("10.1.0.0/16", 1);
const SECOND: Originated = originated("10.2.0.0/16", 2);
const THIRD: Originated = originated("10.3.0.0/16", 3);
const FOURTH: Originated = originated("10.4.0.0/16", 4);
/// `FIRST` with every attribute a request can change, changed.
const FIRST_REPLACED: Originated = Originated {
    prefix: "10.1.0.0/16",
    community: 11,
    local_pref: 200,
    med: 5,
};
/// Originated after recovery, to read both peers up to a known point.
const MARKER: Originated = originated("10.255.0.0/16", 255);
/// Announced by the healthy peer, and reflected to the constrained one.
const LEARNED: &str = "10.9.0.0/16";

impl Originated {
    fn params(self) -> OriginateRouteParams {
        OriginateRouteParams {
            prefix: self.prefix.to_owned(),
            next_hop: NEXT_HOP.to_string(),
            origin: ApiOrigin::Igp,
            communities: vec![(LOCAL_AS << 16) | u32::from(self.community)],
            large_communities: vec![],
            extended_communities: vec![],
            local_pref: Some(self.local_pref),
            med: Some(self.med),
            next_hop_requirement: Default::default(),
        }
    }

    fn entry(self) -> (Nlri<Ipv4Addr>, Attributes) {
        let community = Community::from((LOCAL_AS << 16) | u32::from(self.community));
        (
            nlri(self.prefix),
            attributes(&[
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![])),
                PathAttribute::NextHop(NEXT_HOP),
                PathAttribute::Med(self.med),
                PathAttribute::LocalPref(self.local_pref),
                PathAttribute::Communities(vec![community]),
            ]),
        )
    }
}

fn learned_attributes() -> Vec<PathAttribute> {
    vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::from_sequence(vec![])),
        PathAttribute::NextHop(NEXT_HOP),
        PathAttribute::LocalPref(100),
    ]
}

/// [`LEARNED`] as reflected (RFC 4456 §8).
fn reflected() -> (Nlri<Ipv4Addr>, Attributes) {
    let mut list = learned_attributes();
    list.push(PathAttribute::OriginatorId(HEALTHY_ID));
    list.push(PathAttribute::ClusterList(vec![u32::from(LOCAL_ID)]));
    (nlri(LEARNED), attributes(&list))
}

fn table(routes: &[Originated]) -> Table {
    routes.iter().map(|r| r.entry()).collect()
}

fn with_reflected(routes: &[Originated]) -> Table {
    let mut table = table(routes);
    table.extend([reflected()]);
    table
}

// ── The peers ────────────────────────────────────────────────────────────

struct Peer {
    listener: TcpListener,
    id: Ipv4Addr,
    /// The AS it shares with the daemon.
    asn: u32,
    conn: Option<PeerConn>,
    table: Table,
}

impl Peer {
    async fn bind(address: IpAddr, id: Ipv4Addr) -> Self {
        Self {
            listener: TcpListener::bind((address, 0)).await.unwrap(),
            id,
            asn: 0,
            conn: None,
            table: Table::new(),
        }
    }

    fn conn(&mut self) -> &mut PeerConn {
        self.conn.as_mut().expect("no session")
    }

    /// Accepts the session's next dial and reads the table dump that follows.
    async fn connect(&mut self) {
        let (stream, _) = tokio::time::timeout(TIMEOUT, self.listener.accept())
            .await
            .expect("the session never dialled the peer")
            .unwrap();
        let mut conn = PeerConn::receive_open(stream).await;
        conn.send(BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: u16::try_from(self.asn).unwrap(),
            hold_time: 90,
            bgp_id: self.id,
            capabilities: vec![Capability::FourByteAsn(self.asn)],
        }))
        .await;
        assert!(matches!(conn.recv().await, BgpMessage::Keepalive));
        conn.send(BgpMessage::Keepalive).await;
        self.conn = Some(conn);
        self.table.clear();
        loop {
            let update = self.next_update().await;
            if update.withdrawn.is_empty()
                && update.attributes.is_empty()
                && update.announced.is_empty()
            {
                return;
            }
            apply(&mut self.table, &update);
        }
    }

    /// The next UPDATE. Panics on a NOTIFICATION.
    async fn next_update(&mut self) -> UpdateMessage {
        loop {
            match self.conn().recv().await {
                BgpMessage::Update(update) => return update,
                BgpMessage::Keepalive => {}
                other => panic!("expected an UPDATE, got {other:?}"),
            }
        }
    }

    /// Reads UPDATEs until the table is `expected`.
    async fn expect_table(&mut self, expected: &Table) {
        let started = Instant::now();
        while self.table != *expected {
            assert!(
                started.elapsed() < TIMEOUT,
                "table is {:?}, expected {expected:?}",
                self.table
            );
            let update = self.next_update().await;
            apply(&mut self.table, &update);
        }
    }
}

// ── The daemon ───────────────────────────────────────────────────────────

struct Harness {
    api: PathvectorClient,
    state: Arc<RwLock<DaemonState>>,
    metrics: Snapshotter,
    constrained: Peer,
    healthy: Peer,
    _recorder: metrics::LocalRecorderGuard<'static>,
}

/// A configuration with the given peers, as `(address, port, remote AS, route
/// reflector client)`. Parsed, so that new settings take their defaults.
fn configuration(local_as: u32, peers: &[(IpAddr, u16, u32, bool)]) -> config::Config {
    let mut text =
        format!("[daemon]\nlocal_as = {local_as}\nbgp_id = \"{LOCAL_ID}\"\nbgp_port = 0\n");
    for (address, port, remote_as, is_rr_client) in peers {
        write!(
            text,
            "[[peers]]\naddress = \"{address}\"\nport = {port}\nremote_as = {remote_as}\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n\
             is_rr_client = {is_rr_client}\n"
        )
        .unwrap();
    }
    toml::from_str(&text).unwrap()
}

/// Serves the management API as `run_with` does and returns a client for it.
async fn serve_management(
    local_as: u32,
    state: &Arc<RwLock<DaemonState>>,
    commands: mpsc::Sender<DaemonCommand>,
    stop_senders: &Arc<Mutex<HashMap<IpAddr, mpsc::Sender<SessionCommand>>>>,
) -> PathvectorClient {
    let started = Instant::now();
    loop {
        // `serve` binds the port itself, so one is found first. If something
        // else takes it in between, `serve` returns and another is tried;
        // `local_as` tells this daemon from another test's on that port.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let listener = ManagementListener::load(
            &config::ManagementConfig::default(),
            port,
            std::path::Path::new("."),
        )
        .unwrap_or_else(|e| panic!("default [daemon.management]: {e}"));
        let server = tokio::spawn(grpc::serve(
            Arc::clone(state),
            listener,
            commands.clone(),
            Arc::clone(stop_senders),
        ));
        while !server.is_finished() {
            assert!(started.elapsed() < TIMEOUT, "the API never answered");
            let mut client = PathvectorClient::connect(format!("http://127.0.0.1:{port}")).unwrap();
            let ours = |p: Vec<pathvector_client::types::PeerState>| {
                p.len() == 2 && p.iter().all(|p| p.local_as == local_as)
            };
            if client.list_peers().await.is_ok_and(ours) {
                return client;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Harness {
    /// Both sessions Established, `FIRST` and `SECOND` originated through the
    /// API, and `LEARNED` announced by the healthy peer, all of it received.
    async fn start() -> Self {
        // The tests run on one thread, so a thread-local recorder sees all.
        let recorder: &'static DebuggingRecorder = Box::leak(Box::default());
        let metrics = recorder.snapshotter();
        let guard = metrics::set_default_local_recorder(recorder);

        let mut constrained = Peer::bind(CONSTRAINED, CONSTRAINED_ID).await;
        let mut healthy = Peer::bind(HEALTHY, HEALTHY_ID).await;
        let port = |p: &Peer| p.listener.local_addr().unwrap().port();
        // Held for the whole test, so no other test has this number.
        let local_as = u32::from(port(&constrained));
        constrained.asn = local_as;
        healthy.asn = local_as;
        let cfg = configuration(
            local_as,
            &[
                (CONSTRAINED, port(&constrained), local_as, false),
                (HEALTHY, port(&healthy), local_as, true),
            ],
        );
        let spawn = |mut session: SessionConfig| -> SpawnedSessionHandle {
            session.connect_retry_time = CONNECT_RETRY;
            transport::spawn(session)
        };
        let (state, event_rx, event_tx, stop_senders, incoming, md5) =
            build_daemon(&cfg, spawn).await;
        tokio::spawn(run_event_loop(
            event_rx,
            Arc::clone(&state),
            Arc::clone(&stop_senders),
            None,
        ));
        let (commands, command_rx) = mpsc::channel(4);
        tokio::spawn(run_command_processor(
            command_rx,
            Arc::clone(&state),
            Arc::clone(&stop_senders),
            incoming,
            md5,
            event_tx,
            spawn,
            SpawnConfig {
                close_drains: pathvector_session::transport::CloseDrains::default(),
                local_as,
                local_bgp_id: LOCAL_ID,
                hold_time: 90,
                graceful_restart_time: 0,
                configured_restarting: false,
                first_open_forwarding: crate::daemon::gr_local::ForwardingState::NotPreserved,
                confederation_id: None,
                startup_instant: Instant::now(),
                md5_enforcement: cfg.daemon.tcp_md5_enforcement.into(),
            },
            None,
        ));
        let api = serve_management(local_as, &state, commands, &stop_senders).await;

        let mut this = Self {
            api,
            state,
            metrics,
            constrained,
            healthy,
            _recorder: guard,
        };
        this.constrained.connect().await;
        this.healthy.connect().await;
        this.api
            .originate_routes(vec![FIRST.params(), SECOND.params()])
            .await
            .unwrap();
        this.healthy
            .conn()
            .send(BgpMessage::Update(UpdateMessage {
                withdrawn: vec![],
                attributes: learned_attributes(),
                announced: vec![nlri(LEARNED)],
            }))
            .await;
        this.constrained
            .expect_table(&with_reflected(&[FIRST, SECOND]))
            .await;
        this.healthy.expect_table(&table(&[FIRST, SECOND])).await;
        this
    }

    /// Takes every slot of the constrained peer's outbound queue until the
    /// returned permits are dropped.
    async fn constrain(&self) -> Vec<mpsc::OwnedPermit<UpdateMessage>> {
        let sender = self.state.read().await.update_senders[&CONSTRAINED].clone();
        let permits: Vec<_> =
            std::iter::from_fn(|| sender.clone().try_reserve_owned().ok()).collect();
        assert_eq!(permits.len(), sender.max_capacity(), "channel not drained");
        permits
    }

    /// While the permits are held the constrained peer is sent nothing; once
    /// they are dropped it is sent the change, on the same session, and holds
    /// exactly `expected`. Its session is never reset.
    async fn assert_recovers(
        &mut self,
        permits: Vec<mpsc::OwnedPermit<UpdateMessage>>,
        expected: &Table,
    ) {
        let before = self.constrained.table.clone();
        // Full means wait: nothing, and in particular no NOTIFICATION.
        let quiet = Instant::now() + Duration::from_millis(300);
        while let Ok(message) =
            tokio::time::timeout_at(quiet.into(), self.constrained.conn().recv()).await
        {
            assert!(
                matches!(message, BgpMessage::Keepalive),
                "sent while the queue was full: {message:?}"
            );
        }
        assert_eq!(self.constrained.table, before);
        assert_eq!(
            self.peer_state(CONSTRAINED).await.0,
            SessionState::Established
        );

        drop(permits);
        self.constrained.expect_table(expected).await;
        assert_eq!(
            self.peer_state(CONSTRAINED).await,
            (
                SessionState::Established,
                u32::try_from(expected.len()).unwrap()
            )
        );
        assert_eq!(self.terminated(CONSTRAINED), []);
        assert_eq!(self.established(CONSTRAINED), 1);
    }

    /// The healthy peer is on its first session and holds exactly `expected`.
    ///
    /// A marker route is originated first, and each peer read up to it, so that
    /// anything sent before it has arrived too. `constrained_exports` is false
    /// where the policy now sends the constrained peer nothing.
    async fn assert_unaffected(&mut self, mut expected: Table, constrained_exports: bool) {
        self.api.originate_route(MARKER.params()).await.unwrap();
        if constrained_exports {
            let mut constrained = self.constrained.table.clone();
            constrained.extend([MARKER.entry()]);
            self.constrained.expect_table(&constrained).await;
        }
        expected.extend([MARKER.entry()]);
        self.healthy.expect_table(&expected).await;
        assert_eq!(self.peer_state(HEALTHY).await.0, SessionState::Established);
        assert_eq!(self.terminated(HEALTHY), []);
        assert_eq!(self.established(HEALTHY), 1);
    }

    /// `session_state` and `prefixes_advertised`, as the API reports them.
    async fn peer_state(&mut self, peer: IpAddr) -> (SessionState, u32) {
        let state = self.api.get_peer(peer).await.unwrap();
        (state.session_state, state.prefixes_advertised)
    }

    /// `pathvectord_bgp_sessions_terminated_total` for `peer`, by reason.
    fn terminated(&self, peer: IpAddr) -> Vec<(String, u64)> {
        self.counters("pathvectord_bgp_sessions_terminated_total", peer)
    }

    /// `pathvectord_bgp_sessions_established_total` for `peer`.
    fn established(&self, peer: IpAddr) -> u64 {
        self.counters("pathvectord_bgp_sessions_established_total", peer)
            .iter()
            .map(|(_, n)| n)
            .sum()
    }

    fn counters(&self, name: &str, peer: IpAddr) -> Vec<(String, u64)> {
        let peer = peer.to_string();
        self.metrics
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(key, _, _, value)| {
                let (_, key) = key.into_parts();
                let label = |name: &str| {
                    key.labels()
                        .find(|l| l.key() == name)
                        .map(|l| l.value().to_owned())
                };
                match value {
                    DebugValue::Counter(n)
                        if key.name() == name && label("peer") == Some(peer.clone()) =>
                    {
                        Some((label("reason").unwrap_or_default(), n))
                    }
                    _ => None,
                }
            })
            .filter(|(_, n)| *n > 0)
            .collect()
    }
}

// ── Origination and withdrawal ───────────────────────────────────────────

#[tokio::test]
async fn originate_route_to_a_full_queue_is_delivered_later() {
    let mut daemon = Harness::start().await;
    let permits = daemon.constrain().await;
    daemon.api.originate_route(THIRD.params()).await.unwrap();

    daemon
        .assert_recovers(permits, &with_reflected(&[FIRST, SECOND, THIRD]))
        .await;
    daemon
        .assert_unaffected(table(&[FIRST, SECOND, THIRD]), true)
        .await;
}

#[tokio::test]
async fn originate_routes_to_a_full_queue_are_delivered_later_with_replaced_attributes() {
    let mut daemon = Harness::start().await;
    let permits = daemon.constrain().await;
    daemon
        .api
        .originate_routes(vec![
            FIRST_REPLACED.params(),
            THIRD.params(),
            FOURTH.params(),
        ])
        .await
        .unwrap();

    let routes = [FIRST_REPLACED, SECOND, THIRD, FOURTH];
    daemon
        .assert_recovers(permits, &with_reflected(&routes))
        .await;
    daemon.assert_unaffected(table(&routes), true).await;
}

#[tokio::test]
async fn withdraw_originated_route_to_a_full_queue_leaves_nothing_stale() {
    let mut daemon = Harness::start().await;
    let permits = daemon.constrain().await;
    daemon
        .api
        .withdraw_originated_route(FIRST.prefix)
        .await
        .unwrap();

    daemon
        .assert_recovers(permits, &with_reflected(&[SECOND]))
        .await;
    daemon.assert_unaffected(table(&[SECOND]), true).await;
}

#[tokio::test]
async fn withdraw_originated_routes_to_a_full_queue_leaves_nothing_stale() {
    let mut daemon = Harness::start().await;
    let permits = daemon.constrain().await;
    daemon
        .api
        .withdraw_originated_routes(vec![FIRST.prefix.to_owned(), SECOND.prefix.to_owned()])
        .await
        .unwrap();

    daemon.assert_recovers(permits, &with_reflected(&[])).await;
    daemon.assert_unaffected(table(&[]), true).await;
}

// ── Policy re-evaluation ─────────────────────────────────────────────────

#[tokio::test]
async fn set_export_default_reject_to_a_full_queue_leaves_nothing_stale() {
    let mut daemon = Harness::start().await;
    let permits = daemon.constrain().await;
    daemon
        .api
        .set_export_default(&CONSTRAINED.to_string(), false)
        .await
        .unwrap();

    daemon.assert_recovers(permits, &Table::new()).await;
    daemon
        .assert_unaffected(table(&[FIRST, SECOND]), false)
        .await;
}

#[tokio::test]
async fn set_export_default_accept_to_a_full_queue_is_delivered_later() {
    let mut daemon = Harness::start().await;
    daemon
        .api
        .set_export_default(&CONSTRAINED.to_string(), false)
        .await
        .unwrap();
    daemon.constrained.expect_table(&Table::new()).await;
    let permits = daemon.constrain().await;
    daemon
        .api
        .set_export_default(&CONSTRAINED.to_string(), true)
        .await
        .unwrap();

    daemon
        .assert_recovers(permits, &with_reflected(&[FIRST, SECOND]))
        .await;
    daemon
        .assert_unaffected(table(&[FIRST, SECOND]), true)
        .await;
}

/// The healthy peer's import policy changes, so its route is withdrawn from the
/// constrained peer.
#[tokio::test]
async fn set_import_default_reject_to_a_full_queue_leaves_nothing_stale() {
    let mut daemon = Harness::start().await;
    let permits = daemon.constrain().await;
    daemon
        .api
        .set_import_default(&HEALTHY.to_string(), false)
        .await
        .unwrap();

    daemon
        .assert_recovers(permits, &table(&[FIRST, SECOND]))
        .await;
    daemon
        .assert_unaffected(table(&[FIRST, SECOND]), true)
        .await;
}

#[tokio::test]
async fn set_import_default_accept_to_a_full_queue_is_delivered_later() {
    let mut daemon = Harness::start().await;
    daemon
        .api
        .set_import_default(&HEALTHY.to_string(), false)
        .await
        .unwrap();
    daemon
        .constrained
        .expect_table(&table(&[FIRST, SECOND]))
        .await;
    let permits = daemon.constrain().await;
    daemon
        .api
        .set_import_default(&HEALTHY.to_string(), true)
        .await
        .unwrap();

    daemon
        .assert_recovers(permits, &with_reflected(&[FIRST, SECOND]))
        .await;
    daemon
        .assert_unaffected(table(&[FIRST, SECOND]), true)
        .await;
}

// ── Peer removal ─────────────────────────────────────────────────────────

/// The removed peer's route is withdrawn from the constrained peer by the event
/// loop, in the handler for its session's `Terminated`, which returns before
/// the end of the batch. The peer removed is the healthy one, so there is no
/// third peer to show isolation with here.
#[tokio::test]
async fn remove_peer_with_a_full_queue_leaves_nothing_stale() {
    let mut daemon = Harness::start().await;
    let permits = daemon.constrain().await;
    daemon.api.remove_peer(HEALTHY).await.unwrap();

    daemon
        .assert_recovers(permits, &table(&[FIRST, SECOND]))
        .await;
}

// ── A teardown no request asked for ──────────────────────────────────────

/// The same path as above when the session is simply lost: the withdrawal
/// the other peer is owed waits for room in its queue, and no command is sent
/// to its session.
#[tokio::test]
async fn a_lost_session_with_the_other_peers_queue_full_resets_nothing() {
    let source = Ipv4Addr::new(10, 0, 0, 2);
    let slow = Ipv4Addr::new(10, 0, 0, 3);
    let (source_tx, _source_rx) = mpsc::channel(64);
    let (slow_tx, mut slow_rx) = mpsc::channel(64);
    let mut state = DaemonState::new(
        LOCAL_AS,
        LOCAL_ID,
        None,
        None,
        None,
        &configuration(
            LOCAL_AS,
            &[
                (IpAddr::V4(source), 179, 65002, false),
                (IpAddr::V4(slow), 179, 65003, false),
            ],
        )
        .peers,
        HashMap::from([
            (IpAddr::V4(source), source_tx),
            (IpAddr::V4(slow), slow_tx.clone()),
        ]),
        vec![],
    );
    for (address, asn) in [(source, 65002), (slow, 65003)] {
        state.on_established(
            IpAddr::V4(address),
            address,
            PeerType::External,
            asn,
            90,
            &[],
            None,
        );
    }
    let announce = UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
            PathAttribute::NextHop(source),
        ],
        announced: vec![nlri(LEARNED)],
    };
    assert!(
        state
            .on_route_update(IpAddr::V4(source), announce)
            .is_none()
    );
    state.flush_pending();
    while slow_rx.try_recv().is_ok() {}
    let full: Vec<_> = std::iter::from_fn(|| slow_tx.clone().try_reserve_owned().ok()).collect();

    let (slow_commands_tx, mut slow_commands) = mpsc::channel(8);
    let stop_senders = Arc::new(Mutex::new(HashMap::from([(
        IpAddr::V4(slow),
        slow_commands_tx,
    )])));
    // Kept open, so the loop is idle after the event rather than finished.
    let (event_tx, event_rx) = mpsc::channel(1);
    tokio::spawn(run_event_loop(
        event_rx,
        Arc::new(RwLock::new(state)),
        stop_senders,
        None,
    ));
    event_tx
        .send((
            IpAddr::V4(source),
            SessionEvent::Terminated(TerminationReason::Unclean),
        ))
        .await
        .unwrap();

    // Nothing for the slow peer's session to do: it is not reset.
    assert!(
        tokio::time::timeout(Duration::from_millis(500), slow_commands.recv())
            .await
            .is_err(),
        "a command was sent to the peer whose queue is full"
    );
    // Room: the withdrawal goes out.
    drop(full);
    let update = tokio::time::timeout(TIMEOUT, slow_rx.recv())
        .await
        .expect("the withdrawal never went out")
        .unwrap();
    assert_eq!(update.withdrawn, vec![nlri(LEARNED)]);
    assert!(slow_commands.try_recv().is_err());
}
