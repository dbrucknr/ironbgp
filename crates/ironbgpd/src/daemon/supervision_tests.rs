//! Issue #235: the three failure classes (startup failure, a task ending while
//! the daemon runs, and a failing backend) and what each does to readiness.
//!
//! The tests drive the real composition root (`run_until`) with mock sessions,
//! a scripted kernel and real sockets. That a supervisor notices both a return
//! and a panic of each task is proved in `supervision/mod.rs`; here, ending
//! each task of a running daemon proves that it is watched.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use ironbgp_client::{DaemonClient, IronbgpClient, types::AddPeerParams};
use ironbgp_session::{
    fsm::{SessionInfo, UpdateSender},
    message::{
        Capability, CeaseError, NotificationError, NotificationMessage, PathAttribute,
        RouteRefreshMessage, UpdateMessage, decode_shutdown_message,
    },
    transport::{SessionCommand, SessionConfig, SessionEvent, SessionHandle},
};
use ironbgp_sys::FibWrite;
use ironbgp_sys::fib::ImmediateNextHop;
use ironbgp_types::{AsPath, Asn, Nlri, Origin, PeerType};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, watch},
    task::JoinHandle,
};

use super::{
    bootstrap::{
        Exit, KernelFibParts, SnapshotState, StopOutcome, Stopped, build_daemon, run_until,
    },
    event_loop::run_event_loop_with_heartbeat,
};
use crate::{
    config,
    management::ManagementListener,
    shutdown::{
        Signal, StopRequests,
        coordinator::{Closed, KernelOutcome},
    },
    supervision::{
        Cause, FatalFailure, Startup, Task,
        health::{Health, ListenerFamily, Report, Status},
    },
};

const PEER: &str = "192.0.2.1";
const DOOMED_PEER: &str = "192.0.2.99";
/// A peer whose session never reports that it has finished closing.
const STUCK_PEER: &str = "192.0.2.77";
/// A peer whose session reports that its NOTIFICATION could not be written.
const MUTE_PEER: &str = "192.0.2.78";
const V4: Task = Task::BgpListener(ListenerFamily::Ipv4);
const V6: Task = Task::BgpListener(ListenerFamily::Ipv6);

// ── Sessions ─────────────────────────────────────────────────────────────

/// What a mock session task is told to do.
enum Script {
    Emit(SessionEvent),
    Panic,
}

/// One real task per session. Dropping its script sender makes it return.
type Sessions = Arc<Mutex<Vec<mpsc::Sender<Script>>>>;

struct MockSession {
    events: mpsc::Receiver<SessionEvent>,
    updates: mpsc::Sender<UpdateMessage>,
    commands: mpsc::Sender<SessionCommand>,
    starts: Arc<AtomicUsize>,
}

impl SessionHandle for MockSession {
    async fn start(&self) {
        self.starts.fetch_add(1, Ordering::SeqCst);
    }
    /// Like a real session, attaches the session's UPDATE queue to
    /// `Established`.
    async fn next_event(&mut self) -> Option<SessionEvent> {
        let mut event = self.events.recv().await?;
        if let SessionEvent::Established(info) = &mut event {
            info.updates
                .get_or_insert_with(|| UpdateSender(self.updates.clone()));
        }
        Some(event)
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

fn mock_sessions() -> (
    impl Fn(SessionConfig) -> MockSession + Clone + Send + Sync + 'static,
    Sessions,
) {
    let (spawn, sessions, _) = mock_sessions_counting();
    (spawn, sessions)
}

/// [`mock_sessions`], and how many times a session has been started, by
/// `start()` or by `SessionCommand::Start`.
fn mock_sessions_counting() -> (
    impl Fn(SessionConfig) -> MockSession + Clone + Send + Sync + 'static,
    Sessions,
    Arc<AtomicUsize>,
) {
    let (spawn, sessions, starts, _) = mock_sessions_recording();
    (spawn, sessions, starts)
}

/// What a mock session was told, other than to start.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Told {
    /// `SessionCommand::Notification`.
    Notification(NotificationMessage),
    /// `SessionCommand::HardStop`.
    HardStop(NotificationMessage),
    /// `SessionCommand::StopForRestart`.
    StopForRestart(NotificationMessage),
    Retire,
    Other,
}

type CommandLog = Arc<Mutex<Vec<(IpAddr, Told)>>>;

/// [`mock_sessions_counting`], also recording what each session is told. A
/// session answers `SessionCommand::Retire` as a real one does, with
/// `SessionEvent::Retired`, except one to [`STUCK_PEER`], and one to
/// [`MUTE_PEER`] says its NOTIFICATION was not written.
fn mock_sessions_recording() -> (
    impl Fn(SessionConfig) -> MockSession + Clone + Send + Sync + 'static,
    Sessions,
    Arc<AtomicUsize>,
    CommandLog,
) {
    let sessions = Sessions::default();
    let scripts = Arc::clone(&sessions);
    let starts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&starts);
    let log = CommandLog::default();
    let logged = Arc::clone(&log);
    let spawn = move |cfg: SessionConfig| {
        let peer = cfg.peer_addr.ip();
        let stuck = peer.to_string() == STUCK_PEER;
        let delivery = if peer.to_string() == MUTE_PEER {
            ironbgp_session::transport::NotificationDelivery::NotWritten
        } else {
            ironbgp_session::transport::NotificationDelivery::Written
        };
        assert_ne!(
            cfg.peer_addr.ip().to_string(),
            DOOMED_PEER,
            "injected session spawn failure"
        );
        let (event_tx, events) = mpsc::channel(8);
        let (updates, mut update_rx) = mpsc::channel(8);
        let (commands, mut command_rx) = mpsc::channel(8);
        let started = Arc::clone(&counted);
        let log = Arc::clone(&logged);
        // Weak: the session's event stream must end when its script does.
        let retired = event_tx.downgrade();
        tokio::spawn(async move {
            while let Some(command) = command_rx.recv().await {
                let told = match command {
                    SessionCommand::Start => {
                        started.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    SessionCommand::Notification(n) => Told::Notification(n),
                    SessionCommand::HardStop(n) => Told::HardStop(n),
                    SessionCommand::StopForRestart(n) => Told::StopForRestart(n),
                    SessionCommand::Retire => Told::Retire,
                    _ => Told::Other,
                };
                let is_retire = told == Told::Retire;
                log.lock().unwrap().push((peer, told));
                if let (true, Some(events)) = (is_retire && !stuck, retired.upgrade()) {
                    let _ = events.send(SessionEvent::Retired(delivery)).await;
                }
            }
        });
        let (script_tx, mut script_rx) = mpsc::channel(8);
        tokio::spawn(async move {
            while let Some(step) = script_rx.recv().await {
                match step {
                    Script::Emit(event) => event_tx.send(event).await.unwrap(),
                    Script::Panic => panic!("injected session task panic"),
                }
            }
        });
        tokio::spawn(async move { while update_rx.recv().await.is_some() {} });
        scripts.lock().unwrap().push(script_tx);
        MockSession {
            events,
            updates,
            commands,
            starts: Arc::clone(&counted),
        }
    };
    (spawn, sessions, starts, log)
}

fn established() -> SessionEvent {
    SessionEvent::Established(SessionInfo {
        peer_as: 65002,
        peer_bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        hold_time: 90,
        peer_capabilities: vec![Capability::FourByteAsn(65002)],
        peer_type: PeerType::External,
        local_addr: Some(std::net::IpAddr::V4(
            crate::daemon::tests::INJECTED_LOCAL_V4,
        )),
        without_capabilities: false,
        updates: None,
    })
}

fn route() -> Nlri<Ipv4Addr> {
    "203.0.113.0/24".parse().unwrap()
}

fn announce() -> SessionEvent {
    SessionEvent::RouteUpdate(UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
            PathAttribute::NextHop(PEER.parse().unwrap()),
        ],
        announced: vec![route()],
    })
}

fn withdraw() -> SessionEvent {
    SessionEvent::RouteUpdate(UpdateMessage {
        withdrawn: vec![route()],
        attributes: vec![],
        announced: vec![],
    })
}

// ── Kernel ───────────────────────────────────────────────────────────────

/// The kernel as the daemon sees it, under the test's control.
#[derive(Clone)]
struct Kernel {
    writer_missing: bool,
    writes_fail: Arc<AtomicBool>,
    writer_panics: Arc<AtomicBool>,
    snapshot: Arc<Mutex<SnapshotState>>,
    /// The routes written and not removed.
    routes: Arc<Mutex<std::collections::BTreeSet<(IpAddr, u8)>>>,
}

impl Kernel {
    fn healthy() -> Self {
        Self {
            writer_missing: false,
            writes_fail: Arc::default(),
            writer_panics: Arc::default(),
            snapshot: Arc::new(Mutex::new(SnapshotState::Current)),
            routes: Arc::default(),
        }
    }

    fn routes(&self) -> Vec<(IpAddr, u8)> {
        self.routes.lock().unwrap().iter().copied().collect()
    }

    /// A write: it fails or not as the test says, and is recorded if it
    /// succeeds.
    fn put(&self, destination: impl Into<IpAddr>, len: u8, present: bool) -> io::Result<()> {
        self.write()?;
        let mut routes = self.routes.lock().unwrap();
        if present {
            routes.insert((destination.into(), len));
        } else {
            routes.remove(&(destination.into(), len));
        }
        Ok(())
    }

    fn without_writer() -> Self {
        Self {
            writer_missing: true,
            ..Self::healthy()
        }
    }

    fn set_snapshot(&self, state: SnapshotState) {
        *self.snapshot.lock().unwrap() = state;
    }

    fn write(&self) -> io::Result<()> {
        assert!(
            !self.writer_panics.load(Ordering::SeqCst),
            "injected FIB writer failure"
        );
        if self.writes_fail.load(Ordering::SeqCst) {
            Err(io::Error::other("injected netlink error"))
        } else {
            Ok(())
        }
    }

    fn parts(self) -> KernelFibParts<Kernel> {
        let snapshot = Arc::clone(&self.snapshot);
        KernelFibParts {
            resolver: None,
            disabled: false,
            journal_unusable: None,
            journal_failure: None,
            oracles: None,
            writer: if self.writer_missing {
                Err(io::Error::other("injected: no netlink socket"))
            } else {
                Ok(self.clone())
            },
            changes: watch::channel(()).1,
            tracker: (!self.writer_missing).then(|| tokio::spawn(std::future::pending())),
            snapshot: Some(Box::new(move || snapshot.lock().unwrap().clone())),
        }
    }
}

impl FibWrite for Kernel {
    fn held_prefixes(&self) -> Vec<(IpAddr, u8)> {
        self.routes()
    }
    async fn install_v4(&self, d: Ipv4Addr, l: u8, _: ImmediateNextHop) -> io::Result<()> {
        self.put(d, l, true)
    }
    async fn withdraw_v4(&self, d: Ipv4Addr, l: u8) -> io::Result<()> {
        self.put(d, l, false)
    }
    async fn install_v6(&self, d: Ipv6Addr, l: u8, _: ImmediateNextHop) -> io::Result<()> {
        self.put(d, l, true)
    }
    async fn withdraw_v6(&self, d: Ipv6Addr, l: u8) -> io::Result<()> {
        self.put(d, l, false)
    }
    async fn install_blackhole_v4(&self, d: Ipv4Addr, l: u8) -> io::Result<()> {
        self.put(d, l, true)
    }
    async fn withdraw_blackhole_v4(&self, d: Ipv4Addr, l: u8) -> io::Result<()> {
        self.put(d, l, false)
    }
    async fn install_blackhole_v6(&self, d: Ipv6Addr, l: u8) -> io::Result<()> {
        self.put(d, l, true)
    }
    async fn withdraw_blackhole_v6(&self, d: Ipv6Addr, l: u8) -> io::Result<()> {
        self.put(d, l, false)
    }
}

