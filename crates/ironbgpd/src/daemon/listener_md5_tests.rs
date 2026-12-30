//! TCP MD5 keys on the BGP listener, through the daemon (issue #66).
//!
//! The listener itself is proven in `ironbgp-session`
//! (`transport::listener` unit tests and `tests/listener_md5_loopback.rs`).
//! These tests prove the daemon wiring: static peers' keys reach the
//! listener, `AddPeer` installs a key before the peer's inbound connections
//! are routed, `RemovePeer` removes it, and a key that cannot be enforced
//! keeps the peer's inbound connections away from its session.
//!
//! Each test observes the outcome where an attacker would see it: whether a
//! TCP client from the peer's address completes its handshake, and whether
//! that connection reaches the session as `SessionCommand::IncomingConnection`.
//!
//! RFC 4271 Security Considerations: a BGP implementation "MUST support the
//! authentication mechanism specified in RFC 2385" and "must allow a network
//! administrator to activate it on a per-peer basis". RFC 5925 §8: required
//! TCP MD5 must be "validated on all incoming segments". RFC 2385 §2.0:
//! failing segments are "dropped" with no response, so a client without the
//! right key times out (§4.1).

#![allow(clippy::too_many_lines)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ironbgp_session::transport::tcp_md5::{TcpMd5Error, TcpMd5Key, TcpMd5Unsupported};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpSocket, TcpStream};

use super::*;
use crate::supervision::log_limit::LogLimit;

const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LOOPBACK_V6: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);
const CONNECT_WAIT: Duration = Duration::from_millis(1500);

/// How long something the test waits for may take before the test fails. It
/// waits for what it needs to see (a command applied, a socket replaced, a
/// connection routed or closed), never for a fixed time: on a loaded machine
/// a fixed wait can end before the daemon has acted, and a check that
/// nothing happened then passes without testing anything (#253).
const DEADLINE: Duration = Duration::from_secs(10);

// ── test doubles ─────────────────────────────────────────────────────────────

/// A session handle whose inbound connections arrive on a test channel.
struct ProbeHandle {
    incoming: mpsc::Sender<SessionCommand>,
}

impl SessionHandle for ProbeHandle {
    async fn start(&self) {}
    async fn next_event(&mut self) -> Option<SessionEvent> {
        std::future::pending().await
    }
    fn stop_sender(&self) -> mpsc::Sender<SessionCommand> {
        mpsc::channel(1).0
    }
    fn incoming_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.incoming.clone()
    }
    async fn send_route_refresh(&self, _rr: ironbgp_session::message::RouteRefreshMessage) {}
    async fn set_reconnect_capabilities(&self, _caps: Vec<Capability>) {}
}

/// A [`TcpMd5Port`] that records calls and either "installs" every key or
/// reports that the host cannot enforce TCP MD5. It never touches the
/// kernel, so it proves wiring, not enforcement.
pub(super) struct FakePort {
    supported: bool,
    calls: StdMutex<Vec<(&'static str, IpAddr)>>,
}

impl FakePort {
    pub(super) fn new(supported: bool) -> Self {
        Self {
            supported,
            calls: StdMutex::new(Vec::new()),
        }
    }
    fn calls(&self) -> Vec<(&'static str, IpAddr)> {
        self.calls.lock().unwrap().clone()
    }
}

impl TcpMd5Port for FakePort {
    fn install(
        &self,
        _socket: BorrowedFd<'_>,
        peer: IpAddr,
        _key: &TcpMd5Key,
    ) -> Result<(), TcpMd5Error> {
        self.calls.lock().unwrap().push(("install", peer));
        if self.supported {
            Ok(())
        } else {
            Err(TcpMd5Error::Unsupported(TcpMd5Unsupported::Platform))
        }
    }

