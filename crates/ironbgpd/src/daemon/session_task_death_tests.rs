// daemon/session_task_death_tests.rs — GH #223: a peer's session task dies
// while the peer stays configured.
//
// The sessions here are real (`transport::spawn_with`): the FSM, the session
// task and its event stream are production code. Only the transport is the
// test's, over loopback TCP, and it injects the failure: once armed, its reader
// panics in the session task on the next message the peer sends. The far end
// of each connection is played by the test (`PeerConn`), so what a peer is
// told is read off the wire.
//
// Oracles, independent of the implementation:
// - RFC 4271 §8.2.2 (Established, Event 18 TcpConnectionFails): the local
//   system "deletes all routes associated with this connection"; §9.2: a
//   route that is no longer feasible is withdrawn from the other peers.
// - RFC 4724 §4.2: "When the Receiving Speaker detects termination of the TCP
//   session for a BGP session with a peer that has advertised the Graceful
//   Restart Capability, it MUST retain the routes received from the peer ...
//   and MUST mark them as stale routing information."
// - ADR-032: the replacement is spawned after a delay that doubles with each
//   death in a row, and the peer is reported degraded until it is Established
//   again.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use ironbgp_rib::RouteBuilder;
use ironbgp_session::framing::{BgpCodec, FramingError};
use ironbgp_session::message::{
    BgpMessage, Capability, GracefulRestartFamily, OpenMessage, PathAttribute, UpdateMessage,
};
use ironbgp_session::transport::{
    self, BgpReader, BgpTransport, BgpWriter, MessagesWritten, SessionConfig, SpawnedSessionHandle,
};
use ironbgp_types::{AfiSafi, AsPath, Asn, NextHop, Nlri, Origin, PeerType};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{RwLock, mpsc};
use tokio_util::codec::{FramedRead, FramedWrite};

use super::peer::run_command_processor;
use super::session_restarts::RestartBackoff;
use super::{DaemonCommand, DaemonState, SpawnConfig, build_daemon, run_event_loop};
use crate::config;

const LOCAL_AS: u32 = 65001;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
/// The peer whose session task dies.
const DOOMED: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
const DOOMED_AS: u32 = 65002;
/// A peer that is told what the death changed.
const OBSERVER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
const OBSERVER_AS: u32 = 65003;
const TIMEOUT: Duration = Duration::from_secs(10);
/// The route the doomed peer announces.
const PREFIX: &str = "198.51.100.0/24";
/// A route the daemon originates, sent to both peers.
const ORIGINATED: &str = "203.0.113.0/24";

// ── The transport ────────────────────────────────────────────────────────────

/// One loopback connection; its reader panics once `armed`.
struct Wire {
    reader: PanickingReader,
    writer: Writer,
}

struct PanickingReader {
    inner: FramedRead<OwnedReadHalf, BgpCodec>,
    armed: Arc<AtomicBool>,
}

/// Writes whole messages, keeping its place across cancelled flushes.
struct Writer {
    io: OwnedWriteHalf,
    buf: Vec<u8>,
    /// Where each queued message ends in `buf`.
    ends: std::collections::VecDeque<usize>,
    written: usize,
}

impl BgpTransport for Wire {
    type Reader = PanickingReader;
    type Writer = Writer;
    fn into_split(self) -> (PanickingReader, Writer) {
        (self.reader, self.writer)
    }

    /// The loopback socket's own address, as a TCP session reports it.
    fn local_addr(&self) -> Option<std::net::IpAddr> {
        self.writer.io.local_addr().ok().map(|a| a.ip())
    }
}

impl BgpReader for PanickingReader {
    async fn recv(&mut self) -> Option<Result<BgpMessage, FramingError>> {
        let msg = self.inner.next().await;
        // Inside the session task: this is the task dying.
        assert!(
            !(msg.is_some() && self.armed.load(Ordering::SeqCst)),
            "injected session task panic (#223)"
        );
        msg
    }
}

impl BgpWriter for Writer {
    fn queue(&mut self, msg: BgpMessage) -> io::Result<usize> {
        let bytes = msg.encode();
        self.buf.extend_from_slice(&bytes);
        self.ends.push_back(self.buf.len());
        Ok(bytes.len())
    }

