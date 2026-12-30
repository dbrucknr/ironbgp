//! `[daemon] replay_timeout`, seen from the peer: what the daemon dials,
//! accepts and sends while it holds its sessions and when it lets them go.
//!
//! RFC 4271 §8.2.2 Idle: "In this state, BGP FSM refuses all incoming BGP
//! connections for this peer." A held session is one that has not been given
//! its start event.
//!
//! What a Graceful Restart peer keeps meanwhile is in `gr_restart_gobgp.rs`.
//!
//! End-of-RIB and the replay timeout (ADR-062). RFC 4724 §4: "The End-of-RIB
//! marker MUST be sent by a BGP speaker to its peer once it completes the
//! initial routing update"; §4.2 has a Graceful Restart peer, "Once the
//! End-of-RIB marker for an address family is received from the peer, ...
//! immediately remove any routes from the peer that are still marked as
//! stale". For a table the controller originates, only the controller knows
//! when the initial update is complete, and says so with `CompleteReplay`. So
//! the expectations here are: End-of-RIB never comes before `CompleteReplay`,
//! however long the replay takes past `replay_timeout`; it comes once that
//! call is made, after everything replayed; and nothing the controller
//! replays is withdrawn on the way.

mod common;

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use common::*;
use ironbgp_client::{
    DaemonClient as _,
    error::ClientError,
    types::{DaemonInstanceId, ReplayOutcome, SessionState},
};
use ironbgp_session::message::{BgpMessage, PathAttribute};
use tokio::{
    io::AsyncReadExt as _,
    net::{TcpSocket, TcpStream},
};

const ROUTES: [&str; 3] = ["192.0.2.128/25", "198.51.100.0/24", "203.0.113.0/24"];
/// Long enough that no test reaches it.
const LONG: u16 = 600;

/// A site whose daemon holds its sessions for `replay_timeout` seconds.
fn held_site(replay_timeout: u16, peers: impl Into<String>) -> Site {
    let mut site = Site::new(peers);
    site.daemon_lines = format!("replay_timeout = {replay_timeout}\n");
    site
}

const EXPORTING: &str = "export_default = \"accept\"\nconnect_retry_time = 1\n";

fn exporting(peer: &FakePeer) -> String {
    peer.table(EXPORTING)
}

/// A held site whose peer is sent originated routes.
fn held_route_site(replay_timeout: u16, peer: &RoutePeer) -> Site {
    let mut site = held_site(replay_timeout, peer.table(EXPORTING));
    RoutePeer::listen_for(&mut site);
    site
}

async fn originate(daemon: &mut Daemon, prefixes: &[&str]) {
    daemon
        .client
        .originate_routes(prefixes.iter().map(|p| route(p)).collect())
        .await
        .unwrap();
}

async fn complete(daemon: &mut Daemon) -> ReplayOutcome {
    let (instance, _) = daemon.originated().await;
    daemon.client.complete_replay(&instance).await.unwrap()
}

fn set(prefixes: &[&str]) -> Announced {
    prefixes.iter().map(|p| (*p).to_owned()).collect()
}

async fn assert_not_dialled(peer: &FakePeer) {
    assert!(
        !peer.is_dialled_within(QUIET).await,
        "the daemon dialled a held peer"
    );
}

/// Dials the daemon's BGP port from 127.0.0.1, the configured peer's address.
async fn dial_daemon(bgp_port: u16) -> TcpStream {
    let to = SocketAddr::from((Ipv4Addr::LOCALHOST, bgp_port));
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        match socket.connect(to).await {
            Ok(stream) => return stream,
            // The listener may start a moment after the management API.
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("cannot reach the daemon's BGP port: {e}"),
        }
    }
}

#[tokio::test]
async fn while_the_controller_is_absent_the_peer_is_not_dialled() {
    let peer = FakePeer::bind().await;
    let site = held_site(LONG, exporting(&peer));
    let mut daemon = site.start().await;

    assert_not_dialled(&peer).await;
    originate(&mut daemon, &ROUTES).await;
    assert_not_dialled(&peer).await;

    let peers = daemon.client.list_peers().await.unwrap();
    assert_eq!(peers[0].session_state, SessionState::Idle);
    let log = daemon.log_text();
    assert!(log.contains("holding BGP sessions"), "{log}");
}

