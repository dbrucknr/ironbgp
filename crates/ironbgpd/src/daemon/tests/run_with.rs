use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ironbgp_session::message::{PathAttribute, UpdateMessage};
use ironbgp_session::transport::{
    SendProgress, SessionCommand, SessionConfig, SessionEvent, SessionHandle, SessionUpdates,
    TerminationReason, UpdateSender, UpdatesWritten,
};
use ironbgp_types::{AsPath, Asn, Origin, PeerType};
use tokio::sync::mpsc;

use crate::config;
use crate::daemon::*;

// ── MockSessionHandle ─────────────────────────────────────────────────────

/// A zero-cost session handle for unit tests: no TCP, no background tasks.
///
/// Events are injected through a channel whose sender is held by
/// [`MockPeer`]; `start()` records that it was called via an `AtomicBool`.
pub(super) struct MockSessionHandle {
    event_rx: mpsc::Receiver<SessionEvent>,
    update_tx: mpsc::Sender<UpdateMessage>,
    stop_tx: mpsc::Sender<SessionCommand>,
    started: Arc<AtomicBool>,
    reconnect: ReconnectCapabilities,
}

/// What `set_reconnect_capabilities` was given, and whether `start` had
/// already run by then.
type ReconnectCapabilities = Arc<Mutex<Option<(Vec<ironbgp_session::message::Capability>, bool)>>>;

impl SessionHandle for MockSessionHandle {
    async fn start(&self) {
        self.started.store(true, Ordering::SeqCst);
    }

    /// Like a real session, attaches the session's UPDATE queue to
    /// `Established`.
    async fn next_event(&mut self) -> Option<SessionEvent> {
        let mut event = self.event_rx.recv().await?;
        if let SessionEvent::Established(info) = &mut event {
            info.updates.get_or_insert_with(|| SessionUpdates {
                sender: UpdateSender(self.update_tx.clone()),
                written: UpdatesWritten::default(),
                progress: SendProgress::default(),
            });
        }
        Some(event)
    }

    fn stop_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.stop_tx.clone()
    }

    fn incoming_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.stop_tx.clone()
    }

    async fn send_route_refresh(&self, _rr: ironbgp_session::message::RouteRefreshMessage) {}

    async fn set_reconnect_capabilities(&self, caps: Vec<ironbgp_session::message::Capability>) {
        let started = self.started.load(Ordering::SeqCst);
        *self.reconnect.lock().unwrap() = Some((caps, started));
    }
}

/// Test-side view of a spawned mock session.
pub(super) struct MockPeer {
    /// Send events into the forwarding task that `build_daemon` spawned.
    event_tx: mpsc::Sender<SessionEvent>,
}

/// Returns a `spawn_fn` compatible with [`build_daemon`] together with a
/// shared list that is appended to on each invocation.
pub(super) fn make_mock_spawn() -> (
    impl Fn(SessionConfig) -> MockSessionHandle,
    Arc<Mutex<Vec<MockPeer>>>,
) {
    let peers: Arc<Mutex<Vec<MockPeer>>> = Arc::new(Mutex::new(vec![]));
    let peers_clone = Arc::clone(&peers);
    let spawn_fn = move |_cfg: SessionConfig| {
        let (event_tx, event_rx) = mpsc::channel(8);
        let (update_tx, _update_rx) = mpsc::channel(8);
        let (stop_tx, _stop_rx) = mpsc::channel(8);
        let started = Arc::new(AtomicBool::new(false));
        peers_clone.lock().unwrap().push(MockPeer { event_tx });
        MockSessionHandle {
            event_rx,
            update_tx,
            stop_tx,
            started,
            reconnect: ReconnectCapabilities::default(),
        }
    };
    (spawn_fn, peers)
}

