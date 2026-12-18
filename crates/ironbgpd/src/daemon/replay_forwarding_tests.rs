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
// - `Mutant::RestartOnlyWhenConfigured` (R from `restarting` alone, before
//   #531), `Mutant::RestartWithoutMarker` (R on a first start) and
//   `Mutant::RestartWhenDetectionUnavailable` (R when the marker could not be
//   used): `negative_control_restart_*`.
//
// The Restart State (R) bit of the same first OPENs (#531): RFC 4724 §4.1,
// "To re-establish the session with its peer, the Restarting Speaker MUST set
// the "Restart State" bit"; §4.2, it "MUST NOT be set unless the Receiving
// Speaker has restarted". R comes from the restart marker (ADR-027's
// amendment), however the replay hold ends.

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
use crate::restart_marker::Detection;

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

/// The R bit of a capability set; `None` without Graceful Restart.
fn restart_bit(caps: &[Capability]) -> Option<bool> {
    caps.iter().find_map(|c| match c {
        Capability::GracefulRestart { restart_flags, .. } => Some(restart_flags & 0x08 != 0),
        _ => None,
    })
}

/// What one spawned session has been given, in order.
struct Told {
    /// The capabilities it was spawned with, then each set it was given.
    capabilities: Vec<Vec<Capability>>,
    /// The capabilities in force at its first start, if it has started.
    first_open: Option<Vec<Capability>>,
    /// What it has been sent and not yet recorded.
    received: mpsc::Receiver<SessionCommand>,
}

impl Told {
    /// Records what has been sent so far, in order, as a session task would
    /// act on it. Synchronous: nothing sent before the call is missed.
    fn take_sent(&mut self) {
        while let Ok(command) = self.received.try_recv() {
            match command {
                SessionCommand::SetCapabilities(caps) => self.capabilities.push(caps),
                SessionCommand::Start => self.started(),
                _ => {}
            }
        }
    }

    fn started(&mut self) {
        if self.first_open.is_none() {
            self.first_open = self.capabilities.last().cloned();
        }
    }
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
        told.take_sent();
        told.started();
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

/// Spawns a session whose commands the test records when it looks
/// ([`Told::take_sent`]).
fn spawner(
    sessions: &Sessions,
) -> impl Fn(SessionConfig) -> Recording + Clone + Send + Sync + use<> {
    let sessions = Arc::clone(sessions);
    move |cfg: SessionConfig| {
        let peer = cfg.peer_addr.ip();
        let (commands, received) = mpsc::channel(8);
        sessions.lock().unwrap().insert(
            peer,
            Told {
                capabilities: vec![cfg.capabilities.clone()],
                first_open: None,
                received,
            },
        );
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
        restart_marker: None,
        restart_detection: Default::default(),
    }
}

/// The startup wiring and the command processor, as `run_with` sets them up,
/// over recording sessions.
struct Daemon {
    state: Arc<RwLock<DaemonState>>,
    commands: mpsc::Sender<DaemonCommand>,
    sessions: Sessions,
    /// Each session's command sender, as the daemon's start paths use them.
    stop_senders: Arc<super::event_loop::StopSenders>,
    _events: mpsc::Receiver<(IpAddr, SessionEvent)>,
}

impl Daemon {
    async fn start(mode: &str, replay_timeout: u16, peers: &[&str]) -> Self {
        Self::start_detected(mode, replay_timeout, peers, Detection::NotChecked).await
    }

    /// [`Daemon::start`], with what the restart marker said at startup.
    async fn start_detected(
        mode: &str,
        replay_timeout: u16,
        peers: &[&str],
        detection: Detection,
    ) -> Self {
        let sessions = Sessions::default();
        let spawn_fn = spawner(&sessions);
        let mut cfg = daemon_config(mode, replay_timeout, peers);
        cfg.restart_detection = detection;
        let (state, events, event_tx, stop_senders, incoming_senders, keys) =
            build_daemon(&cfg, spawn_fn.clone()).await;
        let (commands, command_rx) = mpsc::channel(8);
        tokio::spawn(run_command_processor(
            command_rx,
            Arc::clone(&state),
            Arc::clone(&stop_senders),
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
                first_open_restart: SpawnConfig::first_open_restart(&cfg),
                first_open_forwarding: SpawnConfig::first_open_forwarding(&cfg),
                confederation_id: None,
                md5_enforcement: cfg.daemon.tcp_md5_enforcement.into(),
            },
            None,
        ));
        Self {
            state,
            commands,
            sessions,
            stop_senders,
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
        // Answered after `start_with` has queued every command it sends.
        outcome.await.unwrap()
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
        self.wait_for(
            &format!("AddPeer {address} to spawn a session"),
            |sessions| sessions.contains_key(&ip(address)),
        )
        .await;
    }

