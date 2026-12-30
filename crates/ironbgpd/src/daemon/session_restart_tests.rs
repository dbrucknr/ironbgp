// daemon/session_restart_tests.rs — which of the daemon's own resets bring a
// session back, and when.
//
// RFC 4271 §8.1.2 separates the two kinds of stop. Event 2 (ManualStop) is
// "Local system administrator manually stops the peer connection". Event 8
// (AutomaticStop) is "Local system automatically stops the BGP connection",
// and its example is "exceeding the number of prefixes for a given peer".
// §6.7 leaves terminating on a prefix limit "under control of local
// configuration" and requires the Cease. Whether and when the session starts
// again is local policy too: §8.1.1 `AllowAutomaticStart`, and the
// IdleHoldTimer that "keeps the BGP peer in Idle for a particular duration".
//
// ironbgpd's policy for a prefix limit:
// - `max_prefixes_restart` absent or 0: the session stays down until an
//   operator acts (AllowAutomaticStart false).
// - positive N: it is started again N seconds after the Cease
//   (IdleHoldTimer, Event 13), whatever `connect_retry_time` is.
// Every other reset the daemon decides on reconnects after
// `connect_retry_time`, including a NOTIFICATION for an UPDATE error it
// detects (§8.2.2 Established, Event 28).
//
// These tests drive `run_event_loop` and `run_command_processor` with a real
// session task over loopback TCP and a hand-driven peer, because a mock command
// channel can only show which command was sent, not what the session does
// afterwards.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use ironbgp_session::framing::BgpCodec;
use ironbgp_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
    PathAttribute, RouteRefreshMessage, UpdateMessage, UpdateMsgError,
};
use ironbgp_session::transport::{
    self, NotificationDelivery, SessionCommand, SessionConfig, SessionEvent, SessionHandle,
    SpawnedSessionHandle,
};
use ironbgp_types::{AsPath, Asn, Nlri, Origin};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};
use tokio_util::codec::{FramedRead, FramedWrite};

use super::peer::run_command_processor;
use super::{DaemonCommand, DaemonState, SpawnConfig, build_daemon, run_event_loop};
use crate::config;

const LOCAL_AS: u32 = 65001;
const PEER_AS: u32 = 65002;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const PEER_IP: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const CONNECT_RETRY: Duration = Duration::from_millis(100);
/// Many `CONNECT_RETRY` intervals: long enough that no dial means none is due.
const QUIET: Duration = Duration::from_millis(1500);
const TIMEOUT: Duration = Duration::from_secs(5);

/// How a pair that exchanged the RFC 8538 "N" bit hears of an exceeded limit
/// (§3.1): Cease / Hard Reset (6/9) carrying Cease (6) / Maximum Number of
/// Prefixes Reached (1).
fn max_prefix_hard_reset() -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(CeaseError::HardReset),
        data: vec![6, 1],
    }
}

fn max_prefix_cease(n_bit: bool) -> NotificationMessage {
    if n_bit {
        max_prefix_hard_reset()
    } else {
        NotificationMessage {
            error: NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached),
            data: vec![],
        }
    }
}

/// The peer's capabilities, with the "N" bit if `n_bit`.
fn peer_capabilities(n_bit: bool) -> Vec<Capability> {
    let mut capabilities = vec![Capability::FourByteAsn(PEER_AS)];
    if n_bit {
        capabilities.push(Capability::GracefulRestart {
            restart_flags: 0x04,
            restart_time: 120,
            families: vec![],
        });
    }
    capabilities
}

/// The remote end of one TCP connection from the session under test.
pub(super) struct PeerConn {
    /// The OPEN the session sent on this connection.
    pub(super) open: OpenMessage,
    reader: FramedRead<OwnedReadHalf, BgpCodec>,
    writer: FramedWrite<OwnedWriteHalf, BgpCodec>,
}