fn make_config(peer_ips: &[(IpAddr, u32)]) -> config::Config {
    config::Config {
        daemon: config::DaemonConfig {
            local_as: 65001,
            bgp_id: Ipv4Addr::new(10, 0, 0, 1),
            hold_time: 90,
            grpc_port: 0,
            management: config::ManagementConfig::default(),
            bgp_port: 0, // 0 = OS assigns; listener will fail to bind but tests don't need it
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
        peers: peer_ips
            .iter()
            .map(|&(address, remote_as)| config::PeerConfig {
                ebgp_multihop: None,
                ttl_security_hops: None,
                address,
                port: 179,
                remote_as,
                import_default: None,
                export_default: None,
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
            })
            .collect(),
        bmp_stations: vec![],
        sidecar_path: None,
        restored: Default::default(),
        planned_restart_record: None,
        previous_stop: Default::default(),
        restart_marker: None,
        restart_detection: Default::default(),
    }
}

// ── tests ─────────────────────────────────────────────────────────────────

/// `DaemonState.rpki` starts `None` when `[daemon.rpki]` is absent — the
/// common case for most deployments. Confirms `build_daemon` never
/// populates it unprompted.
#[tokio::test]
async fn daemon_state_rpki_is_none_when_unconfigured() {
    let (spawn_fn, _peers) = make_mock_spawn();
    let cfg = make_config(&[]);
    let (state, ..) = build_daemon(&cfg, spawn_fn).await;
    assert!(state.read().await.rpki.is_none());
}

/// Mirrors the exact spawn-and-wire sequence `run_with` performs for
/// `[daemon.rpki]`, pointed at a closed port. `RtrClient::spawn` must
/// return immediately regardless of whether the TCP connect will
/// eventually succeed — confirms the RPKI wiring can never block daemon
/// startup, matching the FIB/metrics graceful-degradation pattern.
#[tokio::test]
async fn rpki_client_spawn_never_blocks_and_populates_daemon_state() {
    let (spawn_fn, _peers) = make_mock_spawn();
    let cfg = make_config(&[]);
    let (state, ..) = build_daemon(&cfg, spawn_fn).await;

    let spawn_started = std::time::Instant::now();
    let (handle, _join) = ironbgp_rpki::RtrClient::spawn(ironbgp_rpki::RtrConfig {
        host: "127.0.0.1".to_string(),
        port: 1, // reserved; nothing listens here — connect will fail
        ..Default::default()
    });
    assert!(
        spawn_started.elapsed() < std::time::Duration::from_millis(100),
        "RtrClient::spawn must return immediately, not block on the TCP connect"
    );

    state.write().await.rpki = Some(handle);
    assert!(state.read().await.rpki.is_some());
}

/// Exercises the exact production wiring in `install_rpki` (the
/// function `run_with` calls) end-to-end: a route accepted while the
/// ROA cache is empty must be automatically rejected once the cache
/// changes — *without* the test calling `reevaluate_all_import_policies`
/// itself. Proves the background task `install_rpki` spawns actually
/// fires, not just that the method it calls is correct in isolation
/// (already covered directly in `daemon::tests`).
///
/// Uses a `for_testing()`/`insert_roa_v4`-driven handle rather than a
/// real TCP RTR server — the wire protocol itself is already covered by
/// `ironbgp-rpki`'s own mock-server tests; this test is only
/// responsible for proving ironbgpd's reaction to a cache change.
#[tokio::test]
async fn rpki_reactive_task_reevaluates_on_cache_change() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (spawn_fn, _peers) = make_mock_spawn();
    let mut cfg = make_config(&[(peer_ip, 65002)]);
    // RFC 8212 default-rejects eBGP peers with no explicit import policy —
    // opt this peer in to accept-by-default so ROV alone governs whether
    // the test route is accepted.
    cfg.peers[0].import_default = Some(config::ImportDefault::Accept);
    let (state, ..) = build_daemon(&cfg, spawn_fn).await;

    let rtr = ironbgp_rpki::for_testing(std::iter::empty(), std::iter::empty());
    install_rpki(rtr.clone(), RovPolicy::import(true), &state).await;

    let nlri: ironbgp_types::Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
    {
        let mut guard = state.write().await;
        guard.on_established(
            peer_ip,
            must_v4(peer_ip),
            PeerType::External,
            65002,
            90,
            &[],
            None,
        );
        guard.on_route_update(
            peer_ip,
            UpdateMessage {
                withdrawn: vec![],
                attributes: vec![
                    PathAttribute::Origin(Origin::Igp),
                    PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                    PathAttribute::NextHop(must_v4(peer_ip)),
                ],
                announced: vec![nlri],
            },
        );
    }
    assert!(
        state.read().await.rib.loc_rib.best(&nlri).is_some(),
        "route should be accepted while the cache is still empty (NotFound)"
    );

    // A ROA arrives making the already-accepted route Invalid. Nothing
    // in this test calls reevaluate_all_import_policies — only the
    // background task install_rpki spawned should react.
    rtr.insert_roa_v4(Ipv4Addr::new(10, 0, 0, 0), 8, 8, 99999);

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if state.read().await.rib.loc_rib.best(&nlri).is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("reactive task did not reject the route within 5s of the cache change");
}