    fn remove(&self, _socket: BorrowedFd<'_>, peer: IpAddr) -> Result<(), TcpMd5Error> {
        self.calls.lock().unwrap().push(("remove", peer));
        Ok(())
    }
}

/// A [`TcpMd5Port`] that passes every call to `P` and records it.
struct Recorded<P> {
    port: P,
    calls: StdMutex<Vec<(&'static str, IpAddr)>>,
}

impl<P> Recorded<P> {
    fn new(port: P) -> Self {
        Self {
            port,
            calls: StdMutex::new(Vec::new()),
        }
    }
    fn installs(&self) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(call, _)| *call == "install")
            .count()
    }
}

impl<P: TcpMd5Port> TcpMd5Port for Recorded<P> {
    fn install(
        &self,
        socket: BorrowedFd<'_>,
        peer: IpAddr,
        key: &TcpMd5Key,
    ) -> Result<(), TcpMd5Error> {
        self.calls.lock().unwrap().push(("install", peer));
        self.port.install(socket, peer, key)
    }

    fn remove(&self, socket: BorrowedFd<'_>, peer: IpAddr) -> Result<(), TcpMd5Error> {
        self.calls.lock().unwrap().push(("remove", peer));
        self.port.remove(socket, peer)
    }
}

// ── helpers ──────────────────────────────────────────────────────────────────

/// Returns once the command processor has applied every command sent on
/// `cmd_tx` before this call: `CompleteReplay` is queued behind earlier peer
/// changes, so they are applied before it is answered (`DaemonCommand`).
/// With no replay gate configured it changes nothing.
async fn applied(cmd_tx: &mpsc::Sender<DaemonCommand>) {
    let (reply, answered) = tokio::sync::oneshot::channel();
    cmd_tx
        .send(DaemonCommand::CompleteReplay(reply))
        .await
        .unwrap();
    tokio::time::timeout(DEADLINE, answered)
        .await
        .expect("the command processor never answered")
        .expect("the command processor dropped the answer");
}

