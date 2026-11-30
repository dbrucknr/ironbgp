//! What survives a restart of the real `pathvectord` binary: one test per row,
//! or group of rows, of the matrix in `pathvectord/PERSISTENCE.md`.
//!
//! Each test starts the daemon, changes it over the management API, kills it
//! (SIGKILL, as in a crash), starts it again on the same files and looks at
//! what it does. Where a change affects what a peer is sent, the evidence is
//! the messages a peer on loopback receives, not what an RPC reports.

use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use futures::{SinkExt as _, StreamExt as _};
use pathvector_client::{
    DaemonClient as _, PathvectorClient,
    types::{AddPeerParams, DaemonInstanceId, Origin, OriginateRouteParams, PolicyDirection},
};
use pathvector_session::{
    framing::BgpCodec,
    message::{
        BgpMessage, Capability, GracefulRestartFamily, OpenMessage, PathAttribute, Prefix,
        UpdateMessage,
    },
};
use pathvector_types::{AfiSafi, AsPath, Asn};
use tokio::net::{TcpListener, TcpStream, tcp::OwnedReadHalf, tcp::OwnedWriteHalf};
use tokio_util::codec::{FramedRead, FramedWrite};

const TIMEOUT: Duration = Duration::from_secs(20);
/// How long to listen when asserting that nothing arrives.
const QUIET: Duration = Duration::from_millis(1500);
const PEER_AS: u16 = 65002;
const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

// ── The daemon under test ────────────────────────────────────────────────────

/// A directory holding one daemon's config file and sidecar.
struct Site {
    dir: tempfile::TempDir,
    /// The `[[peers]]` tables of the config file.
    peers: String,
}