/// Regression test for a subscribe-after-spawn race: `RtrClient::spawn`
/// starts its background sync task before `install_rpki` gets a chance
/// to call `handle.subscribe()`, so if the first sync completes first,
/// its `watch` notification is sent to no receiver and would otherwise
/// be silently missed — leaving an already-accepted-but-now-Invalid
/// route unrejected until the next unrelated cache change.
///
/// `for_testing()` conveniently starts in exactly that "sync already
/// happened" state (`status().connected == true`, ROA data already
/// loaded, no watch notification ever fired for it) — a deterministic
/// stand-in for the race, no real timing dependency needed. The route
/// must be rejected the instant `install_rpki` returns, without this
/// test ever calling `reevaluate_all_import_policies` or
/// `insert_roa_v4` (which would exercise the normal, already-covered
/// watch-notification path instead of the eager catch-up check).
#[tokio::test]
async fn install_rpki_catches_up_when_first_sync_precedes_subscribe() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (spawn_fn, _peers) = make_mock_spawn();
    let mut cfg = make_config(&[(peer_ip, 65002)]);
    cfg.peers[0].import_default = Some(config::ImportDefault::Accept);
    let (state, ..) = build_daemon(&cfg, spawn_fn).await;

    let nlri: ironbgp_types::Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
    {
        let mut guard = state.write().await;
        guard.on_established(
            peer_ip,
            must_v4(peer_ip),
            PeerType::External,
            65002,
            90,
            &[],
            None,
        );
        guard.on_route_update(
            peer_ip,
            UpdateMessage {
                withdrawn: vec![],
                attributes: vec![
                    PathAttribute::Origin(Origin::Igp),
                    PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                    PathAttribute::NextHop(must_v4(peer_ip)),
                ],
                announced: vec![nlri],
            },
        );
    }
    assert!(
        state.read().await.rib.loc_rib.best(&nlri).is_some(),
        "route should be accepted before RPKI is installed at all"
    );

    // Already "synced" before install_rpki ever calls subscribe() —
    // stands in for the background task's first sync winning the race.
    let rtr = ironbgp_rpki::for_testing(
        [(Ipv4Addr::new(10, 0, 0, 0), 8, 8, 99999)],
        std::iter::empty(),
    );
    install_rpki(rtr, RovPolicy::import(true), &state).await;

    assert!(
        state.read().await.rib.loc_rib.best(&nlri).is_none(),
        "install_rpki must eagerly re-evaluate once if the handle was already \
         synced when subscribe() was called, not only react to later changes"
    );
}

/// `build_daemon` calls the spawn function exactly once per configured peer.
#[tokio::test]
async fn build_daemon_calls_spawn_once_per_peer() {
    let (spawn_fn, peers) = make_mock_spawn();
    let cfg = make_config(&[
        (IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 65002),
        (IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 65003),
    ]);
    let _ = build_daemon(&cfg, spawn_fn).await;
    assert_eq!(peers.lock().unwrap().len(), 2);
}

/// `build_daemon` starts none of the sessions it spawns. `run_with` does that
/// once everything it must listen on is bound, so that a daemon that then
/// fails to start has dialled nobody (issue #233).
#[tokio::test]
async fn build_daemon_starts_no_session() {
    let (spawn_fn, peers) = make_mock_spawn_capturing_stop();
    let cfg = make_config(&[
        (IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 65002),
        (IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 65003),
    ]);
    let _ = crate::daemon::bootstrap::build_daemon(&cfg, spawn_fn).await;
    let mut peers = peers.lock().unwrap();
    assert_eq!(peers.len(), 2);
    for peer in peers.iter_mut() {
        assert!(peer.stop_rx.try_recv().is_err(), "a session was started");
    }
}

/// `start_initial` then starts every session it spawned, once.
#[tokio::test]
async fn start_initial_starts_each_session() {
    let (spawn_fn, peers) = make_mock_spawn_capturing_stop();
    let cfg = make_config(&[
        (IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 65002),
        (IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 65003),
    ]);
    let _ = build_daemon(&cfg, spawn_fn).await;
    let mut peers = peers.lock().unwrap();
    for peer in peers.iter_mut() {
        assert!(matches!(peer.stop_rx.try_recv(), Ok(SessionCommand::Start)));
        assert!(peer.stop_rx.try_recv().is_err(), "started twice");
    }
}