impl PeerConn {
    /// Completes the OPEN/KEEPALIVE exchange on a connection the session dialled.
    pub(super) async fn handshake(stream: TcpStream) -> Self {
        Self::handshake_with(stream, vec![Capability::FourByteAsn(PEER_AS)]).await
    }

    /// As [`handshake`](Self::handshake), advertising `capabilities`.
    pub(super) async fn handshake_with(stream: TcpStream, capabilities: Vec<Capability>) -> Self {
        let mut conn = Self::receive_open(stream).await;
        conn.send(BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: u16::try_from(PEER_AS).unwrap(),
            hold_time: 90,
            bgp_id: PEER_ID,
            capabilities,
        }))
        .await;
        assert!(matches!(conn.recv().await, BgpMessage::Keepalive));
        conn.send(BgpMessage::Keepalive).await;
        conn
    }

    /// Reads the session's OPEN and sends nothing back.
    pub(super) async fn receive_open(stream: TcpStream) -> Self {
        let (r, w) = stream.into_split();
        let mut reader = FramedRead::new(r, BgpCodec::new());
        let first = tokio::time::timeout(TIMEOUT, reader.next())
            .await
            .expect("timed out waiting for the session's OPEN")
            .expect("session closed the connection")
            .expect("decode error");
        let BgpMessage::Open(open) = first else {
            panic!("expected an OPEN, got {first:?}");
        };
        Self {
            open,
            reader,
            writer: FramedWrite::new(w, BgpCodec::new()),
        }
    }

    pub(super) async fn recv(&mut self) -> BgpMessage {
        tokio::time::timeout(TIMEOUT, self.reader.next())
            .await
            .expect("timed out waiting for a message from the session")
            .expect("session closed the connection")
            .expect("decode error")
    }

    pub(super) async fn send(&mut self, msg: BgpMessage) {
        self.writer.send(msg).await.expect("send to session");
    }

    /// The next NOTIFICATION, skipping anything else the session sends.
    pub(super) async fn notification(&mut self) -> NotificationMessage {
        loop {
            if let BgpMessage::Notification(n) = self.recv().await {
                return n;
            }
        }
    }
}

pub(super) struct Daemon {
    pub(super) listener: TcpListener,
    peer_cfg: config::PeerConfig,
    pub(super) state: Arc<RwLock<DaemonState>>,
    event_tx: mpsc::Sender<(IpAddr, SessionEvent)>,
    pub(super) incoming: Arc<RwLock<HashMap<IpAddr, mpsc::Sender<SessionCommand>>>>,
    commands: mpsc::Sender<DaemonCommand>,
    /// Whether both ends advertise the RFC 8538 "N" bit.
    n_bit: bool,
    /// With [`Daemon::start_graceful_holding_established`]: one release per
    /// `Established` the session has emitted and is held back.
    held: Option<Mutex<mpsc::Receiver<oneshot::Sender<()>>>>,
}

/// A real session handle that, when `held` is set, holds each `Established`
/// back from the event loop until the test releases it.
///
/// The forwarding task asks for the next event only once the previous one is
/// in the event loop's channel, so while an `Established` is held, everything
/// the session emitted before it is already queued for the event loop, and
/// nothing after it is.
struct HoldEstablished {
    inner: SpawnedSessionHandle,
    held: Option<mpsc::Sender<oneshot::Sender<()>>>,
}

impl SessionHandle for HoldEstablished {
    async fn start(&self) {
        self.inner.start().await;
    }
    async fn next_event(&mut self) -> Option<SessionEvent> {
        let event = self.inner.next_event().await;
        if let (Some(held), Some(SessionEvent::Established(_))) = (&self.held, &event) {
            let (release, released) = oneshot::channel();
            if held.send(release).await.is_ok() {
                let _ = released.await;
            }
        }
        event
    }
    fn stop_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.inner.stop_sender()
    }
    fn incoming_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.inner.incoming_sender()
    }
    async fn send_route_refresh(&self, rr: RouteRefreshMessage) {
        self.inner.send_route_refresh(rr).await;
    }
    async fn set_reconnect_capabilities(&self, caps: Vec<Capability>) {
        self.inner.set_reconnect_capabilities(caps).await;
    }
}

