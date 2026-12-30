//! How the management RPCs fail: refused input, a daemon or session that is
//! no longer taking commands, and a change that cannot be saved.
//!
//! Expected status codes come from the RPC contracts in
//! `proto/ironbgp/v1/management.proto` ("Status codes:" under each RPC).
//! Where the contract is silent (the daemon's command channel has closed,
//! for example during shutdown), the expectation comes from
//! `ENGINEERING_PRINCIPLES.md`: "Distinguish a request being accepted,
//! applied in memory, durably stored, and observed by a peer. Define what
//! success acknowledges". A command that never reached the daemon must not
//! be answered with OK.

use std::{collections::HashMap, net::IpAddr, time::Duration};

use tokio::sync::{RwLock, mpsc};
use tonic::{Code, Request};

use super::*;
use crate::daemon::DaemonCommand;

/// An external peer (remote AS differs from ours).
const EBGP: &str = "10.0.0.2";
/// An internal peer (same AS as ours).
const IBGP: &str = "10.0.0.3";
const LOCAL_AS: u32 = 65001;

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

fn state() -> Arc<RwLock<DaemonState>> {
    let cfg: crate::config::Config = toml::from_str(&format!(
        "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"10.0.0.1\"\n\
         [[peers]]\naddress = \"{EBGP}\"\nremote_as = 65002\n\
         [[peers]]\naddress = \"{IBGP}\"\nremote_as = {LOCAL_AS}\n"
    ))
    .unwrap();
    let senders = cfg
        .peers
        .iter()
        .map(|p| (p.address, mpsc::channel(64).0))
        .collect();
    Arc::new(RwLock::new(DaemonState::new(
        LOCAL_AS,
        cfg.daemon.bgp_id,
        None,
        None,
        None,
        &cfg.peers,
        senders,
        // So that a peer that also advertises it has Route Refresh
        // negotiated (RFC 2918 §4).
        vec![ironbgp_session::message::Capability::RouteRefresh],
    )))
}

type StopSenders = Arc<Mutex<HashMap<IpAddr, mpsc::Sender<SessionCommand>>>>;

fn peers_with(
    state: Arc<RwLock<DaemonState>>,
    cmd_tx: mpsc::Sender<DaemonCommand>,
    stop_senders: StopSenders,
) -> PeerServiceImpl {
    PeerServiceImpl {
        state,
        cmd_tx,
        stop_senders,
    }
}

/// A peer service whose daemon command channel is closed, as when the
/// command processor has exited.
fn peers_with_closed_daemon(state: Arc<RwLock<DaemonState>>) -> PeerServiceImpl {
    let (cmd_tx, cmd_rx) = mpsc::channel(1);
    drop(cmd_rx);
    peers_with(state, cmd_tx, StopSenders::default())
}

/// Brings `peer` to Established with Route Refresh negotiated (RFC 2918 §4).
async fn establish(state: &Arc<RwLock<DaemonState>>, peer: &str, peer_type: PeerType, asn: u32) {
    let mut s = state.write().await;
    s.on_established(
        ip(peer),
        Ipv4Addr::new(10, 9, 9, 9),
        peer_type,
        asn,
        90,
        &[ironbgp_session::message::Capability::RouteRefresh],
        Some(ip("10.0.0.1")),
    );
}

fn add_request(address: &str, remote_as: u32) -> AddPeerRequest {
    AddPeerRequest {
        address: address.into(),
        remote_as,
        ..Default::default()
    }
}

// ── AddPeer / RemovePeer ─────────────────────────────────────────────────────

/// Issue #760: a peer at an IPv6 link-local address (fe80::/10, RFC 4291 §2.4)
/// is added, since it can connect to us, and the log says that we cannot dial
/// it. The addresses just outside the prefix, and IPv4 link-local, are added
/// without a word.
#[tokio::test]
async fn add_peer_warns_that_a_link_local_peer_cannot_be_dialled() {
    for (address, warned) in [
        ("fe80::1", true),
        ("febf::1", true),
        ("fe7f::1", false),
        ("fec0::1", false),
        ("169.254.1.2", false),
    ] {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
        let peers = peers_with(state(), cmd_tx, StopSenders::default());
        let (log, _on) = crate::log_capture::capture("warn".into());
        // Answers the command, then leaves `add_peer` to finish: a request that
        // is refused sends none, and must fail the test rather than hang it.
        let daemon = async {
            if let Some(DaemonCommand::AddPeer(_, reply)) = cmd_rx.recv().await {
                reply.send(Ok(())).unwrap();
            }
            std::future::pending::<()>().await;
        };
        let answer = tokio::select! {
            answer = peers.add_peer(Request::new(add_request(address, 65009))) => answer,
            () = daemon => unreachable!(),
        };
        assert!(answer.is_ok(), "{address}: {answer:?}");
        let lines = log.lines();
        let said = lines.iter().any(|l| {
            let line = format!("{l:?}");
            line.contains("AddPeer: ") && line.contains("cannot be dialled")
        });
        assert_eq!(said, warned, "{address}: {lines:?}");
    }
}