/// The returned stop-sender map contains an entry for every peer address.
#[tokio::test]
async fn build_daemon_provides_stop_sender_per_peer() {
    let peer_a = Ipv4Addr::new(10, 0, 0, 1);
    let peer_b = Ipv4Addr::new(10, 0, 0, 2);
    let (spawn_fn, _peers) = make_mock_spawn();
    let cfg = make_config(&[(IpAddr::V4(peer_a), 65002), (IpAddr::V4(peer_b), 65003)]);
    let (_state, _rx, _event_tx, stop_senders, _, _) = build_daemon(&cfg, spawn_fn).await;
    assert!(
        stop_senders
            .lock()
            .unwrap()
            .contains_key(&IpAddr::V4(peer_a))
    );
    assert!(
        stop_senders
            .lock()
            .unwrap()
            .contains_key(&IpAddr::V4(peer_b))
    );
}

/// An event injected through a mock peer's sender appears on the returned
/// event receiver — verifying the per-peer forwarding task is wired up.
#[tokio::test]
async fn build_daemon_forwards_events_to_receiver() {
    let peer_a = Ipv4Addr::new(10, 0, 0, 1);
    let (spawn_fn, peers) = make_mock_spawn();
    let cfg = make_config(&[(IpAddr::V4(peer_a), 65002)]);
    let (_state, mut event_rx, _event_tx, _stop, _, _) = build_daemon(&cfg, spawn_fn).await;

    let event_tx = peers.lock().unwrap()[0].event_tx.clone();
    event_tx
        .send(SessionEvent::Terminated(TerminationReason::Unclean))
        .await
        .unwrap();

    let (ip, event) = event_rx.recv().await.unwrap();
    assert_eq!(ip, peer_a);
    assert!(matches!(event, SessionEvent::Terminated(_)));
}

/// The returned `DaemonState` has an update-sender entry for every
/// configured peer — i.e. the state is fully pre-populated at startup.
#[tokio::test]
async fn build_daemon_state_has_entry_per_peer() {
    let peer_a = Ipv4Addr::new(10, 0, 0, 1);
    let peer_b = Ipv4Addr::new(10, 0, 0, 2);
    let (spawn_fn, _peers) = make_mock_spawn();
    let cfg = make_config(&[(IpAddr::V4(peer_a), 65002), (IpAddr::V4(peer_b), 65003)]);
    let (state, _rx, _event_tx, _stop, _, _) = build_daemon(&cfg, spawn_fn).await;
    let s = state.read().await;
    assert!(s.update_senders.contains_key(&IpAddr::V4(peer_a)));
    assert!(s.update_senders.contains_key(&IpAddr::V4(peer_b)));
}

/// With no configured peers `build_daemon` succeeds and the event receiver
/// closes immediately (all senders were dropped, no peers to forward from).
#[tokio::test]
async fn build_daemon_no_peers_closes_event_channel() {
    let (spawn_fn, peers) = make_mock_spawn();
    let cfg = make_config(&[]);
    let (_state, mut event_rx, event_tx, _stop, _, _) = build_daemon(&cfg, spawn_fn).await;
    assert_eq!(peers.lock().unwrap().len(), 0);
    // Drop the returned event_tx; since there are no per-peer forwarding
    // tasks, no other senders remain and recv() returns None.
    drop(event_tx);
    assert!(event_rx.recv().await.is_none());
}

// ── TCP MD5 wiring tests ──────────────────────────────────────────────────

/// A peer configured with `md5_password` must appear in the password map
/// returned by `build_daemon` so `serve_bgp_listener` can apply the key to
/// the listener socket before any SYN arrives.
#[tokio::test]
async fn build_daemon_md5_password_present_in_map() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (spawn_fn, _peers) = make_mock_spawn();

    let mut cfg = make_config(&[(peer_ip, 65002)]);
    cfg.peers[0].md5_password = Some("s3cr3t".parse().unwrap());

    let (_state, _rx, _event_tx, _stop, _incoming, md5_passwords) =
        build_daemon(&cfg, spawn_fn).await;

    assert_eq!(
        md5_passwords.configured(peer_ip),
        Some(TcpMd5Auth::required("s3cr3t".parse().unwrap())),
        "MD5 key must be present in the listener key table"
    );
}