// ── A daemon ─────────────────────────────────────────────────────────────

/// The ports a daemon is given. `health`, `metrics` and `rtr` are used only
/// by a test whose config says so.
struct Ports {
    grpc: u16,
    bgp: u16,
    health: u16,
    metrics: u16,
    /// Where an RTR cache would be, with nothing listening.
    rtr: u16,
}

/// Ports nothing is listening on now, and distinct: each is held until all are
/// chosen, since two separate requests for a free port can be given the same
/// one. They are then released, so another process can take one before the
/// daemon binds it: use [`start_free`], which starts the daemon again on other
/// ports when that happens.
fn ports() -> Ports {
    let held: Vec<TcpListener> = (0..5)
        .map(|_| TcpListener::bind("0.0.0.0:0").unwrap())
        .collect();
    let port = |i: usize| held[i].local_addr().unwrap().port();
    Ports {
        grpc: port(0),
        bgp: port(1),
        health: port(2),
        metrics: port(3),
        rtr: port(4),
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
{daemon}

[[peers]]
address        = "{PEER}"
remote_as      = 65002
import_default = "accept"
"#,
        ports.grpc, ports.bgp
    ))
    .unwrap()
}

fn rpki(port: u16, reject_invalid: bool) -> String {
    format!("[daemon.rpki]\nhost = \"127.0.0.1\"\nport = {port}\nreject_invalid = {reject_invalid}")
}

struct Daemon {
    health: Health,
    run: JoinHandle<Exit>,
    sessions: Sessions,
    /// How many sessions the daemon has started.
    starts: Arc<AtomicUsize>,
    /// What each session has been told.
    told: CommandLog,
    /// A SIGINT or SIGTERM sent here reaches the daemon as one would.
    stop: mpsc::UnboundedSender<Signal>,
    kernel: Kernel,
}

fn start_with(cfg: config::Config, kernel: Kernel) -> Daemon {
    let table = kernel.clone();
    start_on(cfg, std::future::ready(kernel.parts()), table)
}

/// A daemon on the kernel `parts` describe. `kernel` is only what the test
/// can control of it.
fn start_on<W: FibWrite + Send + Sync + 'static>(
    cfg: config::Config,
    parts: impl Future<Output = KernelFibParts<W>> + Send + 'static,
    kernel: Kernel,
) -> Daemon {
    let (spawn, sessions, starts, told) = mock_sessions_recording();
    let health = Health::new();
    let stopped = StopRequests::none();
    let stop = stopped.sender();
    let management =
        ManagementListener::load(&cfg.daemon.management, cfg.daemon.grpc_port, Path::new("."))
            .unwrap();
    let run = tokio::spawn(run_until(
        cfg,
        management,
        spawn,
        health.clone(),
        parts,
        stopped,
    ));
    Daemon {
        health,
        run,
        sessions,
        starts,
        told,
        stop,
        kernel,
    }
}

fn start(cfg: config::Config) -> Daemon {
    start_with(cfg, Kernel::healthy())
}

/// How many times [`start_free_with`] gives the daemon other ports.
const START_ATTEMPTS: usize = 8;

/// [`start`] on free ports, which `extra` (lines for `[daemon]`) may use.
async fn start_free(extra: impl Fn(&Ports) -> String) -> (Daemon, Ports) {
    start_free_with(extra, Kernel::healthy()).await
}

/// [`start_with`] on free ports.
async fn start_free_with(extra: impl Fn(&Ports) -> String, kernel: Kernel) -> (Daemon, Ports) {
    start_free_after(Vec::new(), extra, kernel).await
}

/// [`start_free_with`], trying `first` before any free ports: to test that a
/// taken one is replaced.
///
/// A port that is free when it is chosen can be taken before the daemon binds
/// it, by another test or process. The daemon says so: it does not start, or
/// it starts without a listener, which it reports as degraded. Either is
/// answered by starting it again on others, so a collision does not fail a
/// test that has nothing to do with ports.
async fn start_free_after(
    first: Vec<Ports>,
    extra: impl Fn(&Ports) -> String,
    kernel: Kernel,
) -> (Daemon, Ports) {
    start_free_by(first, extra, |cfg| start_with(cfg, kernel.clone())).await
}

/// [`start_free_after`], with each daemon started by `start`.
async fn start_free_by(
    first: Vec<Ports>,
    extra: impl Fn(&Ports) -> String,
    start: impl Fn(config::Config) -> Daemon,
) -> (Daemon, Ports) {
    let mut first = first.into_iter();
    let choose = || first.next().unwrap_or_else(ports);
    start_free_but(&[], choose, extra, start).await
}

/// [`start_free_by`] on the ports `choose` returns for each try, for a test
/// that holds one of them itself: a daemon that lost only what `expected`
/// names (reason codes) is the one the test asked for.
async fn start_free_but(
    expected: &[&str],
    mut choose: impl FnMut() -> Ports,
    extra: impl Fn(&Ports) -> String,
    start: impl Fn(config::Config) -> Daemon,
) -> (Daemon, Ports) {
    let mut conflicts = Vec::new();
    for attempt in 1..=START_ATTEMPTS {
        let ports = choose();
        assert!(
            !extra(&ports).contains("metrics_port"),
            "a metrics exporter installs the process's only recorder: see `in_fresh_process`"
        );
        match start_once(ports, expected, &extra, &start).await {
            Ok(started) => return started,
            Err(conflict) => {
                eprintln!("start {attempt}: {conflict}; trying other ports");
                conflicts.push(conflict);
            }
        }
    }
    panic!(
        "the daemon could not bind its ports in {START_ATTEMPTS} tries:\n{}",
        conflicts.join("\n")
    );
}

/// One start on `ports`; `Err` says which could not be bound, and the daemon
/// has been stopped. One that `expected` names is no conflict.
async fn start_once(
    ports: Ports,
    expected: &[&str],
    extra: &impl Fn(&Ports) -> String,
    start: &impl Fn(config::Config) -> Daemon,
) -> Result<(Daemon, Ports), String> {
    let lines = extra(&ports);
    let daemon = start(config_with(&ports, &lines));
    let report = daemon.settled().await;
    match port_conflict(&report, lines.contains("metrics_port"), expected) {
        None => Ok((daemon, ports)),
        Some(conflict) => {
            daemon.run.abort();
            Err(conflict)
        }
    }
}

/// What the report says about a port that the daemon could not bind.
///
/// `with_metrics` also counts a metrics exporter that is down: the start is
/// then given up on in a process of its own, never this one (see
/// [`in_fresh_process`]). What `expected` names is not counted.
fn port_conflict(report: &Report, with_metrics: bool, expected: &[&str]) -> Option<String> {
    const FAILURES: [&str; 3] = [
        "management_server_bind_failed",
        "health_listener_bind_failed",
        "no_bgp_listener",
    ];
    const DEGRADED: [&str; 3] = [
        "bgp_listener_ipv4_down",
        "bgp_listener_ipv6_down",
        "metrics_exporter_down",
    ];
    let unexpected = |reason| !expected.contains(&reason);
    let failed = report
        .failed
        .iter()
        .find(|r| FAILURES.contains(&r.reason) && unexpected(r.reason));
    let degraded = report.degraded.iter().find(|r| {
        DEGRADED.contains(&r.reason)
            && (with_metrics || r.reason != "metrics_exporter_down")
            && unexpected(r.reason)
    });
    failed
        .or(degraded)
        .map(|r| format!("{}: {}", r.reason, r.detail.as_deref().unwrap_or("")))
}

/// The failure a run ended with, and the health report after it.
fn failed(exit: Result<Exit, tokio::task::JoinError>, health: &Health) -> (FatalFailure, Report) {
    let Exit::Failed(failure) = exit.expect("run_until panicked") else {
        panic!("the daemon was stopped, not failed");
    };
    (failure, health.report())
}

/// How long a test waits on the daemon before calling it hung. Not a latency
/// bound: each wait it limits ends on an observation (a health report, or
/// the run ending), and the limit only keeps a hung daemon from hanging the
/// test run (TESTING.md lessons 7 and 13). Startup takes about
/// 100 ms in a debug build, and about as long with 32 copies sharing two
/// cores; a fixed 10 s limit was still seen to expire under load, so this
/// one is far past anything a working daemon needs.
const HANG_GUARD: Duration = Duration::from_secs(120);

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
        tokio::time::timeout(HANG_GUARD, wait)
            .await
            .unwrap_or_else(|_| panic!("never {what}: {:?}", self.health.report()))
    }

    async fn ready(&self) -> Report {
        self.wait_for("ready", |r| r.ready).await
    }

    /// Startup is over, one way or the other: every port is bound or not.
    async fn settled(&self) -> Report {
        self.wait_for("settled", |r| {
            !r.failed.is_empty() || !r.not_ready_codes().contains(&"starting")
        })
        .await
    }

    /// Startup is over, whether or not the daemon is ready.
    async fn started(&self) -> Report {
        self.wait_for("started", |r| !r.not_ready_codes().contains(&"starting"))
            .await
    }

    /// The failure that ended the daemon, waiting for it to end.
    async fn fatal(self) -> (FatalFailure, Report) {
        let exit = tokio::time::timeout(HANG_GUARD, self.run)
            .await
            .unwrap_or_else(|_| panic!("the daemon kept running for {HANG_GUARD:?}"));
        failed(exit, &self.health)
    }

    /// The failure that ended startup. Waits on the outcome itself: the run
    /// ending, or startup finishing without a failure, which fails the test
    /// at once with the report (as when the address it was meant to fail on
    /// could be bound after all). A startup still under way is waited for.
    async fn startup_fatal(self) -> (FatalFailure, Report) {
        let health = self.health.clone();
        let started = async {
            loop {
                let report = health.report();
                if report.failed.is_empty() && !report.not_ready_codes().contains(&"starting") {
                    return report;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let outcome = tokio::time::timeout(HANG_GUARD, async {
            tokio::select! {
                exit = self.run => Ok(exit),
                report = started => Err(report),
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "startup neither failed nor finished in {HANG_GUARD:?}: {:?}",
                health.report()
            )
        });
        match outcome {
            Ok(exit) => failed(exit, &health),
            Err(report) => panic!("startup finished without the failure expected: {report:?}"),
        }
    }

    async fn emit(&self, event: SessionEvent) {
        let session = self.sessions.lock().unwrap()[0].clone();
        session.send(Script::Emit(event)).await.unwrap();
    }

    /// Establishes the peer and has it announce a route.
    async fn learn_a_route(&self) {
        self.emit(established()).await;
        self.emit(announce()).await;
    }
}

/// A port that stays taken while the listener lives.
fn taken_port() -> (TcpListener, u16) {
    let listener = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// A port that stays taken, on the loopback address the health listener binds.
fn taken_loopback_port() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// Listens on `[::]:port`, IPv6 only; port 0 lets the system choose.
fn try_hold_v6(port: u16) -> std::io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None)?;
    socket.set_only_v6(true)?;
    socket.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())?;
    socket.listen(1)?;
    Ok(socket)
}

/// A port that stays taken on IPv6 only, chosen by the system so that it is
/// free there (a port free on IPv4 can be in use on IPv6, by another test).
fn taken_v6_port() -> (socket2::Socket, u16) {
    let socket = try_hold_v6(0).unwrap();
    let port = socket.local_addr().unwrap().as_socket().unwrap().port();
    (socket, port)
}

/// A port that stays taken on both IPv4 and IPv6. The system chooses it on
/// IPv4; if another process holds it on IPv6, another one is chosen.
fn taken_dual_port() -> (TcpListener, socket2::Socket, u16) {
    for _ in 0..64 {
        let (v4, port) = taken_port();
        if let Ok(v6) = try_hold_v6(port) {
            return (v4, v6, port);
        }
    }
    panic!("no port free on both IPv4 and IPv6 in 64 tries");
}