impl Site {
    fn new(peers: impl Into<String>) -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            peers: peers.into(),
        }
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("config.toml")
    }

    fn sidecar(&self) -> PathBuf {
        self.dir.path().join("dynamic_peers.toml")
    }

    fn sidecar_text(&self) -> String {
        std::fs::read_to_string(self.sidecar()).unwrap_or_default()
    }

    /// Waits until the sidecar satisfies `done`: the RPC that changes it
    /// answers before it is written.
    async fn wait_for_sidecar(&self, done: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !done(&self.sidecar_text()) {
            assert!(
                Instant::now() < deadline,
                "sidecar never got there:\n{}",
                self.sidecar_text()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Writes the config file. Only the management port differs between
    /// starts.
    fn write_config(&self, grpc_port: u16) {
        // A FIB table nothing else uses: on Linux with enough privilege the
        // daemon removes BGP routes from its table at startup.
        let text = format!(
            "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\nlocal_ipv6 = \"2001:db8::1\"\n\
             grpc_port = {grpc_port}\nbgp_port = 0\nfib_table = 4242\n\
             graceful_restart_time = 120\n\n{}",
            self.peers
        );
        std::fs::write(self.config(), text).unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pathvectord"));
        command.arg(self.config()).env("RUST_LOG", "info");
        command
    }

    /// Starts the daemon and waits until its management API answers.
    async fn start(&self) -> Daemon {
        let grpc_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        self.write_config(grpc_port);
        let log = self.dir.path().join("daemon.log");
        let out = std::fs::File::create(&log).unwrap();
        let child = self
            .command()
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap();
        let client = PathvectorClient::connect(format!("http://127.0.0.1:{grpc_port}")).unwrap();
        let mut daemon = Daemon { child, client, log };

        let deadline = Instant::now() + TIMEOUT;
        while daemon.client.list_peers().await.is_err() {
            let exited = daemon.child.try_wait().unwrap();
            assert!(
                exited.is_none() && Instant::now() < deadline,
                "the daemon did not come up ({exited:?}):\n{}",
                daemon.log_text()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        daemon
    }

    /// Runs the daemon expecting it to give up at startup.
    fn run_to_exit(&self) -> Output {
        self.write_config(0);
        let mut child = self
            .command()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                panic!("the daemon kept running");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }

    /// `pathvectord sidecar <command> <config> [backup]`.
    fn sidecar_command(&self, command: &str, backup: Option<&Path>) -> Output {
        Command::new(env!("CARGO_BIN_EXE_pathvectord"))
            .args(["sidecar", command])
            .arg(self.config())
            .args(backup)
            .output()
            .unwrap()
    }
}

struct Daemon {
    child: Child,
    client: PathvectorClient,
    log: PathBuf,
}

impl Daemon {
    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// SIGKILL: the daemon gets no chance to write anything on the way out.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    /// The peers the daemon has, with their remote AS.
    async fn peers(&mut self) -> BTreeSet<(IpAddr, u32)> {
        self.client
            .list_peers()
            .await
            .unwrap()
            .into_iter()
            .map(|p| (p.address, p.remote_as))
            .collect()
    }

    /// Waits until the daemon has, or no longer has, `address`.
    async fn wait_for_peer(&mut self, address: IpAddr, present: bool) {
        let deadline = Instant::now() + TIMEOUT;
        while self.peers().await.iter().any(|p| p.0 == address) != present {
            assert!(Instant::now() < deadline, "{address}: present != {present}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn originated(&mut self) -> (DaemonInstanceId, Vec<String>) {
        let originated = self.client.originated_routes().await.unwrap();
        let mut prefixes: Vec<String> = originated.routes.into_iter().map(|r| r.prefix).collect();
        prefixes.sort();
        (originated.daemon_instance_id.unwrap(), prefixes)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ── The peer on loopback ─────────────────────────────────────────────────────

struct FakePeer(TcpListener);

impl FakePeer {
    async fn bind() -> Self {
        Self(TcpListener::bind("127.0.0.1:0").await.unwrap())
    }

    /// A `[[peers]]` table for this peer, with `extra` lines.
    fn table(&self, extra: &str) -> String {
        format!(
            "[[peers]]\naddress = \"127.0.0.1\"\nport = {}\nremote_as = {PEER_AS}\n{extra}\n",
            self.0.local_addr().unwrap().port()
        )
    }

    /// Accepts the daemon's next connection and completes the handshake.
    async fn accept(&self) -> Session {
        let (stream, _) = tokio::time::timeout(TIMEOUT, self.0.accept())
            .await
            .expect("the daemon never dialled the peer")
            .unwrap();
        Session::establish(stream).await
    }
}

/// What the daemon announced, by family.
type Announced = BTreeSet<String>;

struct Session {
    daemon_open: OpenMessage,
    reader: FramedRead<OwnedReadHalf, BgpCodec>,
    writer: FramedWrite<OwnedWriteHalf, BgpCodec>,
}

impl Session {
    async fn establish(stream: TcpStream) -> Self {
        let (r, w) = stream.into_split();
        let mut reader = FramedRead::new(r, BgpCodec::new());
        let mut writer = FramedWrite::new(w, BgpCodec::new());
        let Some(Ok(BgpMessage::Open(daemon_open))) =
            tokio::time::timeout(TIMEOUT, reader.next()).await.unwrap()
        else {
            panic!("expected an OPEN from the daemon");
        };
        let families = [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST];
        writer
            .send(BgpMessage::Open(OpenMessage {
                version: 4,
                my_as: PEER_AS,
                hold_time: 90,
                bgp_id: Ipv4Addr::new(10, 0, 0, 2),
                capabilities: vec![
                    Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
                    Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
                    Capability::FourByteAsn(u32::from(PEER_AS)),
                    Capability::RouteRefresh,
                    Capability::GracefulRestart {
                        restart_flags: 0,
                        restart_time: 120,
                        families: families
                            .into_iter()
                            .map(|afi_safi| GracefulRestartFamily {
                                afi_safi,
                                forwarding_preserved: true,
                            })
                            .collect(),
                    },
                ],
            }))
            .await
            .unwrap();
        writer.send(BgpMessage::Keepalive).await.unwrap();
        let mut session = Self {
            daemon_open,
            reader,
            writer,
        };
        assert!(matches!(session.recv().await, BgpMessage::Keepalive));
        session
    }

    async fn recv(&mut self) -> BgpMessage {
        tokio::time::timeout(TIMEOUT, self.reader.next())
            .await
            .expect("timed out waiting for the daemon")
            .expect("the daemon closed the connection")
            .expect("decode error")
    }

    async fn next_update(&mut self) -> UpdateMessage {
        loop {
            match self.recv().await {
                BgpMessage::Update(update) => return update,
                BgpMessage::Keepalive | BgpMessage::RouteRefresh(_) => {}
                other => panic!("expected an UPDATE, got {other:?}"),
            }
        }
    }

    /// Reads the initial update: what was announced before both families'
    /// End-of-RIB markers.
    async fn initial_update(&mut self) -> Announced {
        let mut announced = Announced::new();
        let (mut v4_done, mut v6_done) = (false, false);
        while !(v4_done && v6_done) {
            let update = self.next_update().await;
            let v6_end = matches!(
                &update.attributes[..],
                [PathAttribute::MpUnreachNlri(u)]
                    if u.afi_safi == AfiSafi::IPV6_UNICAST && u.prefixes.is_empty()
            );
            if update.withdrawn.is_empty()
                && update.attributes.is_empty()
                && update.announced.is_empty()
            {
                v4_done = true;
            } else if v6_end {
                v6_done = true;
            } else {
                collect(&update, &mut announced);
            }
        }
        announced
    }

    /// Reads until all of `expected` has been announced.
    async fn expect_announced(&mut self, expected: &[&str]) {
        let mut announced = Announced::new();
        while !expected.iter().all(|p| announced.contains(*p)) {
            let update = self.next_update().await;
            collect(&update, &mut announced);
        }
    }

    /// Everything announced in the next [`QUIET`] period.
    async fn announced_while_quiet(&mut self) -> Announced {
        let mut announced = Announced::new();
        let deadline = tokio::time::Instant::now() + QUIET;
        while let Ok(message) = tokio::time::timeout_at(deadline, self.reader.next()).await {
            match message.expect("the daemon closed the connection").unwrap() {
                BgpMessage::Update(update) => collect(&update, &mut announced),
                BgpMessage::Keepalive | BgpMessage::RouteRefresh(_) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        announced
    }

    async fn announce(&mut self, prefix: &str) {
        self.writer
            .send(BgpMessage::Update(UpdateMessage {
                withdrawn: vec![],
                attributes: vec![
                    PathAttribute::Origin(pathvector_types::Origin::Igp),
                    PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(u32::from(
                        PEER_AS,
                    ))])),
                    PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
                ],
                announced: vec![prefix.parse().unwrap()],
            }))
            .await
            .unwrap();
    }

    /// The F bit of each family the daemon's OPEN lists.
    fn forwarding_state_bits(&self) -> Vec<bool> {
        self.daemon_open
            .capabilities
            .iter()
            .find_map(|c| match c {
                Capability::GracefulRestart { families, .. } => {
                    Some(families.iter().map(|f| f.forwarding_preserved).collect())
                }
                _ => None,
            })
            .expect("the daemon's OPEN has a Graceful Restart capability")
    }
}

fn collect(update: &UpdateMessage, announced: &mut Announced) {
    announced.extend(update.announced.iter().map(ToString::to_string));
    for attribute in &update.attributes {
        if let PathAttribute::MpReachNlri(reach) = attribute {
            announced.extend(reach.prefixes.iter().map(|p| match p {
                Prefix::V4(n) => n.to_string(),
                Prefix::V6(n) => n.to_string(),
            }));
        }
    }
}

fn route(prefix: &str) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: "192.0.2.1".to_owned(),
        origin: Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
    }
}

fn ip(address: &str) -> IpAddr {
    address.parse().unwrap()
}

fn dynamic_peer(address: &str, remote_as: u32) -> AddPeerParams {
    AddPeerParams {
        address: ip(address),
        remote_as,
        port: None,
        import_default: None,
        export_default: None,
        md5_password: None,
    }
}

fn static_peer(address: &str, remote_as: u32) -> String {
    format!("[[peers]]\naddress = \"{address}\"\nremote_as = {remote_as}\n")
}

// ── The matrix ───────────────────────────────────────────────────────────────

/// `AddPeer` and `RemovePeer`: saved for dynamic peers; the config file
/// decides about the peers it names. A dynamic peer's stored policy goes with
/// it.
#[tokio::test]
async fn dynamic_peer_changes_survive_a_restart() {
    let site = Site::new(static_peer("192.0.2.10", 65010) + &static_peer("192.0.2.11", 65011));
    let mut daemon = site.start().await;

    daemon
        .client
        .add_peer(AddPeerParams {
            export_default: Some(false),
            ..dynamic_peer("192.0.2.20", 65020)
        })
        .await
        .unwrap();
    daemon.wait_for_peer(ip("192.0.2.20"), true).await;
    // A later policy change is saved beside the peer, not written into it.
    daemon
        .client
        .set_export_default("192.0.2.20", true)
        .await
        .unwrap();
    daemon
        .client
        .add_peer(dynamic_peer("192.0.2.21", 65021))
        .await
        .unwrap();
    daemon.wait_for_peer(ip("192.0.2.21"), true).await;
    daemon.client.remove_peer(ip("192.0.2.21")).await.unwrap();
    daemon.wait_for_peer(ip("192.0.2.21"), false).await;

    // A static peer removed at runtime, and another removed and added back
    // with other settings.
    daemon.client.remove_peer(ip("192.0.2.10")).await.unwrap();
    daemon.client.remove_peer(ip("192.0.2.11")).await.unwrap();
    daemon.wait_for_peer(ip("192.0.2.10"), false).await;
    daemon.wait_for_peer(ip("192.0.2.11"), false).await;
    daemon
        .client
        .add_peer(dynamic_peer("192.0.2.11", 64999))
        .await
        .unwrap();
    site.wait_for_sidecar(|t| t.contains("192.0.2.11") && !t.contains("192.0.2.21"))
        .await;
    assert!(site.sidecar_text().starts_with("version = 1\n"));
    assert!(site.sidecar_text().contains("export_default = \"reject\""));
    daemon.kill();

    let mut daemon = site.start().await;
    assert_eq!(
        daemon.peers().await,
        BTreeSet::from([
            (ip("192.0.2.10"), 65010),
            (ip("192.0.2.11"), 65011),
            (ip("192.0.2.20"), 65020),
        ])
    );
    let stored = daemon.client.list_stored_policies().await.unwrap();
    assert_eq!(
        stored
            .iter()
            .map(|p| (p.peer, p.accept))
            .collect::<Vec<_>>(),
        [(ip("192.0.2.20"), true)]
    );
    daemon.client.remove_peer(ip("192.0.2.20")).await.unwrap();
    site.wait_for_sidecar(|t| !t.contains("192.0.2.20")).await;
    assert!(
        daemon
            .client
            .list_stored_policies()
            .await
            .unwrap()
            .is_empty()
    );
}

/// `OriginateRoute(s)` and `WithdrawOriginatedRoute(s)`: nothing originated
/// survives, the instance ID says so, and the controller sends its set again.
///
/// It also records what a Graceful Restart peer sees. RFC 4724 §4.2: if the F
/// bit for a family is not set in the capability received on re-establishment,
/// "the Receiving Speaker MUST immediately remove all the stale routes from
/// the peer that it is retaining for that address family". §4: End-of-RIB
/// follows the initial update "including the case when there is no update to
/// send". So the peer drops what it retained as the session comes back, before
/// anything can be replayed.
#[tokio::test]
async fn originated_routes_are_lost_and_the_instance_id_changes() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table("export_default = \"accept\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    assert!(session.initial_update().await.is_empty());

    let (first_instance, none) = daemon.originated().await;
    assert!(none.is_empty());
    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();
    daemon
        .client
        .originate_routes(vec![route("203.0.113.0/24"), route("203.0.113.128/25")])
        .await
        .unwrap();
    daemon
        .client
        .originate_route(route("2001:db8:100::/48"))
        .await
        .unwrap();
    session
        .expect_announced(&[
            "198.51.100.0/24",
            "203.0.113.0/24",
            "203.0.113.128/25",
            "2001:db8:100::/48",
        ])
        .await;
    daemon
        .client
        .withdraw_originated_route("203.0.113.128/25")
        .await
        .unwrap();
    daemon
        .client
        .withdraw_originated_routes(vec!["203.0.113.0/24".to_owned()])
        .await
        .unwrap();
    // IPv6 originated routes are not listed (issue #120).
    assert_eq!(
        daemon.originated().await,
        (first_instance.clone(), vec!["198.51.100.0/24".to_owned()])
    );
    daemon.kill();

    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
    assert_eq!(session.initial_update().await, Announced::new());
    assert!(session.announced_while_quiet().await.is_empty());
    let (second_instance, none) = daemon.originated().await;
    assert!(none.is_empty());
    assert_ne!(second_instance, first_instance);

    // The replay: the whole desired set again.
    daemon
        .client
        .originate_routes(vec![route("198.51.100.0/24"), route("2001:db8:100::/48")])
        .await
        .unwrap();
    session
        .expect_announced(&["198.51.100.0/24", "2001:db8:100::/48"])
        .await;
    assert_eq!(daemon.originated().await.0, second_instance);
}

/// Waits until the daemon has accepted a route from the loopback peer, or
/// asserts that it only received it.
async fn expect_import(daemon: &mut Daemon, accepted: bool) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let state = daemon.client.get_peer(LOOPBACK).await.unwrap();
        // `received` is counted before policy, `accepted` after.
        if state.prefixes_received == 1 && state.prefixes_accepted == u32::from(accepted) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "received {} accepted {}",
            state.prefixes_received,
            state.prefixes_accepted
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `SetImportDefault` and `SetExportDefault` are saved: an acknowledged
/// restriction on a peer the config file leaves open is still in force after a
/// crash, in both directions. `SoftReset` has nothing to keep.
#[tokio::test]
async fn an_acknowledged_restriction_survives_a_restart() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table("import_default = \"accept\"\nexport_default = \"accept\""));

    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;
    daemon
        .client
        .set_import_default("127.0.0.1", false)
        .await
        .unwrap();
    daemon
        .client
        .set_export_default("127.0.0.1", false)
        .await
        .unwrap();
    daemon.client.soft_reset(LOOPBACK, "ipv4").await.unwrap();
    // Saved by the time the calls returned: no waiting before the kill.
    daemon.kill();

    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    assert!(session.initial_update().await.is_empty());
    session.announce("192.0.2.128/25").await;
    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();
    assert!(session.announced_while_quiet().await.is_empty());
    expect_import(&mut daemon, false).await;

    // Clearing the export restriction returns to the config file, durably.
    daemon
        .client
        .clear_stored_policy(LOOPBACK, PolicyDirection::Export)
        .await
        .unwrap();
    session.expect_announced(&["198.51.100.0/24"]).await;
    daemon.kill();

    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;
    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();
    session.expect_announced(&["198.51.100.0/24"]).await;
    let stored: Vec<_> = daemon
        .client
        .list_stored_policies()
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.direction, p.accept))
        .collect();
    assert_eq!(stored, [(PolicyDirection::Import, false)]);
}

/// A change that cannot be saved fails, and the running policy and the next
/// start are as before.
#[tokio::test]
async fn a_restriction_that_cannot_be_saved_fails_the_call() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table("export_default = \"accept\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;
    // A directory where the sidecar's temporary file goes.
    std::fs::create_dir(site.sidecar().with_extension("tmp")).unwrap();

    let refused = daemon.client.set_export_default("127.0.0.1", false).await;

    let error = refused.unwrap_err().to_string();
    assert!(error.contains("not saved"), "{error}");
    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();
    session.expect_announced(&["198.51.100.0/24"]).await;
    assert!(
        daemon
            .client
            .list_stored_policies()
            .await
            .unwrap()
            .is_empty()
    );
}

/// The config file changes while the daemon is down: a stored permission does
/// not outlast a new restriction in the file, and the daemon says so.
#[tokio::test]
async fn a_config_file_restriction_added_later_wins_over_a_stored_permission() {
    let peer = FakePeer::bind().await;
    let mut site = Site::new(peer.table("export_default = \"accept\""));
    let mut daemon = site.start().await;
    peer.accept().await.initial_update().await;
    daemon
        .client
        .set_export_default("127.0.0.1", true)
        .await
        .unwrap();
    daemon.kill();

    site.peers = peer.table("export_default = \"reject\"");
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;
    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();

    assert!(session.announced_while_quiet().await.is_empty());
    let stored = daemon.client.list_stored_policies().await.unwrap();
    assert_eq!(stored[0].in_force_ipv4, Some(false));
    assert!(stored[0].definition_changed);
    assert!(
        daemon.log_text().contains("reject wins"),
        "{}",
        daemon.log_text()
    );
}

/// A maximum-prefix latch is not saved: a restart lets the session back.
#[tokio::test]
async fn a_max_prefix_latch_is_cleared_by_a_restart() {
    let peer = FakePeer::bind().await;
    let site = Site::new(
        peer.table("import_default = \"accept\"\nmax_prefixes_v4 = 1\nconnect_retry_time = 1"),
    );

    let daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;
    session.announce("192.0.2.0/25").await;
    session.announce("192.0.2.128/25").await;
    loop {
        match session.recv().await {
            BgpMessage::Notification(_) => break,
            BgpMessage::Keepalive | BgpMessage::Update(_) => {}
            other => panic!("expected a NOTIFICATION, got {other:?}"),
        }
    }
    // Three connect-retry times with no dial.
    assert!(
        tokio::time::timeout(Duration::from_secs(3), peer.0.accept())
            .await
            .is_err(),
        "a latched session must not reconnect"
    );
    daemon.kill();

    let _daemon = site.start().await;
    peer.accept().await.initial_update().await;
}

// ── The sidecar at startup ───────────────────────────────────────────────────

#[tokio::test]
async fn an_unversioned_sidecar_is_loaded_and_migrated_by_the_next_change() {
    let site = Site::new("");
    std::fs::write(
        site.sidecar(),
        "[[peers]]\naddress = \"192.0.2.20\"\nport = 179\nremote_as = 65020\n\
         is_rr_client = false\nnext_hop_self = false\n",
    )
    .unwrap();

    let mut daemon = site.start().await;
    assert_eq!(
        daemon.peers().await,
        BTreeSet::from([(ip("192.0.2.20"), 65020)])
    );
    daemon
        .client
        .add_peer(dynamic_peer("192.0.2.21", 65021))
        .await
        .unwrap();
    site.wait_for_sidecar(|t| t.starts_with("version = 1\n") && t.contains("192.0.2.21"))
        .await;
    daemon.kill();

    let mut daemon = site.start().await;
    assert_eq!(daemon.peers().await.len(), 2);
}

#[test]
fn a_damaged_or_newer_sidecar_stops_the_start() {
    let cases = [
        ("", "no `peers` list"),
        ("[[peers]]\naddress = \"192.0.2.", "not valid TOML"),
        ("version = 2\npeers = []\n", "newer than this pathvectord"),
        (
            "version = 1\n[[peers]]\naddress = \"192.0.2.20\"\nremote_as = 0\n",
            "AS 0",
        ),
    ];
    for (text, why) in cases {
        let site = Site::new("");
        std::fs::write(site.sidecar(), text).unwrap();

        let out = site.run_to_exit();

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{text:?}");
        assert!(stderr.contains(why), "{text:?}: {stderr}");
        assert!(stderr.contains("dynamic_peers.toml"), "{stderr}");
        assert_eq!(site.sidecar_text(), text, "the file must be left alone");
    }
}

/// Export, lose the sidecar to damage, restore, start.
#[tokio::test]
async fn an_exported_backup_restores_the_dynamic_peers() {
    let site = Site::new("");
    let backup = site.dir.path().join("backup.toml");
    let mut daemon = site.start().await;
    daemon
        .client
        .add_peer(dynamic_peer("192.0.2.20", 65020))
        .await
        .unwrap();
    site.wait_for_sidecar(|t| t.contains("192.0.2.20")).await;

    // Exporting needs no stop.
    let out = site.sidecar_command("export", Some(&backup));
    assert!(out.status.success(), "{out:?}");
    daemon.kill();

    std::fs::write(site.sidecar(), "garbage").unwrap();
    assert!(!site.sidecar_command("check", None).status.success());
    assert!(!site.run_to_exit().status.success());

    let out = site.sidecar_command("restore", Some(&backup));
    assert!(out.status.success(), "{out:?}");
    assert!(site.sidecar_command("check", None).status.success());

    let mut daemon = site.start().await;
    assert_eq!(
        daemon.peers().await,
        BTreeSet::from([(ip("192.0.2.20"), 65020)])
    );
}