    async fn flush(&mut self) -> io::Result<MessagesWritten> {
        if self.ends.is_empty() {
            return Ok(MessagesWritten(0));
        }
        loop {
            let n = self.io.write(&self.buf[self.written..]).await?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.written += n;
            let mut done = 0;
            while self.ends.front().is_some_and(|&end| end <= self.written) {
                self.ends.pop_front();
                done += 1;
            }
            if self.ends.is_empty() {
                self.buf.clear();
                self.written = 0;
            }
            if done > 0 {
                return Ok(MessagesWritten(done));
            }
        }
    }
}

/// A connection handed to the test: its far end, and the switch that kills
/// the session task reading the near end.
struct Spawned {
    peer: IpAddr,
    stream: TcpStream,
    armed: Arc<AtomicBool>,
    at: Instant,
}

fn loopback_pair() -> (TcpStream, TcpStream) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let near = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (far, _) = listener.accept().unwrap();
    near.set_nonblocking(true).unwrap();
    far.set_nonblocking(true).unwrap();
    (
        TcpStream::from_std(near).unwrap(),
        TcpStream::from_std(far).unwrap(),
    )
}

/// Spawns real sessions over [`Wire`]s, handing the far ends to the test.
fn spawner(
    spawned: mpsc::UnboundedSender<Spawned>,
) -> impl Fn(SessionConfig) -> SpawnedSessionHandle + Clone {
    move |cfg: SessionConfig| {
        let (near, far) = loopback_pair();
        let armed = Arc::new(AtomicBool::new(false));
        let (r, w) = near.into_split();
        let wire = Wire {
            reader: PanickingReader {
                inner: FramedRead::new(r, BgpCodec::new()),
                armed: Arc::clone(&armed),
            },
            writer: Writer {
                io: w,
                buf: Vec::new(),
                ends: Default::default(),
                written: 0,
            },
        };
        let _ = spawned.send(Spawned {
            peer: cfg.peer_addr.ip(),
            stream: far,
            armed,
            at: Instant::now(),
        });
        transport::spawn_with(cfg, wire)
    }
}

// ── The peer ─────────────────────────────────────────────────────────────────

/// The test's end of one session's connection.
struct Peer {
    reader: FramedRead<OwnedReadHalf, BgpCodec>,
    writer: FramedWrite<OwnedWriteHalf, BgpCodec>,
    armed: Arc<AtomicBool>,
}