fn degraded(report: &Report, reason: &str) -> bool {
    report.degraded_codes().contains(&reason)
}

fn unmet(report: &Report, reason: &str) -> bool {
    report.not_ready_codes().contains(&reason)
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

fn client(ports: &Ports) -> IronbgpClient {
    IronbgpClient::connect(format!("http://127.0.0.1:{}", ports.grpc)).unwrap()
}

// ── Startup ──────────────────────────────────────────────────────────────

/// Its one peer never establishes: that alone does not make it unready.
#[tokio::test]
async fn a_started_daemon_is_ready_with_no_established_peer() {
    let (daemon, ports) = start_free(|p| format!("health_port = {}", p.health)).await;
    let report = daemon.ready().await;
    for reason in [
        "bgp_listener_ipv4_down",
        "bgp_listener_ipv6_down",
        "peer_session_task_dead",
    ] {
        assert!(!degraded(&report, reason), "{report:?}");
    }
    let readyz = http_get(ports.health, "/readyz").await;
    assert!(readyz.starts_with("HTTP/1.1 200 "), "{readyz}");
    assert!(!daemon.run.is_finished());
}

/// Exits, with the reason, having never been ready.
///
/// And having started no session: a daemon that fails to start must not have
/// dialled a peer first (issue #233). Every start failure below goes through
/// here, so each is checked for it.
async fn assert_startup_failure(daemon: Daemon, what: Startup) {
    let starts = Arc::clone(&daemon.starts);
    let (failure, report) = daemon.startup_fatal().await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        0,
        "a session was started by a daemon that then failed to start"
    );
    assert_eq!(failure.cause, Cause::Startup(what), "{failure}");
    assert!(!report.live, "{report:?}");
    assert!(!report.ready, "{report:?}");
    assert!(unmet(&report, "starting"), "{report:?}");
    assert_eq!(report.failed[0].reason, what.code());
}