/// Returns once `installs()` reaches `n`. A key installed while the listener
/// listens makes it replace its socket, installing every key on the new one
/// before `listen()`; the replacement is synchronous in the listener's task,
/// which runs on this test's single thread, so once the install is seen the
/// new socket is listening.
async fn installs_reach(installs: impl Fn() -> usize, n: usize) {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while installs() < n {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{} of {n} key installs: the listener never replaced its socket",
            installs()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub(super) fn key(s: &str) -> TcpMd5Key {
    s.parse().unwrap()
}

fn peer_config(address: IpAddr, md5: Option<&str>) -> config::PeerConfig {
    config::PeerConfig {
        ebgp_multihop: None,
        ttl_security_hops: None,
        address,
        port: 179,
        remote_as: 65002,
        import_default: None,
        export_default: None,
        import_default_v6: None,
        md5_password: md5.map(|k| k.parse().unwrap()),
        is_rr_client: false,
        next_hop_self: false,
        originated_next_hop_v4: Default::default(),
        originated_next_hop_v6: Default::default(),
        hold_time: None,
        shutdown_message: None,
        connect_retry_time: None,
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

fn daemon_config(peers: Vec<config::PeerConfig>) -> config::Config {
    config::Config {
        daemon: config::DaemonConfig {
            local_as: 65001,
            bgp_id: Ipv4Addr::new(10, 0, 0, 1),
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
            graceful_restart_time: 0,
            restarting: false,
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
        peers,
        bmp_stations: vec![],
        sidecar_path: None,
        restored: Default::default(),
        planned_restart_record: None,
        previous_stop: Default::default(),
        restart_marker: None,
        restart_detection: Default::default(),
    }
}

fn spawn_config() -> SpawnConfig {
    SpawnConfig {
        close_drains: ironbgp_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        graceful_restart_time: 0,
        first_open_restart: crate::daemon::gr_local::RestartState::NotRestarted,
        first_open_forwarding: crate::daemon::gr_local::ForwardingState::NotPreserved.into(),
        confederation_id: None,
        md5_enforcement: Md5Enforcement::Required,
    }
}

pub(super) type Incoming = Arc<RwLock<HashMap<IpAddr, mpsc::Sender<SessionCommand>>>>;

/// Starts a BGP listener on a loopback port of the system's choosing and
/// returns where it listens. It is bound before this returns, so no port is
/// chosen and given up on the way: another process could take it.
fn start_listener<P: TcpMd5Port + Send + Sync + 'static>(
    incoming: Incoming,
    keys: Md5Keys<P>,
) -> SocketAddr {
    start_listener_on(LOOPBACK, incoming, keys)
}

fn start_listener_on<P: TcpMd5Port + Send + Sync + 'static>(
    loopback: IpAddr,
    incoming: Incoming,
    keys: Md5Keys<P>,
) -> SocketAddr {
    let listener = super::peer::bind_bgp_listener(SocketAddr::new(loopback, 0), keys)
        .expect("a loopback listener");
    let addr = listener.local_addr();
    tokio::spawn(super::peer::serve_bgp_listener(
        listener,
        incoming,
        crate::supervision::health::Health::new(),
    ));
    addr
}

/// Starts the command processor; returns its command sender and the channel
/// on which the spawned session's inbound connections arrive.
async fn start_processor<P: TcpMd5Port + Send + Sync + 'static>(
    incoming: Incoming,
    keys: Md5Keys<P>,
    on_spawn: impl Fn() + Send + 'static,
) -> (
    mpsc::Sender<DaemonCommand>,
    mpsc::Receiver<SessionCommand>,
    Arc<RwLock<DaemonState>>,
) {
    let (state, _event_rx, event_tx, stop_senders, _incoming, _keys) =
        build_daemon(&daemon_config(vec![]), |_| ProbeHandle {
            incoming: mpsc::channel(1).0,
        })
        .await;
    let (cmd_tx, cmd_rx) = mpsc::channel(4);
    let (session_tx, session_rx) = mpsc::channel(4);
    tokio::spawn(run_command_processor(
        cmd_rx,
        Arc::clone(&state),
        stop_senders,
        incoming,
        keys,
        event_tx,
        move |_cfg: SessionConfig| {
            on_spawn();
            ProbeHandle {
                incoming: session_tx.clone(),
            }
        },
        spawn_config(),
        None,
    ));
    (cmd_tx, session_rx, state)
}

/// Connects from loopback, signing with `md5` if given (real kernel). `None`
/// if the handshake did not complete within [`CONNECT_WAIT`].
async fn connect(addr: SocketAddr, md5: Option<&TcpMd5Key>) -> Option<TcpStream> {
    let s = match addr {
        SocketAddr::V4(_) => TcpSocket::new_v4().unwrap(),
        SocketAddr::V6(_) => TcpSocket::new_v6().unwrap(),
    };
    if let Some(k) = md5 {
        KernelTcpMd5
            .install(s.as_fd(), addr.ip(), k)
            .expect("install client key");
    }
    match tokio::time::timeout(CONNECT_WAIT, s.connect(addr)).await {
        Ok(Ok(stream)) => Some(stream),
        Ok(Err(e)) => panic!("connect failed instead of timing out (RFC 2385 §4.1): {e}"),
        Err(_) => None,
    }
}

/// Whether the session received an inbound connection, waiting up to
/// [`DEADLINE`] for one.
pub(super) async fn session_got_connection(rx: &mut mpsc::Receiver<SessionCommand>) -> bool {
    matches!(
        tokio::time::timeout(DEADLINE, rx.recv()).await,
        Ok(Some(SessionCommand::IncomingConnection(_)))
    )
}

/// Whether the session has received an inbound connection by now. Only
/// meaningful once the daemon has decided about every connection the test
/// made: it closed them ([`closed_by_daemon`]), or their handshakes never
/// completed.
fn session_has_connection(rx: &mut mpsc::Receiver<SessionCommand>) -> bool {
    matches!(rx.try_recv(), Ok(SessionCommand::IncomingConnection(_)))
}

/// Waits for the daemon's decision on `client`, a connection it should
/// refuse: `true` if it closed it and the session got no connection, `false`
/// if the session got one first (or neither happened within [`DEADLINE`]).
/// Waiting for the close, not for a quiet spell, is what makes "nothing was
/// routed" mean something: once closed, the connection cannot be routed.
async fn refused(client: TcpStream, rx: &mut mpsc::Receiver<SessionCommand>) -> bool {
    tokio::select! {
        closed = closed_by_daemon(client) => closed && !session_has_connection(rx),
        Some(SessionCommand::IncomingConnection(_)) = rx.recv() => false,
    }
}

/// `true` if the daemon closed `client` without sending anything.
async fn closed_by_daemon(mut client: TcpStream) -> bool {
    let mut buf = [0u8; 1];
    match tokio::time::timeout(DEADLINE, client.read(&mut buf)).await {
        Ok(Ok(0)) => true,
        Ok(Err(e)) => e.kind() == std::io::ErrorKind::ConnectionReset,
        Ok(Ok(_)) | Err(_) => false,
    }
}

/// Whether this host enforces TCP MD5. Fails under `CI` on Linux if not.
pub(super) fn host_supports_md5(test: &str) -> bool {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    match KernelTcpMd5.install(probe.as_fd(), LOOPBACK, &key("probe")) {
        Ok(()) => true,
        Err(TcpMd5Error::Unsupported(why)) => {
            assert!(
                !(cfg!(target_os = "linux") && std::env::var_os("CI").is_some()),
                "{test}: CI kernels must support TCP_MD5SIG ({why})"
            );
            eprintln!("{test}: host cannot enforce TCP MD5 ({why}); checking fail-closed");
            false
        }
        Err(e) => panic!("{test}: unexpected error probing TCP_MD5SIG: {e:?}"),
    }
}

// ── wiring (fake port, every platform) ──────────────────────────────────────

/// `AddPeer` installs the key on the listener before the session exists, so
/// before the peer is in `incoming_senders`; afterwards the peer's inbound
/// connection reaches its session.
#[tokio::test]
async fn add_peer_installs_listener_key_before_routing_inbound() {
    let keys: Md5Keys<FakePort> = Arc::new(ListenerKeys::new(FakePort::new(true)));
    let incoming: Incoming = Arc::default();
    let addr = start_listener(Arc::clone(&incoming), Arc::clone(&keys));

    let installed_before_spawn = Arc::new(StdMutex::new(None));
    let (cmd_tx, mut session_rx, _state) = {
        let keys = Arc::clone(&keys);
        let flag = Arc::clone(&installed_before_spawn);
        start_processor(Arc::clone(&incoming), Arc::clone(&keys), move || {
            *flag.lock().unwrap() = Some(keys.port().calls().contains(&("install", LOOPBACK)));
        })
        .await
    };

    cmd_tx
        .send(DaemonCommand::add_peer(peer_config(LOOPBACK, Some("k"))))
        .await
        .unwrap();
    applied(&cmd_tx).await;
    // On the live listener, then on its replacement socket.
    installs_reach(|| keys.port().calls().len(), 2).await;

    assert_eq!(*installed_before_spawn.lock().unwrap(), Some(true));
    assert_eq!(
        keys.configured(LOOPBACK),
        Some(TcpMd5Auth::required(key("k")))
    );
    let _client = TcpStream::connect(addr).await.unwrap();
    assert!(session_got_connection(&mut session_rx).await);
}

/// Issue #66: a required key that the host cannot enforce on the listener
/// must not leave the inbound path open. The handshake completes (nothing
/// in the kernel checks it), but the connection never reaches the session.
/// Such a session is one from the config file, which is kept (set up here as
/// `build_started_daemon` does); `AddPeer` is refused (`addpeer_reply_tests`).
#[tokio::test]
async fn a_peer_with_an_unenforceable_required_key_has_inbound_refused() {
    let keys: Md5Keys<FakePort> = Arc::new(ListenerKeys::new(FakePort::new(false)));
    let incoming: Incoming = Arc::default();
    let addr = start_listener(Arc::clone(&incoming), Arc::clone(&keys));
    let (session_tx, mut session_rx) = mpsc::channel(4);
    set_listener_key(&keys, LOOPBACK, TcpMd5Auth::required(key("k"))).unwrap_err();
    incoming.write().await.insert(LOOPBACK, session_tx);

    let client = TcpStream::connect(addr).await.unwrap();
    assert!(
        refused(client, &mut session_rx).await,
        "the connection was routed, or never closed"
    );
}

/// `RemovePeer` takes the key off the listener (with the remove operation)
/// and forgets it.
#[tokio::test]
async fn remove_peer_removes_the_listener_key() {
    let keys: Md5Keys<FakePort> = Arc::new(ListenerKeys::new(FakePort::new(true)));
    let incoming: Incoming = Arc::default();
    let _addr = start_listener(Arc::clone(&incoming), Arc::clone(&keys));
    let (cmd_tx, _session_rx, _state) =
        start_processor(Arc::clone(&incoming), Arc::clone(&keys), || {}).await;

    cmd_tx
        .send(DaemonCommand::add_peer(peer_config(LOOPBACK, Some("k"))))
        .await
        .unwrap();
    applied(&cmd_tx).await;
    installs_reach(|| keys.port().calls().len(), 2).await;
    cmd_tx
        .send(DaemonCommand::RemovePeer(LOOPBACK))
        .await
        .unwrap();
    applied(&cmd_tx).await;

    assert_eq!(
        keys.port().calls(),
        vec![
            ("install", LOOPBACK), // on the live listener by AddPeer
            ("install", LOOPBACK), // on the listener's replacement socket
            ("remove", LOOPBACK),
        ]
    );
    assert_eq!(keys.configured(LOOPBACK), None);
}

/// Codex review of PR #127: a connection accepted unkeyed just before
/// `AddPeer` installs the peer's key could be looked up in `incoming_senders`
/// just after `AddPeer` added the session, and so reach it without ever
/// having been authenticated. `route_inbound` re-checks the connection's
/// stamp after the lookup; `AddPeer` sets the key before adding the session,
/// so a connection that finds the session also sees the key change.
#[tokio::test]
async fn connection_accepted_before_add_peer_is_not_routed_to_the_new_session() {
    accepted_before_add_peer_body().await;
}

/// Negative control for [`refused`]: with `route_inbound`'s re-check of the
/// connection's stamp switched off, the stale connection is routed, and the
/// test fails at once rather than after a quiet spell.
#[tokio::test]
#[should_panic(expected = "the connection was routed, or never closed")]
async fn the_refusal_check_fails_when_a_stale_connection_is_routed() {
    let _on = super::mutants::activate(super::mutants::Mutant::StaleInboundRouted);
    accepted_before_add_peer_body().await;
}

async fn accepted_before_add_peer_body() {
    let keys: Md5Keys<FakePort> = Arc::new(ListenerKeys::new(FakePort::new(true)));
    let mut listener =
        BgpListener::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&keys)).unwrap();
    let (tx, mut session_rx) = mpsc::channel(4);
    let incoming: Incoming = Arc::default();

    // Positive control: an unkeyed peer's connection is routed.
    incoming.write().await.insert(LOOPBACK, tx.clone());
    let _routed = TcpStream::connect(listener.local_addr()).await.unwrap();
    let inbound = listener.accept().await.unwrap();
    super::peer::route_inbound(&listener, inbound, &incoming, &LogLimit::default()).await;
    assert!(session_got_connection(&mut session_rx).await);
    incoming.write().await.clear();

    // The race: accepted before AddPeer, routed after it.
    let client = TcpStream::connect(listener.local_addr()).await.unwrap();
    let inbound = listener.accept().await.unwrap();
    set_listener_key(&keys, LOOPBACK, TcpMd5Auth::required(key("k"))).unwrap();
    incoming.write().await.insert(LOOPBACK, tx);
    super::peer::route_inbound(&listener, inbound, &incoming, &LogLimit::default()).await;

    assert!(
        refused(client, &mut session_rx).await,
        "the connection was routed, or never closed"
    );
}