/// The peer's port is closed, so that after the release the daemon is waiting
/// and takes the same inbound connection it refused while holding.
///
/// The port stays closed for the whole test. Released, it could be bound by
/// something that answers: the daemon's dial then fails on what it reads and
/// the session goes to Idle (RFC 4271 §8.2.2, OpenSent, Event 21), where it
/// refuses this test's connection too (#253).
#[tokio::test]
async fn a_held_peer_that_dials_in_is_refused() {
    let closed_port = ClosedPort::bind();
    let closed = closed_port.port();
    let mut site = held_site(
        LONG,
        format!(
            "[[peers]]\naddress = \"127.0.0.1\"\nport = {closed}\nremote_as = {PEER_AS}\n\
             connect_retry_time = 600\n"
        ),
    );
    site.choose_bgp_port = true;
    let mut daemon = site.start().await;

    let mut stream = dial_daemon(daemon.bgp_port).await;
    let mut received = Vec::new();
    let closed_without_a_byte =
        tokio::time::timeout(TIMEOUT, stream.read_to_end(&mut received)).await;
    // A close or a reset, but no OPEN.
    assert!(closed_without_a_byte.is_ok(), "the connection stayed open");
    assert_eq!(received, Vec::<u8>::new());

    assert_eq!(complete(&mut daemon).await, ReplayOutcome::Released);
    // The first dial has failed by now, or will have in a moment.
    tokio::time::sleep(QUIET).await;
    let session = Session::establish(dial_daemon(daemon.bgp_port).await).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
}

#[tokio::test]
async fn completing_the_replay_sends_it_in_the_first_update() {
    let peer = RoutePeer::bind().await;
    let site = held_route_site(LONG, &peer);
    let mut daemon = site.start().await;
    originate(&mut daemon, &ROUTES).await;
    peer.assert_not_dialled().await;

    assert_eq!(complete(&mut daemon).await, ReplayOutcome::Released);

    let mut session = peer.accept(&daemon).await;
    // Holding claims nothing: F is clear, as for any first session, and R is
    // as configured (RFC 4724 §4.1, §4.2).
    assert_eq!(session.forwarding_state_bits(), [false, false]);
    assert_eq!(session.restart_flags() & 0b1000, 0, "R is not set");
    assert_eq!(session.initial_update().await, set(&ROUTES));

    assert_eq!(complete(&mut daemon).await, ReplayOutcome::AlreadyReleased);
}