impl Daemon {
    pub(super) async fn start(
        max_prefixes_v4: Option<u32>,
        max_prefixes_restart: Option<u16>,
    ) -> Self {
        Self::start_with(max_prefixes_v4, max_prefixes_restart, CONNECT_RETRY, false).await
    }

    /// The daemon as `run_with` assembles it, with one configured peer that
    /// dials this test's listener every `connect_retry`. With `n_bit`, Graceful
    /// Restart is on and the peer advertises the "N" bit too.
    async fn start_with(
        max_prefixes_v4: Option<u32>,
        max_prefixes_restart: Option<u16>,
        connect_retry: Duration,
        n_bit: bool,
    ) -> Self {
        let graceful_restart_time = if n_bit { 120 } else { 0 };
        Self::assemble(
            max_prefixes_v4,
            max_prefixes_restart,
            connect_retry,
            (graceful_restart_time, false),
            n_bit,
            config::StaleRouteTime::default(),
            false,
        )
        .await
    }

    /// With Graceful Restart enabled (`graceful_restart_time = 120`) and the
    /// given `[daemon] restarting`.
    pub(super) async fn start_graceful(restarting: bool) -> Self {
        let stale = config::StaleRouteTime::default();
        Self::assemble(
            None,
            None,
            CONNECT_RETRY,
            (120, restarting),
            false,
            stale,
            false,
        )
        .await
    }

    /// As [`start_graceful`](Self::start_graceful) (`restarting = false`), with
    /// each `Established` held back from the event loop until
    /// [`release_established`](Self::release_established).
    pub(super) async fn start_graceful_holding_established() -> Self {
        let stale = config::StaleRouteTime::default();
        Self::assemble(None, None, CONNECT_RETRY, (120, false), false, stale, true).await
    }

    /// With Graceful Restart enabled and the peer's `stale_route_time`.
    pub(super) async fn start_with_stale_route_time(stale: config::StaleRouteTime) -> Self {
        Self::assemble(None, None, CONNECT_RETRY, (120, false), false, stale, false).await
    }