/// A peer without `md5_password` must not appear in the password map.
#[tokio::test]
async fn build_daemon_no_md5_password_absent_from_map() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (spawn_fn, _peers) = make_mock_spawn();
    let cfg = make_config(&[(peer_ip, 65002)]); // md5_password = None

    let (_state, _rx, _event_tx, _stop, _incoming, md5_passwords) =
        build_daemon(&cfg, spawn_fn).await;

    assert_eq!(
        md5_passwords.configured(peer_ip),
        None,
        "no MD5 password configured → no listener key"
    );
}

/// When multiple peers are configured, only the ones with a password appear
/// in the map; the others are absent.
#[tokio::test]
async fn build_daemon_md5_map_contains_only_configured_peers() {
    let peer_a: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let peer_b: Ipv4Addr = "10.0.0.3".parse().unwrap();
    let (spawn_fn, _peers) = make_mock_spawn();

    let mut cfg = make_config(&[(IpAddr::V4(peer_a), 65002), (IpAddr::V4(peer_b), 65003)]);
    cfg.peers[0].md5_password = Some("key-for-a".parse().unwrap());
    // peer_b has no password

    let (_state, _rx, _event_tx, _stop, _incoming, md5_passwords) =
        build_daemon(&cfg, spawn_fn).await;
    assert_eq!(
        md5_passwords.configured(IpAddr::V4(peer_a)),
        Some(TcpMd5Auth::required("key-for-a".parse().unwrap())),
    );
    assert_eq!(
        md5_passwords.configured(IpAddr::V4(peer_b)),
        None,
        "peer_b has no MD5 password and must not be in the table"
    );
}

/// `md5_password` is threaded into `SessionConfig` so the outbound connect
/// task can apply `TCP_MD5SIG` before dialling the peer. Verify the value
/// reaches the spawned session config.
#[tokio::test]
async fn build_daemon_md5_password_reaches_session_config() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();

    // Capture the SessionConfig that build_daemon passes to spawn_fn.
    let captured: std::sync::Arc<
        std::sync::Mutex<Option<ironbgp_session::transport::SessionConfig>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(None));
    let captured_clone = std::sync::Arc::clone(&captured);

    let (base_spawn, _peers) = make_mock_spawn();
    let spawn_fn = move |cfg: ironbgp_session::transport::SessionConfig| {
        *captured_clone.lock().unwrap() = Some(cfg.clone());
        base_spawn(cfg)
    };

    let mut config = make_config(&[(peer_ip, 65002)]);
    config.peers[0].md5_password = Some("session-key".parse().unwrap());

    build_daemon(&config, spawn_fn).await;

    let session_cfg = captured
        .lock()
        .unwrap()
        .take()
        .expect("spawn_fn must be called");
    assert_eq!(
        session_cfg.tcp_md5,
        Some(TcpMd5Auth::required("session-key".parse().unwrap())),
        "md5_password must reach SessionConfig with enforcement required by default"
    );
}

/// `[daemon] tcp_md5_enforcement = "best-effort"` is the only way a
/// session may connect without enforcement (issue #58: the fallback must
/// be an explicit choice). It must reach the static peer's session and
/// the listener key table unchanged.
#[tokio::test]
async fn build_daemon_best_effort_md5_reaches_session_config() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let captured: std::sync::Arc<
        std::sync::Mutex<Option<ironbgp_session::transport::SessionConfig>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(None));
    let captured_clone = std::sync::Arc::clone(&captured);
    let (base_spawn, _peers) = make_mock_spawn();
    let spawn_fn = move |cfg: ironbgp_session::transport::SessionConfig| {
        *captured_clone.lock().unwrap() = Some(cfg.clone());
        base_spawn(cfg)
    };

    let mut config = make_config(&[(peer_ip, 65002)]);
    config.daemon.tcp_md5_enforcement = config::TcpMd5EnforcementConfig::BestEffort;
    config.peers[0].md5_password = Some("session-key".parse().unwrap());

    let (_state, _rx, _event_tx, _stop, _incoming, md5_passwords) =
        build_daemon(&config, spawn_fn).await;

    let expected = TcpMd5Auth::new("session-key".parse().unwrap(), Md5Enforcement::BestEffort);
    let session_cfg = captured.lock().unwrap().take().unwrap();
    assert_eq!(session_cfg.tcp_md5.as_ref(), Some(&expected));
    assert_eq!(md5_passwords.configured(peer_ip), Some(expected));
}