impl Peer {
    /// Completes the OPEN/KEEPALIVE exchange.
    async fn handshake(spawned: Spawned, asn: u32, capabilities: Vec<Capability>) -> Self {
        let (r, w) = spawned.stream.into_split();
        let mut peer = Self {
            reader: FramedRead::new(r, BgpCodec::new()),
            writer: FramedWrite::new(w, BgpCodec::new()),
            armed: spawned.armed,
        };
        assert!(matches!(peer.recv().await, Some(BgpMessage::Open(_))));
        let mut caps = vec![Capability::FourByteAsn(asn)];
        caps.extend(capabilities);
        peer.send(BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: u16::try_from(asn).unwrap(),
            hold_time: 90,
            bgp_id: Ipv4Addr::from(asn),
            capabilities: caps,
        }))
        .await;
        assert!(matches!(peer.recv().await, Some(BgpMessage::Keepalive)));
        peer.send(BgpMessage::Keepalive).await;
        peer
    }

    /// The next message; `None` once the session has closed the connection.
    async fn recv(&mut self) -> Option<BgpMessage> {
        tokio::time::timeout(TIMEOUT, self.reader.next())
            .await
            .expect("timed out waiting for a message from the session")
            .map(|m| m.expect("decode error"))
    }

    async fn send(&mut self, msg: BgpMessage) {
        self.writer.send(msg).await.expect("send to session");
    }

    async fn announce(&mut self, prefix: &str, asn: u32) {
        self.send(BgpMessage::Update(UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(asn)])),
                PathAttribute::NextHop(Ipv4Addr::new(10, 0, 0, 2)),
            ],
            announced: vec![prefix.parse().unwrap()],
        }))
        .await;
    }

    /// Kills the session task: the next message it reads panics it.
    async fn kill(&mut self) {
        self.armed.store(true, Ordering::SeqCst);
        self.send(BgpMessage::Keepalive).await;
    }

    /// Waits for the session to close the connection, skipping what it sends.
    async fn closed(&mut self) {
        while self.recv().await.is_some() {}
    }

    /// Waits for an UPDATE that withdraws or announces `prefix`, skipping
    /// KEEPALIVEs and End-of-RIB.
    async fn update_for(&mut self, prefix: &str) -> Change {
        let nlri: Nlri<Ipv4Addr> = prefix.parse().unwrap();
        loop {
            match self.recv().await {
                Some(BgpMessage::Update(u)) => {
                    if u.withdrawn.contains(&nlri) {
                        return Change::Withdrawn;
                    }
                    if u.announced.contains(&nlri) {
                        return Change::Announced;
                    }
                }
                Some(_) => {}
                None => panic!("the session closed before an UPDATE for {prefix}"),
            }
        }
    }

    /// Whether an UPDATE for `prefix` arrives within `within`.
    async fn quiet_about(&mut self, prefix: &str, within: Duration) -> bool {
        tokio::time::timeout(within, self.update_for(prefix))
            .await
            .is_err()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Change {
    Announced,
    Withdrawn,
}

fn graceful_restart() -> Vec<Capability> {
    vec![Capability::GracefulRestart {
        restart_flags: 0,
        restart_time: 120,
        families: vec![GracefulRestartFamily {
            afi_safi: AfiSafi::IPV4_UNICAST,
            forwarding_preserved: true,
        }],
    }]
}

// ── The daemon ───────────────────────────────────────────────────────────────

fn peer_config(address: IpAddr, remote_as: u32) -> config::PeerConfig {
    config::PeerConfig {
        ebgp_multihop: None,
        ttl_security_hops: None,
        address,
        port: 179,
        remote_as,
        import_default: Some(config::ImportDefault::Accept),
        export_default: Some(config::ExportDefault::Accept),
        import_default_v6: None,
        md5_password: None,
        is_rr_client: false,
        next_hop_self: false,
        originated_next_hop_v4: Default::default(),
        originated_next_hop_v6: Default::default(),
        hold_time: None,
        shutdown_message: None,
        connect_retry_time: Some(1),
        advertisement_interval: None,
        max_prefixes_v4: None,
        max_prefixes_v6: None,
        max_prefixes_restart: None,
        idle_hold_time: None,
        max_idle_hold_time: None,
        send_rate_limit: None,
        automatic_retry_limit: None,
        role: None,
        confederation_member: false,
        stale_route_time: Default::default(),
        blackhole_authorized_prefixes: None,
    }
}

fn daemon_config(graceful_restart_time: u16) -> config::Config {
    let mut cfg: config::Config = toml::from_str(&format!(
        "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n\
         graceful_restart_time = {graceful_restart_time}\n"
    ))
    .unwrap();
    cfg.peers = vec![
        peer_config(DOOMED, DOOMED_AS),
        peer_config(OBSERVER, OBSERVER_AS),
    ];
    cfg
}

struct Daemon {
    state: Arc<RwLock<DaemonState>>,
    spawned: mpsc::UnboundedReceiver<Spawned>,
    /// Connections spawned for a peer the test was not waiting on.
    parked: HashMap<IpAddr, Vec<Spawned>>,
    commands: mpsc::Sender<DaemonCommand>,
}

impl Daemon {
    /// Starts the daemon; `tune` runs on its state before any session does.
    async fn start(graceful_restart_time: u16, tune: impl FnOnce(&mut DaemonState)) -> Self {
        let (tx, spawned) = mpsc::unbounded_channel();
        let spawn_fn = spawner(tx);
        let cfg = daemon_config(graceful_restart_time);
        let (state, event_rx, event_tx, stop_senders, incoming, keys) =
            build_daemon(&cfg, spawn_fn.clone()).await;
        tune(&mut *state.write().await);
        let (commands, command_rx) = mpsc::channel(4);
        tokio::spawn(run_command_processor::<
            _,
            _,
            transport::tcp_md5::KernelTcpMd5,
        >(
            command_rx,
            Arc::clone(&state),
            Arc::clone(&stop_senders),
            incoming,
            keys,
            event_tx,
            spawn_fn,
            SpawnConfig {
                close_drains: ironbgp_session::transport::CloseDrains::default(),
                local_as: LOCAL_AS,
                local_bgp_id: LOCAL_ID,
                hold_time: 90,
                graceful_restart_time,
                first_open_restart: crate::daemon::gr_local::RestartState::NotRestarted,
                confederation_id: None,
                md5_enforcement: transport::tcp_md5::Md5Enforcement::Required,
                first_open_forwarding: crate::daemon::gr_local::ForwardingState::NotPreserved
                    .into(),
            },
            None,
        ));
        tokio::spawn(run_event_loop(
            event_rx,
            Arc::clone(&state),
            stop_senders,
            None,
        ));
        Self {
            state,
            spawned,
            parked: HashMap::new(),
            commands,
        }
    }

    /// The next connection spawned for `peer`.
    async fn next_spawn(&mut self, peer: IpAddr) -> Spawned {
        if let Some(s) = self.parked.get_mut(&peer).and_then(Vec::pop) {
            return s;
        }
        loop {
            let s = tokio::time::timeout(TIMEOUT, self.spawned.recv())
                .await
                .unwrap_or_else(|_| panic!("no session was spawned for {peer}"))
                .expect("the spawner is gone");
            if s.peer == peer {
                return s;
            }
            self.parked.entry(s.peer).or_default().push(s);
        }
    }

    /// Whether a session is spawned for `peer` within `within`.
    async fn spawns_within(&mut self, peer: IpAddr, within: Duration) -> Option<Spawned> {
        tokio::time::timeout(within, self.next_spawn(peer))
            .await
            .ok()
    }

    async fn wait_until(&self, what: &str, done: impl Fn(&DaemonState) -> bool) {
        tokio::time::timeout(TIMEOUT, async {
            while !done(&*self.state.read().await) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never {what}"));
    }

    /// Establishes both peers, the doomed one announcing [`PREFIX`], and
    /// waits until the observer has been sent it.
    async fn establish_both(&mut self, doomed_caps: Vec<Capability>) -> (Peer, Peer) {
        let s = self.next_spawn(OBSERVER).await;
        let mut observer = Peer::handshake(s, OBSERVER_AS, vec![]).await;
        let s = self.next_spawn(DOOMED).await;
        let mut doomed = Peer::handshake(s, DOOMED_AS, doomed_caps).await;
        self.wait_until("both established", |s| {
            s.rib.peer_types.contains_key(&DOOMED) && s.rib.peer_types.contains_key(&OBSERVER)
        })
        .await;
        doomed.announce(PREFIX, DOOMED_AS).await;
        assert_eq!(observer.update_for(PREFIX).await, Change::Announced);
        (doomed, observer)
    }
}

fn has_route(s: &DaemonState) -> bool {
    let nlri: Nlri<Ipv4Addr> = PREFIX.parse().unwrap();
    s.rib.loc_rib.best(&nlri).is_some()
}

// ── Tests ────────────────────────────────────────────────────────────────────

fn adj_rib_out_len(s: &DaemonState, peer: IpAddr) -> usize {
    s.adj_ribs_out
        .get(&peer)
        .map_or(0, ironbgp_rib::AdjRibOut::len)
        + s.adj_ribs_out_v6
            .get(&peer)
            .map_or(0, ironbgp_rib::AdjRibOut::len)
}

impl Daemon {
    /// Originates [`ORIGINATED`], as a gRPC request would.
    async fn originate(&self) {
        let nlri: Nlri<Ipv4Addr> = ORIGINATED.parse().unwrap();
        let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(vec![]))
            .next_hop(NextHop::V4(Ipv4Addr::new(10, 0, 0, 9)))
            .peer_type(PeerType::Local)
            .build();
        self.state.write().await.originate_route(route);
    }

    async fn dead_sessions(&self) -> std::collections::BTreeSet<IpAddr> {
        self.state.read().await.dead_sessions.borrow().clone()
    }
}

/// The schedule the backoff tests use: short enough to wait for, long enough
/// to tell apart.
const QUICK: RestartBackoff = RestartBackoff {
    first: Duration::from_millis(300),
    max: Duration::from_millis(1200),
    stable_after: Duration::from_secs(60),
};

// ── Tests ────────────────────────────────────────────────────────────────────

/// The regression for GH #223. Without Graceful Restart, a session task that
/// dies loses the peer's routes as a lost connection does (RFC 4271 §8.2.2
/// Event 18), the other peer is told (§9.2), what the peer was sent is
/// forgotten, and the session comes back and is sent the table again.
///
/// Fails before the fix: the observer is never told, and no session is
/// spawned.
#[tokio::test]
async fn a_dead_session_task_withdraws_its_routes_and_is_replaced() {
    let mut daemon = Daemon::start(0, |_| {}).await;
    daemon.originate().await;
    let (mut doomed, mut observer) = daemon.establish_both(vec![]).await;
    assert_eq!(doomed.update_for(ORIGINATED).await, Change::Announced);
    // Control for the Adj-RIB-Out check below: it holds what was sent.
    assert!(adj_rib_out_len(&*daemon.state.read().await, DOOMED) > 0);
    assert!(daemon.dead_sessions().await.is_empty());

    doomed.kill().await;
    doomed.closed().await;

    // §9.2: the observer is told the route is gone.
    assert_eq!(observer.update_for(PREFIX).await, Change::Withdrawn);
    daemon
        .wait_until("the route was deleted", |s| !has_route(s))
        .await;
    {
        let s = daemon.state.read().await;
        assert_eq!(adj_rib_out_len(&s, DOOMED), 0, "the Adj-RIB-Out was kept");
        assert!(s.gr.deadlines.is_empty(), "a restart window opened");
    }
    assert!(daemon.dead_sessions().await.contains(&DOOMED));

    // A replacement session is spawned and re-establishes with the peer, which
    // is sent the table again.
    let s = daemon.next_spawn(DOOMED).await;
    let mut doomed = Peer::handshake(s, DOOMED_AS, vec![]).await;
    assert_eq!(doomed.update_for(ORIGINATED).await, Change::Announced);
    daemon
        .wait_until("the replacement was Established", |s| {
            s.rib.peer_types.contains_key(&DOOMED)
        })
        .await;
    assert!(
        daemon.dead_sessions().await.is_empty(),
        "still reported after recovering"
    );
    // The observer is not told yet: RFC 4271 §9.2.1.1 MRAI (30 s) spaces
    // advertisements of the same prefix to it.
    doomed.announce(PREFIX, DOOMED_AS).await;
    daemon
        .wait_until("the replacement's route was learned", has_route)
        .await;
}

/// With Graceful Restart the peer's routes are retained as stale (RFC 4724
/// §4.2), so the observer is told nothing, and the replacement's session
/// settles them. The contrast with the test above is the control: the same
/// death, without the capability, withdraws.
#[tokio::test]
async fn a_dead_session_task_of_a_graceful_restart_peer_retains_its_routes() {
    let mut daemon = Daemon::start(120, |_| {}).await;
    let (mut doomed, mut observer) = daemon.establish_both(graceful_restart()).await;

    doomed.kill().await;
    doomed.closed().await;
    daemon
        .wait_until("the restart window opened", |s| {
            s.gr.deadlines.contains_key(&DOOMED)
        })
        .await;
    {
        let s = daemon.state.read().await;
        let nlri: Nlri<Ipv4Addr> = PREFIX.parse().unwrap();
        let route = s.rib.loc_rib.best(&nlri).expect("the route was deleted");
        assert_eq!(route.staleness(), ironbgp_rib::Staleness::GrStale);
    }
    assert!(
        observer
            .quiet_about(PREFIX, Duration::from_millis(1500))
            .await,
        "the observer was told about a retained route"
    );

    // The replacement re-establishes, re-announces and ends its table: the
    // route is fresh again and the window closed.
    let s = daemon.next_spawn(DOOMED).await;
    let mut doomed = Peer::handshake(s, DOOMED_AS, graceful_restart()).await;
    doomed.announce(PREFIX, DOOMED_AS).await;
    doomed
        .send(BgpMessage::Update(UpdateMessage {
            withdrawn: vec![],
            attributes: vec![],
            announced: vec![],
        }))
        .await;
    daemon
        .wait_until("the route was refreshed", |s| {
            let nlri: Nlri<Ipv4Addr> = PREFIX.parse().unwrap();
            !s.gr.deadlines.contains_key(&DOOMED)
                && s.rib
                    .loc_rib
                    .best(&nlri)
                    .is_some_and(|r| r.staleness() == ironbgp_rib::Staleness::Fresh)
        })
        .await;
}

/// A session that dies on every restart is replaced after 1×, 2×, 4× the
/// first delay, capped, and stays reported meanwhile. Each wait is measured
/// from just before the death, which the daemon records later, so it is a
/// lower bound on the delay the daemon applied.
#[tokio::test]
async fn a_session_that_keeps_dying_backs_off_and_stays_degraded() {
    let mut daemon = Daemon::start(0, |s| s.session_restarts.set_backoff(QUICK)).await;
    let (mut doomed, _observer) = daemon.establish_both(vec![]).await;

    // Written out, not computed from `QUICK.delay`.
    let expected = [300, 600, 1200, 1200].map(Duration::from_millis);
    for (n, want) in expected.into_iter().enumerate() {
        let killed_at = Instant::now();
        doomed.kill().await;
        doomed.closed().await;
        let spawned = daemon.next_spawn(DOOMED).await;
        let waited = spawned.at - killed_at;
        assert!(
            waited >= want,
            "death {}: replaced after {waited:?}, before {want:?}",
            n + 1
        );
        assert!(
            waited < want + Duration::from_secs(2),
            "death {}: replaced only after {waited:?}",
            n + 1
        );
        assert!(
            daemon.dead_sessions().await.contains(&DOOMED),
            "death {}: not reported before the replacement is Established",
            n + 1
        );
        assert_eq!(
            daemon.state.read().await.session_restarts.deaths(DOOMED),
            u32::try_from(n + 1).unwrap()
        );
        doomed = Peer::handshake(spawned, DOOMED_AS, vec![]).await;
        daemon
            .wait_until("the replacement was Established", |s| {
                s.rib.peer_types.contains_key(&DOOMED)
            })
            .await;
    }
    // Recovered: no longer reported, and nothing more is spawned.
    assert!(daemon.dead_sessions().await.is_empty());
    assert!(
        daemon
            .spawns_within(DOOMED, Duration::from_millis(1500))
            .await
            .is_none(),
        "a session was spawned for a live one"
    );
}

/// A peer removed while its replacement is pending is not replaced, and is no
/// longer reported. Control: the same death without the removal is replaced
/// (the tests above).
#[tokio::test]
async fn a_peer_removed_during_the_backoff_is_not_replaced() {
    let mut daemon = Daemon::start(0, |s| s.session_restarts.set_backoff(QUICK)).await;
    let (mut doomed, _observer) = daemon.establish_both(vec![]).await;

    doomed.kill().await;
    doomed.closed().await;
    daemon
        .wait_until("the replacement was scheduled", |s| {
            s.session_restarts.is_due(DOOMED)
        })
        .await;
    daemon
        .commands
        .send(DaemonCommand::RemovePeer(DOOMED))
        .await
        .ok()
        .unwrap();
    daemon
        .wait_until("the peer was removed", |s| {
            !s.adj_ribs_in.contains_key(&DOOMED) && !s.pending_removal.contains(&DOOMED)
        })
        .await;
    assert!(daemon.dead_sessions().await.is_empty());
    assert!(
        daemon
            .spawns_within(DOOMED, QUICK.first * 4)
            .await
            .is_none(),
        "a removed peer's session was replaced"
    );
}

/// A session that dies before it is Established has nothing to tear down, but
/// is still replaced, and the replacement establishes.
#[tokio::test]
async fn a_session_that_dies_before_establishing_is_replaced() {
    let mut daemon = Daemon::start(0, |s| s.session_restarts.set_backoff(QUICK)).await;
    let s = daemon.next_spawn(DOOMED).await;
    let (r, w) = s.stream.into_split();
    let mut doomed = Peer {
        reader: FramedRead::new(r, BgpCodec::new()),
        writer: FramedWrite::new(w, BgpCodec::new()),
        armed: s.armed,
    };
    // The session's OPEN; the death comes before the peer's.
    assert!(matches!(doomed.recv().await, Some(BgpMessage::Open(_))));
    doomed.kill().await;
    doomed.closed().await;

    let s = daemon.next_spawn(DOOMED).await;
    let _doomed = Peer::handshake(s, DOOMED_AS, vec![]).await;
    daemon
        .wait_until("the replacement was Established", |s| {
            s.rib.peer_types.contains_key(&DOOMED)
        })
        .await;
    assert!(daemon.dead_sessions().await.is_empty());
}

// ── A hold released while the replacement is being built (review of #419) ────
//
// The replacement is built from a snapshot of the state, then spawned and
// installed. A max-prefix idle-hold that applies at the snapshot can expire
// before the install; its expiry starts the session through its command
// sender, and finds none. The install must then start it itself. These tests
// run the three steps in that order, with the expiry handler between them.

/// A handle that records the commands its session is sent; `start` is a
/// `Start` command, as for a real session.
struct Recorded {
    commands: mpsc::Sender<transport::SessionCommand>,
    _events: mpsc::Receiver<transport::SessionEvent>,
}

impl transport::SessionHandle for Recorded {
    async fn start(&self) {
        let _ = self.commands.send(transport::SessionCommand::Start).await;
    }
    async fn next_event(&mut self) -> Option<transport::SessionEvent> {
        std::future::pending().await
    }
    fn stop_sender(&self) -> mpsc::Sender<transport::SessionCommand> {
        self.commands.clone()
    }
    fn incoming_sender(&self) -> mpsc::Sender<transport::SessionCommand> {
        self.commands.clone()
    }
    async fn send_route_refresh(&self, _: ironbgp_session::message::RouteRefreshMessage) {}
    async fn set_reconnect_capabilities(&self, _: Vec<Capability>) {}
}

/// How many `Start`s the session has been sent so far.
fn starts(commands: &mut mpsc::Receiver<transport::SessionCommand>) -> usize {
    std::iter::from_fn(|| commands.try_recv().ok())
        .filter(|c| matches!(c, transport::SessionCommand::Start))
        .count()
}

/// The dead peer's state, with a max-prefix idle-hold of `hold` from now.
async fn held_dead_peer(
    hold: Duration,
) -> (
    Arc<RwLock<DaemonState>>,
    Arc<super::event_loop::StopSenders>,
) {
    let cfg = daemon_config(0);
    let state = DaemonState::new(
        LOCAL_AS,
        LOCAL_ID,
        None,
        None,
        None,
        &cfg.peers,
        HashMap::new(),
        vec![],
    );
    let state = Arc::new(RwLock::new(state));
    state
        .write()
        .await
        .max_prefix_idle
        .insert(DOOMED, Instant::now() + hold);
    (state, Arc::default())
}

fn replacement_spawn_config() -> SpawnConfig {
    SpawnConfig {
        close_drains: ironbgp_session::transport::CloseDrains::default(),
        local_as: LOCAL_AS,
        local_bgp_id: LOCAL_ID,
        hold_time: 90,
        graceful_restart_time: 0,
        first_open_restart: crate::daemon::gr_local::RestartState::NotRestarted,
        confederation_id: None,
        md5_enforcement: transport::tcp_md5::Md5Enforcement::Required,
        first_open_forwarding: crate::daemon::gr_local::ForwardingState::NotPreserved.into(),
    }
}

/// Snapshot under the hold, expiry, then install: the install starts it.
/// Fails if the install trusts the snapshot's view of the hold.
#[tokio::test]
async fn a_hold_released_before_the_install_still_starts_the_replacement() {
    let hold = Duration::from_millis(50);
    let (state, stop_senders) = held_dead_peer(hold).await;
    let incoming = RwLock::new(HashMap::new());
    let (event_tx, _event_rx) = mpsc::channel(8);

    let built = super::peer::dead_session_replacement(
        DOOMED,
        &state,
        &stop_senders,
        &replacement_spawn_config(),
    )
    .await
    .expect("a replacement is owed");
    assert!(
        state.read().await.is_max_prefix_held(DOOMED),
        "control: held"
    );

    tokio::time::sleep(hold).await;
    super::event_loop::on_max_prefix_idle_expired(&state, &stop_senders).await;
    assert!(!state.read().await.is_max_prefix_held(DOOMED));

    let (commands, mut command_rx) = mpsc::channel(8);
    let (_events_tx, events) = mpsc::channel(1);
    super::peer::install_replacement(
        DOOMED,
        Recorded {
            commands,
            _events: events,
        },
        built.reconnect,
        &state,
        &stop_senders,
        &incoming,
        &event_tx,
    )
    .await;
    assert_eq!(
        starts(&mut command_rx),
        1,
        "the replacement was left stopped"
    );
}

/// The other order: installed under the hold, not started; the expiry then
/// finds the sender and starts it. Control for the test above: the install
/// does not start a held session.
#[tokio::test]
async fn a_hold_released_after_the_install_starts_the_replacement() {
    let hold = Duration::from_millis(200);
    let (state, stop_senders) = held_dead_peer(hold).await;
    let incoming = RwLock::new(HashMap::new());
    let (event_tx, _event_rx) = mpsc::channel(8);

    let built = super::peer::dead_session_replacement(
        DOOMED,
        &state,
        &stop_senders,
        &replacement_spawn_config(),
    )
    .await
    .unwrap();
    let (commands, mut command_rx) = mpsc::channel(8);
    let (_events_tx, events) = mpsc::channel(1);
    super::peer::install_replacement(
        DOOMED,
        Recorded {
            commands,
            _events: events,
        },
        built.reconnect,
        &state,
        &stop_senders,
        &incoming,
        &event_tx,
    )
    .await;
    assert_eq!(starts(&mut command_rx), 0, "a held session was started");

    tokio::time::sleep(hold).await;
    super::event_loop::on_max_prefix_idle_expired(&state, &stop_senders).await;
    assert_eq!(starts(&mut command_rx), 1, "the expiry did not start it");
}

/// A peer removed between the snapshot and the install gets no session.
#[tokio::test]
async fn a_peer_removed_before_the_install_gets_no_replacement() {
    let (state, stop_senders) = held_dead_peer(Duration::ZERO).await;
    let incoming = RwLock::new(HashMap::new());
    let (event_tx, _event_rx) = mpsc::channel(8);
    let built = super::peer::dead_session_replacement(
        DOOMED,
        &state,
        &stop_senders,
        &replacement_spawn_config(),
    )
    .await
    .unwrap();
    state.write().await.pending_removal.insert(DOOMED);

    let (commands, mut command_rx) = mpsc::channel(8);
    let (_events_tx, events) = mpsc::channel(1);
    super::peer::install_replacement(
        DOOMED,
        Recorded {
            commands,
            _events: events,
        },
        built.reconnect,
        &state,
        &stop_senders,
        &incoming,
        &event_tx,
    )
    .await;
    assert!(!stop_senders.lock().unwrap().contains_key(&DOOMED));
    assert_eq!(starts(&mut command_rx), 0);
}

/// ADR-080, issue #623: the lines about an idle-hold that ended and about a
/// replacement that was refused or could not be started are logged with the
/// state lock released.
#[tokio::test(flavor = "current_thread")]
async fn replacement_and_idle_hold_lines_are_logged_with_the_lock_released() {
    let (state, stop_senders) = held_dead_peer(Duration::ZERO).await;
    let (states, _guard) = crate::log_capture::capture_lock_state(&state);
    let (commands, _command_rx) = mpsc::channel(8);
    stop_senders.lock().unwrap().insert(DOOMED, commands);
    super::event_loop::on_max_prefix_idle_expired(&state, &stop_senders).await;
    states.assert_released("max-prefix idle-hold expired");

    let install = async || {
        // Its session is gone: the start fails.
        let (commands, command_rx) = mpsc::channel(8);
        drop(command_rx);
        let (_events_tx, events) = mpsc::channel(1);
        super::peer::install_replacement(
            DOOMED,
            Recorded {
                commands,
                _events: events,
            },
            vec![],
            &state,
            &stop_senders,
            &RwLock::new(HashMap::new()),
            &mpsc::channel(8).0,
        )
        .await;
    };
    install().await;
    states.assert_released("could not start the replacement session");
    state.write().await.pending_removal.insert(DOOMED);
    install().await;
    states.assert_released("peer removed before its replacement");
}

const LOGGED_TEST: &str =
    "daemon::session_task_death_tests::a_session_task_panic_is_one_line_with_the_peer";

/// ADR-098: the panic is one whole ERROR line with where it was, in the
/// session's span, so it names the peer; and, as without the hook, the process
/// goes on and the task is replaced (ADR-032). In a child process, which has
/// the daemon's own log.
#[test]
fn a_session_task_panic_is_one_line_with_the_peer() {
    use crate::panic_hook::tests::{child, location, run, scenario, the_report};
    if scenario().is_some() {
        let _flush = crate::start_log();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut daemon = Daemon::start(0, |s| s.session_restarts.set_backoff(QUICK)).await;
            let (mut doomed, _observer) = daemon.establish_both(vec![]).await;
            doomed.kill().await;
            daemon.next_spawn(DOOMED).await;
        });
        crate::log_output::exit(0);
    }
    let ended = run(child(LOGGED_TEST, "session"));
    assert_eq!(ended.status.code(), Some(0), "{}", ended.stderr);
    let source = include_str!("session_task_death_tests.rs");
    let injected = "assert!(\n            !(msg.is_some()";
    let report = the_report(&ended.stdout, &location(file!(), source, injected));
    assert!(report.contains("session{peer=192.0.2.1 "), "{report}");
    assert!(report.contains("injected session task panic"), "{report}");
    assert_eq!(ended.stderr, "");
}