/// A controller that has sent part of its set and not completed leaves the
/// sessions held; the timeout then starts them with exactly that part, and no
/// End-of-RIB. The rest of the replay follows as it comes, and End-of-RIB
/// only once `CompleteReplay` says the table is complete, even though the
/// call comes after the timeout.
#[tokio::test]
async fn a_partial_replay_waits_for_the_timeout() {
    let peer = RoutePeer::bind().await;
    let mut site = held_route_site(5, &peer);
    site.choose_metrics_port = true;
    let started = Instant::now();
    let mut daemon = site.start().await;
    let metrics_port = daemon.metrics_port;
    originate(&mut daemon, &ROUTES[..1]).await;
    peer.assert_not_dialled().await;
    let held = scrape(metrics_port).await;
    assert!(held.contains("ironbgpd_sessions_held 1"), "{held}");
    assert!(held.contains("ironbgpd_replay_timeouts_total 0"), "{held}");

    let dialled = peer.dialled().await;
    assert!(
        started.elapsed() >= Duration::from_secs(5),
        "dialled before the timeout"
    );
    let mut session = peer.take_over(dialled, &daemon).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
    let mut seen = Observed::default();
    session
        .observe_until_announced(&set(&ROUTES[..1]), &mut seen)
        .await;
    seen.extend(session.observe(QUIET).await);
    assert_eq!(seen.end_of_rib, [], "End-of-RIB before CompleteReplay");

    let after = scrape(metrics_port).await;
    assert!(after.contains("ironbgpd_sessions_held 0"), "{after}");
    assert!(
        after.contains("ironbgpd_replay_timeouts_total 1"),
        "{after}"
    );
    assert!(after.contains("ironbgpd_replay_incomplete 1"), "{after}");
    assert!(
        daemon
            .log_text()
            .contains("replay timeout passed without CompleteReplay")
    );

    // The rest of the replay, after the timeout.
    originate(&mut daemon, &ROUTES[1..]).await;
    session
        .observe_until_announced(&set(&ROUTES), &mut seen)
        .await;
    seen.extend(session.observe(QUIET).await);
    assert_eq!(seen.end_of_rib, [], "End-of-RIB before CompleteReplay");

    assert_eq!(complete(&mut daemon).await, ReplayOutcome::TimedOut);
    session.observe_until_end_of_rib(&mut seen).await;
    assert_eq!(seen.announced, set(&ROUTES), "the whole table");
    assert_eq!(seen.withdrawn, set(&[]), "nothing replayed was withdrawn");
    let done = scrape(metrics_port).await;
    assert!(done.contains("ironbgpd_replay_incomplete 0"), "{done}");
    assert_eq!(complete(&mut daemon).await, ReplayOutcome::TimedOut);
    assert_eq!(
        session.observe(QUIET).await.end_of_rib,
        [],
        "End-of-RIB once per session and family"
    );
}

/// The bound driven past: a controller that replays a table in paced batches,
/// so that the replay runs on for seconds after `replay_timeout` has started
/// the session. The timeout is not shortened to fit the replay; the replay
/// outlasts it. End-of-RIB still waits for `CompleteReplay`, and follows the
/// whole table.
#[tokio::test]
async fn a_replay_slower_than_the_timeout_gets_its_end_of_rib_from_complete_replay() {
    const TIMEOUT_SECS: u16 = 2;
    const BATCHES: u32 = 10;
    const PER_BATCH: u32 = 200;
    let table: Vec<String> = (0..BATCHES * PER_BATCH)
        .map(|i| {
            let [_, _, a, b] = i.to_be_bytes();
            format!("10.{a}.{b}.0/24")
        })
        .collect();
    let batch = |k: u32| -> Vec<&str> {
        let range = (k * PER_BATCH) as usize..((k + 1) * PER_BATCH) as usize;
        table[range].iter().map(String::as_str).collect()
    };
    let peer = RoutePeer::bind().await;
    let mut site = held_route_site(TIMEOUT_SECS, &peer);
    site.choose_metrics_port = true;
    let mut daemon = site.start().await;
    let started = Instant::now();
    originate(&mut daemon, &batch(0)).await;

    // The timeout starts the session with the first batch only.
    let dialled = peer.dialled().await;
    let mut session = peer.take_over(dialled, &daemon).await;
    let mut seen = Observed::default();
    for k in 1..BATCHES {
        originate(&mut daemon, &batch(k)).await;
        seen.extend(session.observe(Duration::from_millis(300)).await);
        assert_eq!(seen.end_of_rib, [], "End-of-RIB during the replay");
    }
    let replayed_for = started.elapsed();
    assert!(
        replayed_for > Duration::from_secs(u64::from(TIMEOUT_SECS) + 2),
        "the replay must outlast the timeout: it took {replayed_for:?}"
    );
    let all: Announced = table.iter().cloned().collect();
    session.observe_until_announced(&all, &mut seen).await;
    seen.extend(session.observe(QUIET).await);
    assert_eq!(seen.end_of_rib, [], "End-of-RIB before CompleteReplay");
    assert_eq!(seen.withdrawn, Announced::new(), "nothing withdrawn");
    let waiting = scrape(daemon.metrics_port).await;
    assert!(
        waiting.contains("ironbgpd_replay_incomplete 1"),
        "{waiting}"
    );

    assert_eq!(complete(&mut daemon).await, ReplayOutcome::TimedOut);
    session.observe_until_end_of_rib(&mut seen).await;
    assert_eq!(seen.announced, all);
    assert_eq!(seen.withdrawn, Announced::new(), "nothing withdrawn");
}

