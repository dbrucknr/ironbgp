// daemon/stuck_session_tests.rs — one session that takes no commands must not
// hold up the tasks that serve every peer (#532): the command processor, the
// event loop and the BGP listeners.
//
// A session task takes commands before anything else and waits for neither its
// peer nor the event loop (`ironbgp-session`,
// `tests/deadline_supervision.rs`), so no peer is known to bring this about. A
// task that never gets back to its `select!`, by a defect of ours, would. So
// the sessions here are command queues that the test reads, or does not: a
// stuck session is a full queue nobody reads.
//
// What must hold, whatever the size of the queue (each test runs with a queue
// of 8, the real one, and of 1):
//
// - the shared task goes on to the next peer;
// - a command that found no room is not lost and keeps its place: the session
//   takes it, in order, if it ever comes back;
// - a peer is removed only once its session has ended. Until then its address
//   stays taken, so that no second session can meet the first (RFC 4271 §8.2.1
//   has one FSM for each configured peer).
//
// Time is paused where no socket is used, so `DEADLINE` passes at once when,
// and only when, nothing in the daemon can make progress.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironbgp_session::fsm::SessionInfo;
use ironbgp_session::message::{
    Capability, CeaseError, NotificationError, PathAttribute, RouteRefreshMessage, UpdateMessage,
};
use ironbgp_session::transport::listener::ListenerKeys;
use ironbgp_session::transport::{
    NotificationDelivery, SessionCommand, SessionConfig, SessionEvent, SessionHandle,
};
use ironbgp_types::{AsPath, Asn, Origin, PeerType};
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use tokio::io::AsyncReadExt as _;
use tokio::net::TcpStream;
use tokio::sync::{RwLock, mpsc, oneshot};

use super::command::AddPeerError;
use super::peer::{bind_bgp_listener, run_command_processor, serve_bgp_listener};
use super::{
    DaemonCommand, DaemonState, Md5Keys, ReplayOutcome, SpawnConfig, StartPeerError, build_daemon,
    run_event_loop,
};
use crate::config;

const STUCK: &str = "192.0.2.2";
const OTHER: &str = "192.0.2.3";
const THIRD: &str = "192.0.2.4";
const PEER_AS: u32 = 64496;
const PREFIX: &str = "198.51.100.0/24";
const DEADLINE: Duration = Duration::from_secs(10);
const REPLAY_TIMEOUT: u16 = 60;
/// The real queue's size, and the smallest there can be.
const QUEUES: [usize; 2] = [8, 1];

fn ip(address: &str) -> IpAddr {
    address.parse().unwrap()
}

fn peer(address: &str) -> config::PeerConfig {
    toml::from_str(&format!(
        "address = \"{address}\"\nremote_as = {PEER_AS}\nimport_default = \"accept\""
    ))
    .unwrap()
}

async fn within<T>(what: &str, step: impl Future<Output = T>) -> T {
    tokio::time::timeout(DEADLINE, step)
        .await
        .unwrap_or_else(|_| panic!("held up by the stuck session: {what}"))
}

// ── Sessions ─────────────────────────────────────────────────────────────────

/// Each session's end of its command queue, by peer: that of the last session
/// spawned for it.
type Queues = Arc<Mutex<HashMap<IpAddr, mpsc::Receiver<SessionCommand>>>>;

struct Stub(mpsc::Sender<SessionCommand>);

impl SessionHandle for Stub {
    async fn start(&self) {
        let _ = self.0.send(SessionCommand::Start).await;
    }
    async fn next_event(&mut self) -> Option<SessionEvent> {
        std::future::pending().await
    }
    fn stop_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.0.clone()
    }
    fn incoming_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.0.clone()
    }
    async fn send_route_refresh(&self, _: RouteRefreshMessage) {}
    async fn set_reconnect_capabilities(&self, _: Vec<Capability>) {}
}

fn label(command: &SessionCommand) -> String {
    match command {
        SessionCommand::Start => "Start".into(),
        SessionCommand::Retire => "Retire".into(),
        SessionCommand::SetReconnectCapabilities(_) => "filler".into(),
        SessionCommand::SetCapabilities(_) => "SetCapabilities".into(),
        SessionCommand::HardStop(n) => format!("HardStop {:?}", n.error),
        SessionCommand::Notification(n) => format!("Notification {:?}", n.error),
        _ => "another command".into(),
    }
}

