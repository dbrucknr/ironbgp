//! Where session recovery (#164), management access control (#232),
//! supervision and readiness (#235) and persistence (#237) meet, against the
//! real `pathvectord` binary. Each test needs at least two of them, so none
//! could be written on any one of those branches.

mod common;

use std::{
    io::{Read as _, Write as _},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    process::{Child, Stdio},
    time::{Duration, Instant},
};

use common::*;
use futures::{SinkExt as _, StreamExt as _};
use pathvector_client::{
    ClientTls, DaemonClient as _, PathvectorClient,
    error::ClientError,
    test_pki::{Issued, TestCa},
    types::{AddPeerParams, PolicyDirection, ReplayOutcome},
};
use pathvector_session::{
    framing::BgpCodec,
    message::{BgpMessage, Capability, OpenMessage},
};
use tokio_util::codec::{FramedRead, FramedWrite};

/// Longer than three of the 1 s connect-retry intervals used here, which is
/// also the floor a session applies (#164).
const NO_REDIAL: Duration = Duration::from_millis(3500);

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The status code of one health request, or `None` if nothing answered.
fn readyz(port: u16) -> Option<u16> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(200)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream
        .write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    response.split_whitespace().nth(1)?.parse().ok()
}

/// A daemon this test starts without opening a management connection.
struct Unattended(Child);