/// A replay too large for a session to absorb while its peer does not read:
/// 4,000 IPv4 and 1,000 IPv6 routes, each made large (900 communities and a
/// MULTI_EXIT_DISC of its own, `med_base + i`, so one per UPDATE), some
/// 18 MB in all, far more than the session's queue, the connection's send
/// buffer (4 MiB at most by Linux's default) and a 16 KiB receive buffer hold. The prefixes are in canonical form, as the peer's table
/// records them.
struct BigReplay {
    v4: Vec<String>,
    v6: Vec<String>,
}

impl BigReplay {
    fn new() -> Self {
        const V4: u32 = 4_000;
        const V6: u16 = 1_000;
        let v4 = (0..V4)
            .map(|i| {
                let [_, _, a, b] = i.to_be_bytes();
                format!("10.{a}.{b}.0/24")
            })
            .collect();
        let v6 = (0..V6)
            .map(|i| {
                let address = std::net::Ipv6Addr::new(0x2001, 0xdb8, i, 0, 0, 0, 0, 0);
                format!("{address}/48")
            })
            .collect();
        Self { v4, v6 }
    }

    /// Originates every route, in batches of 500 (a request of 1,000 would
    /// pass the API's 4 MiB message limit).
    async fn originate(&self, daemon: &mut Daemon, med_base: u32) {
        self.originate_first(daemon, usize::MAX, med_base).await;
    }

    /// Originates the first `n` routes of each family.
    async fn originate_first(&self, daemon: &mut Daemon, n: usize, med_base: u32) {
        let all: Vec<_> = self
            .v4
            .iter()
            .take(n)
            .chain(self.v6.iter().take(n))
            .zip(0..)
            .map(|(prefix, i)| {
                let mut r = route(prefix);
                r.med = Some(med_base + i);
                r.communities = (0..900).map(|k| (65_001 << 16) | k).collect();
                r
            })
            .collect();
        for batch in all.chunks(500) {
            daemon
                .client
                .originate_routes(batch.to_vec())
                .await
                .unwrap();
        }
    }

    /// Reads the session until both End-of-RIBs, asserting that each comes
    /// after every route of its family. RFC 4724 §4.2: with F set the peer
    /// removes at End-of-RIB "any routes from the peer that are still marked
    /// as stale", so each route accepted before `CompleteReplay` must be
    /// there first, however far behind the peer was.
    async fn assert_all_before_end_of_rib(self, session: &mut Session) {
        let want_v4: Announced = self.v4.into_iter().collect();
        let want_v6: Announced = self.v6.into_iter().collect();
        let mut seen = Observed::default();
        let mut kept_alive = Instant::now();
        while seen.end_of_rib.len() < 2 {
            // However long the reading takes, the hold time must not end it.
            if kept_alive.elapsed() > Duration::from_secs(10) {
                session.keepalive().await;
                kept_alive = Instant::now();
            }
            let update = session.next_update().await;
            match end_of_rib(&update) {
                Some(family) => {
                    let (want, name) = if family == ironbgp_types::AfiSafi::IPV4_UNICAST {
                        (&want_v4, "IPv4")
                    } else {
                        (&want_v6, "IPv6")
                    };
                    let missing = want.difference(&seen.announced).count();
                    assert_eq!(
                        missing, 0,
                        "{name} End-of-RIB came before {missing} routes accepted before \
                         CompleteReplay"
                    );
                    seen.end_of_rib.push(family);
                }
                None => seen.record(&update),
            }
        }
        assert_eq!(seen.withdrawn, Announced::new(), "nothing withdrawn");
    }
}

