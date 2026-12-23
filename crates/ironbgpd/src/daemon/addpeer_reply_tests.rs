// daemon/addpeer_reply_tests.rs — AddPeer tells its caller what became of the
// peer (issue #182).
//
// Each test calls the gRPC handler in front of the real command processor and
// a real sidecar file. The expectations come from the RPC's contract in
// `management.proto` and from ENGINEERING_PRINCIPLES.md ("Distinguish a
// request being accepted, applied in memory, durably stored [...] Define what
// success acknowledges"; "Cancellation must not leave durable and live state
// permanently inconsistent"):
//
// - OK: the peer is configured, and saved if the answer says DURABLE;
// - UNAVAILABLE: the daemon stopped before answering, so it is not known;
// - any other error: nothing was added, live or saved, and it names the
//   reason.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use ironbgp_session::message::{Capability, RouteRefreshMessage};
use ironbgp_session::transport::listener::{BgpListener, ListenerKeys};
use ironbgp_session::transport::tcp_md5::{TcpMd5Error, TcpMd5Key, TcpMd5Port, TcpMd5Unsupported};
use ironbgp_session::transport::{SessionCommand, SessionConfig, SessionEvent, SessionHandle};
use tokio::sync::{RwLock, mpsc, oneshot};
use tonic::{Code, Request, Response, Status};

use super::{DaemonCommand, DaemonState, SpawnConfig, build_daemon, run_command_processor};
use crate::owner_only_file::{Disk, OsDisk, OwnerOnlyFile};
use crate::persistence::{DynamicPeerStore, PeerPersistence, held_disk};
use crate::proto::peer_service_server::PeerService;
use crate::proto::{AddPeerRequest, AddPeerResponse, Persistence};
use crate::{config, grpc};

const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
const OTHER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3));
/// Only a hang reaches it: every wait below is for a stated event.
const TIMEOUT: Duration = Duration::from_secs(10);

struct Idle(mpsc::Sender<SessionCommand>);

impl SessionHandle for Idle {
    async fn start(&self) {}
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

/// How the fake kernel answers a key installation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kernel {
    Installs,
    /// It has no TCP MD5 support.
    Unsupported,
    /// `setsockopt` fails: tcp(7)'s `TCP_MD5SIG` needs option memory, and
    /// socket(7)'s `optmem_max` bounds it (ENOMEM).
    OutOfMemory,
}

struct FakeMd5(Mutex<Kernel>);

impl TcpMd5Port for FakeMd5 {
    fn install(&self, _: BorrowedFd<'_>, _: IpAddr, _: &TcpMd5Key) -> Result<(), TcpMd5Error> {
        match *self.0.lock().unwrap() {
            Kernel::Installs => Ok(()),
            Kernel::Unsupported => Err(TcpMd5Error::Unsupported(TcpMd5Unsupported::Platform)),
            Kernel::OutOfMemory => Err(TcpMd5Error::Os(std::io::ErrorKind::OutOfMemory.into())),
        }
    }
    fn remove(&self, _: BorrowedFd<'_>, _: IpAddr) -> Result<(), TcpMd5Error> {
        Ok(())
    }
}

/// A disk that is full while the flag is set.
struct Full(Arc<AtomicBool>);

impl Disk for Full {
    fn sync_file(&self, file: &std::fs::File) -> std::io::Result<()> {
        if self.0.load(Ordering::SeqCst) {
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        OsDisk.sync_file(file)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        OsDisk.rename(from, to)
    }
    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        OsDisk.sync_dir(dir)
    }
}

/// The command processor, with no peer configured and the BGP listener bound.
struct Daemon {
    state: Arc<RwLock<DaemonState>>,
    commands: mpsc::Sender<DaemonCommand>,
    keys: Arc<ListenerKeys<FakeMd5>>,
    incoming: Arc<RwLock<HashMap<IpAddr, mpsc::Sender<SessionCommand>>>>,
    spawned: Arc<Mutex<Vec<IpAddr>>>,
    dir: tempfile::TempDir,
    metrics: metrics_util::debugging::Snapshotter,
    /// The tests run on one thread, the command processor included.
    _recording: metrics::LocalRecorderGuard<'static>,
    _listener: BgpListener<FakeMd5>,
}

