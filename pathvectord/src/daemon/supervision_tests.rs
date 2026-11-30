//! Issue #235: what the loss of each subsystem does to the running daemon.
//!
//! Most tests drive the real composition root (`run_with`) with mock sessions
//! and real sockets, and provoke the failure from outside.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener},
    sync::{Arc, Mutex},
    time::Duration,
};

use pathvector_client::{DaemonClient, PathvectorClient, types::AddPeerParams};
use pathvector_rib::BestPathChange;
use pathvector_session::{
    message::{Capability, RouteRefreshMessage, UpdateMessage},
    transport::{SessionCommand, SessionConfig, SessionEvent, SessionHandle},
};
use pathvector_sys::FibWrite;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
    task::JoinHandle,
};

use super::{
    bootstrap::{build_daemon, install_fib_writer, run_with},
    event_loop::run_event_loop_with_heartbeat,
};
use crate::{
    config,
    supervision::{
        FatalFailure, Supervisor, Task,
        health::{Health, ListenerFamily, Report, Status},
    },
};

const PEER: &str = "192.0.2.1";
const DOOMED_PEER: &str = "192.0.2.99";

// ── Sessions ─────────────────────────────────────────────────────────────

struct MockSession {
    events: mpsc::Receiver<SessionEvent>,
    updates: mpsc::Sender<UpdateMessage>,
    commands: mpsc::Sender<SessionCommand>,
}