/// The other half of the ordering: once everything is bound, each configured
/// session is started, once.
#[tokio::test]
async fn sessions_start_once_everything_is_bound() {
    let (daemon, _) = start_free(|_| String::new()).await;
    daemon.ready().await;
    // Started by a command to the session task, a moment after readiness.
    for _ in 0..200 {
        if daemon.starts.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(daemon.starts.load(Ordering::SeqCst), 1);
}

/// A daemon asked to hold its sessions for the controller's replay starts none
/// of them by itself.
#[tokio::test]
async fn held_sessions_are_not_started_by_startup() {
    let (daemon, _) = start_free(|_| "replay_timeout = 600".to_string()).await;
    daemon.ready().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(daemon.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_health_port_that_cannot_be_bound_fails_startup() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let daemon = start(config_with(&ports(), &format!("health_port = {port}")));
    assert_startup_failure(daemon, Startup::HealthListener).await;
}

#[tokio::test]
async fn a_management_port_that_cannot_be_bound_fails_startup() {
    // The management API's default address. A wildcard holder would not do:
    // macOS lets a loopback bind succeed beside it.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let grpc = taken.local_addr().unwrap().port();
    let ports = Ports { grpc, ..ports() };
    let daemon = start(config_with(&ports, ""));
    assert_startup_failure(daemon, Startup::ManagementServer).await;
}

/// An address this host cannot bind, found by trying: the documentation
/// ranges (RFC 5737) are on no interface by convention only, and a local
/// network (a lab's container bridge, say) may hold one. An address that
/// binds is skipped; one refused for any other reason than "not available"
/// is not evidence and is skipped too. Panics if every candidate binds, so
/// the test cannot pass against an address the daemon could have bound.
fn unbindable_address() -> std::net::Ipv4Addr {
    let candidates = [[192, 0, 2], [198, 51, 100], [203, 0, 113]]
        .into_iter()
        .flat_map(|[a, b, c]| (1..=254).map(move |d| std::net::Ipv4Addr::new(a, b, c, d)));
    first_unbindable(candidates)
}

/// The first of `candidates` this host refuses to bind as not available.
fn first_unbindable(
    candidates: impl IntoIterator<Item = std::net::Ipv4Addr>,
) -> std::net::Ipv4Addr {
    use std::net::{SocketAddr, TcpListener};
    for address in candidates {
        match TcpListener::bind(SocketAddr::from((address, 0))) {
            Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable => return address,
            _ => {}
        }
    }
    panic!(
        "every candidate address can be bound on this host (non-local binding \
         allowed?): no address to test an unbindable management address with"
    );
}

/// The address found cannot be bound, by the same call the daemon's bind
/// check makes.
#[test]
fn the_address_found_cannot_be_bound() {
    let address = unbindable_address();
    assert!(
        std::net::TcpListener::bind((address, 0)).is_err(),
        "{address}"
    );
}

/// The candidates that this host lets a socket bind: the opposite property
/// to [`first_unbindable`]'s, found the same way, by trying the bind. Not
/// assumed: 127.0.0.2 and up can be bound on Linux, but not on macOS unless
/// an alias was added (TESTING.md, "a second loopback address"). Panics,
/// naming the reason, if none can.
fn bindable(candidates: impl IntoIterator<Item = std::net::Ipv4Addr>) -> Vec<std::net::Ipv4Addr> {
    let found: Vec<_> = candidates
        .into_iter()
        .filter(|&address| std::net::TcpListener::bind((address, 0)).is_ok())
        .collect();
    assert!(
        !found.is_empty(),
        "no candidate address can be bound on this host: nothing to show the \
         unbindable-address search a bindable one with"
    );
    found
}

/// Negative control: given only addresses this host can bind (found, not
/// assumed), the search fails loudly instead of returning one the daemon
/// could bind.
#[test]
#[should_panic(expected = "every candidate address can be bound")]
fn the_search_fails_when_every_candidate_binds() {
    let loopbacks = (1..=3).map(|d| std::net::Ipv4Addr::new(127, 0, 0, d));
    first_unbindable(bindable(loopbacks));
}

/// Control for [`bindable`]: given only an address this host refuses, it
/// fails loudly rather than hand the control an empty list, with which the
/// control would pass for the wrong reason.
#[test]
#[should_panic(expected = "no candidate address can be bound")]
fn the_bindable_search_fails_when_no_candidate_binds() {
    bindable([unbindable_address()]);
}

/// The bind check follows the configured address, not only the port.
#[tokio::test]
async fn a_management_address_that_cannot_be_bound_fails_startup() {
    let address = unbindable_address();
    let daemon = start(config_with(
        &ports(),
        &format!(r#"management = {{ address = "{address}", allow_insecure = true }}"#),
    ));
    assert_startup_failure(daemon, Startup::ManagementServer).await;
}

/// Negative control for the startup verdict: when startup succeeds after
/// all (here, on an address the daemon can bind), the test fails at once
/// with the report, instead of waiting for a failure that will not come.
#[tokio::test]
#[should_panic(expected = "startup finished without the failure expected")]
async fn the_startup_verdict_fails_at_once_when_startup_succeeds() {
    // On ports found free and retried if another process takes one first
    // (`start_free_after`): a collision would be a real startup failure,
    // which the verdict would accept, and this control would fail for the
    // wrong reason. The first ports offered have the management port taken,
    // so the retry is exercised on every run, not only under contention.
    let (_taken, grpc) = taken_loopback_port();
    let (daemon, ports) = start_free_after(
        vec![Ports { grpc, ..ports() }],
        |_| r#"management = { address = "127.0.0.1", allow_insecure = true }"#.to_string(),
        Kernel::healthy(),
    )
    .await;
    assert_ne!(ports.grpc, grpc, "started on the taken port");
    let began = std::time::Instant::now();
    let caught = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
        assert_startup_failure(daemon, Startup::ManagementServer),
    ))
    .await;
    // Far inside the hang guard: the verdict ended on the report.
    assert!(began.elapsed() < HANG_GUARD / 4, "{:?}", began.elapsed());
    std::panic::resume_unwind(caught.expect_err("startup succeeded"));
}

/// A daemon on free ports but for the BGP port, which `taken` holds and names
/// for each try, and which costs it `expected` (a reason code). The first try
/// is given a management port that is taken too, so that losing a port the test
/// does not hold, as to another process, is exercised on every run (#253).
async fn start_with_bgp_port_taken(expected: &str, mut taken: impl FnMut() -> u16) -> Daemon {
    let (_grpc, grpc) = taken_loopback_port();
    let mut first = Some(grpc);
    let choose = || {
        let mut ports = ports();
        ports.grpc = first.take().unwrap_or(ports.grpc);
        ports.bgp = taken();
        ports
    };
    let (daemon, ports) = start_free_but(&[expected], choose, |_| String::new(), start).await;
    assert_ne!(ports.grpc, grpc, "started on the taken port");
    daemon
}

#[tokio::test]
async fn no_bindable_bgp_listener_fails_startup() {
    let mut held = Vec::new();
    let choose = || {
        let (v4, v6, bgp) = taken_dual_port();
        held.push((v4, v6));
        bgp
    };
    let daemon = start_with_bgp_port_taken(Startup::NoBgpListener.code(), choose).await;
    assert_startup_failure(daemon, Startup::NoBgpListener).await;
}

#[tokio::test]
async fn a_required_fib_without_a_writer_fails_startup() {
    let daemon = start_with(
        config_with(&ports(), "fib_required = true"),
        Kernel::without_writer(),
    );
    assert_startup_failure(daemon, Startup::FibWriter).await;
}

#[tokio::test]
async fn an_optional_fib_without_a_writer_is_degraded() {
    let (daemon, _) = start_free_with(|_| String::new(), Kernel::without_writer()).await;
    let report = daemon.ready().await;
    assert!(degraded(&report, "kernel_fib_unavailable"), "{report:?}");
}

#[tokio::test]
async fn one_listener_down_is_degraded() {
    let mut held = Vec::new();
    let choose = || {
        let (listener, bgp) = taken_port();
        held.push(listener);
        bgp
    };
    let daemon = start_with_bgp_port_taken("bgp_listener_ipv4_down", choose).await;
    let report = daemon.ready().await;
    assert!(degraded(&report, "bgp_listener_ipv4_down"), "{report:?}");
    assert!(!degraded(&report, "bgp_listener_ipv6_down"), "{report:?}");
    assert_eq!(report.status, Status::Degraded);
}

#[tokio::test]
async fn a_metrics_listener_that_cannot_be_bound_is_degraded() {
    let (_taken, port) = taken_loopback_port();
    // Started again if its other ports are taken: only the metrics port is to
    // be lost.
    let (daemon, _) = start_tuned(&format!("metrics_port = {port}"), |_| {}).await;
    let report = daemon.ready().await;
    assert!(degraded(&report, "metrics_exporter_down"), "{report:?}");
    assert!(report.live);
}

/// A port that is free when chosen can be taken before the daemon binds it
/// (seen in CI as `left: Degraded` in `a_stale_kernel_snapshot_holds_back_
/// readiness_only_when_required`: a BGP listener lost to a port another test
/// had taken). Each start below is given one taken port, and the daemon that
/// is returned has none of them.
#[tokio::test]
async fn a_port_taken_before_the_daemon_binds_it_is_replaced() {
    let (_grpc, grpc) = taken_loopback_port();
    let (_v4, bgp_v4) = taken_port();
    let (_v6, bgp_v6) = taken_v6_port();
    let (_both, _both_v6, bgp_both) = taken_dual_port();
    let (_health, health) = taken_loopback_port();
    let first = vec![
        Ports { grpc, ..ports() },
        Ports {
            bgp: bgp_v4,
            ..ports()
        },
        // The IPv6 listener alone is lost, which leaves the daemon degraded.
        Ports {
            bgp: bgp_v6,
            ..ports()
        },
        // Neither listener, which is fatal.
        Ports {
            bgp: bgp_both,
            ..ports()
        },
        Ports { health, ..ports() },
    ];

    let (daemon, ports) = start_free_after(
        first,
        |p| format!("health_port = {}", p.health),
        Kernel::healthy(),
    )
    .await;

    let report = daemon.ready().await;
    assert_eq!(report.status, Status::Ok, "{report:?}");
    assert_ne!(ports.grpc, grpc);
    assert!(![bgp_v4, bgp_v6, bgp_both].contains(&ports.bgp));
    assert_ne!(ports.health, health);
    assert!(!daemon.run.is_finished());
}

// ── A task ends while running ────────────────────────────────────────────

/// What ending a task of a running daemon must do.
#[derive(Debug, Clone, Copy)]
enum Ends {
    Process,
    Degraded(&'static str),
}

/// A daemon with every task it can have, bar the metrics exporter.
async fn fully_configured(fib_required: bool, reject_invalid: bool) -> Daemon {
    let (daemon, _) = start_free(|p| {
        format!(
            "health_port = {}\nfib_required = {fib_required}\n{}",
            p.health,
            rpki(p.rtr, reject_invalid)
        )
    })
    .await;
    daemon.started().await;
    daemon
}

async fn end_each_task(fib_required: bool, reject_invalid: bool, expected: &[(Task, Ends)]) {
    let daemon = fully_configured(fib_required, reject_invalid).await;
    let watched = daemon.health.watched();
    assert_eq!(watched.len(), expected.len(), "{watched:?}");
    for (task, _) in expected {
        assert!(watched.contains(task), "{task:?} is not watched");
    }
    drop(daemon);

    for &(task, ends) in expected {
        let daemon = fully_configured(fib_required, reject_invalid).await;
        daemon.health.abort(task);
        match ends {
            Ends::Process => {
                let (failure, report) = daemon.fatal().await;
                assert_eq!(failure.cause, Cause::TaskLost(task), "{failure}");
                assert!(!report.live, "{task:?}: {report:?}");
            }
            Ends::Degraded(reason) => {
                let report = daemon.wait_for("degraded", |r| degraded(r, reason)).await;
                assert!(report.live, "{task:?}: {report:?}");
                assert!(!daemon.run.is_finished(), "{task:?}");
            }
        }
    }
}

#[tokio::test]
async fn every_task_is_watched_with_everything_required() {
    use Ends::{Degraded, Process};
    end_each_task(
        true,
        true,
        &[
            (Task::HealthListener, Process),
            (Task::KernelFibTracking, Process),
            (Task::FibWriter, Process),
            (Task::ManagementApi, Process),
            (Task::ManagementHandler, Process),
            (Task::RpkiClient, Process),
            (Task::RpkiReevaluation, Process),
            (V4, Degraded("bgp_listener_ipv4_down")),
            (V6, Degraded("bgp_listener_ipv6_down")),
            (Task::CommandProcessor, Process),
            (Task::EventLoop, Process),
        ],
    )
    .await;
}

/// Without rejection there is no re-evaluation task.
#[tokio::test]
async fn every_task_is_watched_with_nothing_optional_required() {
    use Ends::{Degraded, Process};
    end_each_task(
        false,
        false,
        &[
            (Task::HealthListener, Process),
            (
                Task::KernelFibTracking,
                Degraded("kernel_fib_tracking_unavailable"),
            ),
            (Task::FibWriter, Process),
            (Task::ManagementApi, Process),
            (Task::ManagementHandler, Process),
            (Task::RpkiClient, Degraded("rpki_client_stopped")),
            (V4, Degraded("bgp_listener_ipv4_down")),
            (V6, Degraded("bgp_listener_ipv6_down")),
            (Task::CommandProcessor, Process),
            (Task::EventLoop, Process),
        ],
    )
    .await;
}

#[tokio::test]
async fn losing_both_listeners_at_run_time_is_fatal() {
    let (daemon, _) = start_free(|_| String::new()).await;
    daemon.ready().await;
    daemon.health.abort(V4);
    daemon
        .wait_for("degraded", |r| degraded(r, "bgp_listener_ipv4_down"))
        .await;
    daemon.health.abort(V6);
    let (failure, report) = daemon.fatal().await;
    assert_eq!(failure.cause, Cause::TaskLost(V6));
    assert_eq!(report.failed[0].reason, "bgp_listeners_stopped");
}

/// Issue #312, on a whole daemon: `AddPeer` with a TCP MD5 key makes the IPv4
/// listener replace its socket, the new one cannot be bound, and `/readyz`
/// says so until it can. The daemon stays ready: IPv6 is still accepted.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_listener_not_bound_again_after_add_peer_shows_in_readyz() {
    use super::listener_outage_tests::Blocker;

    if !super::listener_md5_tests::host_supports_md5("listener not bound again") {
        // No key goes on the socket, so it is never replaced.
        return;
    }
    let mut blocker = None;
    let choose = || {
        // The blocker chooses the port and holds it until the test ends. It
        // used to take one that `ports` had chosen and released. A process
        // that another test was starting could still have a copy of that
        // listener: the blocker was refused, and the daemon, a moment later,
        // was not (#253).
        let any = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0);
        let blocker = blocker.insert(Blocker::beside(any).expect("a port the system chose"));
        Ports {
            bgp: blocker.addr().port(),
            ..ports()
        }
    };
    let health = |p: &Ports| format!("health_port = {}", p.health);
    let (daemon, ports) = start_free_but(&[], choose, health, start).await;
    let blocker = blocker.expect("chosen with the ports");
    daemon.ready().await;
    let readyz = http_get(ports.health, "/readyz").await;
    assert!(readyz.contains(r#""status":"ok""#), "{readyz}");

    blocker.block();
    client(&ports)
        .add_peer(AddPeerParams {
            address: "192.0.2.51".parse().unwrap(),
            remote_as: 65051,
            port: None,
            import_default: None,
            export_default: None,
            md5_password: Some(ironbgp_client::types::Md5Password::new("k").unwrap()),
            originated_next_hop_v4: Default::default(),
            originated_next_hop_v6: Default::default(),
            advertisement_interval: None,
            max_prefixes_v4: None,
            max_prefixes_v6: None,
            max_prefixes_restart: None,
        })
        .await
        .unwrap();
    daemon
        .wait_for("degraded", |r| degraded(r, "bgp_listener_ipv4_down"))
        .await;
    let readyz = http_get(ports.health, "/readyz").await;
    assert!(readyz.starts_with("HTTP/1.1 200 "), "{readyz}");
    assert!(readyz.contains(r#""status":"degraded""#), "{readyz}");
    assert!(readyz.contains("bgp_listener_ipv4_down"), "{readyz}");
    assert!(!readyz.contains("bgp_listener_ipv6_down"), "{readyz}");

    blocker.unblock();
    daemon
        .wait_for("recovered", |r| r.status == Status::Ok)
        .await;
    let readyz = http_get(ports.health, "/readyz").await;
    assert!(readyz.contains(r#""status":"ok""#), "{readyz}");
}

// A metrics exporter installs the process's only metrics recorder, before the
// management API binds. A start that is given up on because a port was taken
// leaves it installed, and the next start in the process cannot install its
// own: it is degraded from the first moment, which would satisfy a test that
// waits for the exporter to be lost. So a start with metrics is never repeated
// in the same process. The test runs in a process of its own (`in_fresh_process`),
// and when that process finds a port taken it says so and exits, and another
// is started.

pub(super) const FRESH_PROCESS: &str = "IRONBGPD_TEST_FRESH_PROCESS";
/// A management port for the first process to find taken, to test the retry.
const TAKEN_MANAGEMENT_PORT: &str = "IRONBGPD_TEST_TAKEN_MANAGEMENT_PORT";
const PORT_CONFLICT: &str = "PORT_CONFLICT";
const METRICS_TEST: &str =
    "daemon::supervision_tests::losing_a_running_metrics_exporter_is_degraded";

/// Runs `test` in processes of its own until one does not find a port taken.
/// Returns how many it took. `taken_management_port` is what the first is
/// told to use for the management API.
pub(super) fn in_fresh_process(test: &str, taken_management_port: Option<u16>) -> usize {
    let exe = std::env::current_exe().unwrap();
    for attempt in 1..=START_ATTEMPTS {
        let mut command = std::process::Command::new(&exe);
        command
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env(FRESH_PROCESS, "1")
            .env_remove(TAKEN_MANAGEMENT_PORT);
        if let Some(port) = taken_management_port.filter(|_| attempt == 1) {
            command.env(TAKEN_MANAGEMENT_PORT, port.to_string());
        }
        let output = command.output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if output.status.success() {
            assert!(text.contains("1 passed"), "{test} did not run:\n{text}");
            return attempt;
        }
        assert!(
            text.contains(PORT_CONFLICT) && attempt < START_ATTEMPTS,
            "{test}, try {attempt}:\n{text}"
        );
        eprintln!("start {attempt}: a port was taken; trying again in a new process");
    }
    unreachable!("the last try returns or fails")
}

/// A daemon with a metrics exporter, started once: the test panics with
/// [`PORT_CONFLICT`] when a port it was given is taken.
async fn start_with_metrics() -> Daemon {
    let first = std::env::var(TAKEN_MANAGEMENT_PORT)
        .ok()
        .map(|port| port.parse().unwrap());
    let mut ports = ports();
    if let Some(taken) = first {
        ports.grpc = taken;
    }
    let lines = |p: &Ports| format!("metrics_port = {}", p.metrics);
    match start_once(ports, &[], &lines, &start).await {
        Ok((daemon, _)) => daemon,
        Err(conflict) => panic!("{PORT_CONFLICT}: {conflict}"),
    }
}

/// The only test that installs the process-wide metrics recorder.
#[tokio::test]
async fn losing_a_running_metrics_exporter_is_degraded() {
    if std::env::var_os(FRESH_PROCESS).is_none() {
        in_fresh_process(METRICS_TEST, None);
        return;
    }
    let daemon = start_with_metrics().await;
    let report = daemon.ready().await;
    // The exporter is running, so that its loss is what degrades the daemon.
    assert!(!degraded(&report, "metrics_exporter_down"), "{report:?}");
    assert_eq!(report.status, Status::Ok, "{report:?}");
    daemon.health.abort(Task::MetricsExporter);
    let report = daemon
        .wait_for("degraded", |r| degraded(r, "metrics_exporter_down"))
        .await;
    assert!(report.ready);
}

#[tokio::test]
async fn a_metrics_start_that_found_a_port_taken_runs_again_in_a_new_process() {
    let (_taken, port) = taken_loopback_port();
    // At least: the second may find a port taken too, by another process.
    assert!(in_fresh_process(METRICS_TEST, Some(port)) >= 2);
}

#[tokio::test]
async fn a_command_processor_panic_is_fatal_and_named() {
    let (daemon, ports) = start_free(|_| String::new()).await;
    daemon.ready().await;
    let mut client = client(&ports);
    // The session factory panics for this peer, inside the processor.
    let doomed = AddPeerParams {
        address: DOOMED_PEER.parse().unwrap(),
        remote_as: 65099,
        port: None,
        import_default: None,
        export_default: None,
        md5_password: None,
        originated_next_hop_v4: Default::default(),
        originated_next_hop_v6: Default::default(),
        advertisement_interval: None,
        max_prefixes_v4: None,
        max_prefixes_v6: None,
        max_prefixes_restart: None,
    };
    // Retried while the server is still starting to accept.
    while client.list_peers().await.is_err() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The caller is not told that the peer was added, nor left waiting. The
    // daemon may be gone before the answer is sent.
    client.add_peer(doomed).await.expect_err("the add panicked");
    let (failure, _) = daemon.fatal().await;
    assert_eq!(failure.cause, Cause::TaskLost(Task::CommandProcessor));
    assert!(failure.detail.contains("injected"), "{}", failure.detail);
}

/// In either mode: installed routes could no longer be withdrawn.
#[tokio::test]
async fn a_fib_writer_panic_is_fatal_whether_or_not_the_fib_is_required() {
    for fib_required in [false, true] {
        let kernel = Kernel::healthy();
        let (daemon, _) =
            start_free_with(|_| format!("fib_required = {fib_required}"), kernel.clone()).await;
        daemon.ready().await;
        kernel.writer_panics.store(true, Ordering::SeqCst);
        daemon.learn_a_route().await;

        let (failure, report) = daemon.fatal().await;
        assert_eq!(failure.cause, Cause::TaskLost(Task::FibWriter));
        assert_eq!(report.failed[0].reason, "fib_writer_stopped");
    }
}

/// GH #223, ADR-032: a dead session task is reported, through `/readyz`'s
/// degraded reasons, until its replacement is Established. The daemon stays
/// ready: the reason is optional.
#[tokio::test]
async fn a_dead_session_task_is_reported_until_its_replacement_is_established() {
    for panics in [false, true] {
        let (daemon, _ports) = start_free(|_| String::new()).await;
        daemon.ready().await;
        assert_eq!(daemon.starts.load(Ordering::SeqCst), 1);

        let session = daemon.sessions.lock().unwrap().pop().unwrap();
        if panics {
            session.send(Script::Panic).await.unwrap();
        }
        drop(session); // Otherwise the task returns.

        let report = daemon
            .wait_for("degraded", |r| degraded(r, "peer_session_task_dead"))
            .await;
        assert!(report.ready, "panics={panics}: {report:?}");
        let dead = report
            .degraded
            .iter()
            .find(|r| r.reason == "peer_session_task_dead")
            .unwrap();
        assert_eq!(dead.detail.as_deref(), Some(PEER));

        // The replacement is spawned and started...
        daemon
            .wait_for("replaced", |_| {
                daemon.starts.load(Ordering::SeqCst) == 2
                    && daemon.sessions.lock().unwrap().len() == 1
            })
            .await;
        // ...and the peer is still reported until it is Established.
        assert!(
            degraded(&daemon.health.report(), "peer_session_task_dead"),
            "panics={panics}: cleared before the replacement was Established"
        );
        daemon.emit(established()).await;
        daemon
            .wait_for("cleared", |r| !degraded(r, "peer_session_task_dead"))
            .await;
    }
}

/// A dead session task's peer removed before its replacement is due is no
/// longer reported.
#[tokio::test]
async fn removing_a_peer_whose_session_task_died_clears_the_report() {
    let (daemon, ports) = start_free(|_| String::new()).await;
    daemon.ready().await;
    drop(daemon.sessions.lock().unwrap().pop().unwrap());
    daemon
        .wait_for("degraded", |r| degraded(r, "peer_session_task_dead"))
        .await;

    let mut client = client(&ports);
    let peer: IpAddr = PEER.parse().unwrap();
    while client.remove_peer(peer).await.is_err() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    daemon
        .wait_for("cleared", |r| !degraded(r, "peer_session_task_dead"))
        .await;
}

// ── A backend fails ──────────────────────────────────────────────────────

#[tokio::test]
async fn a_stale_kernel_snapshot_holds_back_readiness_only_when_required() {
    const REASON: &str = "kernel_fib_tracking_unavailable";
    for fib_required in [true, false] {
        let kernel = Kernel::healthy();
        let (daemon, _) =
            start_free_with(|_| format!("fib_required = {fib_required}"), kernel.clone()).await;
        daemon.ready().await;

        kernel.set_snapshot(SnapshotState::Stale("resynchronizing".into()));
        let report = daemon.health.report();
        assert_eq!(unmet(&report, REASON), fib_required, "{report:?}");
        assert_eq!(degraded(&report, REASON), !fib_required, "{report:?}");
        assert_eq!(report.ready, !fib_required);
        assert!(report.live);

        kernel.set_snapshot(SnapshotState::Current);
        let report = daemon.health.report();
        assert_eq!(report.status, Status::Ok, "{report:?}");
        assert!(!daemon.run.is_finished(), "a backend failure never exits");
    }
}

#[tokio::test]
async fn a_first_route_dump_is_waited_for_only_when_the_fib_is_required() {
    for fib_required in [true, false] {
        let kernel = Kernel::healthy();
        kernel.set_snapshot(SnapshotState::Loading);
        let (daemon, _) =
            start_free_with(|_| format!("fib_required = {fib_required}"), kernel.clone()).await;
        let report = daemon.started().await;
        assert_eq!(report.ready, !fib_required, "{report:?}");
        assert!(report.degraded.is_empty(), "{report:?}");
    }
}

#[tokio::test]
async fn failed_kernel_writes_are_reported_until_a_later_write_succeeds() {
    const REASON: &str = "kernel_fib_routes_not_applied";
    for fib_required in [true, false] {
        let kernel = Kernel::healthy();
        let (daemon, _) =
            start_free_with(|_| format!("fib_required = {fib_required}"), kernel.clone()).await;
        daemon.ready().await;

        kernel.writes_fail.store(true, Ordering::SeqCst);
        daemon.learn_a_route().await;
        let report = daemon
            .wait_for("reported", |r| {
                if fib_required {
                    unmet(r, REASON)
                } else {
                    degraded(r, REASON)
                }
            })
            .await;
        assert_eq!(report.ready, !fib_required, "{report:?}");

        kernel.writes_fail.store(false, Ordering::SeqCst);
        daemon.emit(withdraw()).await;
        daemon
            .wait_for("recovered", |r| r.status == Status::Ok)
            .await;
        assert!(!daemon.run.is_finished());
    }
}

// ── No route writer (issue #313) ─────────────────────────────────────────
//
// The daemon runs on what `open_kernel_fib` itself hands it. Expected results
// come from RFC 4271 §9.1.2, "If the NEXT_HOP attribute of a BGP route depicts
// an address that is not resolvable [...] the BGP route MUST be excluded from
// the Phase 2 decision function", and §9.1.2.1, resolvable "if the Routing
// Table contains at least one resolvable route" that matches it. Neither asks
// whether the speaker can write to that table.

/// What the kernel integration hands the daemon when the route writer cannot
/// be opened and the table is read by `track`.
#[cfg(target_os = "linux")]
async fn parts_without_writer<T>(
    track: impl FnOnce(ironbgp_sys::KernelFib) -> T,
) -> KernelFibParts<ironbgp_sys::FibWriter>
where
    T: Future<Output = io::Result<()>> + Send + 'static,
{
    super::bootstrap::open_kernel_fib(
        config::FibTables {
            install: 254,
            next_hop: 254,
        },
        20,
        // Not reached: the record is for a writer.
        super::bootstrap::RouteInstall::Recorded(None),
        |_, _| Err(io::Error::other("injected: no route writer")),
        track,
    )
    .await
}

/// A daemon on [`parts_without_writer`].
#[cfg(target_os = "linux")]
async fn daemon_without_writer<T>(track: fn(ironbgp_sys::KernelFib) -> T) -> (Daemon, IronbgpClient)
where
    T: Future<Output = io::Result<()>> + Send + 'static,
{
    let (daemon, ports) = start_free_by(
        Vec::new(),
        |_| String::new(),
        |mut cfg| {
            // RFC 8212 §3: an eBGP peer is sent nothing without a policy.
            cfg.peers[0].export_default = Some(config::ExportDefault::Accept);
            // Our next hop for IPv6 routes, which the IPv4 session has none of.
            // No route here uses it: one of our own addresses resolves for an
            // originated route whatever the kernel table holds (§5.1.3).
            cfg.daemon.local_ipv6 = Some("2001:db8::ffff".parse().unwrap());
            start_on(cfg, parts_without_writer(track), Kernel::without_writer())
        },
    )
    .await;
    (daemon, client(&ports))
}

fn detail<'a>(report: &'a Report, reason: &str) -> &'a str {
    let found = report.degraded.iter().find(|r| r.reason == reason);
    found.and_then(|r| r.detail.as_deref()).unwrap_or("")
}

/// The peer comes up with both families and announces each prefix with the
/// next hop beside it. Returns every UPDATE the peer is sent.
#[cfg(target_os = "linux")]
async fn learn(daemon: &Daemon, routes: &[(&str, &str)]) -> Arc<Mutex<Vec<UpdateMessage>>> {
    use ironbgp_session::message::{MpReachNlri, Prefix};
    use ironbgp_types::{AfiSafi, NextHop};

    let SessionEvent::Established(mut info) = established() else {
        unreachable!()
    };
    info.peer_capabilities.extend([
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ]);
    let (updates, mut queued) = mpsc::channel(8);
    info.updates = Some(UpdateSender(updates));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&sent);
    tokio::spawn(async move {
        while let Some(update) = queued.recv().await {
            log.lock().unwrap().push(update);
        }
    });
    daemon.emit(SessionEvent::Established(info)).await;
    for (prefix, next_hop) in routes {
        let mut attributes = vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
        ];
        let mut announced = vec![];
        match next_hop.parse().unwrap() {
            IpAddr::V4(next_hop) => {
                attributes.push(PathAttribute::NextHop(next_hop));
                announced.push(prefix.parse().unwrap());
            }
            IpAddr::V6(next_hop) => attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6(next_hop),
                prefixes: vec![Prefix::V6(prefix.parse().unwrap())],
            })),
        }
        daemon
            .emit(SessionEvent::RouteUpdate(UpdateMessage {
                withdrawn: vec![],
                attributes,
                announced,
            }))
            .await;
    }
    sent
}