impl Daemon {
    async fn start(disk: Arc<dyn Disk>) -> Self {
        let recorder: &'static _ =
            Box::leak(Box::new(metrics_util::debugging::DebuggingRecorder::new()));
        let recording = metrics::set_default_local_recorder(recorder);
        let cfg: config::Config = toml::from_str(
            "[daemon]\nlocal_as = 64511\nbgp_id = \"192.0.2.1\"\nfib_install = false\n",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = DynamicPeerStore::on(OwnerOnlyFile::on(dir.path().join("peers.toml"), disk));
        let spawned = Arc::new(Mutex::new(Vec::new()));
        let spawn_fn = {
            let spawned = Arc::clone(&spawned);
            move |cfg: SessionConfig| {
                spawned.lock().unwrap().push(cfg.peer_addr.ip());
                Idle(mpsc::channel(16).0)
            }
        };
        let (state, _events, event_tx, stop_senders, incoming, _) =
            build_daemon(&cfg, spawn_fn.clone()).await;
        state.write().await.peer_persistence =
            PeerPersistence::with_sidecar(&[], &Default::default());
        let keys = Arc::new(ListenerKeys::new(FakeMd5(Mutex::new(Kernel::Installs))));
        let listener = BgpListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            Arc::clone(&keys),
        )
        .unwrap();
        let (commands, command_rx) = mpsc::channel(8);
        tokio::spawn(run_command_processor(
            command_rx,
            Arc::clone(&state),
            stop_senders,
            Arc::clone(&incoming),
            Arc::clone(&keys),
            event_tx,
            spawn_fn,
            SpawnConfig {
                close_drains: ironbgp_session::transport::CloseDrains::default(),
                local_as: 64511,
                local_bgp_id: cfg.daemon.bgp_id,
                hold_time: 90,
                graceful_restart_time: 0,
                first_open_restart: SpawnConfig::first_open_restart(&cfg),
                first_open_forwarding: SpawnConfig::first_open_forwarding(&cfg),
                confederation_id: None,
                md5_enforcement: cfg.daemon.tcp_md5_enforcement.into(),
            },
            Some(Arc::new(store)),
        ));
        Self {
            state,
            commands,
            keys,
            incoming,
            spawned,
            dir,
            metrics: recorder.snapshotter(),
            _recording: recording,
            _listener: listener,
        }
    }

    /// Calls the RPC, with the handler's commands going to `commands`.
    fn call_through(
        &self,
        commands: mpsc::Sender<DaemonCommand>,
        peer: IpAddr,
        md5: &str,
    ) -> tokio::task::JoinHandle<Result<Response<AddPeerResponse>, Status>> {
        let service =
            grpc::peer_service_for_tests(Arc::clone(&self.state), commands, Arc::default());
        let request = AddPeerRequest {
            address: peer.to_string(),
            remote_as: 64496,
            md5_password: md5.into(),
            ..Default::default()
        };
        tokio::spawn(async move { service.add_peer(Request::new(request)).await })
    }

    fn call(
        &self,
        peer: IpAddr,
        md5: &str,
    ) -> tokio::task::JoinHandle<Result<Response<AddPeerResponse>, Status>> {
        self.call_through(self.commands.clone(), peer, md5)
    }

    async fn add(&self, peer: IpAddr, md5: &str) -> Result<Persistence, Status> {
        answer(self.call(peer, md5)).await
    }

    /// The peers the sidecar file holds, read as a restart would.
    fn saved(&self) -> Vec<IpAddr> {
        let store = DynamicPeerStore::new(self.dir.path().join("peers.toml"));
        let peers = store.contents().unwrap().peers;
        peers.iter().map(|p| p.address).collect()
    }

    async fn configured(&self, peer: IpAddr) -> bool {
        let s = self.state.read().await;
        s.rib.peer_remote_as.contains_key(&peer) && s.adj_ribs_in.contains_key(&peer)
    }