impl SessionHandle for MockSession {
    async fn start(&self) {}
    async fn next_event(&mut self) -> Option<SessionEvent> {
        self.events.recv().await
    }
    fn update_sender(&self) -> mpsc::Sender<UpdateMessage> {
        self.updates.clone()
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

/// Keeps each mock session alive. Clearing it ends their event streams, as the
/// death of a real session task does.
type Sessions = Arc<Mutex<Vec<mpsc::Sender<SessionEvent>>>>;

fn mock_sessions() -> (
    impl Fn(SessionConfig) -> MockSession + Clone + Send + Sync + 'static,
    Sessions,
) {
    let sessions = Sessions::default();
    let alive = Arc::clone(&sessions);
    let spawn = move |cfg: SessionConfig| {
        assert_ne!(
            cfg.peer_addr.ip().to_string(),
            DOOMED_PEER,
            "injected session spawn failure"
        );
        let (event_tx, events) = mpsc::channel(8);
        let (updates, _) = mpsc::channel(8);
        let (commands, _) = mpsc::channel(8);
        alive.lock().unwrap().push(event_tx);
        MockSession {
            events,
            updates,
            commands,
        }
    };
    (spawn, sessions)
}

// ── A daemon ─────────────────────────────────────────────────────────────

struct Ports {
    grpc: u16,
    bgp: u16,
}

fn free_port() -> u16 {
    TcpListener::bind("0.0.0.0:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn ports() -> Ports {
    Ports {
        grpc: free_port(),
        bgp: free_port(),
    }
}

/// `daemon` is extra lines for the `[daemon]` table.
fn config_with(ports: &Ports, daemon: &str) -> config::Config {
    toml::from_str(&format!(
        r#"
[daemon]
local_as  = 65001
bgp_id    = "10.0.0.1"
grpc_port = {}
bgp_port  = {}
fib_table = 4242
{daemon}

[[peers]]
address   = "{PEER}"
remote_as = 65002
"#,
        ports.grpc, ports.bgp
    ))
    .unwrap()
}

struct Daemon {
    health: Health,
    run: JoinHandle<FatalFailure>,
    sessions: Sessions,
}

fn start(cfg: config::Config) -> Daemon {
    let (spawn, sessions) = mock_sessions();
    let health = Health::new();
    let run = tokio::spawn(run_with(cfg, spawn, health.clone()));
    Daemon {
        health,
        run,
        sessions,
    }
}

impl Daemon {
    async fn wait_for(&self, what: &str, holds: impl Fn(&Report) -> bool) -> Report {
        let wait = async {
            loop {
                let report = self.health.report();
                if holds(&report) {
                    return report;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .unwrap_or_else(|_| panic!("never {what}: {:?}", self.health.report()))
    }

    async fn ready(&self) -> Report {
        self.wait_for("ready", |r| r.ready).await
    }

    async fn fatal(self) -> (FatalFailure, Report) {
        let failure = tokio::time::timeout(Duration::from_secs(10), self.run)
            .await
            .expect("the daemon kept running")
            .expect("run_with panicked");
        (failure, self.health.report())
    }
}

fn hold(port: u16) -> TcpListener {
    TcpListener::bind(("0.0.0.0", port)).unwrap()
}

fn hold_v6(port: u16) -> socket2::Socket {
    let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).unwrap();
    socket.set_only_v6(true).unwrap();
    socket
        .bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())
        .unwrap();
    socket.listen(1).unwrap();
    socket
}

fn has(report: &Report, reason: &str) -> bool {
    report.degraded_codes().contains(&reason)
}

async fn http_get(port: u16, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

// ── Startup ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_started_daemon_serves_readiness_on_its_own_port() {
    let health_port = free_port();
    let daemon = start(config_with(
        &ports(),
        &format!("health_port = {health_port}"),
    ));
    let report = daemon.ready().await;
    for reason in [
        "bgp_listener_ipv4_down",
        "bgp_listener_ipv6_down",
        "peer_session_task_dead",
    ] {
        assert!(!has(&report, reason), "{report:?}");
    }
    let readyz = http_get(health_port, "/readyz").await;
    assert!(readyz.starts_with("HTTP/1.1 200 "), "{readyz}");
    assert!(!daemon.run.is_finished());
}

#[tokio::test]
async fn a_health_port_that_cannot_be_bound_fails_startup() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let daemon = start(config_with(&ports(), &format!("health_port = {port}")));
    let (failure, _) = daemon.fatal().await;
    assert_eq!(failure.task, Task::HealthListener);
}

// ── Management API ───────────────────────────────────────────────────────

/// Before supervision the daemon carried on without its management API.
#[tokio::test]
async fn losing_the_management_api_is_fatal() {
    let ports = ports();
    let _taken = hold(ports.grpc);
    let (failure, report) = start(config_with(&ports, "")).fatal().await;
    assert_eq!(failure.task, Task::ManagementApi);
    assert!(!report.live);
    assert_eq!(report.failed[0].reason, "management_api_stopped");
}

#[tokio::test]
async fn a_command_processor_panic_is_fatal_and_named() {
    let ports = ports();
    let daemon = start(config_with(&ports, ""));
    daemon.ready().await;
    let mut client = PathvectorClient::connect(format!("http://127.0.0.1:{}", ports.grpc)).unwrap();
    // The session factory panics for this peer, inside the processor.
    let doomed = AddPeerParams {
        address: DOOMED_PEER.parse().unwrap(),
        remote_as: 65099,
        port: None,
        import_default: None,
        export_default: None,
        md5_password: None,
    };
    // Retried while the server is still binding.
    while client.add_peer(doomed.clone()).await.is_err() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (failure, _) = daemon.fatal().await;
    assert_eq!(failure.task, Task::CommandProcessor);
    assert!(failure.detail.contains("injected"), "{}", failure.detail);
}

// ── BGP listeners ────────────────────────────────────────────────────────

#[tokio::test]
async fn one_listener_down_is_degraded() {
    let ports = ports();
    let _taken = hold(ports.bgp);
    let daemon = start(config_with(&ports, ""));
    let report = daemon.ready().await;
    assert!(has(&report, "bgp_listener_ipv4_down"), "{report:?}");
    assert!(!has(&report, "bgp_listener_ipv6_down"), "{report:?}");
    assert_eq!(report.status, Status::Degraded);
}

#[tokio::test]
async fn no_listener_is_alive_but_not_ready() {
    let ports = ports();
    let _v4 = hold(ports.bgp);
    let _v6 = hold_v6(ports.bgp);
    let daemon = start(config_with(&ports, ""));
    let report = daemon
        .wait_for("started", |r| !r.not_ready_codes().contains(&"starting"))
        .await;
    assert_eq!(report.not_ready_codes(), ["no_bgp_listener"]);
    assert!(report.live);
    assert!(has(&report, "bgp_listener_ipv4_down"));
    assert!(has(&report, "bgp_listener_ipv6_down"));
    assert!(!daemon.run.is_finished(), "dial-only is not fatal");
}

// ── Metrics ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_metrics_listener_that_cannot_be_bound_is_degraded() {
    let taken = hold(0);
    let port = taken.local_addr().unwrap().port();
    let daemon = start(config_with(&ports(), &format!("metrics_port = {port}")));
    let report = daemon.ready().await;
    assert!(has(&report, "metrics_exporter_down"), "{report:?}");
    assert!(report.live);
}

// ── RPKI ─────────────────────────────────────────────────────────────────

/// An RTR cache that completes one empty synchronization and then, when told
/// to, closes the connection and stops listening (RFC 8210 §5.5, §5.8).
async fn rtr_cache() -> (u16, tokio::sync::oneshot::Sender<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (close, closed) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut reset_query = [0; 8];
        stream.read_exact(&mut reset_query).await.unwrap();
        // Version 1, Cache Response (3), Session ID 7, length 8.
        let mut reply = vec![1, 3, 0, 7, 0, 0, 0, 8];
        // Version 1, End of Data (7), Session ID 7, length 24, then serial
        // number and the refresh, retry and expire intervals.
        reply.extend([1, 7, 0, 7, 0, 0, 0, 24]);
        for word in [1_u32, 3600, 600, 7200] {
            reply.extend(word.to_be_bytes());
        }
        stream.write_all(&reply).await.unwrap();
        let _ = closed.await;
    });
    (port, close)
}

