// daemon/replay_forwarding_tests.rs — The Forwarding State bit of each
// session's first OPEN with `forwarding_state_after_crash = "replay"`
// (ADR-073's amendment, option 2, #569), as the sessions are told it: the
// capabilities each is spawned with, and any it is given before it starts.
//
// What a peer reads from the OPEN is checked against the binary in
// `tests/forwarding_state_after_crash_replay.rs`. The expectations come from
// the RFC and the ADRs, not from the code:
//
// - RFC 4724 §4.1: "Unless allowed via configuration, the "Forwarding State"
//   bit for an address family in the capability can be set only if the
//   forwarding state has indeed been preserved for that address family during
//   the restart." The setting is the configuration.
// - ADR-073's amendment, option 2: the claim's basis is that the whole
//   replayed set precedes End-of-RIB, and End-of-RIB never goes without
//   `CompleteReplay` (ADR-062). Issue #569: "F = 1 after a crash only with the
//   setting, and with a replay before any session"; "A release by timeout
//   gives F = 0".
// - ADR-062 decision 1: with `replay_timeout > 0` End-of-RIB is withheld
//   "from the start of the process until `CompleteReplay`, however long that
//   takes"; decision 2: the timeout "starts the sessions and nothing else".
//
// Negative controls, each run and failing as stated:
// - `Mutant::ReplayClaimNotGiven` (the released sessions keep what they were
//   spawned with): `negative_control_*_claim_not_given`.
// - `Mutant::ClaimWithoutSetting` (the replay sets F whatever the setting):
//   `negative_control_*_claim_without_setting`.
// - `Mutant::EndOfRibAtTimeout` (the timeout lets End-of-RIB go):
//   `negative_control_*_end_of_rib_at_timeout`.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use ironbgp_session::{
    message::{Capability, RouteRefreshMessage},
    transport::{SessionCommand, SessionConfig, SessionEvent, SessionHandle},
};
use tokio::sync::{RwLock, mpsc, oneshot};

use super::{
    DaemonCommand, DaemonState, SpawnConfig, build_daemon,
    mutants::{Mutant, activate},
    run_command_processor,
    startup_gate::ReplayOutcome,
};
use crate::config;

const A: &str = "192.0.2.2";
const B: &str = "192.0.2.3";

fn ip(address: &str) -> IpAddr {
    address.parse().unwrap()
}