    /// Whether any metric has a series of `peer`.
    fn has_series(&self, peer: IpAddr) -> bool {
        let peer = peer.to_string();
        self.metrics
            .snapshot()
            .into_vec()
            .iter()
            .any(|(key, ..)| key.key().labels().any(|l| l.value() == peer))
    }

    /// Nothing of `peer` is left anywhere an add puts something.
    async fn assert_no_trace(&self, peer: IpAddr) {
        assert!(!self.configured(peer).await, "in the routing state");
        assert!(!self.spawned.lock().unwrap().contains(&peer), "a session");
        assert!(
            !self.incoming.read().await.contains_key(&peer),
            "inbound connections are routed"
        );
        assert!(self.keys.configured(peer).is_none(), "a listener key");
        assert!(!self.saved().contains(&peer), "saved");
        // Only removing a peer drops its series, and this one is not there to
        // be removed.
        assert!(!self.has_series(peer), "metrics");
    }
}

async fn answer(
    call: tokio::task::JoinHandle<Result<Response<AddPeerResponse>, Status>>,
) -> Result<Persistence, Status> {
    let result = tokio::time::timeout(TIMEOUT, call)
        .await
        .expect("AddPeer never answered")
        .unwrap();
    result.map(|r| r.into_inner().persistence())
}

#[tokio::test]
async fn a_key_the_listener_cannot_take_refuses_the_peer() {
    for kernel in [Kernel::Unsupported, Kernel::OutOfMemory] {
        let daemon = Daemon::start(Arc::new(OsDisk)).await;
        *daemon.keys.port().0.lock().unwrap() = kernel;

        let refused = daemon.add(PEER, "secret").await.expect_err("accepted");

        assert_eq!(refused.code(), Code::Internal, "{kernel:?}: {refused:?}");
        let message = refused.message();
        assert!(
            message.contains("192.0.2.2 was not added") && message.contains("TCP MD5"),
            "{kernel:?}: {message}"
        );
        assert!(!message.contains("secret"), "{message}");
        daemon.assert_no_trace(PEER).await;

        // The refusal left nothing in the way of another try.
        *daemon.keys.port().0.lock().unwrap() = Kernel::Installs;
        daemon.add(PEER, "secret").await.unwrap();
        assert!(daemon.configured(PEER).await);
        assert!(daemon.has_series(PEER), "an added peer has its metrics");
    }
}

#[tokio::test]
async fn a_peer_that_cannot_be_saved_is_refused() {
    let full = Arc::new(AtomicBool::new(true));
    let daemon = Daemon::start(Arc::new(Full(Arc::clone(&full)))).await;

    let refused = daemon.add(PEER, "secret").await.expect_err("accepted");

    assert_eq!(refused.code(), Code::Internal, "{refused:?}");
    assert!(
        refused.message().contains("192.0.2.2 was not added")
            && refused.message().contains("could not be saved"),
        "{refused:?}"
    );
    daemon.assert_no_trace(PEER).await;

    full.store(false, Ordering::SeqCst);
    assert_eq!(
        daemon.add(PEER, "secret").await.unwrap(),
        Persistence::Durable
    );
    assert!(daemon.configured(PEER).await);
    assert_eq!(daemon.saved(), [PEER]);
}

/// A restart goes back to the config file's entry whatever the sidecar holds,
/// and the answer says so (EPHEMERAL). Refusing would keep a peer removed at
/// runtime out until the restart, for a file that decides nothing.
#[tokio::test]
async fn a_peer_the_config_file_names_is_added_even_if_it_cannot_be_saved() {
    let daemon = Daemon::start(Arc::new(Full(Arc::new(AtomicBool::new(true))))).await;
    let named: config::PeerConfig =
        toml::from_str("address = \"192.0.2.2\"\nremote_as = 64496\n").unwrap();
    daemon.state.write().await.peer_persistence =
        PeerPersistence::with_sidecar(&[named], &Default::default());

    assert_eq!(daemon.add(PEER, "").await.unwrap(), Persistence::Ephemeral);
    assert!(daemon.configured(PEER).await);
}