#[tokio::test]
async fn losing_the_rpki_cache_degrades_and_nothing_else() {
    let (port, close) = rtr_cache().await;
    let daemon = start(config_with(
        &ports(),
        &format!("[daemon.rpki]\nhost = \"127.0.0.1\"\nport = {port}"),
    ));
    daemon
        .wait_for("synchronized", |r| {
            r.ready && !has(r, "rpki_cache_disconnected")
        })
        .await;

    close.send(()).unwrap();
    let report = daemon
        .wait_for("degraded", |r| has(r, "rpki_cache_disconnected"))
        .await;
    assert!(report.ready);
    assert!(report.live);
    assert!(!daemon.run.is_finished());
}

// ── Peer session tasks ───────────────────────────────────────────────────

#[tokio::test]
async fn a_dead_session_task_is_reported_until_the_peer_is_removed() {
    let ports = ports();
    let daemon = start(config_with(&ports, ""));
    daemon.ready().await;

    daemon.sessions.lock().unwrap().clear();
    let report = daemon
        .wait_for("degraded", |r| has(r, "peer_session_task_dead"))
        .await;
    assert!(report.ready, "not restarted here (GH #223), only reported");
    let dead = report
        .degraded
        .iter()
        .find(|r| r.reason == "peer_session_task_dead")
        .unwrap();
    assert_eq!(dead.detail.as_deref(), Some(PEER));

    let mut client = PathvectorClient::connect(format!("http://127.0.0.1:{}", ports.grpc)).unwrap();
    let peer: IpAddr = PEER.parse().unwrap();
    while client.remove_peer(peer).await.is_err() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    daemon
        .wait_for("recovered", |r| !has(r, "peer_session_task_dead"))
        .await;
}

// ── FIB writer ───────────────────────────────────────────────────────────

struct PanickingFib;

impl FibWrite for PanickingFib {
    async fn install_v4(&self, _: Ipv4Addr, _: u8, _: Ipv4Addr) -> std::io::Result<()> {
        panic!("injected FIB writer failure")
    }
    async fn withdraw_v4(&self, _: Ipv4Addr, _: u8) -> std::io::Result<()> {
        panic!("injected FIB writer failure")
    }
    async fn install_v6(&self, _: Ipv6Addr, _: u8, _: Ipv6Addr) -> std::io::Result<()> {
        panic!("injected FIB writer failure")
    }
    async fn withdraw_v6(&self, _: Ipv6Addr, _: u8) -> std::io::Result<()> {
        panic!("injected FIB writer failure")
    }
    async fn install_blackhole_v4(&self, _: Ipv4Addr, _: u8) -> std::io::Result<()> {
        panic!("injected FIB writer failure")
    }
    async fn withdraw_blackhole_v4(&self, _: Ipv4Addr, _: u8) -> std::io::Result<()> {
        panic!("injected FIB writer failure")
    }
    async fn install_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> std::io::Result<()> {
        panic!("injected FIB writer failure")
    }
    async fn withdraw_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> std::io::Result<()> {
        panic!("injected FIB writer failure")
    }
}

#[tokio::test]
async fn losing_the_fib_writer_is_fatal() {
    let (spawn, _sessions) = mock_sessions();
    let (state, ..) = build_daemon(&config_with(&ports(), ""), spawn).await;
    let health = Health::new();
    let mut supervisor = Supervisor::new(health.clone());
    let fib = {
        let mut state = state.write().await;
        install_fib_writer(PanickingFib, &mut state, &mut supervisor);
        state.fib_manager.clone().expect("installed")
    };

    fib.apply_v4(BestPathChange::Withdrawn("10.0.0.0/8".parse().unwrap()));

    let failure = tokio::time::timeout(Duration::from_secs(5), supervisor.run())
        .await
        .expect("the writer's death went unnoticed");
    assert_eq!(failure.task, Task::FibWriter);
    assert_eq!(health.report().failed[0].reason, "fib_writer_stopped");
}

// ── Event loop ───────────────────────────────────────────────────────────

/// A loop that cannot take the state lock can process nothing, though its
/// task and every socket are still there.
#[tokio::test(start_paused = true)]
async fn an_event_loop_that_cannot_progress_is_not_ready() {
    let (spawn, _sessions) = mock_sessions();
    let cfg = config_with(&ports(), "");
    let (state, event_rx, _event_tx, stop_senders, _, _) = build_daemon(&cfg, spawn).await;
    let health = Health::new();
    health.listener_bound(ListenerFamily::Ipv4);
    health.startup_complete();
    tokio::spawn(run_event_loop_with_heartbeat(
        event_rx,
        Arc::clone(&state),
        stop_senders,
        None,
        health.heartbeat(),
    ));
    // Just after the MRAI tick at 60 s. The next is at 75 s, so for the
    // window below no timer handler wants the lock: only the loop's own check
    // can notice that it cannot be had.
    tokio::time::sleep(Duration::from_millis(60_500)).await;
    assert!(health.report().ready, "an idle loop is responsive");

    let stuck = state.write().await;
    tokio::time::sleep(Duration::from_secs(12)).await;
    let report = health.report();
    assert_eq!(report.not_ready_codes(), ["event_loop_unresponsive"]);
    assert!(report.live);

    drop(stuck);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(health.report().ready);
}