    async fn assemble(
        max_prefixes_v4: Option<u32>,
        max_prefixes_restart: Option<u16>,
        connect_retry: Duration,
        (graceful_restart_time, restarting): (u16, bool),
        n_bit: bool,
        stale_route_time: config::StaleRouteTime,
        hold_established: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_cfg = config::PeerConfig {
            ebgp_multihop: None,
            ttl_security_hops: None,
            address: PEER_IP,
            port: listener.local_addr().unwrap().port(),
            remote_as: PEER_AS,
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
            connect_retry_time: None,
            advertisement_interval: None,
            max_prefixes_v4,
            max_prefixes_v6: None,
            max_prefixes_restart,
            idle_hold_time: None,
            // Reconnections here are timed against other timers; damping
            // (`ironbgp_session::fsm::IdleHoldPolicy`) is tested on its own.
            max_idle_hold_time: Some(1),
            send_rate_limit: None,
            automatic_retry_limit: None,
            role: None,
            confederation_member: false,
            stale_route_time,
            blackhole_authorized_prefixes: None,
        };
        let cfg = config::Config {
            daemon: config::DaemonConfig {
                local_as: LOCAL_AS,
                bgp_id: LOCAL_ID,
                hold_time: 90,
                grpc_port: 0,
                management: config::ManagementConfig::default(),
                bgp_port: 0,
                metrics_port: None,
                metrics_address: std::net::Ipv4Addr::LOCALHOST.into(),
                fib_required: false,
                health_port: None,
                health_address: std::net::Ipv4Addr::LOCALHOST.into(),
                local_ipv6: None,
                cluster_id: None,
                confederation_id: None,
                fib_table: 254,
                next_hop_table: None,
                fib_metric: 20,
                fib_journal: None,
                fib_install: true,
                graceful_restart_time,
                restarting,
                restart_marker: None,
                selection_deferral_time: 0,
                replay_timeout: 0,
                forwarding_state_after_restart: false,
                forwarding_state_after_crash: crate::config::CrashForwarding::Off,
                max_originated_routes_v4: None,
                max_originated_routes_v6: None,
                originated_routes_warn_percent: 90,
                peer_down_after: crate::config::DEFAULT_PEER_DOWN_AFTER,
                planned_restart_record: None,
                rpki: None,
                tcp_md5_enforcement: config::TcpMd5EnforcementConfig::Required,
                shutdown_deadline: Default::default(),
                shutdown_mode: Default::default(),
                shutdown_message: None,
            },
            peers: vec![peer_cfg.clone()],
            bmp_stations: vec![],
            sidecar_path: None,
            restored: Default::default(),
            planned_restart_record: None,
            previous_stop: Default::default(),
            restart_marker: None,
            restart_detection: Default::default(),
        };
        let (held_tx, held) = if hold_established {
            let (tx, rx) = mpsc::channel(1);
            (Some(tx), Some(Mutex::new(rx)))
        } else {
            (None, None)
        };
        let spawn = move |mut session: SessionConfig| -> HoldEstablished {
            session.connect_retry_time = connect_retry;
            HoldEstablished {
                inner: transport::spawn(session),
                held: held_tx.clone(),
            }
        };

        let (state, event_rx, event_tx, stop_senders, incoming, md5) =
            build_daemon(&cfg, spawn.clone()).await;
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
            Arc::clone(&incoming),
            md5,
            event_tx.clone(),
            spawn,
            SpawnConfig {
                close_drains: ironbgp_session::transport::CloseDrains::default(),
                local_as: LOCAL_AS,
                local_bgp_id: LOCAL_ID,
                hold_time: 90,
                graceful_restart_time,
                first_open_restart: SpawnConfig::first_open_restart(&cfg),
                first_open_forwarding: crate::daemon::gr_local::ForwardingState::NotPreserved
                    .into(),
                confederation_id: None,
                md5_enforcement: cfg.daemon.tcp_md5_enforcement.into(),
            },
            None,
        ));

        Self {
            listener,
            peer_cfg,
            state,
            event_tx,
            incoming,
            commands,
            n_bit,
            held,
        }
    }

    /// Waits for the session's next `Established` and returns its release:
    /// the event loop sees the `Established` once it is sent. Only with
    /// [`start_graceful_holding_established`](Self::start_graceful_holding_established).
    pub(super) async fn held_established(&self) -> oneshot::Sender<()> {
        let mut held = self
            .held
            .as_ref()
            .expect("start_graceful_holding_established")
            .lock()
            .await;
        tokio::time::timeout(TIMEOUT, held.recv())
            .await
            .expect("the session never reached Established")
            .expect("no session is running")
    }

    /// Returns once the event loop has handled every event queued for it
    /// before this call.
    ///
    /// The marker is a `Retired` for an address no peer has: queued behind
    /// those events, it is handled after them, and all it does is record a
    /// dead session for that address, which is what this waits for.
    pub(super) async fn event_loop_caught_up(&self) {
        const MARKER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 255));
        let mut dead = self.state.read().await.dead_sessions.subscribe();
        assert!(!dead.borrow().contains(&MARKER), "marker already used");
        self.event_tx
            .send((MARKER, SessionEvent::Retired(NotificationDelivery::NotOwed)))
            .await
            .unwrap();
        tokio::time::timeout(TIMEOUT, dead.wait_for(|dead| dead.contains(&MARKER)))
            .await
            .expect("the event loop never reached the marker")
            .unwrap();
        // Once the marker's batch has let go of the lock; so the marker can
        // be used again.
        self.state.write().await.clear_dead_session(MARKER);
    }

    /// Accepts the session's next dial and completes the handshake.
    async fn accept(&self) -> PeerConn {
        let (stream, _) = tokio::time::timeout(TIMEOUT, self.listener.accept())
            .await
            .expect("the session never dialled the peer again")
            .unwrap();
        PeerConn::handshake_with(stream, peer_capabilities(self.n_bit)).await
    }

    async fn assert_no_dial(&self, within: Duration) {
        assert!(
            tokio::time::timeout(within, self.listener.accept())
                .await
                .is_err(),
            "the session dialled the peer again"
        );
    }

    /// Hands the session a connection from the peer and requires it to be
    /// closed without a byte of BGP.
    async fn assert_inbound_refused(&self) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (peer, accepted) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let session = self.incoming.read().await[&PEER_IP].clone();
        session
            .send(SessionCommand::IncomingConnection(accepted.unwrap().0))
            .await
            .unwrap();
        let (read, _write) = peer.unwrap().into_split();
        let next = tokio::time::timeout(TIMEOUT, FramedRead::new(read, BgpCodec::new()).next())
            .await
            .expect("the inbound connection was left open");
        assert!(
            next.is_none(),
            "the inbound connection was answered: {next:?}"
        );
    }

    async fn is_registered(&self) -> bool {
        self.state
            .read()
            .await
            .rib
            .peer_types
            .contains_key(&PEER_IP)
    }

    pub(super) async fn wait_until_registered(&self) {
        wait_for("the peer to be registered", async || {
            self.is_registered().await
        })
        .await;
    }

    pub(super) async fn wait_until_unregistered(&self) {
        wait_for("the teardown to be processed", async || {
            !self.is_registered().await
        })
        .await;
    }

    /// Sends two prefixes to a peer limited to one, and returns after the
    /// Cease and its teardown.
    async fn exceed_limit(&self, mut conn: PeerConn) {
        self.wait_until_registered().await;
        conn.send(two_prefixes()).await;
        assert_eq!(conn.notification().await, max_prefix_cease(self.n_bit));
        self.wait_until_unregistered().await;
    }

    pub(super) async fn remove_peer(&self) {
        self.commands
            .send(DaemonCommand::RemovePeer(PEER_IP))
            .await
            .unwrap();
        wait_for("the peer to be removed", async || {
            !self.state.read().await.adj_ribs_in.contains_key(&PEER_IP)
        })
        .await;
    }

    pub(super) async fn add_peer(&self) {
        self.commands
            .send(DaemonCommand::add_peer(self.peer_cfg.clone()))
            .await
            .unwrap();
    }
}