/// A peer without `md5_password` puts nothing on the listener.
#[tokio::test]
async fn add_peer_without_password_installs_nothing() {
    without_password_body().await;
}

/// Negative control for [`applied`]: with the command processor dropping
/// `AddPeer` and still answering the `CompleteReplay` behind it, the test
/// fails on its precondition instead of finding nothing installed.
#[tokio::test]
#[should_panic(expected = "precondition: the peer was added")]
async fn the_applied_wait_fails_when_add_peer_is_dropped() {
    let _on = super::mutants::activate(super::mutants::Mutant::PeerChangesIgnored);
    without_password_body().await;
}

async fn without_password_body() {
    let keys: Md5Keys<FakePort> = Arc::new(ListenerKeys::new(FakePort::new(true)));
    let incoming: Incoming = Arc::default();
    let _addr = start_listener(Arc::clone(&incoming), Arc::clone(&keys));
    let (cmd_tx, _session_rx, _state) =
        start_processor(Arc::clone(&incoming), Arc::clone(&keys), || {}).await;

    cmd_tx
        .send(DaemonCommand::add_peer(peer_config(LOOPBACK, None)))
        .await
        .unwrap();
    applied(&cmd_tx).await;
    assert!(
        incoming.read().await.contains_key(&LOOPBACK),
        "precondition: the peer was added"
    );
    assert!(keys.port().calls().is_empty());
}