/// Fills the queue behind `session`: from here on it is stuck.
fn fill(session: &mpsc::Sender<SessionCommand>) {
    while session
        .try_send(SessionCommand::SetReconnectCapabilities(vec![]))
        .is_ok()
    {}
    assert_eq!(session.capacity(), 0);
}

// ── The daemon ───────────────────────────────────────────────────────────────

struct Daemon {
    state: Arc<RwLock<DaemonState>>,
    commands: mpsc::Sender<DaemonCommand>,
    events: mpsc::Sender<(IpAddr, SessionEvent)>,
    sessions: Arc<super::event_loop::StopSenders>,
    queues: Queues,
}

impl Daemon {
    /// The startup wiring, the command processor and the event loop, with
    /// sessions whose command queues hold `queue`, and are empty by now.
    async fn start(queue: usize, replay_timeout: u16, peers: &[&str]) -> Self {
        let queues = Queues::default();
        let spawned = Arc::clone(&queues);
        let spawn_fn = move |cfg: SessionConfig| {
            let (commands, received) = mpsc::channel(queue);
            spawned.lock().unwrap().insert(cfg.peer_addr.ip(), received);
            Stub(commands)
        };
        let daemon: config::DaemonConfig = toml::from_str(&format!(
            "local_as = 64511\nbgp_id = \"192.0.2.1\"\ngraceful_restart_time = 300\n\
             replay_timeout = {replay_timeout}\nfib_install = false\nshutdown_mode = \"retain\"\n\
             forwarding_state_after_crash = \"replay\""
        ))
        .unwrap();
        let cfg = config::Config {
            daemon,
            peers: peers.iter().map(|a| peer(a)).collect(),
            bmp_stations: vec![],
            sidecar_path: None,
            restored: Default::default(),
            planned_restart_record: None,
            previous_stop: Default::default(),
            restart_marker: None,
            restart_detection: Default::default(),
        };
        let (state, event_rx, events, sessions, incoming, keys) =
            build_daemon(&cfg, spawn_fn.clone()).await;
        let (commands, command_rx) = mpsc::channel(8);
        tokio::spawn(run_command_processor(
            command_rx,
            Arc::clone(&state),
            Arc::clone(&sessions),
            incoming,
            keys,
            events.clone(),
            spawn_fn,
            SpawnConfig {
                close_drains: ironbgp_session::transport::CloseDrains::default(),
                local_as: cfg.daemon.local_as,
                local_bgp_id: cfg.daemon.bgp_id,
                hold_time: 90,
                graceful_restart_time: cfg.daemon.graceful_restart_time,
                first_open_restart: SpawnConfig::first_open_restart(&cfg),
                first_open_forwarding: SpawnConfig::first_open_forwarding(&cfg),
                confederation_id: None,
                md5_enforcement: cfg.daemon.tcp_md5_enforcement.into(),
            },
            None,
        ));
        tokio::spawn(run_event_loop(
            event_rx,
            Arc::clone(&state),
            Arc::clone(&sessions),
            None,
        ));
        let daemon = Self {
            state,
            commands,
            events,
            sessions,
            queues,
        };
        if replay_timeout == 0 {
            for address in peers {
                assert_eq!(daemon.takes(address, 1).await, ["Start"]);
            }
        }
        daemon
    }

    fn session(&self, address: &str) -> mpsc::Sender<SessionCommand> {
        self.sessions.lock().unwrap()[&ip(address)].clone()
    }

    async fn command(&self, command: DaemonCommand) {
        within("the command processor's queue", self.commands.send(command))
            .await
            .ok()
            .unwrap();
    }

    async fn add(&self, address: &str) -> Result<(), AddPeerError> {
        let (reply, added) = oneshot::channel();
        self.command(DaemonCommand::AddPeer(peer(address), reply))
            .await;
        within("AddPeer", added).await.unwrap()
    }

    async fn complete_replay(&self) -> ReplayOutcome {
        let (reply, outcome) = oneshot::channel();
        self.command(DaemonCommand::CompleteReplay(reply)).await;
        within("CompleteReplay", outcome).await.unwrap()
    }

