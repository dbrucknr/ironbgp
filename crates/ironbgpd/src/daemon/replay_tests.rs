// daemon/replay_tests.rs — Which sessions `replay_timeout` holds, and which
// are started when the hold ends.
//
// What the held and released sessions do on the wire is checked against the
// binary in `tests/replay_gate.rs`; these watch the commands each session is
// given.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use ironbgp_session::{
    message::{Capability, RouteRefreshMessage},
    transport::{SessionCommand, SessionConfig, SessionEvent, SessionHandle},
};
use tokio::sync::{RwLock, mpsc, oneshot};

use super::{
    DaemonCommand, DaemonState, SpawnConfig, build_daemon, deferral::SelectionDeferral,
    run_command_processor, startup_gate::ReplayOutcome,
};
use crate::config;

const A: &str = "10.0.0.2";
const B: &str = "10.0.0.3";
const C: &str = "10.0.0.4";

fn ip(address: &str) -> IpAddr {
    address.parse().unwrap()
}

/// What one spawned session has been told.
struct Spy {
    /// Direct `start()` calls.
    started: Arc<AtomicUsize>,
    commands: mpsc::Receiver<SessionCommand>,
    /// `SessionCommand::Start`s received so far.
    start_commands: usize,
}

impl Spy {
    /// Starts of either kind.
    fn starts(&mut self) -> usize {
        while let Ok(command) = self.commands.try_recv() {
            self.start_commands += usize::from(matches!(command, SessionCommand::Start));
        }
        self.started.load(Ordering::SeqCst) + self.start_commands
    }
}

struct Recording {
    started: Arc<AtomicUsize>,
    commands: mpsc::Sender<SessionCommand>,
}

impl SessionHandle for Recording {
    async fn start(&self) {
        self.started.fetch_add(1, Ordering::SeqCst);
    }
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

type Spies = Arc<Mutex<HashMap<IpAddr, Spy>>>;

fn spawner(spies: &Spies) -> impl Fn(SessionConfig) -> Recording + Clone + Send + Sync + 'static {
    let spies = Arc::clone(spies);
    move |cfg: SessionConfig| {
        let started = Arc::new(AtomicUsize::new(0));
        let (commands, received) = mpsc::channel(8);
        spies.lock().unwrap().insert(
            cfg.peer_addr.ip(),
            Spy {
                started: Arc::clone(&started),
                commands: received,
                start_commands: 0,
            },
        );
        Recording { started, commands }
    }
}

fn peer(address: &str) -> config::PeerConfig {
    toml::from_str(&format!("address = \"{address}\"\nremote_as = 65002")).unwrap()
}

fn daemon_config(replay_timeout: u16, peers: &[&str]) -> config::Config {
    let daemon: config::DaemonConfig = toml::from_str(&format!(
        "local_as = 65001\nbgp_id = \"10.0.0.1\"\nreplay_timeout = {replay_timeout}"
    ))
    .unwrap();
    config::Config {
        daemon,
        peers: peers.iter().map(|a| peer(a)).collect(),
        sidecar_path: None,
        restored: Default::default(),
        planned_restart_record: None,
        previous_stop: Default::default(),
        originated_store: Default::default(),
        restart_marker: None,
        restart_detection: Default::default(),
    }
}

/// The startup wiring and the command processor over recording sessions.
struct Daemon {
    state: Arc<RwLock<DaemonState>>,
    commands: mpsc::Sender<DaemonCommand>,
    spies: Spies,
    // Held so that the forwarding tasks keep running.
    _events: mpsc::Receiver<(IpAddr, SessionEvent)>,
}

impl Daemon {
    async fn start(replay_timeout: u16, peers: &[&str]) -> Self {
        let spies = Spies::default();
        let spawn_fn = spawner(&spies);
        let cfg = daemon_config(replay_timeout, peers);
        let (state, events, event_tx, stop_senders, incoming_senders, keys) =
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
                local_as: 65001,
                local_bgp_id: "10.0.0.1".parse().unwrap(),
                hold_time: 90,
                graceful_restart_time: 0,
                first_open_restart: crate::daemon::gr_local::RestartState::NotRestarted,
                first_open_forwarding: crate::daemon::gr_local::ForwardingState::NotPreserved
                    .into(),
                confederation_id: None,
                md5_enforcement: cfg.daemon.tcp_md5_enforcement.into(),
            },
            None,
        ));
        Self {
            state,
            commands,
            spies,
            _events: events,
        }
    }

    async fn send(&self, command: DaemonCommand) {
        self.commands.send(command).await.ok().unwrap();
    }

    /// Sends `CompleteReplay` and waits for the answer, by which time every
    /// earlier command has been applied.
    async fn complete_replay(&self) -> ReplayOutcome {
        let (reply, outcome) = oneshot::channel();
        self.send(DaemonCommand::CompleteReplay(reply)).await;
        outcome.await.unwrap()
    }

    fn starts(&self, address: &str) -> usize {
        self.spies
            .lock()
            .unwrap()
            .get_mut(&ip(address))
            .expect("no session was spawned for the peer")
            .starts()
    }
}