// ── live kernel ──────────────────────────────────────────────────────────────

/// Whether `::1` can be bound. Only a developer's host may lack it.
fn ipv6_loopback() -> bool {
    let bound = std::net::TcpListener::bind((LOOPBACK_V6, 0));
    assert!(
        bound.is_ok() || std::env::var_os("CI").is_none(),
        "CI needs an IPv6 loopback: {bound:?}"
    );
    bound.is_ok()
}

/// A statically configured peer with `md5_password`: on a host that
/// enforces TCP MD5, an unsigned or wrongly signed client from the peer's
/// address never completes its handshake and never reaches the session,
/// while the matching key does. On a host that cannot enforce it, the
/// unsigned client gets a TCP connection that the daemon closes without
/// routing it.
#[tokio::test]
async fn static_peer_inbound_requires_the_key() {
    static_peer_inbound_requires_the_key_body(LOOPBACK).await;
}

/// The same over IPv6 (issue #188).
#[tokio::test]
async fn static_peer_inbound_requires_the_key_over_ipv6() {
    if ipv6_loopback() {
        static_peer_inbound_requires_the_key_body(LOOPBACK_V6).await;
    }
}

async fn static_peer_inbound_requires_the_key_body(loopback: IpAddr) {
    let enforced = host_supports_md5("static_peer_inbound_requires_the_key");
    let (session_tx, mut session_rx) = mpsc::channel(4);
    let cfg = daemon_config(vec![peer_config(loopback, Some("static-key"))]);
    let (_state, _rx, _event_tx, _stop, incoming, keys) =
        build_daemon(&cfg, move |_| ProbeHandle {
            incoming: session_tx.clone(),
        })
        .await;
    let addr = start_listener_on(loopback, incoming, keys);

    if enforced {
        assert!(connect(addr, None).await.is_none(), "unsigned SYN dropped");
        assert!(connect(addr, Some(&key("wrong"))).await.is_none());
        assert!(!session_has_connection(&mut session_rx));
        let _c = connect(addr, Some(&key("static-key")))
            .await
            .expect("matching key connects");
        assert!(session_got_connection(&mut session_rx).await);
    } else {
        let client = connect(addr, None).await.expect("kernel does not check");
        assert!(
            refused(client, &mut session_rx).await,
            "the connection was routed, or never closed"
        );
    }
}