    async fn event(&self, address: &str, event: SessionEvent) {
        within("the event queue", self.events.send((ip(address), event)))
            .await
            .unwrap();
    }

    /// Lets the daemon run until its state is as `seen` wants it.
    async fn until(&self, what: &str, seen: impl Fn(&DaemonState) -> bool) {
        within(what, async {
            while !seen(&*self.state.read().await) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
    }

    /// The session comes back: takes `n` commands, waiting for each.
    async fn takes(&self, address: &str, n: usize) -> Vec<String> {
        let mut queue = self.queues.lock().unwrap().remove(&ip(address)).unwrap();
        let mut taken = Vec::new();
        for _ in 0..n {
            let command = within("a command owed to the session", queue.recv()).await;
            taken.push(label(&command.expect("the queue is open")));
        }
        assert!(queue.try_recv().is_err(), "more commands than {taken:?}");
        self.queues.lock().unwrap().insert(ip(address), queue);
        taken
    }

    async fn configured(&self, address: &str) -> bool {
        self.state
            .read()
            .await
            .adj_ribs_in
            .contains_key(&ip(address))
    }

    async fn holds_route(&self) -> bool {
        let route = PREFIX.parse().unwrap();
        self.state.read().await.rib.loc_rib.best(&route).is_some()
    }
}

fn established() -> SessionEvent {
    SessionEvent::Established(SessionInfo {
        peer_as: PEER_AS,
        peer_bgp_id: Ipv4Addr::new(192, 0, 2, 9),
        hold_time: 90,
        peer_capabilities: vec![Capability::FourByteAsn(PEER_AS)],
        peer_type: PeerType::External,
        local_addr: Some(IpAddr::V4(super::tests::INJECTED_LOCAL_V4)),
        without_capabilities: false,
        updates: None,
        connection: None,
    })
}

fn announcement() -> SessionEvent {
    SessionEvent::RouteUpdate(UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(PEER_AS)])),
            PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 9)),
        ],
        announced: vec![PREFIX.parse().unwrap()],
    })
}

/// The fillers a queue of `queue` held, then `rest`.
fn after_fillers(queue: usize, rest: &[String]) -> Vec<String> {
    let mut all = vec!["filler".to_owned(); queue];
    all.extend_from_slice(rest);
    all
}

fn cease(kind: &str, subcode: CeaseError) -> String {
    format!("{kind} {:?}", NotificationError::Cease(subcode))
}

// ── The command processor ────────────────────────────────────────────────────

/// `RemovePeer` of a stuck peer: other peers are served, and the peer is not
/// said to be gone while its session may still hold the connection. When the
/// session comes back it is told what it was owed (RFC 4486 §4: Cease / "Peer
/// De-configured"), and its end takes the peer and its routes.
#[tokio::test(start_paused = true)]
async fn removing_a_stuck_peer_holds_up_no_other_and_completes_when_it_ends() {
    const FULL: &str = "ironbgpd_session_command_queue_full_total";
    let recorder = DebuggingRecorder::new();
    let metrics = recorder.snapshotter();
    let _recording = metrics::set_default_local_recorder(&recorder);

    for (queue, waited) in QUEUES.into_iter().zip([1, 2]) {
        let daemon = Daemon::start(queue, 0, &[STUCK]).await;
        daemon.event(STUCK, established()).await;
        daemon.event(STUCK, announcement()).await;
        daemon
            .until("the peer's route", |s| {
                s.rib.loc_rib.best(&PREFIX.parse().unwrap()).is_some()
            })
            .await;
        fill(&daemon.session(STUCK));

        daemon.command(DaemonCommand::RemovePeer(ip(STUCK))).await;
        daemon.add(OTHER).await.expect("another peer is added");
        assert_eq!(daemon.takes(OTHER, 1).await, ["Start"]);
        assert_eq!(counter(&metrics, FULL, STUCK), waited);
        assert_eq!(counter(&metrics, FULL, OTHER), 0);

        assert!(
            matches!(daemon.add(STUCK).await, Err(AddPeerError::Removing)),
            "the old session has not ended"
        );
        assert!(daemon.configured(STUCK).await);

        assert_eq!(
            daemon.takes(STUCK, queue + 2).await,
            after_fillers(
                queue,
                &[
                    cease("HardStop", CeaseError::PeerDeconfigured),
                    "Retire".into()
                ]
            )
        );
        let retired = SessionEvent::Retired(NotificationDelivery::Written);
        daemon.event(STUCK, retired).await;
        daemon
            .until("the removal", |s| !s.adj_ribs_in.contains_key(&ip(STUCK)))
            .await;
        assert!(!daemon.holds_route().await);

        // Added again at once, it has a session that has been told nothing
        // meant for the old one.
        daemon.add(STUCK).await.expect("the address is free");
        assert_eq!(daemon.takes(STUCK, 1).await, ["Start"]);
    }
}