/// Dynamic peers (gRPC `AddPeer`) get the daemon-wide
/// `tcp_md5_enforcement` from `SpawnConfig`, the same as static peers, so
/// the unenforced fallback is never applied to one path but not the other.
#[tokio::test]
async fn add_peer_wires_md5_key_and_enforcement_into_session_config() {
    for enforcement in [Md5Enforcement::Required, Md5Enforcement::BestEffort] {
        let captured: Arc<Mutex<Option<SessionConfig>>> = Arc::new(Mutex::new(None));
        let captured_clone = Arc::clone(&captured);
        let (base_spawn, _peers) = make_mock_spawn();
        let spawn_fn = move |cfg: SessionConfig| {
            *captured_clone.lock().unwrap() = Some(cfg.clone());
            base_spawn(cfg)
        };

        let (unused_spawn, _) = make_mock_spawn();
        let (state, _rx, event_tx, stop_senders, incoming, md5) =
            build_daemon(&make_config(&[]), unused_spawn).await;
        let (cmd_tx, cmd_rx) = mpsc::channel(4);
        let processor = tokio::spawn(run_command_processor(
            cmd_rx,
            state,
            stop_senders,
            incoming,
            md5,
            event_tx,
            spawn_fn,
            SpawnConfig {
                close_drains: ironbgp_session::transport::CloseDrains::default(),
                local_as: 65001,
                local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
                hold_time: 90,
                graceful_restart_time: 0,
                first_open_restart: crate::daemon::gr_local::RestartState::NotRestarted,
                first_open_forwarding: crate::daemon::gr_local::ForwardingState::NotPreserved
                    .into(),
                confederation_id: None,
                md5_enforcement: enforcement,
            },
            None,
        ));

        let mut peer = make_config(&[("10.0.5.2".parse().unwrap(), 65050)])
            .peers
            .remove(0);
        peer.md5_password = Some("dyn-key".parse().unwrap());
        cmd_tx.send(DaemonCommand::add_peer(peer)).await.unwrap();
        drop(cmd_tx);
        processor.await.unwrap();

        let session_cfg = captured.lock().unwrap().take().expect("session spawned");
        assert_eq!(
            session_cfg.tcp_md5,
            Some(TcpMd5Auth::new("dyn-key".parse().unwrap(), enforcement))
        );
    }
}

// ── NOTIFICATION pipeline: malformed UPDATE → SessionCommand ─────────────
//
// Variant of make_mock_spawn that also captures the stop_rx so tests can
// observe SessionCommand::Notification sent by the event loop.

/// Test-side view with access to the stop receiver.
struct MockPeerWithStop {
    event_tx: mpsc::Sender<SessionEvent>,
    /// The capability set the session was spawned with.
    spawn_capabilities: Vec<ironbgp_session::message::Capability>,
    reconnect: ReconnectCapabilities,
    stop_rx: mpsc::Receiver<SessionCommand>,
    /// Keep the update receiver alive so `try_send` on the update channel
    /// does not fail with `TrySendError::Closed` when the EOR is sent.
    update_rx: mpsc::Receiver<UpdateMessage>,
}

fn make_mock_spawn_capturing_stop() -> (
    impl Fn(SessionConfig) -> MockSessionHandle,
    Arc<Mutex<Vec<MockPeerWithStop>>>,
) {
    let peers: Arc<Mutex<Vec<MockPeerWithStop>>> = Arc::new(Mutex::new(vec![]));
    let peers_clone = Arc::clone(&peers);
    let spawn_fn = move |cfg: SessionConfig| {
        let (event_tx, event_rx) = mpsc::channel(8);
        let (update_tx, update_rx) = mpsc::channel(8);
        let (stop_tx, stop_rx) = mpsc::channel(8);
        let started = Arc::new(AtomicBool::new(false));
        let reconnect = ReconnectCapabilities::default();
        peers_clone.lock().unwrap().push(MockPeerWithStop {
            event_tx,
            spawn_capabilities: cfg.capabilities,
            reconnect: Arc::clone(&reconnect),
            stop_rx,
            update_rx,
        });
        MockSessionHandle {
            event_rx,
            update_tx,
            stop_tx,
            started,
            reconnect,
        }
    };
    (spawn_fn, peers)
}

fn established_info_for_peer(peer_as: u32) -> SessionEvent {
    use ironbgp_session::fsm::SessionInfo;
    use ironbgp_session::message::Capability;
    use ironbgp_types::PeerType;
    SessionEvent::Established(SessionInfo {
        peer_as,
        peer_bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        hold_time: 90,
        peer_capabilities: vec![Capability::FourByteAsn(peer_as)],
        peer_type: PeerType::External,
        local_addr: Some(std::net::IpAddr::V4(
            crate::daemon::tests::INJECTED_LOCAL_V4,
        )),
        without_capabilities: false,
        updates: None,
        connection: None,
    })
}