/// Originates `prefix` with `next_hop` through the management API.
#[cfg(target_os = "linux")]
async fn originate(client: &mut IronbgpClient, prefix: &str, next_hop: &str) {
    let params = ironbgp_client::types::OriginateRouteParams {
        prefix: prefix.into(),
        next_hop: next_hop.into(),
        origin: ironbgp_client::types::Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: Default::default(),
    };
    client.originate_route(params).await.unwrap();
}

/// Every prefix announced in `sent`, in either family, sorted.
#[cfg(target_os = "linux")]
fn announced(sent: &Mutex<Vec<UpdateMessage>>) -> Vec<String> {
    let mut prefixes = Vec::new();
    for update in sent.lock().unwrap().iter() {
        prefixes.extend(update.announced.iter().map(ToString::to_string));
        for attribute in &update.attributes {
            if let PathAttribute::MpReachNlri(reach) = attribute {
                prefixes.extend(reach.prefixes.iter().map(|p| match p {
                    ironbgp_session::message::Prefix::V4(p) => p.to_string(),
                    ironbgp_session::message::Prefix::V6(p) => p.to_string(),
                }));
            }
        }
    }
    prefixes.sort();
    prefixes
}

/// Waits until the daemon has a route for each of `prefixes` and has selected
/// those for `selected` and no others. A lookup that fails says nothing about
/// selection, so it never counts as a route not selected.
#[cfg(target_os = "linux")]
async fn wait_for_selection(client: &mut IronbgpClient, prefixes: &[&str], selected: &[&str]) {
    let mut seen = None;
    let wait = async {
        loop {
            // Candidates first: a route is one from the same step that decides
            // whether it is selected, so none is taken for unselected early.
            let mut received = 0;
            for prefix in prefixes {
                let candidates = client.list_candidates(prefix).await;
                received += usize::from(candidates.is_ok_and(|c| c.len() == 1));
            }
            let mut best = Vec::new();
            let mut failed = Vec::new();
            for prefix in prefixes {
                match client.get_best_route(prefix).await {
                    Ok(Some(_)) => best.push(*prefix),
                    Ok(None) => {}
                    Err(e) => failed.push(format!("{prefix}: {e}")),
                }
            }
            if received == prefixes.len() && failed.is_empty() && best == selected {
                return;
            }
            seen = Some((received, best, failed));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let settled = tokio::time::timeout(HANG_GUARD, wait).await.is_ok();
    assert!(
        settled,
        "wanted {selected:?} of {prefixes:?}; last received, selected and failed: {seen:?}"
    );
}

/// A next hop on an attached subnet resolves and one no route covers does not,
/// in both families, whether or not routes can be written. The peer is sent the
/// originated routes whose next hop resolves, and only those: a route is not
/// sent back to the peer it came from.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn next_hops_resolve_in_the_kernel_table_without_a_route_writer() {
    let (daemon, mut client) = daemon_without_writer(|table| async move {
        table.load_attached(
            &[("192.0.2.0".parse().unwrap(), 24)],
            &[("2001:db8::".parse().unwrap(), 64)],
        );
        std::future::pending::<()>().await;
        drop(table);
        Ok(())
    })
    .await;
    let sent = learn(
        &daemon,
        &[
            ("203.0.113.0/24", "192.0.2.2"),
            ("2001:db8:1::/48", "2001:db8::2"),
            ("198.51.100.0/24", "10.31.4.2"),
            ("2001:db8:2::/48", "2001:db8:0:4::2"),
        ],
    )
    .await;
    originate(&mut client, "203.0.112.0/24", "192.0.2.3").await;
    originate(&mut client, "2001:db8:3::/48", "2001:db8::3").await;
    originate(&mut client, "198.51.101.0/24", "10.31.4.3").await;
    wait_for_selection(
        &mut client,
        &[
            "203.0.113.0/24",
            "2001:db8:1::/48",
            "198.51.100.0/24",
            "2001:db8:2::/48",
            "203.0.112.0/24",
            "2001:db8:3::/48",
            "198.51.101.0/24",
        ],
        &[
            "203.0.113.0/24",
            "2001:db8:1::/48",
            "203.0.112.0/24",
            "2001:db8:3::/48",
        ],
    )
    .await;
    let both = async {
        while announced(&sent).len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let _ = tokio::time::timeout(HANG_GUARD, both).await;
    assert_eq!(announced(&sent), ["2001:db8:3::/48", "203.0.112.0/24"]);
}

/// The host's own table is read, over a real netlink socket: the daemon's
/// tracker is `KernelFib::spawn`, and its first complete read of both families
/// is signalled.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_kernel_table_is_read_without_a_route_writer() {
    let mut parts = parts_without_writer(ironbgp_sys::KernelFib::spawn).await;
    assert!(parts.writer.is_err());
    let (v4, v6) = parts.oracles.expect("next hops are resolved on Linux");
    tokio::time::timeout(HANG_GUARD, parts.changes.changed())
        .await
        .expect("the kernel table was never read")
        .expect("nothing reads the kernel table");
    for oracle in [v4, v6] {
        assert!(oracle.0.generation() > 0, "over a table nobody reads");
    }
}

/// The report says what is missing, the writer, and nothing else: the table is
/// read, by a task that is watched.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_missing_route_writer_is_the_only_thing_reported() {
    let (daemon, _) = daemon_without_writer(ironbgp_sys::KernelFib::spawn).await;
    let report = daemon.ready().await;
    assert!(
        daemon.health.watched().contains(&Task::KernelFibTracking),
        "{:?}",
        daemon.health.watched()
    );
    let why = detail(&report, "kernel_fib_unavailable");
    assert!(why.contains("injected: no route writer"), "{why}");
    assert!(why.contains("advertised but not installed"), "{why}");
    // Waited for: a link going down on this host has the table read again,
    // which is reported for as long as it takes.
    daemon
        .wait_for("degraded by the writer alone", |r| {
            r.degraded_codes() == ["kernel_fib_unavailable"]
        })
        .await;
}