/// Shutdown asks the command processor to stop, and closes the sessions only
/// once it has: a stuck one must not cost the others their NOTIFICATION.
#[tokio::test(start_paused = true)]
async fn the_command_processor_stops_for_shutdown_behind_a_stuck_removal() {
    for queue in QUEUES {
        let daemon = Daemon::start(queue, 0, &[STUCK]).await;
        fill(&daemon.session(STUCK));
        daemon.command(DaemonCommand::RemovePeer(ip(STUCK))).await;
        let (reply, stopped) = oneshot::channel();
        daemon.command(DaemonCommand::Quiesce(reply)).await;
        within("Quiesce", stopped).await.unwrap();
    }
}

/// `CompleteReplay` gives each held session its first OPEN's capabilities
/// under the state lock, then starts it. A stuck one stops neither the lock
/// nor the other sessions, and is still given both in that order: a start of
/// another kind cannot get in between (#572).
#[tokio::test(start_paused = true)]
async fn a_stuck_held_session_does_not_keep_the_others_from_starting() {
    for queue in QUEUES {
        let daemon = Daemon::start(queue, REPLAY_TIMEOUT, &[STUCK, OTHER, THIRD]).await;
        // Until the processor holds the sessions, their start is not its own.
        daemon
            .until("the hold", |s| s.startup_gate.is_holding())
            .await;
        let stuck = daemon.session(STUCK);
        fill(&stuck);

        assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
        for address in [OTHER, THIRD] {
            assert_eq!(
                daemon.takes(address, 2).await,
                ["SetCapabilities", "Start"],
                "{address}"
            );
        }
        let refused = daemon
            .state
            .write()
            .await
            .start_peer(ip(STUCK), Some(&stuck));
        assert_eq!(refused, Err(StartPeerError::Busy));
        assert_eq!(
            daemon.takes(STUCK, queue + 2).await,
            after_fillers(queue, &["SetCapabilities".into(), "Start".into()])
        );
    }
}

/// A held session whose task has died is reported as gone, by its peer alone,
/// and the others start.
#[tokio::test(start_paused = true)]
async fn a_dead_held_session_is_reported_and_the_others_start() {
    let (logged, _capture) = crate::log_capture::capture_all();
    let daemon = Daemon::start(8, REPLAY_TIMEOUT, &[STUCK, OTHER]).await;
    daemon
        .until("the hold", |s| s.startup_gate.is_holding())
        .await;
    drop(daemon.queues.lock().unwrap().remove(&ip(STUCK)));

    assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
    assert_eq!(daemon.takes(OTHER, 2).await, ["SetCapabilities", "Start"]);
    for message in [
        "held BGP session is gone; not given its capabilities",
        "held BGP session is gone; not started",
    ] {
        assert_eq!(logged.one(message).field("peer"), Some(STUCK));
    }
}

/// The same as for a stuck one when the replay timeout starts them.
#[tokio::test(start_paused = true)]
async fn a_stuck_held_session_does_not_hold_up_the_replay_timeout() {
    for queue in QUEUES {
        let daemon = Daemon::start(queue, REPLAY_TIMEOUT, &[STUCK, OTHER, THIRD]).await;
        fill(&daemon.session(STUCK));
        tokio::time::sleep(Duration::from_secs(REPLAY_TIMEOUT.into())).await;

        for address in [OTHER, THIRD] {
            assert_eq!(daemon.takes(address, 1).await, ["Start"], "{address}");
        }
        daemon.add("192.0.2.5").await.expect("a peer is added");
        assert_eq!(
            daemon.takes(STUCK, queue + 1).await,
            after_fillers(queue, &["Start".into()])
        );
    }
}