#[tokio::test(start_paused = true)]
async fn held_sessions_are_not_started_until_the_replay_is_complete() {
    let daemon = Daemon::start(60, &[A, B]).await;
    tokio::time::sleep(Duration::from_secs(59)).await;
    assert_eq!((daemon.starts(A), daemon.starts(B)), (0, 0));

    assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
    assert_eq!((daemon.starts(A), daemon.starts(B)), (1, 1));

    // Repeating the call, or reaching the timeout, starts nothing again.
    assert_eq!(
        daemon.complete_replay().await,
        ReplayOutcome::AlreadyReleased
    );
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!((daemon.starts(A), daemon.starts(B)), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn with_no_replay_timeout_sessions_start_at_once() {
    let daemon = Daemon::start(0, &[A]).await;
    assert_eq!(daemon.starts(A), 1, "started by build_daemon, as before");

    assert_eq!(daemon.complete_replay().await, ReplayOutcome::NotEnabled);
    daemon.send(DaemonCommand::add_peer(peer(B))).await;
    daemon.complete_replay().await;
    assert_eq!((daemon.starts(A), daemon.starts(B)), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn the_timeout_starts_the_sessions_and_a_later_call_hears_so() {
    let daemon = Daemon::start(30, &[A]).await;
    tokio::time::sleep(Duration::from_secs(29)).await;
    assert_eq!(daemon.starts(A), 0);

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(daemon.starts(A), 1);
    assert_eq!(daemon.complete_replay().await, ReplayOutcome::TimedOut);
    assert_eq!(daemon.starts(A), 1);
}

/// A management server that failed to bind, or has died, must not leave the
/// sessions held for good.
#[tokio::test(start_paused = true)]
async fn the_timeout_still_runs_with_the_management_server_gone() {
    let mut daemon = Daemon::start(30, &[A]).await;
    daemon.commands = mpsc::channel(1).0;
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(daemon.starts(A), 1);
}

/// The daemon has no administrative-stop operation other than `RemovePeer`.
/// A maximum-prefix hold needs an established session, so none can exist while
/// sessions are held; it is set here by hand.
#[tokio::test(start_paused = true)]
async fn removed_and_held_down_peers_are_not_started() {
    let daemon = Daemon::start(60, &[A, B, C]).await;
    daemon.send(DaemonCommand::RemovePeer(ip(A))).await;
    daemon.state.write().await.max_prefix_latched.insert(ip(B));

    assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);

    assert_eq!(
        (daemon.starts(A), daemon.starts(B), daemon.starts(C)),
        (0, 0, 1)
    );
}

#[tokio::test(start_paused = true)]
async fn a_peer_added_while_holding_is_started_with_the_rest() {
    let daemon = Daemon::start(60, &[]).await;
    daemon.send(DaemonCommand::add_peer(peer(A))).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(daemon.starts(A), 0);

    assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
    assert_eq!(daemon.starts(A), 1);

    daemon.send(DaemonCommand::add_peer(peer(B))).await;
    daemon.complete_replay().await;
    assert_eq!(daemon.starts(B), 1, "after the release, started at once");
}

/// RFC 4724 §4.1's Selection_Deferral_Timer bounds the wait for End-of-RIB
/// from peers, so it does not run while there are no sessions.
#[tokio::test(start_paused = true)]
async fn the_selection_deferral_timer_starts_with_the_sessions() {
    let daemon = Daemon::start(60, &[A]).await;
    daemon.state.write().await.selection_deferral = SelectionDeferral::held(10);
    assert_eq!(
        daemon
            .state
            .read()
            .await
            .selection_deferral
            .pending_deadline(),
        None
    );

    let before = std::time::Instant::now();
    daemon.complete_replay().await;

    let s = daemon.state.read().await;
    assert!(s.selection_deferral.v4_deferred() && s.selection_deferral.v6_deferred());
    let deadline = s.selection_deferral.pending_deadline().unwrap();
    assert!(deadline >= before + Duration::from_secs(10));
}

/// ADR-062: the timeout starts the sessions, but End-of-RIB waits for
/// `CompleteReplay`, however long that takes: a day later it still waits,
/// and the wait is visible to health reporting. The call then ends it.
#[tokio::test(start_paused = true)]
async fn end_of_rib_waits_for_complete_replay_past_the_timeout() {
    let daemon = Daemon::start(30, &[A]).await;
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(daemon.starts(A), 1, "the timeout started the session");
    let timed_out = daemon.state.read().await.replay_timed_out.subscribe();
    {
        let s = daemon.state.read().await;
        assert!(s.startup_gate.withholds_end_of_rib());
        assert!(timed_out.borrow().is_some(), "reported to health");
    }

    tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
    let withheld = |s: &DaemonState| s.startup_gate.withholds_end_of_rib();
    assert!(
        withheld(&*daemon.state.read().await),
        "no timer lets End-of-RIB go"
    );

    assert_eq!(daemon.complete_replay().await, ReplayOutcome::TimedOut);
    assert!(!withheld(&*daemon.state.read().await));
    assert!(timed_out.borrow().is_none(), "no longer reported");
    assert_eq!(daemon.starts(A), 1, "nothing started again");
}

/// Until `CompleteReplay`, End-of-RIB waits whether the controller or the
/// timeout starts the sessions; after it, it waits for nothing.
#[tokio::test(start_paused = true)]
async fn a_replay_completed_in_time_withholds_nothing_after() {
    let daemon = Daemon::start(30, &[A]).await;
    let withheld = |s: &DaemonState| s.startup_gate.withholds_end_of_rib();
    assert!(withheld(&*daemon.state.read().await), "while holding");
    assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
    let s = daemon.state.read().await;
    assert!(!withheld(&s));
    assert!(s.replay_timed_out.borrow().is_none());
}

/// `CompleteReplay` drops the previous process's records from the
/// originated-route store even when its caller has gone away before the
/// answer: the daemon, not the request, owns that step (ADR-073; Codex
/// review of #481).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_replay_drops_the_stale_store_records_with_the_caller_gone() {
    use crate::originated_store::{Changes, Key, OriginatedStore};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let quiet = || -> crate::originated_store::OnFailure { Arc::new(|_| {}) };
    // A previous process's store, read back by this one: stale.
    let (previous, _) = OriginatedStore::open(&path, quiet());
    let mut changes = Changes::default();
    changes.originate(Key::v4("192.0.2.0/24".parse().unwrap()), b"");
    previous.unwrap().journal().await.persist(changes).await;
    let (store, _) = OriginatedStore::open(&path, quiet());
    let store = store.unwrap();
    assert_eq!(store.holds_stale().await, Some(true));

    let daemon = Daemon::start(60, &[A]).await;
    daemon.state.write().await.originated_store = Some(store.clone());
    let (reply, answer) = oneshot::channel();
    drop(answer);
    daemon.send(DaemonCommand::CompleteReplay(reply)).await;

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while store.holds_stale().await != Some(false) {
        assert!(
            std::time::Instant::now() < deadline,
            "the stale records outlived a CompleteReplay whose caller went away"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Codex review of #504: `RemovePeer` for the last peer that kept the
/// originated-route store unconfirmed confirms it at once, without waiting
/// for the removed session's `Retired` (the recording session here never
/// sends one) or for another session (#501).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_peer_of_the_last_peer_not_told_confirms_the_store() {
    use crate::originated_store::OriginatedStore;
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = OriginatedStore::open(&dir.path().join("store"), Arc::new(|_| {}));
    let store = store.unwrap();
    let daemon = Daemon::start(0, &[A, B]).await;
    {
        let mut s = daemon.state.write().await;
        s.originated_store = Some(store.clone());
        s.store_awaits_confirmation = true;
        s.on_established(
            ip(A),
            "10.0.2.1".parse().unwrap(),
            ironbgp_types::PeerType::External,
            65002,
            90,
            &[],
            None,
        );
        assert!(s.store_awaits_confirmation, "B not yet told");
    }
    daemon.send(DaemonCommand::RemovePeer(ip(B))).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while store.is_confirmed().await != Some(true) {
        assert!(
            std::time::Instant::now() < deadline,
            "RemovePeer of the last peer not told left the store unconfirmed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// ADR-080, issue #623: an `AddPeer` that is skipped, for a peer that exists or
/// is being removed, is logged with the state lock released.
#[tokio::test(start_paused = true)]
async fn a_skipped_add_is_logged_with_the_lock_released() {
    let daemon = Daemon::start(60, &[A]).await;
    let (states, _guard) = crate::log_capture::capture_lock_state(&daemon.state);
    daemon.send(DaemonCommand::add_peer(peer(A))).await;
    daemon.complete_replay().await;
    states.assert_released("AddPeer: peer already configured");
    daemon.state.write().await.pending_removal.insert(ip(A));
    daemon.send(DaemonCommand::add_peer(peer(A))).await;
    daemon.complete_replay().await;
    states.assert_released("AddPeer: peer teardown is in progress");
}

/// ADR-080, issue #623: the lines about the replay hold, its timeout and its
/// end are logged with the state lock released.
#[tokio::test(start_paused = true)]
async fn the_replay_lines_are_logged_with_the_lock_released() {
    let daemon = Daemon::start(30, &[A]).await;
    let (states, _guard) = crate::log_capture::capture_lock_state(&daemon.state);
    tokio::time::sleep(Duration::from_secs(31)).await;
    states.assert_released("replay timeout passed without CompleteReplay");
    assert_eq!(daemon.complete_replay().await, ReplayOutcome::TimedOut);
    states.assert_released("replay complete after the replay timeout");

    let daemon = Daemon::start(30, &[A]).await;
    let (states, _guard) = crate::log_capture::capture_lock_state(&daemon.state);
    super::replay::begin_holding(&daemon.state).await;
    states.assert_released("holding BGP sessions");
    assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
    states.assert_released("replay complete: starting BGP sessions");
}