/// RFC 7606 §3(d): "If any of the well-known mandatory attributes are
/// not present in an UPDATE message, then 'treat-as-withdraw' MUST be
/// used." A malformed UPDATE (missing ORIGIN) sent through the full
/// event loop must NOT result in a SessionCommand on the peer's stop
/// channel (no NOTIFICATION, session stays up), and the announced
/// prefix must not be installed in LocRib.
#[tokio::test]
async fn malformed_update_missing_origin_no_notification_route_not_installed() {
    use ironbgp_session::message::PathAttribute;
    use ironbgp_types::{AsPath, Asn};

    let peer_ip = Ipv4Addr::new(10, 0, 0, 2);
    let (spawn_fn, peers) = make_mock_spawn_capturing_stop();
    let cfg = make_config(&[(IpAddr::V4(peer_ip), 65002)]);
    let (state, event_rx, _event_tx, stop_senders, _, _) = build_daemon(&cfg, spawn_fn).await;
    let state_check = Arc::clone(&state);

    // Run the event loop in the background; inject events via the mock peer.
    tokio::spawn(run_event_loop(event_rx, state, stop_senders, None));

    // Allow the spawned task to start.
    tokio::task::yield_now().await;

    let (event_tx, mut stop_rx, _update_rx) = {
        let mut guard = peers.lock().unwrap();
        let p = guard.pop().expect("one peer spawned");
        (p.event_tx, p.stop_rx, p.update_rx)
    };
    // The start `build_daemon` stands in for is not what is being asked about.
    assert!(matches!(stop_rx.try_recv(), Ok(SessionCommand::Start)));

    // Establish the session so the daemon has peer state.
    event_tx
        .send(established_info_for_peer(65002))
        .await
        .unwrap();
    tokio::task::yield_now().await;

    let n: ironbgp_types::Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();

    // Send a malformed UPDATE: announced NLRI but ORIGIN is absent.
    event_tx
        .send(SessionEvent::RouteUpdate(UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                PathAttribute::NextHop(Ipv4Addr::new(10, 0, 0, 2)),
                // No Origin!
            ],
            announced: vec![n],
        }))
        .await
        .unwrap();
    tokio::task::yield_now().await;

    // No SessionCommand (in particular, no Notification) must be sent —
    // treat-as-withdraw keeps the session up, unlike the pre-fix
    // session-reset behavior this test used to assert.
    let result = tokio::time::timeout(std::time::Duration::from_millis(300), stop_rx.recv()).await;
    assert!(
        result.is_err(),
        "expected no SessionCommand after a treat-as-withdraw UPDATE, got {result:?}"
    );

    // The malformed announcement must not have installed a route.
    assert!(
        state_check.read().await.rib.loc_rib.best(&n).is_none(),
        "RFC 7606 §2: prefix from an UPDATE missing a mandatory attribute \
         must not be installed in LocRib"
    );
}

// ── Capabilities handed to a session at spawn ─────────────────────────────

/// `(R bit set, F bit per advertised family)` of the GR capability.
fn restart_bits(
    caps: &[ironbgp_session::message::Capability],
) -> (bool, Vec<(ironbgp_types::AfiSafi, bool)>) {
    caps.iter()
        .find_map(|c| match c {
            ironbgp_session::message::Capability::GracefulRestart {
                restart_flags,
                families,
                ..
            } => Some((
                restart_flags & 0x08 != 0,
                families
                    .iter()
                    .map(|f| (f.afi_safi, f.forwarding_preserved))
                    .collect(),
            )),
            _ => None,
        })
        .expect("GracefulRestart capability must be present")
}