// ── The event loop ───────────────────────────────────────────────────────────

/// A peer held down at its prefix limit whose session comes up is stopped
/// again. If that session takes no commands, the event loop still handles the
/// other peers' events, whether the event was the first of its batch or
/// coalesced behind another; and `StartPeer` cannot overtake the stop.
#[tokio::test(start_paused = true)]
async fn the_event_loop_goes_on_past_a_stuck_session_it_must_stop() {
    for queue in QUEUES {
        for coalesced in [false, true] {
            let daemon = Daemon::start(queue, 0, &[STUCK, OTHER, THIRD]).await;
            let stuck = daemon.session(STUCK);
            fill(&stuck);
            {
                // The loop takes no event before all are queued: the batch
                // is the same each time.
                let mut state = daemon.state.write().await;
                state.max_prefix_latched.insert(ip(STUCK));
                if coalesced {
                    daemon.event(OTHER, established()).await;
                }
                daemon.event(STUCK, established()).await;
            }
            daemon.event(THIRD, established()).await;
            daemon
                .until("another peer's Established", |s| {
                    s.rib.peer_types.contains_key(&ip(THIRD))
                })
                .await;

            let refused = daemon
                .state
                .write()
                .await
                .start_peer(ip(STUCK), Some(&stuck));
            assert_eq!(refused, Err(StartPeerError::Busy));
            assert_eq!(
                daemon.takes(STUCK, queue + 1).await,
                after_fillers(
                    queue,
                    &[cease("Notification", CeaseError::ConnectionRejected)]
                ),
                "coalesced: {coalesced}"
            );
        }
    }
}

// ── The listener ─────────────────────────────────────────────────────────────

fn counter(metrics: &Snapshotter, name: &str, peer: &str) -> u64 {
    metrics
        .snapshot()
        .into_vec()
        .into_iter()
        .find(|(k, ..)| k.key().name() == name && k.key().labels().any(|l| l.value() == peer))
        .map_or(0, |(_, _, _, value)| match value {
            DebugValue::Counter(n) => n,
            other => panic!("{name}: {other:?}"),
        })
}

/// A connection for a session that has no room for it is closed and counted,
/// and the listener goes on to the next. The peer sees what it sees while the
/// session is Idle (RFC 4271 §8.2.2: "refuses all incoming BGP connections"),
/// and its next attempt is served once there is room.
#[tokio::test]
async fn an_inbound_connection_to_a_stuck_session_is_closed_and_the_next_served() {
    const DROPPED: &str = "ironbgpd_bgp_inbound_connections_dropped_total";
    let recorder = DebuggingRecorder::new();
    let metrics = recorder.snapshotter();
    let _recording = metrics::set_default_local_recorder(&recorder);

    for (queue, dropped) in QUEUES.into_iter().zip([2, 4]) {
        let address = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (session, mut received) = mpsc::channel(queue);
        fill(&session);
        let incoming = Arc::new(RwLock::new(HashMap::from([(address, session)])));
        let keys: Md5Keys = Arc::new(ListenerKeys::default());
        let listener = bind_bgp_listener(SocketAddr::new(address, 0), keys).unwrap();
        let to = listener.local_addr();
        tokio::spawn(serve_bgp_listener(
            listener,
            incoming,
            crate::supervision::health::Health::new(),
        ));

        for _ in 0..2 {
            let mut refused = TcpStream::connect(to).await.unwrap();
            let read = within("closing the connection", refused.read(&mut [0; 1])).await;
            assert_eq!(read.unwrap(), 0, "closed, with nothing sent");
        }
        assert_eq!(counter(&metrics, DROPPED, "127.0.0.1"), dropped);

        for _ in 0..queue {
            assert_eq!(label(&received.recv().await.unwrap()), "filler");
        }
        let _served = TcpStream::connect(to).await.unwrap();
        let command = within("routing the next connection", received.recv()).await;
        assert!(matches!(
            command,
            Some(SessionCommand::IncomingConnection(_))
        ));
        assert_eq!(counter(&metrics, DROPPED, "127.0.0.1"), dropped);
    }
}