/// The ordering the controller can rely on: `CompleteReplay` called as soon
/// as its last `OriginateRoutes` returns, while the peer is not reading and
/// most of the replay is still queued for it as later changes. End-of-RIB
/// must follow all of it, in both families.
#[tokio::test]
async fn end_of_rib_follows_every_route_accepted_before_complete_replay() {
    let replay = BigReplay::new();
    let peer = RoutePeer::bind().await;
    let mut daemon = held_route_site(1, &peer).start().await;

    // The timeout starts the session with nothing replayed; its initial
    // walks are over at once.
    let mut session = peer.accept_with_receive_buffer(&daemon, 16 * 1024).await;
    let quiet = session.observe(QUIET).await;
    assert_eq!(quiet.end_of_rib, [], "End-of-RIB before CompleteReplay");

    // The peer stops reading. The controller replays and completes at once.
    replay.originate(&mut daemon, 0).await;
    assert_eq!(complete(&mut daemon).await, ReplayOutcome::TimedOut);

    // The peer reads again.
    replay.assert_all_before_end_of_rib(&mut session).await;
}

/// The same ordering when the replay is owed by an export policy
/// re-evaluation asked for before `CompleteReplay`, not queued as later
/// changes: with the peer's export default off, the replay goes nowhere;
/// turned back on, a re-evaluation pass owes all of it to the peer, which is
/// not reading, so the pass is still under way at the call. Meanwhile the
/// controller updates the first routes of each family (a new
/// MULTI_EXIT_DISC), most of which that pass has already queued: each
/// update joins the queued entry.
#[tokio::test]
async fn end_of_rib_follows_a_replay_queued_by_a_policy_reevaluation() {
    let replay = BigReplay::new();
    let peer = RoutePeer::bind().await;
    // Kept: the policy changes are saved in its directory.
    let site = held_route_site(1, &peer);
    let mut daemon = site.start().await;
    let route_peer = ROUTE_PEER.to_string();

    let mut session = peer.accept_with_receive_buffer(&daemon, 16 * 1024).await;
    daemon
        .client
        .set_export_default(&route_peer, false)
        .await
        .unwrap();
    replay.originate(&mut daemon, 0).await;
    let quiet = session.observe(QUIET).await;
    assert_eq!(quiet.announced, Announced::new(), "export default off");
    assert_eq!(quiet.end_of_rib, [], "End-of-RIB before CompleteReplay");

    // The peer stops reading.
    daemon
        .client
        .set_export_default(&route_peer, true)
        .await
        .unwrap();
    replay.originate_first(&mut daemon, 50, 100_000).await;
    assert_eq!(complete(&mut daemon).await, ReplayOutcome::TimedOut);

    replay.assert_all_before_end_of_rib(&mut session).await;
}

/// A controller that never calls `CompleteReplay` (a legacy or broken one):
/// the documented behaviour (ADR-062) is that this process never sends
/// End-of-RIB, what the controller does send is advertised, and the wait is
/// visible as `replay_incomplete` on `/readyz` (ready, degraded) and in the
/// metrics, with its age.
#[tokio::test]
async fn without_complete_replay_end_of_rib_is_never_sent() {
    let peer = RoutePeer::bind().await;
    let mut site = held_route_site(1, &peer);
    site.choose_metrics_port = true;
    site.choose_health_port = true;
    let mut daemon = site.start().await;

    let mut session = peer.accept(&daemon).await;
    originate(&mut daemon, &ROUTES).await;
    let mut seen = Observed::default();
    session
        .observe_until_announced(&set(&ROUTES), &mut seen)
        .await;
    // Several heartbeats: nothing is owed but End-of-RIB, and it does not
    // come.
    for _ in 0..3 {
        seen.extend(session.observe(QUIET).await);
    }
    assert_eq!(seen.end_of_rib, [], "End-of-RIB without CompleteReplay");
    assert_eq!(seen.withdrawn, Announced::new());

    let metrics = scrape(daemon.metrics_port).await;
    assert!(
        metrics.contains("ironbgpd_replay_incomplete 1"),
        "{metrics}"
    );
    let waited: f64 = metrics
        .lines()
        .find_map(|l| l.strip_prefix("ironbgpd_replay_incomplete_seconds "))
        .expect("the age of the wait is published")
        .parse()
        .unwrap();
    assert!(waited >= 3.0, "waited {waited} s");
    assert!(
        metrics.contains("ironbgpd_health_degraded{reason=\"replay_incomplete\"} 1"),
        "{metrics}"
    );
    let readyz = get(daemon.health_port, "/readyz").await;
    assert!(readyz.starts_with("HTTP/1.1 200 "), "ready: {readyz}");
    assert!(readyz.contains("replay_incomplete"), "degraded: {readyz}");
}