pub(super) async fn wait_for(what: &str, mut done: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(TIMEOUT, async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

pub(super) fn announce(prefixes: &[[u8; 4]]) -> BgpMessage {
    BgpMessage::Update(UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(PEER_AS)])),
            PathAttribute::NextHop(PEER_ID),
        ],
        announced: prefixes
            .iter()
            .map(|o| Nlri::new(Ipv4Addr::from(*o), 24).unwrap())
            .collect(),
    })
}

fn two_prefixes() -> BgpMessage {
    announce(&[[192, 0, 2, 0], [198, 51, 100, 0]])
}

/// Absent or zero `max_prefixes_restart`: no dial, no inbound connection and no
/// repeated `AddPeer` brings the session back.
async fn assert_latched_down(max_prefixes_restart: Option<u16>, n_bit: bool) {
    let daemon = Daemon::start_with(Some(1), max_prefixes_restart, CONNECT_RETRY, n_bit).await;
    let conn = daemon.accept().await;
    daemon.exceed_limit(conn).await;

    daemon.assert_no_dial(QUIET).await;
    daemon.assert_inbound_refused().await;
    daemon.add_peer().await;
    daemon.assert_no_dial(QUIET).await;
    assert!(!daemon.is_registered().await);
}

#[tokio::test]
async fn max_prefix_without_restart_time_stays_down() {
    assert_latched_down(None, false).await;
}