    /// The F bits of `address`'s first OPEN: `None` if it has not started.
    fn first_open(&self, address: &str) -> Option<Vec<bool>> {
        let mut sessions = self.sessions.lock().unwrap();
        let told = sessions
            .get_mut(&ip(address))
            .expect("no session was spawned for the peer");
        told.take_sent();
        told.first_open.as_deref().map(forwarding_bits)
    }

    /// The R bit of `address`'s first OPEN: `None` if it has not started.
    fn first_open_restart(&self, address: &str) -> Option<bool> {
        let mut sessions = self.sessions.lock().unwrap();
        let told = sessions
            .get_mut(&ip(address))
            .expect("no session was spawned for the peer");
        told.take_sent();
        told.first_open.as_deref().and_then(restart_bit)
    }

    /// The F bits of `address`'s first OPEN, once it has started: for a start
    /// another task makes (the timeout, `AddPeer`), which the test waits to
    /// observe.
    async fn started(&self, address: &str) -> Vec<bool> {
        self.wait_for(&format!("{address} to start"), |sessions| {
            sessions.get_mut(&ip(address)).is_some_and(|told| {
                told.take_sent();
                told.first_open.is_some()
            })
        })
        .await;
        self.first_open(address).unwrap()
    }

    /// Lets the daemon's tasks run until `seen` holds: an observation, not a
    /// count of yields (TESTING_LESSONS.md, entry 7). Time is paused, so the
    /// only way it does not come is that the daemon never does it.
    async fn wait_for(&self, what: &str, mut seen: impl FnMut(&mut HashMap<IpAddr, Told>) -> bool) {
        for _ in 0..100_000 {
            if seen(&mut self.sessions.lock().unwrap()) {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("waited for {what}, and it never came");
    }

    async fn withholds_end_of_rib(&self) -> bool {
        self.state.read().await.startup_gate.withholds_end_of_rib()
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
    assert_eq!(daemon.first_open(A), None, "held");

    assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
    assert_eq!(
        daemon.first_open(A).as_deref(),
        CLAIMED,
        "F after CompleteReplay before the sessions"
    );
    assert!(!daemon.withholds_end_of_rib().await);

    daemon.add_peer(B).await;
    assert_eq!(daemon.started(B).await, [true, true], "added after");
}

#[tokio::test(start_paused = true)]
async fn with_the_setting_complete_replay_before_the_sessions_sets_f() {
    the_replay_before_the_sessions_claims_preserved_forwarding().await;
}

#[tokio::test(start_paused = true)]
async fn negative_control_the_replay_mode_claim_not_given() {
    let _mutant = activate(Mutant::ReplayClaimNotGiven);
    fails_at(
        the_replay_before_the_sessions_claims_preserved_forwarding(),
        "F after CompleteReplay before the sessions",
    )
    .await;
}

/// Runs `check` with the active mutant and requires it to fail at the
/// assertion whose message contains `expected`, not anywhere else. The mutant
/// is thread-local: the test runtime is current-thread, so the spawned task
/// runs on this thread (TESTING_LESSONS.md, entry 22).
async fn fails_at(check: impl Future<Output = ()> + Send + 'static, expected: &str) {
    let failed = tokio::spawn(check)
        .await
        .expect_err("the check passed with the mutant on");
    let panic = failed.into_panic();
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        message.contains(expected),
        "failed at another assertion: {message}"
    );
}

/// #569: "A release by timeout gives F = 0". The timeout starts the sessions
/// (ADR-062 decision 2) with F = 0, and End-of-RIB stays withheld until
/// `CompleteReplay` (decision 1). A late `CompleteReplay` lets End-of-RIB go
/// but does not make a later first OPEN claim anything: the sessions started
/// before the replay was complete.
async fn a_release_by_the_timeout_claims_nothing() {
    let daemon = Daemon::start("\"replay\"", 30, &[A]).await;
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(daemon.started(A).await, [false, false]);
    assert!(
        daemon.withholds_end_of_rib().await,
        "ADR-062: End-of-RIB waits for CompleteReplay, not the timeout"
    );
    // A day on, still withheld.
    tokio::time::sleep(Duration::from_secs(86_400)).await;
    assert!(daemon.withholds_end_of_rib().await);

    daemon.add_peer(B).await;
    assert_eq!(
        daemon.started(B).await,
        [false, false],
        "added after the timeout"
    );
    assert!(daemon.withholds_end_of_rib().await, "AddPeer's call only");

    assert_eq!(daemon.complete_replay().await, ReplayOutcome::TimedOut);
    assert!(!daemon.withholds_end_of_rib().await, "the late call");
    // The sessions spawned before were never given another set.
    for p in [A, B] {
        let mut sessions = daemon.sessions.lock().unwrap();
        let told = sessions.get_mut(&ip(p)).unwrap();
        told.take_sent();
        assert_eq!(told.capabilities.len(), 1, "{p}");
    }
}

#[tokio::test(start_paused = true)]
async fn with_the_setting_a_release_by_the_timeout_clears_f_and_withholds_end_of_rib() {
    a_release_by_the_timeout_claims_nothing().await;
}

#[tokio::test(start_paused = true)]
async fn negative_control_the_timeout_releasing_end_of_rib() {
    let _mutant = activate(Mutant::EndOfRibAtTimeout);
    fails_at(
        a_release_by_the_timeout_claims_nothing(),
        "ADR-062: End-of-RIB waits for CompleteReplay, not the timeout",
    )
    .await;
}

/// Without the setting, or in `"store"` mode with no store read, the same
/// `CompleteReplay` before the sessions claims nothing, and the sessions are
/// given nothing but `Start`, as before #569.
async fn without_the_replay_mode_the_replay_claims_nothing() {
    for mode in ["false", "\"store\""] {
        let daemon = Daemon::start(mode, 60, &[A]).await;
        assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
        assert_eq!(
            daemon.first_open(A).as_deref(),
            NOT_CLAIMED,
            "{mode}: no claim without the replay mode"
        );
        daemon.add_peer(B).await;
        assert_eq!(daemon.started(B).await, [false, false], "{mode}");
        let mut sessions = daemon.sessions.lock().unwrap();
        let told = sessions.get_mut(&ip(A)).unwrap();
        told.take_sent();
        assert_eq!(told.capabilities.len(), 1, "{mode}");
    }
}

#[tokio::test(start_paused = true)]
async fn without_the_setting_complete_replay_before_the_sessions_claims_nothing() {
    without_the_replay_mode_the_replay_claims_nothing().await;
}

#[tokio::test(start_paused = true)]
async fn negative_control_a_claim_without_the_setting() {
    let _mutant = activate(Mutant::ClaimWithoutSetting);
    fails_at(
        without_the_replay_mode_the_replay_claims_nothing(),
        "false: no claim without the replay mode",
    )
    .await;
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
    assert_eq!(daemon.first_open(A), None, "still held");
    tokio::time::sleep(Duration::from_secs(21)).await;
    assert_eq!(daemon.started(A).await, [false, false]);
    assert!(daemon.withholds_end_of_rib().await);

    daemon.commands = commands;
    assert_eq!(daemon.complete_replay().await, ReplayOutcome::TimedOut);
    assert!(!daemon.withholds_end_of_rib().await);
}

/// The start paths other than `CompleteReplay`'s own, which run beside it:
/// `run_with`'s `start_initial` (the management server is up before it), and
/// a `StartPeer` request.
#[derive(Debug, Clone, Copy)]
enum OtherStart {
    Initial,
    StartPeer,
}

/// Codex review of #572: `CompleteReplay` opens the gate under the state lock.
/// Once the lock goes, any other start path sees the gate open and may queue
/// `Start`. If the released sessions' first-OPEN capabilities were not
/// queued by then, the session starts with the F = 0 it was spawned with,
/// and a set given after its OPEN has left is refused. Here the other path
/// runs at exactly that point (a pause the test arms in `CompleteReplay`,
/// after the lock and before the sessions are started), and the first OPEN
/// must still claim preserved forwarding.
async fn another_start_right_after_the_release_still_claims(other: OtherStart) {
    let daemon = Daemon::start("\"replay\"", 60, &[A]).await;
    let (reached_tx, reached) = oneshot::channel();
    let (resume, resume_rx) = oneshot::channel();
    super::replay::hooks::pause_after_release(reached_tx, resume_rx);

    let (reply, outcome) = oneshot::channel();
    daemon
        .commands
        .send(DaemonCommand::CompleteReplay(reply))
        .await
        .ok()
        .unwrap();
    reached
        .await
        .expect("CompleteReplay never released the gate");

    match other {
        OtherStart::Initial => {
            super::replay::start_initial(&daemon.state, &daemon.stop_senders).await;
        }
        OtherStart::StartPeer => {
            let session = daemon.stop_senders.lock().unwrap().get(&ip(A)).cloned();
            assert_eq!(
                daemon
                    .state
                    .write()
                    .await
                    .start_peer(ip(A), session.as_ref()),
                Ok(()),
                "the gate is open"
            );
        }
    }
    resume.send(()).unwrap();
    assert_eq!(outcome.await.unwrap(), ReplayOutcome::Released);
    assert_eq!(
        daemon.first_open(A).as_deref(),
        CLAIMED,
        "{other:?} after the release: F of the first OPEN"
    );
}

#[tokio::test(start_paused = true)]
async fn start_initial_right_after_the_release_still_sends_f() {
    another_start_right_after_the_release_still_claims(OtherStart::Initial).await;
}

#[tokio::test(start_paused = true)]
async fn start_peer_right_after_the_release_still_sends_f() {
    another_start_right_after_the_release_still_claims(OtherStart::StartPeer).await;
}

#[tokio::test(start_paused = true)]
async fn negative_control_capabilities_queued_after_the_release() {
    let _mutant = activate(Mutant::CapabilitiesQueuedAfterRelease);
    for other in [OtherStart::Initial, OtherStart::StartPeer] {
        fails_at(
            another_start_right_after_the_release_still_claims(other),
            "after the release: F of the first OPEN",
        )
        .await;
    }
}

/// #531, the owner's contract (ADR-027's amendment): R comes from the restart
/// marker, and F apart from it. With `forwarding_state_after_crash =
/// "replay"` and `restarting = false` (the pilot's settings):
///
/// - a marker found (a previous instance ran): every first OPEN sets R,
///   whether `CompleteReplay` or the timeout released the hold, a peer added
///   later included. RFC 4724 §4.1: the Restarting Speaker "MUST set the
///   "Restart State" bit"; the timeout's F = 0 leaves R set;
/// - no marker (a first start), or detection unavailable: R is clear
///   (§4.2, "MUST NOT be set unless the Receiving Speaker has restarted"; the
///   second as a fallback), and F is what the replay makes it.
async fn the_restart_bit_follows_the_marker_not_the_replay() {
    let daemon = Daemon::start_detected("\"replay\"", 60, &[A], Detection::Restarted).await;
    assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
    assert_eq!(daemon.first_open(A).as_deref(), CLAIMED);
    assert_eq!(
        daemon.first_open_restart(A),
        Some(true),
        "marker, CompleteReplay: R"
    );
    daemon.add_peer(B).await;
    daemon.started(B).await;
    assert_eq!(daemon.first_open_restart(B), Some(true), "added after: R");

    let daemon = Daemon::start_detected("\"replay\"", 30, &[A], Detection::Restarted).await;
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(daemon.started(A).await, [false, false]);
    assert_eq!(
        daemon.first_open_restart(A),
        Some(true),
        "marker, the timeout: R with F = 0"
    );

    for detection in [Detection::FirstStart, Detection::Unavailable] {
        let daemon = Daemon::start_detected("\"replay\"", 60, &[A], detection).await;
        assert_eq!(daemon.complete_replay().await, ReplayOutcome::Released);
        assert_eq!(daemon.first_open(A).as_deref(), CLAIMED, "{detection:?}: F");
        assert_eq!(
            daemon.first_open_restart(A),
            Some(false),
            "{detection:?}: no R"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn r_follows_the_restart_marker() {
    the_restart_bit_follows_the_marker_not_the_replay().await;
}

#[tokio::test(start_paused = true)]
async fn negative_control_restart_only_when_configured() {
    let _mutant = activate(Mutant::RestartOnlyWhenConfigured);
    fails_at(
        the_restart_bit_follows_the_marker_not_the_replay(),
        "marker, CompleteReplay: R",
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn negative_control_restart_without_marker() {
    let _mutant = activate(Mutant::RestartWithoutMarker);
    fails_at(
        the_restart_bit_follows_the_marker_not_the_replay(),
        "FirstStart: no R",
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn negative_control_restart_when_detection_unavailable() {
    let _mutant = activate(Mutant::RestartWhenDetectionUnavailable);
    fails_at(
        the_restart_bit_follows_the_marker_not_the_replay(),
        "Unavailable: no R",
    )
    .await;
}

/// The log says that the timeout costs the peers' retained routes when the
/// replay would have kept them, and only then.
#[tokio::test(start_paused = true)]
async fn the_timeout_says_it_clears_the_forwarding_state_only_with_the_setting() {
    for (mode, expected) in [("\"replay\"", 1), ("false", 0)] {
        let (captured, _guard) = crate::log_capture::capture_all();
        let daemon = Daemon::start(mode, 30, &[A]).await;
        tokio::time::sleep(Duration::from_secs(31)).await;
        daemon.started(A).await;
        let said = captured
            .lines()
            .iter()
            .filter(|line| {
                line.message
                    .contains("first OPENs clear the Forwarding State bit")
            })
            .count();
        assert_eq!(said, expected, "forwarding_state_after_crash = {mode}");
    }
}