async fn scrape(port: u16) -> String {
    get(port, "/metrics").await
}

async fn get(port: u16, path: &str) -> String {
    use tokio::io::AsyncWriteExt as _;

    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut text = String::new();
    tokio::time::timeout(TIMEOUT, stream.read_to_string(&mut text))
        .await
        .unwrap()
        .unwrap();
    text
}

#[tokio::test]
async fn a_replay_completed_for_an_earlier_process_releases_nothing() {
    let peer = RoutePeer::bind().await;
    let site = held_route_site(LONG, &peer);
    let mut daemon = site.start().await;
    let (earlier, _) = daemon.originated().await;
    daemon.kill();

    let mut daemon = site.start().await;
    originate(&mut daemon, &ROUTES[..1]).await;
    for (claimed, code) in [
        (earlier, "FailedPrecondition"),
        (DaemonInstanceId(String::new()), "InvalidArgument"),
    ] {
        let Err(ClientError::Rpc(status)) = daemon.client.complete_replay(&claimed).await else {
            panic!("{claimed:?} was accepted");
        };
        assert_eq!(format!("{:?}", status.code()), code, "{status:?}");
    }
    peer.assert_not_dialled().await;

    assert_eq!(complete(&mut daemon).await, ReplayOutcome::Released);
    assert_eq!(
        peer.accept(&daemon).await.initial_update().await,
        set(&ROUTES[..1])
    );
}

/// `RemovePeer` is the daemon's only way to stop a peer.
#[tokio::test]
async fn a_peer_removed_while_held_stays_down() {
    let removed = FakePeer::bind().await;
    let kept = FakePeer::bind_v6().await;
    let site = held_site(LONG, exporting(&removed) + &exporting(&kept));
    let mut daemon = site.start().await;
    originate(&mut daemon, &ROUTES[..1]).await;

    daemon.client.remove_peer(LOOPBACK).await.unwrap();
    // Queued behind the removal, so applied after it.
    assert_eq!(complete(&mut daemon).await, ReplayOutcome::Released);

    let _session = kept.accept().await;
    assert_not_dialled(&removed).await;
    daemon.wait_for_peer(LOOPBACK, false).await;
}

#[tokio::test]
async fn a_peer_added_while_holding_is_held_too() {
    let peer = RoutePeer::bind().await;
    let mut site = held_site(LONG, "");
    RoutePeer::listen_for(&mut site);
    let mut daemon = site.start().await;
    let mut added = dynamic_peer("127.0.0.2", u32::from(PEER_AS));
    added.port = Some(peer.port());
    added.export_default = Some(true);
    daemon.client.add_peer(added).await.unwrap();
    daemon.wait_for_peer(ROUTE_PEER, true).await;
    originate(&mut daemon, &ROUTES[..1]).await;
    peer.assert_not_dialled().await;

    assert_eq!(complete(&mut daemon).await, ReplayOutcome::Released);

    assert_eq!(
        peer.accept(&daemon).await.initial_update().await,
        set(&ROUTES[..1])
    );
}

#[tokio::test]
async fn with_no_replay_timeout_the_peer_is_dialled_at_once() {
    let peer = FakePeer::bind().await;
    let site = Site::new(exporting(&peer));
    let mut daemon = site.start().await;

    let mut session = peer.accept().await;
    assert_eq!(session.initial_update().await, Announced::new());
    assert_eq!(complete(&mut daemon).await, ReplayOutcome::NotEnabled);
    let log = daemon.log_text();
    assert!(log.contains("gRPC management API listening"), "{log}");
    assert!(!log.contains("holding BGP sessions"), "{log}");
}

