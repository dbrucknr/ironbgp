//! Acknowledged policy changes are on disk before they are acknowledged, in
//! force from the start after a restart, and not applied when they cannot be
//! saved (<https://github.com/dbrucknr/ironbgp/issues/237>).

use std::sync::Arc;

use ironbgp_session::transport::{SessionCommand, SessionConfig, SessionHandle};

use super::*;
use crate::persistence::{Contents, restore};

const PEER: &str = "10.0.0.2";
const PEER_AS: u32 = 65002;

fn peer() -> IpAddr {
    PEER.parse().unwrap()
}

fn config(peer_lines: &str) -> config::Config {
    toml::from_str(&format!(
        "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\
         [[peers]]\naddress = \"{PEER}\"\nremote_as = {PEER_AS}\n{peer_lines}\n"
    ))
    .unwrap()
}

/// What one daemon process holds, as `main` and `build_daemon` set it up from
/// a config file and the sidecar at `path`.
fn start(mut cfg: config::Config, path: &std::path::Path) -> Arc<RwLock<DaemonState>> {
    let store = DynamicPeerStore::new(path.to_path_buf());
    restore(&mut cfg, store.load().unwrap());
    let senders = cfg
        .peers
        .iter()
        .map(|p| (p.address, mpsc::channel(64).0))
        .collect();
    let mut state = DaemonState::new(
        65001,
        cfg.daemon.bgp_id,
        None,
        None,
        None,
        &cfg.peers,
        senders,
        vec![],
    );
    state.sidecar = Some(store);
    state.peer_persistence =
        crate::persistence::PeerPersistence::with_sidecar(&cfg.peers, &cfg.restored.dynamic_peers);
    state.policy_ledger = cfg.restored.policies.clone();
    Arc::new(RwLock::new(state))
}

/// The default action of each of the peer's four policies:
/// `[import v4, import v6, export v4, export v6]`.
async fn in_force(state: &RwLock<DaemonState>) -> [Action; 4] {
    use ironbgp_policy::{Decision, Policy};
    // A route no term matches gets the policy's default.
    fn default_of<A: ironbgp_types::IpAddress>(policy: &Policy<Route<A>>, nlri: &str) -> Action
    where
        Route<A>: ironbgp_policy::BgpRoute,
        Nlri<A>: std::str::FromStr<Err: std::fmt::Debug>,
    {
        let nlri: Nlri<A> = nlri.parse().unwrap();
        let mut route = RouteBuilder::new(nlri, Origin::Igp, AsPath::new()).build();
        match policy.evaluate(&mut route) {
            Decision::Accept => Action::Accept,
            _ => Action::Reject,
        }
    }
    let s = state.read().await;
    [
        default_of(&s.import_policies[&peer()], "192.0.2.0/24"),
        default_of(&s.import_policies_v6[&peer()], "2001:db8::/32"),
        default_of(&s.export_policies[&peer()], "192.0.2.0/24"),
        default_of(&s.export_policies_v6[&peer()], "2001:db8::/32"),
    ]
}

use Action::{Accept, Reject};

const OPEN_FILE: &str = "import_default = \"accept\"\nexport_default = \"accept\"";

async fn set(
    state: &Arc<RwLock<DaemonState>>,
    direction: Direction,
    action: Action,
) -> Persistence {
    change_policy(state, peer(), direction, PolicyChange::Set(action))
        .await
        .unwrap()
}

#[tokio::test]
async fn an_acknowledged_restriction_is_on_disk_and_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let first = start(config(OPEN_FILE), &path);
    assert_eq!(in_force(&first).await, [Accept; 4]);

    assert_eq!(
        set(&first, Direction::Export, Reject).await,
        Persistence::Durable
    );

    // On disk by the time the call returned.
    let saved = DynamicPeerStore::new(path.clone()).load().unwrap().policies;
    assert_eq!(saved.len(), 1);
    assert_eq!(in_force(&first).await, [Accept, Accept, Reject, Reject]);

    let second = start(config(OPEN_FILE), &path);
    assert_eq!(in_force(&second).await, [Accept, Accept, Reject, Reject]);
}