/// The same for a peer added with `AddPeer` while the listener runs, then
/// removed with `RemovePeer`: after removal a client that still signs is
/// dropped, because the key is gone from the listener (`TCP_MD5UNEXPECTED`).
#[tokio::test]
async fn dynamic_peer_inbound_requires_the_key_until_removed() {
    dynamic_peer_inbound_requires_the_key_until_removed_body(LOOPBACK).await;
}

/// The same over IPv6 (issue #188).
#[tokio::test]
async fn dynamic_peer_inbound_requires_the_key_until_removed_over_ipv6() {
    if ipv6_loopback() {
        dynamic_peer_inbound_requires_the_key_until_removed_body(LOOPBACK_V6).await;
    }
}

async fn dynamic_peer_inbound_requires_the_key_until_removed_body(loopback: IpAddr) {
    let enforced = host_supports_md5("dynamic_peer_inbound_requires_the_key_until_removed");
    let keys: Md5Keys<Recorded<KernelTcpMd5>> =
        Arc::new(ListenerKeys::new(Recorded::new(KernelTcpMd5)));
    let incoming: Incoming = Arc::default();
    let addr = start_listener_on(loopback, Arc::clone(&incoming), Arc::clone(&keys));
    let (cmd_tx, mut session_rx, _state) =
        start_processor(Arc::clone(&incoming), Arc::clone(&keys), || {}).await;

    cmd_tx
        .send(DaemonCommand::add_peer(peer_config(
            loopback,
            Some("dynamic-key"),
        )))
        .await
        .unwrap();
    applied(&cmd_tx).await;

    if enforced {
        // On the live listener, then on its replacement socket.
        installs_reach(|| keys.port().installs(), 2).await;
        assert!(connect(addr, None).await.is_none(), "unsigned SYN dropped");
        assert!(connect(addr, Some(&key("wrong"))).await.is_none());
        assert!(!session_has_connection(&mut session_rx));
        let _c = connect(addr, Some(&key("dynamic-key")))
            .await
            .expect("matching key connects");
        assert!(session_got_connection(&mut session_rx).await);

        cmd_tx
            .send(DaemonCommand::RemovePeer(loopback))
            .await
            .unwrap();
        applied(&cmd_tx).await;
        assert!(
            connect(addr, Some(&key("dynamic-key"))).await.is_none(),
            "key removed from the listener"
        );
    } else {
        let client = connect(addr, None).await.expect("kernel does not check");
        assert!(
            refused(client, &mut session_rx).await,
            "the connection was routed, or never closed"
        );
    }
}

/// A keyed peer written as an IPv4-mapped address: its connections arrive over
/// IPv4, from an address the listener holds no key for. They must be closed,
/// not handed to the peer's session unauthenticated.
#[tokio::test]
async fn an_ipv4_mapped_peer_gets_no_unauthenticated_connection() {
    let mapped = IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
    let (session_tx, mut session_rx) = mpsc::channel(4);
    let cfg = daemon_config(vec![peer_config(mapped, Some("k"))]);
    let (_state, _rx, _event_tx, _stop, incoming, keys) =
        build_daemon(&cfg, move |_| ProbeHandle {
            incoming: session_tx.clone(),
        })
        .await;
    assert!(
        incoming.read().await.contains_key(&mapped),
        "precondition: the peer is configured"
    );
    let addr = start_listener(incoming, keys);

    let client = connect(addr, None).await.expect("no key for 127.0.0.1");
    assert!(
        refused(client, &mut session_rx).await,
        "the connection was routed, or never closed"
    );
}