/// The table cannot be read either, as where the process may not open a
/// netlink socket. No next hop is known to resolve, so no route is selected,
/// in either family, and the report says so beside the missing writer.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn without_a_route_writer_or_a_kernel_table_no_route_is_selected() {
    const REASON: &str = "kernel_fib_tracking_unavailable";
    let (daemon, mut client) = daemon_without_writer(|_| {
        std::future::ready(Err(io::Error::other("injected: no netlink")))
    })
    .await;
    let report = daemon.wait_for("reported", |r| degraded(r, REASON)).await;
    assert!(report.ready, "the FIB is optional: {report:?}");
    assert!(degraded(&report, "kernel_fib_unavailable"), "{report:?}");
    let why = detail(&report, REASON);
    assert!(why.contains("injected: no netlink"), "{why}");
    assert!(why.contains("not selected or advertised"), "{why}");

    learn(
        &daemon,
        &[
            ("203.0.113.0/24", "192.0.2.1"),
            ("2001:db8:1::/48", "2001:db8::1"),
        ],
    )
    .await;
    originate(&mut client, "198.51.100.0/24", "192.0.2.1").await;
    originate(&mut client, "2001:db8:2::/48", "2001:db8::1").await;
    wait_for_selection(
        &mut client,
        &[
            "203.0.113.0/24",
            "2001:db8:1::/48",
            "198.51.100.0/24",
            "2001:db8:2::/48",
        ],
        &[],
    )
    .await;
}

/// Off Linux `FibWriter::new` returns `Unsupported` (issue #65): the daemon
/// runs, says that nothing is installed, and counts nothing as installed.
/// Where the FIB is required it does not start.
#[tokio::test]
async fn a_platform_without_a_kernel_table_says_nothing_is_installed() {
    let parts = || {
        super::bootstrap::open_kernel_fib(
            config::FibTables {
                install: 254,
                next_hop: 254,
            },
            20,
            super::bootstrap::RouteInstall::Recorded(None),
            |table, metric| {
                if cfg!(target_os = "linux") {
                    Err(io::ErrorKind::Unsupported.into())
                } else {
                    ironbgp_sys::FibWriter::new(table, metric)
                }
            },
            |_| std::future::pending::<io::Result<()>>(),
        )
    };
    let error = parts().await.writer.err().map(|e| e.kind());
    assert_eq!(error, Some(io::ErrorKind::Unsupported));

    let start = |cfg| start_on(cfg, parts(), Kernel::without_writer());
    let (daemon, _) = start_free_by(Vec::new(), |_| String::new(), start).await;
    let report = daemon.ready().await;
    let why = detail(&report, "kernel_fib_unavailable");
    assert!(why.contains("advertised but not installed"), "{why}");

    let daemon = start(config_with(&ports(), "fib_required = true"));
    assert_startup_failure(daemon, Startup::FibWriter).await;
}

/// Issue #187: the snapshot's losses, resynchronisations and checks are
/// published from the start and as they change.
#[cfg(target_os = "linux")]
#[test]
fn the_kernel_snapshots_counts_are_published() {
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    metrics::with_local_recorder(&recorder, || {
        runtime.block_on(async {
            let _parts = parts_without_writer(ironbgp_sys::KernelFib::spawn).await;
            let read_once = async {
                loop {
                    let series = snapshotter.snapshot().into_vec();
                    let counts = |name: &str| -> Vec<String> {
                        let named = series.iter().filter(|s| s.0.key().name() == name);
                        named.map(|s| format!("{:?}", s.3)).collect()
                    };
                    if counts("ironbgpd_fib_snapshot_resyncs_total") == ["Counter(1)"] {
                        assert_eq!(counts("ironbgpd_fib_snapshot_losses_total").len(), 1);
                        assert_eq!(counts("ironbgpd_fib_snapshot_checks_total").len(), 4);
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            tokio::time::timeout(HANG_GUARD, read_once)
                .await
                .expect("the first read of the table was not counted");
        });
    });
}

/// On a real table: a next hop on a link resolves and one no route covers does
/// not, in both families, and the routes go when the link does.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see fib::kernel_tests"]
async fn next_hops_resolve_and_follow_the_kernel_without_a_route_writer() {
    const LINK: &str = "ironbgptest313";
    const ROUTES: [(&str, &str); 4] = [
        ("203.0.113.0/24", "10.31.3.2"),
        ("2001:db8:1::/48", "fd31:3::2"),
        ("198.51.100.0/24", "10.31.4.2"),
        ("2001:db8:2::/48", "fd31:4::2"),
    ];
    let ip = |args: &str| {
        let out = std::process::Command::new("ip")
            .args(args.split(' '))
            .output()
            .expect("run ip");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "ip {args}: {stderr}");
        String::from_utf8(out.stdout).unwrap()
    };
    for line in ip("-o link show up").lines() {
        let name = line.split(": ").nth(1).unwrap_or_default();
        assert!(
            name == "lo" || name.starts_with("ironbgptest"),
            "refusing to add a link: interface {name:?} is up; run in a disposable network \
             namespace"
        );
    }
    ip(&format!("link add {LINK} type dummy"));
    ip(&format!("link set {LINK} up"));
    ip(&format!("addr add 10.31.3.1/24 dev {LINK}"));
    ip(&format!("-6 addr add fd31:3::1/64 dev {LINK} nodad"));

    let (daemon, mut client) = daemon_without_writer(ironbgp_sys::KernelFib::spawn).await;
    learn(&daemon, &ROUTES).await;
    let prefixes = ROUTES.map(|(prefix, _)| prefix);
    wait_for_selection(&mut client, &prefixes, &prefixes[..2]).await;
    ip(&format!("link set {LINK} down"));
    wait_for_selection(&mut client, &prefixes, &[]).await;
    ip(&format!("link del {LINK}"));
}

/// The gauges of selected routes the kernel does not hold are the writer's
/// counts. Without one there is no series, not a 0 that says every selected
/// route is installed.
#[test]
fn routes_not_installed_are_not_counted_as_zero_without_a_writer() {
    for writer in [true, false] {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // The daemon runs on this thread alone, so on this recorder.
        metrics::with_local_recorder(&recorder, || {
            runtime.block_on(async {
                let kernel = if writer {
                    Kernel::healthy()
                } else {
                    Kernel::without_writer()
                };
                let (daemon, _) = start_free_with(|_| String::new(), kernel).await;
                daemon.ready().await;
            });
        });
        let series = snapshotter.snapshot().into_vec();
        for gauge in [
            "ironbgpd_bgp_fib_routes_uninstalled",
            "ironbgpd_bgp_fib_routes_blocked",
        ] {
            let count = series.iter().filter(|s| s.0.key().name() == gauge).count();
            assert_eq!(
                count,
                if writer { 2 } else { 0 },
                "{gauge}, writer={writer}"
            );
        }
    }
}

// ── RPKI ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum CacheAction {
    /// Close the connection and stop listening.
    Close,
    /// Send a Serial Notify for another session, which obliges the router to
    /// flush everything learned from this cache (RFC 8210 §5.1).
    ChangeSession,
}

/// An RTR cache that completes one empty synchronization (RFC 8210 §5.5,
/// §5.8) with every router that connects, and then does as it is told.
///
/// Every one, because a daemon that finds a port taken is started again
/// ([`start_free_after`]), and the first may have connected already. A cache
/// that answered only that one left the second waiting (#253).
async fn rtr_cache() -> (u16, watch::Sender<Option<CacheAction>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tell, mut told) = watch::channel(None);
    tokio::spawn(async move {
        loop {
            let stream = tokio::select! {
                accepted = listener.accept() => accepted.unwrap().0,
                action = async { told.wait_for(Option::is_some).await.map(|a| *a) } => {
                    if let Ok(Some(CacheAction::ChangeSession)) = action {
                        // Synchronizes nobody from here on, so that what was
                        // flushed stays flushed.
                        std::future::pending::<()>().await;
                    }
                    return;
                }
            };
            tokio::spawn(rtr_session(stream, told.clone()));
        }
    });
    (port, tell)
}