#[tokio::test]
async fn a_change_that_cannot_be_saved_fails_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let state = start(config(OPEN_FILE), &path);
    // A directory where the temporary file goes.
    std::fs::create_dir(path.with_extension("tmp")).unwrap();

    for direction in [Direction::Import, Direction::Export] {
        let error = change_policy(&state, peer(), direction, PolicyChange::Set(Reject))
            .await
            .unwrap_err();
        assert!(matches!(error, PolicyChangeError::NotSaved(_)), "{error:?}");
    }

    assert_eq!(in_force(&state).await, [Accept; 4]);
    assert!(state.read().await.stored_policies().is_empty());
    assert_eq!(
        in_force(&start(config(OPEN_FILE), &path)).await,
        [Accept; 4]
    );
}

#[tokio::test]
async fn a_failed_clear_keeps_the_restriction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let state = start(config(OPEN_FILE), &path);
    set(&state, Direction::Export, Reject).await;
    std::fs::create_dir(path.with_extension("tmp")).unwrap();

    let cleared = change_policy(&state, peer(), Direction::Export, PolicyChange::Clear).await;

    assert!(matches!(cleared, Err(PolicyChangeError::NotSaved(_))));
    assert_eq!(in_force(&state).await, [Accept, Accept, Reject, Reject]);
}

/// The config file's value changes after a change was stored: where the two
/// disagree, reject wins, whichever side says it.
#[tokio::test]
async fn where_a_changed_config_file_and_a_stored_change_disagree_reject_wins() {
    for (file_then, stored, file_now) in [
        // The stored restriction against a file that was opened up.
        ("reject", Reject, "accept"),
        // The stored permission against a file that was closed.
        ("accept", Accept, "reject"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        let line = |v: &str| format!("export_default = \"{v}\"");
        set(
            &start(config(&line(file_then)), &path),
            Direction::Export,
            stored,
        )
        .await;

        let restarted = start(config(&line(file_now)), &path);

        assert_eq!(
            in_force(&restarted).await[2],
            Reject,
            "file {file_then}, stored {stored}, file now {file_now}"
        );
        let listed = restarted.read().await.stored_policies();
        assert!(listed[0].definition_changed);
        assert_eq!(listed[0].in_force.map(|f| f.ipv4), Some(Reject));
    }
}

/// The comparison is with the value when the change was stored, so a file edit
/// that is taken back leaves the stored change in force again.
#[tokio::test]
async fn a_file_edit_that_is_taken_back_restores_the_stored_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let closed = "export_default = \"reject\"";
    set(&start(config(closed), &path), Direction::Export, Accept).await;

    let edited = start(config("export_default = \"accept\""), &path);
    assert_eq!(in_force(&edited).await[2], Accept);

    assert_eq!(in_force(&start(config(closed), &path)).await[2], Accept);
}

/// `SetImportDefault` sets both families and the config file can set them
/// apart, so the rule is applied to each.
#[tokio::test]
async fn import_precedence_is_per_address_family() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let before = "import_default = \"accept\"";
    set(&start(config(before), &path), Direction::Import, Accept).await;

    // Only the IPv6 value changes.
    let after = "import_default = \"accept\"\nimport_default_v6 = \"reject\"";
    let restarted = start(config(after), &path);

    assert_eq!(in_force(&restarted).await[..2], [Accept, Reject]);
}

#[tokio::test]
async fn clearing_returns_to_the_definition() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let state = start(config(OPEN_FILE), &path);
    set(&state, Direction::Import, Reject).await;

    let cleared = change_policy(&state, peer(), Direction::Import, PolicyChange::Clear)
        .await
        .unwrap();

    assert_eq!(cleared, Persistence::Durable);
    assert_eq!(in_force(&state).await, [Accept; 4]);
    assert_eq!(
        in_force(&start(config(OPEN_FILE), &path)).await,
        [Accept; 4]
    );
    let again = change_policy(&state, peer(), Direction::Import, PolicyChange::Clear).await;
    assert!(matches!(again, Err(PolicyChangeError::NothingStored)));
}

// ── With AddPeer and RemovePeer ─────────────────────────────────────────────