/// A TCP port is 16 bits (RFC 9293 §3.1), so a `port` above 65535 is invalid
/// input: INVALID_ARGUMENT, and nothing reaches the daemon.
#[tokio::test]
async fn add_peer_with_a_port_beyond_16_bits_is_refused() {
    let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
    let peers = peers_with(state(), cmd_tx, StopSenders::default());

    let status = peers
        .add_peer(Request::new(AddPeerRequest {
            port: 65_536,
            ..add_request("10.0.0.9", 65009)
        }))
        .await
        .unwrap_err();

    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert!(
        cmd_rx.try_recv().is_err(),
        "a refused add reached the daemon"
    );
}

/// `AddPeerRequest.import_default` / `export_default`: "UNSPECIFIED means the
/// RFC 8212 default (REJECT for eBGP, ACCEPT for iBGP)". So an explicit
/// REJECT for an iBGP peer must reach the daemon as Reject, not be replaced
/// by the iBGP default.
#[tokio::test]
async fn add_peer_passes_an_explicit_reject_to_the_daemon() {
    let (cmd_tx, mut cmd_rx) = crate::daemon::accepting_processor();
    let peers = peers_with(state(), cmd_tx, StopSenders::default());

    peers
        .add_peer(Request::new(AddPeerRequest {
            import_default: PolicyAction::Reject as i32,
            export_default: PolicyAction::Reject as i32,
            ..add_request("10.0.0.9", LOCAL_AS)
        }))
        .await
        .unwrap();

    let Ok(DaemonCommand::AddPeer(peer, _)) = cmd_rx.try_recv() else {
        panic!("AddPeer did not reach the daemon");
    };
    assert!(matches!(
        peer.import_default,
        Some(crate::config::ImportDefault::Reject)
    ));
    assert!(matches!(
        peer.export_default,
        Some(crate::config::ExportDefault::Reject)
    ));
}

/// The daemon is no longer taking commands: the add was not accepted, so the
/// caller must not be told it was.
#[tokio::test]
async fn add_peer_fails_when_the_daemon_is_not_taking_commands() {
    let peers = peers_with_closed_daemon(state());

    let status = peers
        .add_peer(Request::new(add_request("10.0.0.9", 65009)))
        .await
        .unwrap_err();

    assert_eq!(status.code(), Code::Internal, "{status:?}");
}

/// As for AddPeer: a remove that never reached the daemon is not OK.
#[tokio::test]
async fn remove_peer_fails_when_the_daemon_is_not_taking_commands() {
    let peers = peers_with_closed_daemon(state());

    let status = peers
        .remove_peer(Request::new(RemovePeerRequest {
            address: EBGP.into(),
        }))
        .await
        .unwrap_err();

    assert_eq!(status.code(), Code::Internal, "{status:?}");
}

// ── SoftReset ────────────────────────────────────────────────────────────────

/// SoftReset: "INVALID_ARGUMENT — address is not a valid IP address".
#[tokio::test]
async fn soft_reset_refuses_an_address_that_is_not_an_ip() {
    let peers = peers_with(state(), mpsc::channel(1).0, StopSenders::default());

    let status = peers
        .soft_reset(Request::new(SoftResetRequest {
            address: "not-an-address".into(),
            afi_safi: String::new(),
        }))
        .await
        .unwrap_err();

    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
}

/// SoftReset: "FAILED_PRECONDITION — session is not currently established".
/// The routing state says Established, but the session task is gone (its
/// command sender was never registered, or was removed as it ended): there
/// is no session to send a ROUTE-REFRESH on.
#[tokio::test]
async fn soft_reset_without_a_session_task_is_a_failed_precondition() {
    let state = state();
    establish(&state, EBGP, PeerType::External, 65002).await;
    assert!(state.read().await.route_refresh_peers.contains(&ip(EBGP)));
    let peers = peers_with(state, mpsc::channel(1).0, StopSenders::default());

    let status = peers
        .soft_reset(Request::new(SoftResetRequest {
            address: EBGP.into(),
            afi_safi: "ipv4".into(),
        }))
        .await
        .unwrap_err();

    assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
    assert!(status.message().contains("not established"), "{status:?}");
}

/// The session's command channel has closed (its task is ending): the
/// ROUTE-REFRESH was not sent, so the call is not OK.
#[tokio::test]
async fn soft_reset_fails_when_the_session_is_not_taking_commands() {
    let state = state();
    establish(&state, EBGP, PeerType::External, 65002).await;
    let (session_tx, session_rx) = mpsc::channel(1);
    drop(session_rx);
    let stop_senders = StopSenders::default();
    stop_senders.lock().unwrap().insert(ip(EBGP), session_tx);
    let peers = peers_with(state, mpsc::channel(1).0, stop_senders);

    let status = peers
        .soft_reset(Request::new(SoftResetRequest {
            address: EBGP.into(),
            afi_safi: "ipv4".into(),
        }))
        .await
        .unwrap_err();

    assert_eq!(status.code(), Code::Internal, "{status:?}");
}