/// RFC 4724 §4.1's Selection_Deferral_Timer runs from when the sessions are
/// started: here the hold outlasts it, and the first update is still deferred
/// for a peer that sends no End-of-RIB.
#[tokio::test]
async fn selection_deferral_is_not_used_up_by_the_hold() {
    let peer = RoutePeer::bind().await;
    let mut site = held_route_site(LONG, &peer);
    site.daemon_lines.push_str("selection_deferral_time = 4\n");
    let mut daemon = site.start().await;
    originate(&mut daemon, &ROUTES[..1]).await;
    tokio::time::sleep(Duration::from_secs(5)).await;

    let released = Instant::now();
    assert_eq!(complete(&mut daemon).await, ReplayOutcome::Released);
    let mut session = peer.accept(&daemon).await;

    let mut first = session.recv().await;
    while matches!(first, BgpMessage::Keepalive) {
        first = session.recv().await;
    }
    assert!(matches!(first, BgpMessage::Update(_)));
    assert!(
        released.elapsed() >= Duration::from_secs(4),
        "advertised {:?} after the release",
        released.elapsed()
    );
}

/// RFC 7999 §5: "BLACKHOLE (= 0xFFFF029A)". Written out, not taken from the
/// implementation.
const BLACKHOLE: u32 = 0xFFFF_029A;

/// A controller's block and unblock, end to end: IPv4 and IPv6 BLACKHOLE
/// host routes originated over gRPC, and the replay completed, reach the
/// peer tagged and before both End-of-RIB markers (RFC 4724 §4). Withdrawing
/// both removes them (RFC 4271 §9.2: a withdrawal is an UPDATE, not a
/// session reset), and a block made again on the same session reaches the
/// peer, so the absence was not the session's loss.
///
/// From an independent audit of main a85f465c.
#[tokio::test]
async fn blackhole_host_routes_are_blocked_unblocked_and_blocked_again_on_one_session() {
    let peer = RoutePeer::bind().await;
    let site = held_route_site(LONG, &peer);
    let mut daemon = site.start().await;
    let prefixes = ["198.51.100.9/32", "2001:db8:7::9/128"];
    let blackhole = |prefix: &str| {
        let mut params = route(prefix);
        params.communities = vec![BLACKHOLE];
        params
    };
    daemon
        .client
        .originate_routes(prefixes.iter().map(|p| blackhole(p)).collect())
        .await
        .unwrap();
    assert_eq!(complete(&mut daemon).await, ReplayOutcome::Released);
    let mut session = peer.accept(&daemon).await;

    let mut seen = Observed::default();
    while seen.end_of_rib.len() < 2 {
        let update = session.next_update().await;
        if end_of_rib(&update).is_none() {
            let tagged = update.attributes.iter().any(|a| {
                matches!(a, PathAttribute::Communities(c) if c.iter().any(|v| v.as_u32() == BLACKHOLE))
            });
            assert!(tagged, "missing BLACKHOLE: {update:?}");
        }
        seen.record(&update);
    }
    assert_eq!(
        seen.announced,
        set(&prefixes),
        "both blocks before End-of-RIB"
    );
    assert_eq!(seen.withdrawn, set(&[]));

    daemon
        .client
        .withdraw_originated_routes(prefixes.iter().map(|p| (*p).to_owned()).collect())
        .await
        .unwrap();
    let mut removed = Observed::default();
    while removed.withdrawn != set(&prefixes) {
        removed.record(&session.next_update().await);
    }
    assert_eq!(
        removed.announced,
        set(&[]),
        "nothing announced by the unblock"
    );

    daemon
        .client
        .originate_route(blackhole(prefixes[0]))
        .await
        .unwrap();
    session.expect_announced(&prefixes[..1]).await;
}