impl Unattended {
    fn start(site: &Site) -> Self {
        site.write_config(free_port());
        Self(
            site.command()
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    async fn ready(&mut self, health: u16) {
        let deadline = Instant::now() + TIMEOUT;
        while readyz(health) != Some(200) {
            let exited = self.0.try_wait().unwrap();
            assert!(
                exited.is_none() && Instant::now() < deadline,
                "never ready (exit {exited:?}, last {:?})",
                readyz(health)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Unattended {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn assert_no_dial(peer: &FakePeer, why: &str) {
    assert!(!peer.is_dialled_within(NO_REDIAL).await, "{why}");
}

// ── Stored state under the failure classes (#235, #237) ─────────────────────

/// Corrupt or incompatible stored state is a startup failure: exit status 1,
/// never ready, and nothing dialled first.
#[tokio::test]
async fn bad_stored_state_exits_1_without_ever_being_ready() {
    let cases = [
        "",
        "[[peers]]\naddress = \"192.0.2.",
        "version = 2\npeers = []\n",
        "version = 1\n[[peers]]\naddress = \"192.0.2.20\"\nremote_as = 0\n",
    ];
    for text in cases {
        let peer = FakePeer::bind().await;
        let health = free_port();
        let mut site = Site::new(peer.table("connect_retry_time = 1"));
        site.daemon_lines = format!("health_port = {health}");
        std::fs::write(site.sidecar(), text).unwrap();

        let mut daemon = Unattended::start(&site);
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            assert_ne!(readyz(health), Some(200), "{text:?}: ready");
            if let Some(status) = daemon.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "{text:?}: kept running");
            tokio::time::sleep(Duration::from_millis(5)).await;
        };

        assert_eq!(status.code(), Some(1), "{text:?}");
        assert_no_dial(&peer, "a daemon that cannot read its state dialled a peer").await;
        assert_eq!(site.sidecar_text(), text, "the file must be left alone");
    }
}

// ── Readiness and the controller (#232, #235, #237) ─────────────────────────

/// After a restart that lost originated routes, with a stored restriction and
/// access control in force, the daemon is ready before any management client
/// has connected, let alone replayed.
#[tokio::test]
async fn readiness_does_not_wait_for_a_controller() {
    let health = free_port();
    let mut site = Site::new(static_peer("192.0.2.10", 65010));
    site.daemon_lines = format!("health_port = {health}");

    let mut daemon = site.start().await;
    daemon
        .client
        .set_import_default("192.0.2.10", false)
        .await
        .unwrap();
    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();
    daemon.kill();

    let pki = TestCa::new("cross-feature CA");
    install_tls(&site, &pki);
    site.daemon_lines = format!("health_port = {health}\n{MANAGEMENT_TLS}");
    Unattended::start(&site).ready(health).await;
}

// ── Access control over stored state (#232, #237) ───────────────────────────

const MANAGEMENT_TLS: &str = "[daemon.management.tls]\n\
    certificate = \"server.pem\"\n\
    private_key = \"server.key\"\n\
    client_ca = \"ca.pem\"\n\
    read_clients = [\"dns:viewer.example\"]\n\
    write_clients = [\"dns:operator.example\"]\n";

fn install_tls(site: &Site, ca: &TestCa) {
    let server = ca.server(&["127.0.0.1"]);
    let dir = site.dir.path();
    std::fs::write(dir.join("ca.pem"), ca.certificate()).unwrap();
    std::fs::write(dir.join("server.pem"), server.certificate).unwrap();
    std::fs::write(dir.join("server.key"), server.private_key).unwrap();
}

/// Starts the daemon with mutual TLS and returns it with an operator and a
/// viewer connection.
async fn start_secured(
    site: &Site,
    ca: &TestCa,
) -> (Unattended, PathvectorClient, PathvectorClient) {
    let grpc = free_port();
    site.write_config(grpc);
    let child = site
        .command()
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let connect = |identity: &Issued| {
        let tls = ClientTls::from_pem(
            ca.certificate(),
            identity.certificate.clone(),
            identity.private_key.clone(),
        );
        PathvectorClient::connect_tls(format!("https://127.0.0.1:{grpc}"), &tls).unwrap()
    };
    let mut operator = connect(&ca.client("operator.example"));
    let viewer = connect(&ca.client("viewer.example"));
    let deadline = Instant::now() + TIMEOUT;
    while operator.list_peers().await.is_err() {
        assert!(Instant::now() < deadline, "management never answered");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (Unattended(child), operator, viewer)
}

fn denied(result: &Result<(), ClientError>) -> bool {
    matches!(result, Err(ClientError::Rpc(s)) if s.code() == tonic::Code::PermissionDenied)
}

#[tokio::test]
async fn a_read_only_client_cannot_lift_a_stored_restriction_after_a_restart() {
    let ca = TestCa::new("cross-feature CA");
    let mut site = Site::new(static_peer("192.0.2.10", 65010));
    install_tls(&site, &ca);
    site.daemon_lines = MANAGEMENT_TLS.to_owned();
    let peer = ip("192.0.2.10");

    let (daemon, mut operator, _viewer) = start_secured(&site, &ca).await;
    operator
        .set_import_default("192.0.2.10", false)
        .await
        .unwrap();
    drop(daemon);

    let (daemon, mut operator, mut viewer) = start_secured(&site, &ca).await;
    let stored = viewer.list_stored_policies().await.unwrap();
    assert_eq!(stored.len(), 1, "{stored:?}");
    let before = site.sidecar_text();
    let result = viewer
        .clear_stored_policy(peer, PolicyDirection::Import)
        .await;
    assert!(denied(&result), "{result:?}");
    assert_eq!(site.sidecar_text(), before, "stored state changed");
    assert_eq!(viewer.list_stored_policies().await.unwrap().len(), 1);

    operator
        .clear_stored_policy(peer, PolicyDirection::Import)
        .await
        .unwrap();
    assert!(operator.list_stored_policies().await.unwrap().is_empty());
    drop(daemon);
}

// ── Held sessions (#232, #235, #237) ────────────────────────────────────────

/// Holding sessions for a replay does not hold readiness back: a controller
/// that waits for a ready daemon would otherwise never replay.
#[tokio::test]
async fn a_daemon_holding_its_sessions_is_ready() {
    let peer = FakePeer::bind().await;
    let health = free_port();
    let mut site = Site::new(peer.table("connect_retry_time = 1"));
    site.daemon_lines = format!("health_port = {health}\nreplay_timeout = 600");
    let mut daemon = Unattended::start(&site);
    daemon.ready(health).await;
    assert_no_dial(&peer, "a held peer was dialled").await;
}

#[tokio::test]
async fn a_read_only_client_cannot_release_held_sessions() {
    let ca = TestCa::new("cross-feature CA");
    let peer = FakePeer::bind().await;
    let mut site = Site::new(peer.table("connect_retry_time = 1"));
    install_tls(&site, &ca);
    site.daemon_lines = format!("replay_timeout = 600\n{MANAGEMENT_TLS}");

    let (_daemon, mut operator, mut viewer) = start_secured(&site, &ca).await;
    let originated = viewer.originated_routes().await.unwrap();
    let instance = originated.daemon_instance_id.unwrap();
    let result = viewer.complete_replay(&instance).await.map(drop);
    assert!(denied(&result), "{result:?}");
    assert_no_dial(&peer, "a refused CompleteReplay released the sessions").await;

    let outcome = operator.complete_replay(&instance).await.unwrap();
    assert_eq!(outcome, ReplayOutcome::Released);
    tokio::time::timeout(TIMEOUT, peer.0.accept())
        .await
        .expect("the released session was never dialled")
        .unwrap();
}

// ── Retries and peers that must stay down (#164, #237) ──────────────────────

/// Accepts the daemon's next connection and rejects it with an OPEN from the
/// wrong AS, which #164 retries.
async fn accept_and_provoke_rejection(peer: &FakePeer) {
    // A connection that ends before the daemon's OPEN is a dead daemon's: see
    // `FakePeer::accept`.
    let (open, mut reader, mut writer) = loop {
        let (stream, _) = tokio::time::timeout(TIMEOUT, peer.0.accept())
            .await
            .expect("the daemon never dialled the peer")
            .unwrap();
        let (r, w) = stream.into_split();
        let mut reader = FramedRead::new(r, BgpCodec::new());
        let writer = FramedWrite::new(w, BgpCodec::new());
        let open = tokio::time::timeout(TIMEOUT, reader.next()).await.unwrap();
        if !matches!(open, None | Some(Err(_))) {
            break (open, reader, writer);
        }
    };
    assert!(matches!(open, Some(Ok(BgpMessage::Open(_)))), "{open:?}");
    writer
        .send(BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: PEER_AS + 1,
            hold_time: 90,
            bgp_id: Ipv4Addr::new(10, 0, 0, 2),
            capabilities: vec![Capability::FourByteAsn(u32::from(PEER_AS + 1))],
        }))
        .await
        .unwrap();
    let answer = tokio::time::timeout(TIMEOUT, reader.next()).await.unwrap();
    assert!(
        matches!(answer, Some(Ok(BgpMessage::Notification(_)))),
        "{answer:?}"
    );
}

/// `RemovePeer` stops a session that is between retries.
///
/// The restart then brings a peer the config file names back: its removal is
/// not saved (`PERSISTENCE.md`). That is asserted so that a change to it shows
/// up here.
#[tokio::test]
async fn removing_a_peer_cancels_its_retries_until_a_restart_redefines_it() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table("connect_retry_time = 1"));
    let mut daemon = site.start().await;
    accept_and_provoke_rejection(&peer).await;
    // Retried, so there is something to cancel.
    accept_and_provoke_rejection(&peer).await;

    daemon.client.remove_peer(LOOPBACK).await.unwrap();
    assert_no_dial(&peer, "a removed peer was redialled").await;
    daemon.kill();

    let _daemon = site.start().await;
    accept_and_provoke_rejection(&peer).await;
}

#[tokio::test]
async fn a_removed_dynamic_peer_is_not_dialled_after_a_restart() {
    let peer = FakePeer::bind().await;
    let site = Site::new("");
    let mut daemon = site.start().await;
    daemon
        .client
        .add_peer(AddPeerParams {
            port: Some(peer.0.local_addr().unwrap().port()),
            ..dynamic_peer("127.0.0.1", u32::from(PEER_AS))
        })
        .await
        .unwrap();
    accept_and_provoke_rejection(&peer).await;
    site.wait_for_sidecar(|t| t.contains("127.0.0.1")).await;
    daemon.client.remove_peer(LOOPBACK).await.unwrap();
    daemon.wait_for_peer(LOOPBACK, false).await;
    site.wait_for_sidecar(|t| !t.contains("127.0.0.1")).await;
    daemon.kill();

    let mut daemon = site.start().await;
    assert!(daemon.peers().await.is_empty());
    assert_no_dial(&peer, "a removed dynamic peer was dialled after a restart").await;
}

/// Reads until the daemon ends the session with a NOTIFICATION.
async fn expect_notification(session: &mut Session) {
    loop {
        match session.recv().await {
            BgpMessage::Notification(_) => return,
            BgpMessage::Keepalive | BgpMessage::Update(_) => {}
            other => panic!("expected a NOTIFICATION, got {other:?}"),
        }
    }
}

async fn exceed_limit(peer: &FakePeer) {
    let mut session = peer.accept().await;
    session.initial_update().await;
    session.announce("192.0.2.0/25").await;
    session.announce("192.0.2.128/25").await;
    expect_notification(&mut session).await;
}

/// The maximum-prefix hold-down is not saved, so a restart dials once more.
/// A peer still over its limit is then held down again, and the retry timer
/// does not undo that.
#[tokio::test]
async fn a_peer_held_down_again_after_a_restart_is_not_redialled() {
    let peer = FakePeer::bind().await;
    let site = Site::new(
        peer.table("import_default = \"accept\"\nmax_prefixes_v4 = 1\nconnect_retry_time = 1"),
    );
    let daemon = site.start().await;
    exceed_limit(&peer).await;
    assert_no_dial(&peer, "a held-down peer was redialled").await;
    daemon.kill();

    let _daemon = site.start().await;
    exceed_limit(&peer).await;
    assert_no_dial(&peer, "a peer held down after a restart was redialled").await;
}