/// One router's connection to [`rtr_cache`]. A router that goes away early
/// ends it.
async fn rtr_session(
    mut stream: tokio::net::TcpStream,
    mut told: watch::Receiver<Option<CacheAction>>,
) -> std::io::Result<()> {
    let mut reset_query = [0; 8];
    stream.read_exact(&mut reset_query).await?;
    // Version 1, Cache Response (3), Session ID 7, length 8.
    let mut reply = vec![1, 3, 0, 7, 0, 0, 0, 8];
    // Version 1, End of Data (7), Session ID 7, length 24, then serial
    // number and the refresh, retry and expire intervals.
    reply.extend([1, 7, 0, 7, 0, 0, 0, 24]);
    for word in [1_u32, 3600, 600, 7200] {
        reply.extend(word.to_be_bytes());
    }
    stream.write_all(&reply).await?;
    let action = told.wait_for(Option::is_some).await.map(|action| *action);
    if let Ok(Some(CacheAction::ChangeSession)) = action {
        // Version 1, Serial Notify (0), Session ID 8, length 12, serial
        // number (§5.2).
        stream
            .write_all(&[1, 0, 0, 8, 0, 0, 0, 12, 0, 0, 0, 2])
            .await?;
        stream.read_to_end(&mut Vec::new()).await?;
    }
    Ok(())
}

async fn synchronized(daemon: &Daemon) {
    daemon
        .wait_for("synchronized", |r| r.status == Status::Ok)
        .await;
}

#[tokio::test]
async fn rejecting_invalid_routes_waits_for_validation_data() {
    let (daemon, _) = start_free(|p| rpki(p.rtr, true)).await;
    let report = daemon
        .wait_for("refused", |r| degraded(r, "rpki_cache_disconnected"))
        .await;
    assert!(unmet(&report, "rpki_data_unavailable"), "{report:?}");
    assert!(!report.ready);
    assert!(report.live);
    assert!(!daemon.run.is_finished(), "a backend failure never exits");
}

#[tokio::test]
async fn without_rejection_an_unreachable_cache_is_only_degraded() {
    let (daemon, _) = start_free(|p| rpki(p.rtr, false)).await;
    let report = daemon
        .wait_for("ready and refused", |r| {
            r.ready && degraded(r, "rpki_cache_disconnected")
        })
        .await;
    assert!(degraded(&report, "rpki_data_unavailable"), "{report:?}");
    assert!(report.not_ready.is_empty());
}

#[tokio::test]
async fn a_disconnect_with_data_still_usable_is_only_degraded() {
    let (port, tell) = rtr_cache().await;
    let (daemon, _) = start_free(|_| rpki(port, true)).await;
    synchronized(&daemon).await;

    assert!(tell.send(Some(CacheAction::Close)).is_ok());
    let report = daemon
        .wait_for("disconnected", |r| degraded(r, "rpki_cache_disconnected"))
        .await;
    assert!(report.ready, "{report:?}");
    assert!(!unmet(&report, "rpki_data_unavailable"));
}

/// The cache answers a daemon started after another had connected to it, as
/// happens when the first found a port taken (#253).
#[tokio::test]
async fn the_mock_cache_answers_a_daemon_started_after_another() {
    let (port, _tell) = rtr_cache().await;
    let first = tokio::net::TcpStream::connect(("127.0.0.1", port));
    let _first = first.await.unwrap();
    let (daemon, _) = start_free(|_| rpki(port, true)).await;
    synchronized(&daemon).await;
}

#[tokio::test]
async fn flushed_validation_data_makes_the_daemon_unready_again() {
    let (port, tell) = rtr_cache().await;
    let (daemon, _) = start_free(|_| rpki(port, true)).await;
    synchronized(&daemon).await;

    assert!(tell.send(Some(CacheAction::ChangeSession)).is_ok());
    let report = daemon
        .wait_for("flushed", |r| unmet(r, "rpki_data_unavailable"))
        .await;
    assert!(!report.ready);
    assert!(report.live);
    assert!(!daemon.run.is_finished());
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

// ── Shutdown (issue #233) ────────────────────────────────────────────────

/// A daemon on free ports, its one peer changed by `tune`.
async fn start_tuned(extra: &str, tune: impl Fn(&mut config::Config)) -> (Daemon, Ports) {
    for attempt in 1..=START_ATTEMPTS {
        let ports = ports();
        let mut cfg = config_with(&ports, extra);
        tune(&mut cfg);
        let daemon = start_with(cfg, Kernel::healthy());
        let report = daemon.settled().await;
        match port_conflict(&report, false, &[]) {
            None => return (daemon, ports),
            Some(conflict) => {
                eprintln!("start {attempt}: {conflict}; trying other ports");
                daemon.run.abort();
            }
        }
    }
    panic!("the daemon could not bind its ports in {START_ATTEMPTS} tries");
}

impl Daemon {
    /// A SIGTERM, and what the daemon did about it.
    async fn terminated(self) -> Stopped {
        self.stop.send(Signal::Terminate).unwrap();
        self.stopped().await
    }

    async fn stopped(self) -> Stopped {
        let exit = tokio::time::timeout(Duration::from_secs(10), self.run)
            .await
            .expect("the daemon kept running")
            .expect("run_until panicked");
        match exit {
            Exit::Stopped(stopped) => stopped,
            Exit::Failed(failure) => panic!("the daemon failed instead: {failure}"),
        }
    }

    /// Establishes the peer, has it announce a route and waits for the kernel
    /// to hold it.
    async fn installed_a_route(&self) {
        self.ready().await;
        self.learn_a_route().await;
        for _ in 0..500 {
            if !self.kernel.routes().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the route never reached the kernel");
    }

    fn told(&self) -> Vec<(IpAddr, Told)> {
        self.told.lock().unwrap().clone()
    }

    async fn told_something(&self, what: &str) {
        for _ in 0..500 {
            if !self.told().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what}: no session was told anything");
    }
}

/// RFC 4486 §4: Cease / Administrative Shutdown, with RFC 9003's message.
fn administrative_shutdown(told: &Told) -> Option<(bool, Option<String>)> {
    let (hard, n) = match told {
        Told::HardStop(n) => (true, n),
        Told::Notification(n) | Told::StopForRestart(n) => (false, n),
        _ => return None,
    };
    (n.error == NotificationError::Cease(CeaseError::AdministrativeShutdown))
        .then(|| (hard, decode_shutdown_message(&n.data)))
}

fn done(stopped: &Stopped) -> &crate::shutdown::coordinator::Report {
    match &stopped.outcome {
        StopOutcome::Done(report) => report,
        _ => panic!("shutdown did not run to its end"),
    }
}

/// RFC 4486 §4: an administrative shutdown is a Cease with subcode 2, and
/// RFC 9003 §2 puts the reason in it. The peer's own reason beats the
/// daemon's. By default the kernel's routes are withdrawn, after the sessions
/// close, so that a peer is not still sending traffic to a router that has
/// stopped forwarding for it.
#[tokio::test]
async fn sigterm_closes_each_session_with_administrative_shutdown_and_withdraws_routes() {
    let (daemon, _) = start_tuned("shutdown_message = \"upgrade at 02:00\"", |_| {}).await;
    daemon.installed_a_route().await;
    assert_eq!(daemon.kernel.routes().len(), 1);
    let peer: IpAddr = PEER.parse().unwrap();
    let kernel = daemon.kernel.clone();
    let told = Arc::clone(&daemon.told);

    let stopped = daemon.terminated().await;

    assert_eq!(stopped.signal, Signal::Terminate);
    let report = done(&stopped);
    assert!(report.complete(), "{report:?}");
    assert_eq!(
        report.sessions,
        Some(Closed {
            clean: 1,
            undelivered: 0,
            outstanding: 0,
            unconfirmed: 0,
        })
    );
    assert_eq!(
        report.kernel,
        Some(KernelOutcome::Withdrawn {
            removed: 1,
            failed: 0
        })
    );
    assert_eq!(stopped.exit_code(), 0);
    assert!(kernel.routes().is_empty());
    let told = told.lock().unwrap().clone();
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[0].0, peer);
    assert_eq!(
        administrative_shutdown(&told[0].1),
        Some((true, Some("upgrade at 02:00".to_string()))),
        "{told:?}"
    );
    assert_eq!(told[1], (peer, Told::Retire));
}

#[tokio::test]
async fn a_peers_own_reason_is_sent_in_place_of_the_daemons() {
    let (daemon, _) = start_tuned("shutdown_message = \"daemon wide\"", |cfg| {
        cfg.peers[0].shutdown_message =
            Some(crate::shutdown::ShutdownMessage::try_from("just this peer".to_owned()).unwrap());
    })
    .await;
    daemon.ready().await;
    let told = Arc::clone(&daemon.told);
    daemon.terminated().await;
    let told = told.lock().unwrap().clone();
    assert_eq!(
        administrative_shutdown(&told[0].1),
        Some((true, Some("just this peer".to_string())))
    );
}

/// With nothing configured there is no message to send: RFC 9003 makes it
/// optional.
#[tokio::test]
async fn no_reason_is_sent_unless_one_is_configured() {
    let (daemon, _) = start_tuned("", |_| {}).await;
    daemon.ready().await;
    let told = Arc::clone(&daemon.told);
    daemon.terminated().await;
    let told = told.lock().unwrap().clone();
    assert_eq!(administrative_shutdown(&told[0].1), Some((true, None)));
}

/// SIGINT is the same stop, and says so.
#[tokio::test]
async fn sigint_stops_the_daemon_like_sigterm() {
    let (daemon, _) = start_tuned("", |_| {}).await;
    daemon.ready().await;
    daemon.stop.send(Signal::Interrupt).unwrap();
    let stopped = daemon.stopped().await;
    assert_eq!(stopped.signal, Signal::Interrupt);
    assert!(done(&stopped).complete());
}

/// `retain`: the daemon leaves the kernel as it is and stops the session for
/// a restart. RFC 8538 §3.1: only a Hard Reset makes a peer that exchanged "N"
/// flush, so a plain Cease leaves its routes to be retained; the session
/// itself closes without any NOTIFICATION where Graceful Restart was
/// negotiated without "N" (RFC 4724 §4, §4.2; issue #340).
#[tokio::test]
async fn retain_mode_keeps_the_kernel_routes_and_sends_no_hard_reset() {
    let (daemon, _) = start_tuned("shutdown_mode = \"retain\"", |_| {}).await;
    daemon.installed_a_route().await;
    let kernel = daemon.kernel.clone();
    let told = Arc::clone(&daemon.told);

    let stopped = daemon.terminated().await;

    let report = done(&stopped);
    assert!(report.complete(), "{report:?}");
    assert_eq!(
        report.kernel,
        Some(KernelOutcome::Retained {
            routes: 1,
            unapplied: 0
        })
    );
    assert_eq!(kernel.routes().len(), 1);
    let told = told.lock().unwrap().clone();
    assert!(
        matches!(told[0].1, Told::StopForRestart(_)),
        "{:?}",
        told[0].1
    );
    assert_eq!(administrative_shutdown(&told[0].1), Some((false, None)));
    assert_eq!(told[1].1, Told::Retire);
}

/// PR #349 review: a session that could not write its NOTIFICATION leaves
/// its peer to take the lost connection for a restart (RFC 4724 §4.2), so the
/// shutdown is not clean, though the session ended in time.
#[tokio::test]
async fn a_notification_not_written_makes_the_exit_unclean() {
    let (daemon, _) = start_tuned("", |cfg| {
        cfg.peers[0].address = MUTE_PEER.parse().unwrap();
    })
    .await;
    daemon.ready().await;
    let stopped = daemon.terminated().await;
    let report = done(&stopped);
    assert_eq!(
        report.sessions,
        Some(Closed {
            clean: 0,
            undelivered: 1,
            outstanding: 0,
            unconfirmed: 0,
        })
    );
    assert!(!report.complete(), "{report:?}");
    assert_eq!(stopped.exit_code(), 1);
}

/// PR #349 review: `retain` promises the kernel what the Loc-RIB last chose.
/// A write that failed breaks that promise, so the exit is not clean.
#[tokio::test]
async fn retain_with_a_failed_kernel_write_exits_unclean() {
    let (daemon, _) = start_tuned("shutdown_mode = \"retain\"", |_| {}).await;
    daemon.ready().await;
    daemon.kernel.writes_fail.store(true, Ordering::SeqCst);
    daemon.learn_a_route().await;
    daemon
        .wait_for("reported", |r| degraded(r, "kernel_fib_routes_not_applied"))
        .await;

    let stopped = daemon.terminated().await;
    let report = done(&stopped);
    assert!(
        matches!(
            report.kernel,
            Some(KernelOutcome::Retained { unapplied: 1, .. })
        ),
        "{report:?}"
    );
    assert!(!report.complete(), "{report:?}");
    assert_eq!(stopped.exit_code(), 1);
}

/// Asked before any session has started, the daemon starts none.
#[tokio::test]
async fn a_stop_requested_during_startup_starts_no_session() {
    for attempt in 1..=START_ATTEMPTS {
        let ports = ports();
        let daemon = start_with(config_with(&ports, ""), Kernel::healthy());
        // The runtime has not yet run the daemon: this is queued before it
        // binds anything.
        daemon.stop.send(Signal::Terminate).unwrap();
        let starts = Arc::clone(&daemon.starts);
        let exit = tokio::time::timeout(Duration::from_secs(10), daemon.run)
            .await
            .expect("the daemon kept running")
            .expect("run_until panicked");
        match exit {
            Exit::Stopped(stopped) => {
                assert!(matches!(stopped.outcome, StopOutcome::BeforeStart));
                assert_eq!(stopped.exit_code(), 0);
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(starts.load(Ordering::SeqCst), 0);
                return;
            }
            // A port was taken by someone else: try others.
            Exit::Failed(failure) => eprintln!("start {attempt}: {failure}"),
        }
    }
    panic!("the daemon could not bind its ports in {START_ATTEMPTS} tries");
}

/// The shutdown has a deadline: a session that never reports it is closed is
/// reported, the exit is not clean, and the daemon does not wait for it.
/// Meanwhile it is alive but not ready, and refuses to change.
#[tokio::test]
async fn a_session_that_never_closes_is_reported_at_the_deadline() {
    let (daemon, ports) = start_tuned("shutdown_deadline = 1", |cfg| {
        cfg.peers[0].address = STUCK_PEER.parse().unwrap();
    })
    .await;
    daemon.ready().await;
    daemon.stop.send(Signal::Terminate).unwrap();
    let began = std::time::Instant::now();

    // While it waits.
    daemon.told_something("closing").await;
    let report = daemon.health.report();
    assert!(report.live, "{report:?}");
    assert!(!report.ready, "{report:?}");
    assert!(unmet(&report, "shutting_down"), "{report:?}");
    let mut client = client(&ports);
    let refused = client
        .add_peer(AddPeerParams {
            address: "192.0.2.50".parse().unwrap(),
            remote_as: 65050,
            port: None,
            import_default: None,
            export_default: None,
            md5_password: None,
            originated_next_hop_v4: Default::default(),
            originated_next_hop_v6: Default::default(),
            advertisement_interval: None,
            max_prefixes_v4: None,
            max_prefixes_v6: None,
            max_prefixes_restart: None,
        })
        .await
        .expect_err("a change was accepted during shutdown");
    assert!(refused.to_string().contains("shutting down"), "{refused}");
    // Reading still works.
    client.list_peers().await.expect("reads are still served");

    let stopped = daemon.stopped().await;
    let report = done(&stopped);
    assert!(!report.complete(), "{report:?}");
    assert_eq!(
        report.sessions,
        Some(Closed {
            clean: 0,
            undelivered: 0,
            outstanding: 1,
            unconfirmed: 0,
        })
    );
    assert_eq!(stopped.exit_code(), 1);
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "took {:?}",
        began.elapsed()
    );
}