// ── StartPeer ────────────────────────────────────────────────────────────────

async fn start_peer(peers: &PeerServiceImpl, address: &str) -> Result<(), tonic::Status> {
    peers
        .start_peer(Request::new(StartPeerRequest {
            address: address.into(),
        }))
        .await
        .map(drop)
}

/// StartPeer: "FAILED_PRECONDITION — the peer is being removed". No start
/// may be queued for a session RemovePeer is taking down.
#[tokio::test]
async fn start_peer_refuses_a_peer_being_removed() {
    let state = state();
    state.write().await.pending_removal.insert(ip(EBGP));
    let (session_tx, mut session_rx) = mpsc::channel(4);
    let stop_senders = StopSenders::default();
    stop_senders.lock().unwrap().insert(ip(EBGP), session_tx);
    let peers = peers_with(state, mpsc::channel(1).0, stop_senders);

    let status = start_peer(&peers, EBGP).await.unwrap_err();

    assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
    assert!(session_rx.try_recv().is_err(), "a start was queued");
}

/// StartPeer: "UNAVAILABLE — the session is busy ...; nothing changed,
/// retry". A held-down peer stays held down.
#[tokio::test]
async fn start_peer_on_a_busy_session_changes_nothing() {
    let state = state();
    state.write().await.max_prefix_latched.insert(ip(EBGP));
    let (session_tx, _session_rx) = mpsc::channel(1);
    session_tx.try_send(SessionCommand::Start).unwrap();
    let stop_senders = StopSenders::default();
    stop_senders.lock().unwrap().insert(ip(EBGP), session_tx);
    let peers = peers_with(Arc::clone(&state), mpsc::channel(1).0, stop_senders);

    let status = start_peer(&peers, EBGP).await.unwrap_err();

    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
    assert!(
        state.read().await.max_prefix_latched.contains(&ip(EBGP)),
        "the maximum-prefix hold-down was released by a start that was not queued"
    );
}

// ── CompleteReplay ───────────────────────────────────────────────────────────

async fn complete_replay(peers: &PeerServiceImpl) -> Result<(), tonic::Status> {
    let id = peers.state.read().await.instance_id.to_string();
    peers
        .complete_replay(Request::new(CompleteReplayRequest {
            daemon_instance_id: id,
        }))
        .await
        .map(drop)
}

/// The command processor has exited: the sessions were not released, so a
/// controller must not be told they were (it would stop replaying).
#[tokio::test]
async fn complete_replay_fails_when_the_daemon_is_not_taking_commands() {
    let peers = peers_with_closed_daemon(state());

    let status = complete_replay(&peers).await.unwrap_err();

    assert_eq!(status.code(), Code::Internal, "{status:?}");
}

/// The command was taken, but the daemon dropped it without an answer (it
/// was shutting down): the outcome is unknown, so it is not reported as one.
#[tokio::test]
async fn complete_replay_fails_when_the_daemon_drops_the_request() {
    let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
    let peers = peers_with(state(), cmd_tx, StopSenders::default());
    let daemon = tokio::spawn(async move {
        // Take the command and drop its reply sender unanswered.
        let command = cmd_rx.recv().await;
        assert!(matches!(command, Some(DaemonCommand::CompleteReplay(_))));
    });

    let status = tokio::time::timeout(Duration::from_secs(5), complete_replay(&peers))
        .await
        .expect("CompleteReplay hung on a dropped reply")
        .unwrap_err();

    assert_eq!(status.code(), Code::Internal, "{status:?}");
    daemon.await.unwrap();
}

// ── Policy changes that cannot be saved ──────────────────────────────────────

/// `SetImportDefault` with a sidecar that cannot be written: the RPC fails
/// and the policy in force is unchanged (`daemon/policy_store.rs`: "Writes
/// `stored` ..., then puts it in force"; the gRPC message says "the change
/// was not saved, so it was not applied").
#[tokio::test]
async fn a_policy_change_that_cannot_be_saved_fails_and_is_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    // A directory where the store writes its temporary file.
    std::fs::create_dir(path.with_extension("tmp")).unwrap();
    let state = state();
    state.write().await.sidecar = Some(crate::persistence::DynamicPeerStore::new(path));
    let before = state.read().await.import_policies[&ip(EBGP)].default_action();
    let policy = PolicyServiceImpl {
        state: Arc::clone(&state),
    };
    let wanted = if before == ironbgp_policy::DefaultAction::Accept {
        PolicyAction::Reject
    } else {
        PolicyAction::Accept
    };

    let status = policy
        .set_import_default(Request::new(SetImportDefaultRequest {
            peer_address: EBGP.into(),
            action: wanted as i32,
        }))
        .await
        .unwrap_err();

    assert_eq!(status.code(), Code::Internal, "{status:?}");
    assert_eq!(
        state.read().await.import_policies[&ip(EBGP)].default_action(),
        before,
        "a change that was not saved was applied"
    );
}