/// A daemon that has itself just restarted spawns a static peer's session with
/// R=1 and F=0 (RFC 4724 §4.1), and, before starting it, gives it R=0 and F=1
/// for once it has been Established (RFC 4724 §4.2, RFC 8538 §4). The Role and
/// the rest are the same in both.
#[tokio::test]
async fn session_is_given_first_and_reconnect_capabilities_before_start() {
    use ironbgp_session::message::Capability;
    use ironbgp_types::{AfiSafi, Role};

    let peer_ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
    let (spawn_fn, peers) = make_mock_spawn_capturing_stop();
    let mut cfg = make_config(&[(peer_ip, 65002)]);
    cfg.daemon.graceful_restart_time = 120;
    cfg.daemon.restarting = true;
    cfg.peers[0].role = Some(config::PeerRole::Provider);
    let _daemon = build_daemon(&cfg, spawn_fn).await;

    let peer = peers.lock().unwrap().pop().expect("one peer spawned");
    let (reconnect, after_start) = peer
        .reconnect
        .lock()
        .unwrap()
        .clone()
        .expect("no reconnect capabilities given to the session");
    assert!(!after_start, "they must be in place before Start");

    let families = |f| vec![(AfiSafi::IPV4_UNICAST, f), (AfiSafi::IPV6_UNICAST, f)];
    assert_eq!(
        restart_bits(&peer.spawn_capabilities),
        (true, families(false))
    );
    assert_eq!(restart_bits(&reconnect), (false, families(true)));

    let without_gr = |caps: &[Capability]| {
        caps.iter()
            .filter(|c| !matches!(c, Capability::GracefulRestart { .. }))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(without_gr(&reconnect), without_gr(&peer.spawn_capabilities));
    assert!(reconnect.contains(&Capability::Role(Role::Provider)));
}

// ── Dynamic peer persistence (sidecar) ───────────────────────────────────

/// Simulates a daemon restart: a peer is written to the sidecar, then the
/// sidecar is loaded and merged into a fresh config.  `build_daemon` must
/// spawn a session for the peer as if it had been statically configured.
///
/// This is the integration-level proof that the `main.rs` startup path
/// correctly re-hydrates dynamic peers from the sidecar after a restart —
/// without requiring a real Docker container restart.
#[tokio::test]
async fn dynamic_peer_from_sidecar_is_loaded_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar_path = dir.path().join("dynamic_peers.toml");
    let store = crate::persistence::DynamicPeerStore::new(sidecar_path.clone());

    // Write a peer into the sidecar as if it had been added via add_peer
    // during a previous run.
    let peer_ip = Ipv4Addr::new(10, 0, 0, 5);
    store
        .writer()
        .await
        .upsert(config::PeerConfig {
            ebgp_multihop: None,
            ttl_security_hops: None,
            address: IpAddr::V4(peer_ip),
            port: 179,
            remote_as: 65099,
            import_default: None,
            import_default_v6: None,
            export_default: None,
            md5_password: None,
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
        })
        .await
        .unwrap();

    // What main.rs does on startup: load the sidecar, merge into cfg.
    let mut cfg = make_config(&[]);
    crate::persistence::restore(&mut cfg, store.load().unwrap());
    cfg.sidecar_path = Some(sidecar_path);

    // Build daemon — the sidecar peer must be treated as a static peer.
    let (spawn_fn, spawned_peers) = make_mock_spawn_capturing_stop();
    let _ = build_daemon(&cfg, spawn_fn).await;

    let mut peers = spawned_peers.lock().unwrap();
    assert_eq!(
        peers.len(),
        1,
        "exactly one session must be spawned for the sidecar peer"
    );
    assert!(
        matches!(peers[0].stop_rx.try_recv(), Ok(SessionCommand::Start)),
        "sidecar peer session must be started"
    );
}

/// A peer in the sidecar must not be duplicated if it also appears in the
/// static config — `persistence::restore` must prevent a double-add.
#[tokio::test]
async fn sidecar_peer_already_in_static_config_not_duplicated() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar_path = dir.path().join("dynamic_peers.toml");
    let store = crate::persistence::DynamicPeerStore::new(sidecar_path.clone());

    let peer_ip = Ipv4Addr::new(10, 0, 0, 5);
    store
        .writer()
        .await
        .upsert(config::PeerConfig {
            ebgp_multihop: None,
            ttl_security_hops: None,
            address: IpAddr::V4(peer_ip),
            port: 179,
            remote_as: 65099,
            import_default: None,
            import_default_v6: None,
            export_default: None,
            md5_password: None,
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
        })
        .await
        .unwrap();

    // Same peer already in the static config — dedup must skip the sidecar entry.
    let mut cfg = make_config(&[(IpAddr::V4(peer_ip), 65099)]);
    crate::persistence::restore(&mut cfg, store.load().unwrap());
    cfg.sidecar_path = Some(sidecar_path);

    let (spawn_fn, spawned_peers) = make_mock_spawn();
    let _ = build_daemon(&cfg, spawn_fn).await;

    assert_eq!(
        spawned_peers.lock().unwrap().len(),
        1,
        "peer must not be spawned twice when present in both static config and sidecar"
    );
}