#[tokio::test]
async fn max_prefix_with_zero_restart_time_stays_down() {
    assert_latched_down(Some(0), false).await;
}

/// The Hard Reset form keeps the session down just the same.
#[tokio::test]
async fn max_prefix_hard_reset_stays_down() {
    assert_latched_down(None, true).await;
}

#[tokio::test]
async fn removing_and_adding_the_peer_clears_the_latch() {
    let daemon = Daemon::start(Some(1), None).await;
    let conn = daemon.accept().await;
    daemon.exceed_limit(conn).await;

    daemon.remove_peer().await;
    daemon.add_peer().await;

    let _conn = daemon.accept().await;
    daemon.wait_until_registered().await;
}

/// The restart follows `max_prefixes_restart`, not a longer ConnectRetry time.
#[tokio::test]
async fn max_prefix_restart_shorter_than_connect_retry() {
    let daemon = Daemon::start_with(Some(1), Some(1), Duration::from_secs(60), false).await;
    let conn = daemon.accept().await;
    daemon.wait_until_registered().await;
    let before_cease = Instant::now();
    daemon.exceed_limit(conn).await;

    let _conn = daemon.accept().await;
    let waited = before_cease.elapsed();
    assert!(
        (Duration::from_secs(1)..Duration::from_secs(3)).contains(&waited),
        "restarted after {waited:?}, expected 1 s"
    );
    daemon.wait_until_registered().await;
}

/// Nor does a Hard Reset leave the restart to ConnectRetry.
#[tokio::test]
async fn max_prefix_hard_reset_restarts_after_the_restart_time() {
    let daemon = Daemon::start_with(Some(1), Some(2), CONNECT_RETRY, true).await;
    let conn = daemon.accept().await;
    daemon.wait_until_registered().await;
    let before_cease = Instant::now();
    daemon.exceed_limit(conn).await;

    let _conn = daemon.accept().await;
    let waited = before_cease.elapsed();
    assert!(
        (Duration::from_secs(2)..Duration::from_secs(4)).contains(&waited),
        "restarted after {waited:?}, expected 2 s"
    );
}

/// Nor is it brought forward by a shorter one: nothing happens before it.
#[tokio::test]
async fn max_prefix_restart_longer_than_connect_retry() {
    let daemon = Daemon::start(Some(1), Some(2)).await;
    let conn = daemon.accept().await;
    daemon.wait_until_registered().await;
    let before_cease = Instant::now();
    daemon.exceed_limit(conn).await;

    daemon.assert_inbound_refused().await;
    daemon.assert_no_dial(QUIET).await;

    let _conn = daemon.accept().await;
    let waited = before_cease.elapsed();
    assert!(
        (Duration::from_secs(2)..Duration::from_secs(4)).contains(&waited),
        "restarted after {waited:?}, expected 2 s"
    );
    daemon.wait_until_registered().await;
}

#[tokio::test]
async fn removing_a_peer_cancels_its_pending_restart() {
    let daemon = Daemon::start(Some(1), Some(1)).await;
    let conn = daemon.accept().await;
    daemon.exceed_limit(conn).await;

    daemon.remove_peer().await;

    daemon.assert_no_dial(QUIET).await;
}

/// An UPDATE the daemon resets the session for, and reconnects after (RFC 7606
/// §5.2: path attributes, no NLRI and no ORIGIN cannot be treated as a
/// withdrawal; `session_reconnects_after_daemon_detected_update_error`).
fn update_error_reset() -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::AsPath(AsPath::from_sequence(vec![
            Asn::new(PEER_AS),
        ]))],
        announced: vec![],
    }
}