/// The handler sees no removal, and one begins before the command is taken.
#[tokio::test]
async fn a_removal_that_overtakes_the_add_refuses_it() {
    let daemon = Daemon::start(Arc::new(OsDisk)).await;
    daemon.add(PEER, "").await.unwrap();
    let (commands, mut queue) = mpsc::channel(1);
    let call = daemon.call_through(commands, PEER, "");
    let command = queue.recv().await.unwrap();

    daemon.state.write().await.pending_removal.insert(PEER);
    daemon.commands.send(command).await.ok().unwrap();

    let refused = answer(call).await.expect_err("accepted");
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused:?}");
    assert!(
        refused.message().contains("removal is in progress"),
        "{refused:?}"
    );
}

#[tokio::test]
async fn adding_a_configured_peer_again_is_ok_and_changes_nothing() {
    let daemon = Daemon::start(Arc::new(OsDisk)).await;
    daemon.add(PEER, "").await.unwrap();
    assert_eq!(daemon.add(PEER, "key").await.unwrap(), Persistence::Durable);
    assert_eq!(*daemon.spawned.lock().unwrap(), [PEER]);
    assert!(daemon.keys.configured(PEER).is_none());
}

/// OK says the peer is saved and configured, so it cannot come before.
#[tokio::test]
async fn the_answer_waits_until_the_peer_is_saved_and_added() {
    let (disk, held) = held_disk::gate();
    let daemon = Daemon::start(disk).await;
    let call = daemon.call(PEER, "");

    tokio::time::timeout(TIMEOUT, held.reached()).await.unwrap();
    assert!(!call.is_finished(), "answered before the peer was saved");
    assert!(
        !daemon.configured(PEER).await,
        "applied before it was saved"
    );
    held.release();

    assert_eq!(answer(call).await.unwrap(), Persistence::Durable);
    assert_eq!(daemon.saved(), [PEER]);
    assert!(daemon.configured(PEER).await);
}

/// A caller whose deadline passes meanwhile gets no answer. The add is still
/// finished whole, live and saved, and calling again learns so.
#[tokio::test]
async fn a_caller_that_gives_up_leaves_a_whole_add() {
    let (disk, held) = held_disk::gate();
    let daemon = Daemon::start(disk).await;
    let call = daemon.call(PEER, "");
    tokio::time::timeout(TIMEOUT, held.reached()).await.unwrap();
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    held.release();

    assert_eq!(daemon.add(PEER, "").await.unwrap(), Persistence::Durable);
    assert_eq!(daemon.saved(), [PEER]);
    assert_eq!(*daemon.spawned.lock().unwrap(), [PEER], "added once");
}

/// At shutdown, the add in hand is finished and answered; one still queued
/// behind the shutdown is not applied, and its caller hears that the daemon
/// stopped instead of waiting for good.
#[tokio::test]
async fn an_add_queued_behind_the_shutdown_is_answered_unavailable() {
    let (disk, held) = held_disk::gate();
    let daemon = Daemon::start(disk).await;
    let first = daemon.call(PEER, "");
    tokio::time::timeout(TIMEOUT, held.reached()).await.unwrap();
    let (quiesced, done) = oneshot::channel();
    daemon
        .commands
        .send(DaemonCommand::Quiesce(quiesced))
        .await
        .ok()
        .unwrap();
    let before = daemon.commands.capacity();
    let second = daemon.call(OTHER, "");
    tokio::time::timeout(TIMEOUT, async {
        while daemon.commands.capacity() == before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the second add was never queued");
    held.release();

    answer(first).await.expect("the add in hand");
    done.await.unwrap();
    let lost = answer(second).await.expect_err("accepted");
    assert_eq!(lost.code(), Code::Unavailable, "{lost:?}");
    assert!(lost.message().contains("may or may not"), "{lost:?}");
    daemon.assert_no_trace(OTHER).await;
}