struct NoSession(
    mpsc::Sender<SessionCommand>,
    Option<mpsc::Receiver<SessionCommand>>,
);

impl SessionHandle for NoSession {
    async fn start(&self) {}
    async fn next_event(&mut self) -> Option<SessionEvent> {
        // Ends when the processor retires the session.
        let commands = self.1.as_mut()?;
        while let Some(command) = commands.recv().await {
            if matches!(command, SessionCommand::Retire) {
                self.1 = None;
                return Some(SessionEvent::Retired(
                    ironbgp_session::transport::NotificationDelivery::NotOwed,
                ));
            }
        }
        None
    }
    fn stop_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.0.clone()
    }
    fn incoming_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.0.clone()
    }
    async fn send_route_refresh(&self, _: ironbgp_session::message::RouteRefreshMessage) {}
    async fn set_reconnect_capabilities(&self, _: Vec<Capability>) {}
}

fn no_session(_: SessionConfig) -> NoSession {
    let (commands, receiver) = mpsc::channel(8);
    NoSession(commands, Some(receiver))
}

/// Runs the command processor over `state` until `commands` have been applied.
async fn run_commands(state: &Arc<RwLock<DaemonState>>, commands: Vec<DaemonCommand>) {
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(64);
    let store = state.read().await.sidecar.clone().map(Arc::new);
    for command in commands {
        command_tx.send(command).await.unwrap();
    }
    drop(command_tx);
    super::super::peer::run_command_processor(
        command_rx,
        Arc::clone(state),
        Arc::default(),
        Arc::default(),
        Md5Keys::default(),
        event_tx,
        no_session,
        SpawnConfig {
            close_drains: ironbgp_session::transport::CloseDrains::default(),
            local_as: 65001,
            local_bgp_id: "10.0.0.1".parse().unwrap(),
            hold_time: 90,
            graceful_restart_time: 0,
            first_open_restart: crate::daemon::gr_local::RestartState::NotRestarted,
            first_open_forwarding: crate::daemon::gr_local::ForwardingState::NotPreserved.into(),
            confederation_id: None,
            md5_enforcement: Md5Enforcement::Required,
        },
        store,
    )
    .await;
}

const DYNAMIC: &str = "10.0.0.3";

fn dynamic_peer(export: &str) -> config::PeerConfig {
    toml::from_str(&format!(
        "address = \"{DYNAMIC}\"\nremote_as = 65003\nexport_default = \"{export}\""
    ))
    .unwrap()
}

#[tokio::test]
async fn removing_a_dynamic_peer_removes_its_stored_policy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let state = start(config(""), &path);
    let dynamic: IpAddr = DYNAMIC.parse().unwrap();
    run_commands(
        &state,
        vec![DaemonCommand::add_peer(dynamic_peer("accept"))],
    )
    .await;
    change_policy(
        &state,
        dynamic,
        Direction::Export,
        PolicyChange::Set(Reject),
    )
    .await
    .unwrap();
    let saved = || DynamicPeerStore::new(path.clone()).load().unwrap();
    // The saved peer keeps AddPeer's value; the change is stored beside it.
    assert!(matches!(
        saved().peers[0].export_default,
        Some(config::ExportDefault::Accept)
    ));
    assert_eq!(saved().policies.len(), 1);

    run_commands(&state, vec![DaemonCommand::RemovePeer(dynamic)]).await;

    let Contents { peers, policies } = saved();
    assert!(peers.is_empty() && policies.is_empty());
    assert!(state.read().await.stored_policies().is_empty());
}

/// A static peer's removal does not survive a restart, so its stored
/// restriction must: otherwise the restart would bring the peer back open.
#[tokio::test]
async fn removing_a_static_peer_keeps_its_stored_restriction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let state = start(config(OPEN_FILE), &path);
    set(&state, Direction::Export, Reject).await;

    run_commands(&state, vec![DaemonCommand::RemovePeer(peer())]).await;

    let restarted = start(config(OPEN_FILE), &path);
    assert_eq!(in_force(&restarted).await[2..], [Reject, Reject]);
}