/// The F bit of each family a capability set lists, in order; empty without
/// Graceful Restart families.
fn forwarding_bits(caps: &[Capability]) -> Vec<bool> {
    caps.iter()
        .find_map(|c| match c {
            Capability::GracefulRestart { families, .. } => {
                Some(families.iter().map(|f| f.forwarding_preserved).collect())
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// What one spawned session has been given, in order.
#[derive(Default)]
struct Told {
    /// The capabilities it was spawned with, then each set it was given.
    capabilities: Vec<Vec<Capability>>,
    /// The capabilities in force at its first start, if it has started.
    first_open: Option<Vec<Capability>>,
}

type Sessions = Arc<Mutex<HashMap<IpAddr, Told>>>;

struct Recording {
    peer: IpAddr,
    sessions: Sessions,
    commands: mpsc::Sender<SessionCommand>,
}

impl SessionHandle for Recording {
    async fn start(&self) {
        let mut sessions = self.sessions.lock().unwrap();
        let told = sessions.get_mut(&self.peer).unwrap();
        if told.first_open.is_none() {
            told.first_open = told.capabilities.last().cloned();
        }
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

/// Spawns a session that records, as a session task would act on them in
/// order, the commands it is sent.
fn spawner(
    sessions: &Sessions,
) -> impl Fn(SessionConfig) -> Recording + Clone + Send + Sync + use<> {
    let sessions = Arc::clone(sessions);
    move |cfg: SessionConfig| {
        let peer = cfg.peer_addr.ip();
        sessions.lock().unwrap().insert(
            peer,
            Told {
                capabilities: vec![cfg.capabilities.clone()],
                first_open: None,
            },
        );
        let (commands, mut received) = mpsc::channel(8);
        let record = Arc::clone(&sessions);
        tokio::spawn(async move {
            while let Some(command) = received.recv().await {
                let mut sessions = record.lock().unwrap();
                let told = sessions.get_mut(&peer).unwrap();
                match command {
                    SessionCommand::SetCapabilities(caps) => told.capabilities.push(caps),
                    SessionCommand::Start if told.first_open.is_none() => {
                        told.first_open = told.capabilities.last().cloned();
                    }
                    _ => {}
                }
            }
        });
        Recording {
            peer,
            sessions: Arc::clone(&sessions),
            commands,
        }
    }
}

fn peer(address: &str) -> config::PeerConfig {
    toml::from_str(&format!("address = \"{address}\"\nremote_as = 64496")).unwrap()
}

/// Every condition validation asks of the setting, with `mode` as the
/// setting's value.
fn daemon_config(mode: &str, replay_timeout: u16, peers: &[&str]) -> config::Config {
    let daemon: config::DaemonConfig = toml::from_str(&format!(
        "local_as = 64511\nbgp_id = \"192.0.2.1\"\ngraceful_restart_time = 300\n\
         replay_timeout = {replay_timeout}\nfib_install = false\nshutdown_mode = \"retain\"\n\
         forwarding_state_after_crash = {mode}"
    ))
    .unwrap();
    config::Config {
        daemon,
        peers: peers.iter().map(|a| peer(a)).collect(),
        sidecar_path: None,
        restored: Default::default(),
        planned_restart_record: None,
        // A crash: no planned-restart record.
        previous_stop: Default::default(),
        // No store read (and none kept: `"replay"` keeps none).
        originated_store: Default::default(),
    }
}

/// The startup wiring and the command processor, as `run_with` sets them up,
/// over recording sessions.
struct Daemon {
    state: Arc<RwLock<DaemonState>>,
    commands: mpsc::Sender<DaemonCommand>,
    sessions: Sessions,
    _events: mpsc::Receiver<(IpAddr, SessionEvent)>,
}

impl Daemon {
    async fn start(mode: &str, replay_timeout: u16, peers: &[&str]) -> Self {
        let sessions = Sessions::default();
        let spawn_fn = spawner(&sessions);
        let cfg = daemon_config(mode, replay_timeout, peers);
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
                local_as: cfg.daemon.local_as,
                local_bgp_id: cfg.daemon.bgp_id,
                hold_time: 90,
                graceful_restart_time: cfg.daemon.graceful_restart_time,
                configured_restarting: false,
                first_open_forwarding: SpawnConfig::first_open_forwarding(&cfg),
                confederation_id: None,
                startup_instant: std::time::Instant::now(),
                md5_enforcement: cfg.daemon.tcp_md5_enforcement.into(),
            },
            None,
        ));
        Self {
            state,
            commands,
            sessions,
            _events: events,
        }
    }

    async fn complete_replay(&self) -> ReplayOutcome {
        let (reply, outcome) = oneshot::channel();
        self.commands
            .send(DaemonCommand::CompleteReplay(reply))
            .await
            .ok()
            .unwrap();
        let outcome = outcome.await.unwrap();
        settle().await;
        outcome
    }

    /// Adds a peer and waits until its session has been spawned (and, if
    /// nothing holds it, started). Not by a later `CompleteReplay`, which
    /// would itself release End-of-RIB.
    async fn add_peer(&self, address: &str) {
        self.commands
            .send(DaemonCommand::AddPeer(peer(address)))
            .await
            .ok()
            .unwrap();
        for _ in 0..10_000 {
            if self.sessions.lock().unwrap().contains_key(&ip(address)) {
                settle().await;
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("AddPeer {address} spawned no session");
    }

    /// The F bits of `address`'s first OPEN: `None` if it has not started.
    fn first_open(&self, address: &str) -> Option<Vec<bool>> {
        self.sessions
            .lock()
            .unwrap()
            .get(&ip(address))
            .expect("no session was spawned for the peer")
            .first_open
            .as_deref()
            .map(forwarding_bits)
    }

    async fn withholds_end_of_rib(&self) -> bool {
        self.state.read().await.startup_gate.withholds_end_of_rib()
    }
}

/// Lets the recording tasks take what they were sent.
async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

const CLAIMED: Option<&[bool]> = Some(&[true, true]);
const NOT_CLAIMED: Option<&[bool]> = Some(&[false, false]);

/// #569: with the setting, a `CompleteReplay` before the timeout gives every
/// session's first OPEN F = 1 for both families, including a peer added
/// after it. Until then no session has started.
async fn the_replay_before_the_sessions_claims_preserved_forwarding() {
    let daemon = Daemon::start("\"replay\"", 60, &[A]).await;
    tokio::time::sleep(Duration::from_secs(59)).await;
    settle().await;
    assert_eq!(daemon.first_open(A), None, "held");

    assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
    assert_eq!(daemon.first_open(A).as_deref(), CLAIMED);
    assert!(!daemon.withholds_end_of_rib().await);

    daemon.add_peer(B).await;
    assert_eq!(daemon.first_open(B).as_deref(), CLAIMED, "added after");
}

#[tokio::test(start_paused = true)]
async fn with_the_setting_complete_replay_before_the_sessions_sets_f() {
    the_replay_before_the_sessions_claims_preserved_forwarding().await;
}

#[tokio::test(start_paused = true)]
async fn negative_control_the_replay_mode_claim_not_given() {
    let _mutant = activate(Mutant::ReplayClaimNotGiven);
    let outcome = tokio::spawn(the_replay_before_the_sessions_claims_preserved_forwarding());
    // The mutant is thread-local: the test runtime is current-thread, so
    // the spawned task runs on this thread (TESTING_LESSONS.md, entry 22).
    assert!(outcome.await.is_err(), "the check must catch F = 0");
}

/// #569: "A release by timeout gives F = 0". The timeout starts the sessions
/// (ADR-062 decision 2) with F = 0, and End-of-RIB stays withheld until
/// `CompleteReplay` (decision 1). A late `CompleteReplay` lets End-of-RIB go
/// but does not make a later first OPEN claim anything: the sessions started
/// before the replay was complete.
async fn a_release_by_the_timeout_claims_nothing() {
    let daemon = Daemon::start("\"replay\"", 30, &[A]).await;
    tokio::time::sleep(Duration::from_secs(31)).await;
    settle().await;
    assert_eq!(daemon.first_open(A).as_deref(), NOT_CLAIMED);
    assert!(
        daemon.withholds_end_of_rib().await,
        "ADR-062: End-of-RIB waits for CompleteReplay, not the timeout"
    );
    // A day on, still withheld.
    tokio::time::sleep(Duration::from_secs(86_400)).await;
    assert!(daemon.withholds_end_of_rib().await);

    daemon.add_peer(B).await;
    assert_eq!(
        daemon.first_open(B).as_deref(),
        NOT_CLAIMED,
        "added after the timeout"
    );
    assert!(daemon.withholds_end_of_rib().await, "AddPeer's call only");

    assert_eq!(daemon.complete_replay().await, ReplayOutcome::TimedOut);
    assert!(!daemon.withholds_end_of_rib().await, "the late call");
    // The sessions spawned before were never given another set.
    for p in [A, B] {
        let sessions = daemon.sessions.lock().unwrap();
        assert_eq!(sessions[&ip(p)].capabilities.len(), 1, "{p}");
    }
}

#[tokio::test(start_paused = true)]
async fn with_the_setting_a_release_by_the_timeout_clears_f_and_withholds_end_of_rib() {
    a_release_by_the_timeout_claims_nothing().await;
}

#[tokio::test(start_paused = true)]
async fn negative_control_the_timeout_releasing_end_of_rib() {
    let _mutant = activate(Mutant::EndOfRibAtTimeout);
    let outcome = tokio::spawn(a_release_by_the_timeout_claims_nothing());
    assert!(
        outcome.await.is_err(),
        "the check must catch End-of-RIB at the timeout"
    );
}

/// Without the setting, or in `"store"` mode with no store read, the same
/// `CompleteReplay` before the sessions claims nothing, and the sessions are
/// given nothing but `Start`, as before #569.
async fn without_the_replay_mode_the_replay_claims_nothing() {
    for mode in ["false", "\"store\""] {
        let daemon = Daemon::start(mode, 60, &[A]).await;
        assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
        assert_eq!(daemon.first_open(A).as_deref(), NOT_CLAIMED, "{mode}");
        daemon.add_peer(B).await;
        assert_eq!(daemon.first_open(B).as_deref(), NOT_CLAIMED, "{mode}");
        let sessions = daemon.sessions.lock().unwrap();
        assert_eq!(sessions[&ip(A)].capabilities.len(), 1, "{mode}");
    }
}

#[tokio::test(start_paused = true)]
async fn without_the_setting_complete_replay_before_the_sessions_claims_nothing() {
    without_the_replay_mode_the_replay_claims_nothing().await;
}

#[tokio::test(start_paused = true)]
async fn negative_control_a_claim_without_the_setting() {
    let _mutant = activate(Mutant::ClaimWithoutSetting);
    let outcome = tokio::spawn(without_the_replay_mode_the_replay_claims_nothing());
    assert!(
        outcome.await.is_err(),
        "the check must catch F = 1 without the setting"
    );
}

/// A controller that goes away part way through its replay: the gRPC
/// connection's end is not a `CompleteReplay`, so nothing is released until
/// the timeout, which starts the sessions with F = 0, and End-of-RIB is
/// still withheld. A controller that comes back and completes lets it go.
#[tokio::test(start_paused = true)]
async fn a_controller_gone_mid_replay_leaves_f_clear_and_end_of_rib_withheld() {
    let mut daemon = Daemon::start("\"replay\"", 30, &[A]).await;
    // The management server's sender, gone: no command reaches the
    // processor again until a new one is attached.
    let commands = std::mem::replace(&mut daemon.commands, mpsc::channel(1).0);
    tokio::time::sleep(Duration::from_secs(10)).await;
    settle().await;
    assert_eq!(daemon.first_open(A), None, "still held");
    tokio::time::sleep(Duration::from_secs(21)).await;
    settle().await;
    assert_eq!(daemon.first_open(A).as_deref(), NOT_CLAIMED);
    assert!(daemon.withholds_end_of_rib().await);

    daemon.commands = commands;
    assert_eq!(daemon.complete_replay().await, ReplayOutcome::TimedOut);
    assert!(!daemon.withholds_end_of_rib().await);
}