/// Another reset queued for the same peer behind the latch. RFC 4486 §4: once
/// the bound on automatic restarts is reached (here, with no
/// `max_prefixes_restart`, at once), "the implementation would stop re-trying
/// any BGP connections until some administrative intervention". RFC 4271
/// §8.1.2: a reset for an UPDATE error is an `AutomaticStop` the daemon brings
/// the session back from; queued behind the Cease, it must not.
///
/// The over-limit UPDATE and the UPDATE error are both queued before the event
/// loop handles either: the state lock is held while they are put on its
/// channel, so the loop, blocked on the lock, sees them in that order. With
/// `earlier`, an UPDATE is handled first, so the over-limit one arrives on the
/// drain-loop path (`drain_and_flush`); without, on the first-event path.
///
/// What the peer must see: the max-prefix Cease (in its Hard Reset form when
/// the "N" bit was exchanged, RFC 8538 §3.1), and no second NOTIFICATION; then
/// no dial and no session, after the event loop has handled the queued reset.
async fn assert_stays_down_with_reset_queued_behind(earlier: Option<BgpMessage>, n_bit: bool) {
    let daemon = Daemon::start_with(Some(1), None, CONNECT_RETRY, n_bit).await;
    let mut conn = daemon.accept().await;
    daemon.wait_until_registered().await;

    {
        let _held = daemon.state.write().await;
        if let Some(BgpMessage::Update(update)) = earlier {
            daemon
                .event_tx
                .send((PEER_IP, SessionEvent::RouteUpdate(update)))
                .await
                .unwrap();
        }
        let BgpMessage::Update(over_limit) = two_prefixes() else {
            unreachable!()
        };
        for update in [over_limit, update_error_reset()] {
            daemon
                .event_tx
                .send((PEER_IP, SessionEvent::RouteUpdate(update)))
                .await
                .unwrap();
        }
    }

    assert_eq!(conn.notification().await, max_prefix_cease(n_bit));
    // The session closes the connection after its NOTIFICATION; a second one
    // would arrive before the close.
    let after = tokio::time::timeout(TIMEOUT, conn.reader.next())
        .await
        .expect("the connection was left open after the Cease");
    assert!(after.is_none(), "a message after the Cease: {after:?}");
    daemon.event_loop_caught_up().await;
    assert!(
        daemon
            .state
            .read()
            .await
            .max_prefix_latched
            .contains(&PEER_IP)
    );
    daemon.assert_no_dial(QUIET).await;
    daemon.assert_inbound_refused().await;
    assert!(!daemon.is_registered().await);
}

#[tokio::test]
async fn reset_queued_behind_the_latch_does_not_undo_it_first_event_path() {
    for n_bit in [false, true] {
        assert_stays_down_with_reset_queued_behind(None, n_bit).await;
    }
}

#[tokio::test]
async fn reset_queued_behind_the_latch_does_not_undo_it_drain_loop_path() {
    for n_bit in [false, true] {
        assert_stays_down_with_reset_queued_behind(Some(announce(&[[192, 0, 2, 0]])), n_bit).await;
    }
}

#[tokio::test]
async fn session_reconnects_after_daemon_detected_update_error() {
    let daemon = Daemon::start(None, None).await;
    let mut conn = daemon.accept().await;
    daemon.wait_until_registered().await;

    // RFC 7606 §5.2: path attributes, no NLRI and no ORIGIN cannot be treated
    // as a withdrawal, so the session is reset.
    conn.send(BgpMessage::Update(UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::AsPath(AsPath::from_sequence(vec![
            Asn::new(PEER_AS),
        ]))],
        announced: vec![],
    }))
    .await;
    assert_eq!(
        conn.notification().await.error,
        NotificationError::UpdateMessage(UpdateMsgError::MissingWellKnownAttribute),
    );
    drop(conn);

    let _conn = daemon.accept().await;
    daemon.wait_until_registered().await;
}