/// A second SIGTERM or SIGINT is an operator who will not wait.
#[tokio::test]
async fn a_second_request_abandons_the_shutdown() {
    let (daemon, _) = start_tuned("shutdown_deadline = 60", |cfg| {
        cfg.peers[0].address = STUCK_PEER.parse().unwrap();
    })
    .await;
    daemon.ready().await;
    daemon.stop.send(Signal::Terminate).unwrap();
    daemon.told_something("closing").await;
    daemon.stop.send(Signal::Interrupt).unwrap();
    let stopped = daemon.stopped().await;
    assert!(matches!(stopped.outcome, StopOutcome::Abandoned));
    assert_eq!(stopped.exit_code(), 1);
}

// ── A panicking management handler (#528, ADR-087) ───────────────────────

const ORIGINATE_ROUTES: &str = "/ironbgp.v1.OriginationService/OriginateRoutes";
const BATCH_PANIC: &str = "injected panic in a batch hold after one run (#528)";

/// A batch of three routes, through the real gRPC server.
async fn originate_a_batch(ports: &Ports) -> bool {
    let route = |prefix: &str| ironbgp_client::types::OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: "192.0.2.1".to_owned(),
        origin: ironbgp_client::types::Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: Default::default(),
    };
    let batch = ["198.51.100.0/24", "203.0.113.0/24", "192.0.2.128/25"]
        .map(route)
        .to_vec();
    client(ports).originate_routes(batch).await.is_ok()
}

/// The value of `ironbgpd_task_failures_total{task}` in `snapshot`.
fn task_failures(
    snapshot: metrics_util::debugging::Snapshot,
    task: &str,
) -> Option<metrics_util::debugging::DebugValue> {
    snapshot
        .into_vec()
        .into_iter()
        .find(|(key, ..)| {
            key.key().name() == "ironbgpd_task_failures_total"
                && key.key().labels().any(|l| l.value() == task)
        })
        .map(|(.., value)| value)
}

/// A batch handler that panics with its first run applied ends the daemon as
/// the loss of a required task: the supervisor returns a `FatalFailure`
/// naming the method and the panic, `/readyz` says why, and the failure is
/// counted. Before #528 the panic unwound only the connection's task, and the
/// daemon ran on with the state half-changed: `fatal` timed out.
#[test]
fn a_management_handler_panic_is_fatal_named_and_counted() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (failure, report) = metrics::with_local_recorder(&recorder, || {
        runtime.block_on(async {
            let (daemon, ports) = start_free(|_| String::new()).await;
            daemon.ready().await;
            crate::metrics::init_task_failures();
            assert_eq!(
                task_failures(snapshotter.snapshot(), "management_handler"),
                Some(DebugValue::Counter(0)),
                "the counter exists before the failure"
            );
            // The handlers run on this thread (a current-thread runtime), so
            // the mutant reaches them.
            let _panics = super::mutants::activate(super::mutants::Mutant::BatchPanicsAfterARun);
            assert!(!originate_a_batch(&ports).await, "the batch succeeded");
            daemon.fatal().await
        })
    });
    assert_eq!(failure.cause, Cause::TaskLost(Task::ManagementHandler));
    assert!(
        failure.detail.contains(ORIGINATE_ROUTES),
        "{}",
        failure.detail
    );
    assert!(failure.detail.contains(BATCH_PANIC), "{}", failure.detail);
    assert_eq!(report.failed[0].reason, "management_handler_panicked");
    assert!(!report.live);
    assert_eq!(
        task_failures(snapshotter.snapshot(), "management_handler"),
        Some(DebugValue::Counter(1))
    );
}

/// Negative control: without the catch-panic layer (`Mutant::PanicsUncaught`,
/// which is the server before #528) the same panic goes unnoticed, and the
/// daemon is still running and ready after the wait `fatal` allows.
#[tokio::test]
async fn without_the_layer_the_panic_goes_unnoticed() {
    let _uncaught = super::mutants::activate(super::mutants::Mutant::PanicsUncaught);
    let (daemon, ports) = start_free(|_| String::new()).await;
    daemon.ready().await;
    let _panics = super::mutants::activate(super::mutants::Mutant::BatchPanicsAfterARun);
    assert!(!originate_a_batch(&ports).await, "the batch succeeded");
    let run = tokio::time::timeout(Duration::from_secs(3), daemon.run).await;
    assert!(run.is_err(), "the daemon ended");
    let report = daemon.health.report();
    assert!(report.live && report.ready, "{report:?}");
}

/// ADR-032's control: a session task's panic is still recovered, not fatal.
/// A panic strategy of `abort` would end the process instead, so no profile
/// may set one.
#[test]
fn no_profile_aborts_on_panic() {
    let workspace =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml")).unwrap();
    let crate_manifest =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
    for (name, text) in [("workspace", workspace), ("ironbgpd", crate_manifest)] {
        let aborts = text
            .lines()
            .map(|line| line.split('#').next().unwrap_or("").replace(' ', ""))
            .any(|line| line == "panic=\"abort\"");
        assert!(!aborts, "the {name} manifest sets panic = \"abort\"");
    }
}

const HANDLER_PANIC_TEST: &str =
    "daemon::supervision_tests::a_management_handler_panic_exits_the_process_with_an_error_line";

/// The process: a handler's panic ends it with status 1 and an ERROR line
/// that names the method and the panic, through `exit_status`, the function
/// `main` ends with. The test runs itself in a child process, since the
/// daemon's exit is the end of that process; the injected panic is a test
/// build's mutant, so the child is this test binary, not `ironbgpd`. The panic
/// itself is one more ERROR line, with where it was (ADR-098).
#[test]
fn a_management_handler_panic_exits_the_process_with_an_error_line() {
    use crate::panic_hook::tests::{child, location, run, scenario, the_report};
    if scenario().is_some() {
        let _flush = crate::start_log();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let exit = runtime.block_on(async {
            let (daemon, ports) = start_free(|_| String::new()).await;
            daemon.ready().await;
            let _panics = super::mutants::activate(super::mutants::Mutant::BatchPanicsAfterARun);
            originate_a_batch(&ports).await;
            tokio::time::timeout(Duration::from_secs(10), daemon.run)
                .await
                .expect("the daemon kept running")
                .expect("run_until panicked")
        });
        crate::log_output::exit(crate::exit_status(exit));
    }
    let ended = run(child(HANDLER_PANIC_TEST, "handler"));
    let text = ended.stdout + &ended.stderr;
    assert_eq!(ended.status.code(), Some(1), "{text}");
    let source = include_str!("../grpc_batch.rs");
    let place = file!().replace("daemon/supervision_tests", "grpc_batch");
    let injected = "assert!(\n        !active(Mutant::BatchPanicsAfterARun)";
    let report = the_report(&text, &location(&place, source, injected));
    assert!(report.contains(BATCH_PANIC), "{report}");
    // Among the innermost frames, whatever is cut.
    assert!(report.contains("batch::panic_after_a_run"), "{report}");
    let exiting = text
        .lines()
        .find(|line| line.contains("ironbgpd exiting"))
        .unwrap_or_else(|| panic!("no exit line:\n{text}"));
    assert!(exiting.contains("ERROR"), "{exiting}");
    assert!(exiting.contains("management_handler"), "{exiting}");
    assert!(exiting.contains(ORIGINATE_ROUTES), "{exiting}");
    assert!(exiting.contains(BATCH_PANIC), "{exiting}");
    let caught = text
        .lines()
        .find(|line| line.contains("management handler panicked"))
        .unwrap_or_else(|| panic!("no line for the panic:\n{text}"));
    assert!(
        caught.contains("ERROR") && caught.contains(ORIGINATE_ROUTES),
        "{caught}"
    );
}

#[path = "lost_task_tests.rs"]
mod lost_task;
