//! What an independent Graceful Restart peer (`GoBGP`) does with originated
//! routes across an ironbgpd restart.
//!
//! `GoBGP` is at [`ROUTE_PEER`] and does the dialling, so that the two ends of
//! the session have different addresses: see `RoutePeer` in `common`. On macOS
//! add the address first: `sudo ifconfig lo0 alias 127.0.0.2 up`.
//!
//! These record present behaviour, in which **no forwarding state is preserved
//! by design**. The `held_*` tests cover `[daemon] replay_timeout`.
//! They are ignored by default because they need `gobgpd` and `gobgp`; run
//! them with those on `PATH`, or named by `GOBGPD` and `GOBGP`:
//!
//! ```text
//! cargo test -p ironbgpd --test gr_restart_gobgp -- --ignored
//! ```
//!
//! RFC 4724 §4.2, for the peer, once the session is re-established: if the
//! Forwarding State bit for a family is not set in the capability it receives,
//! it "MUST immediately remove all the stale routes from the peer that it is
//! retaining for that address family". ironbgpd's first OPEN after a start
//! has the bit clear. **`GoBGP` 4.5.0 does not read that bit** and keeps the
//! routes until End-of-RIB; BIRD 2.0.12 removes them as §4.2 says (observed by
//! hand, see `PERSISTENCE.md`).
//!
//! And while the session is down: "If the session does not get re-established
//! within the "Restart Time" that the peer advertised previously, the Receiving
//! Speaker MUST delete all the stale routes from the peer that it is
//! retaining."

mod common;

use std::{
    collections::BTreeSet,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use common::*;
use ironbgp_client::{DaemonClient as _, types::ReplayOutcome};

const ROUTES: [&str; 3] = ["198.51.100.0/24", "203.0.113.0/24", "192.0.2.128/25"];

fn binary(variable: &str, name: &str) -> PathBuf {
    std::env::var_os(variable).map_or_else(|| PathBuf::from(name), PathBuf::from)
}

/// A `GoBGP` with Graceful Restart at [`ROUTE_PEER`], which dials ironbgpd.
struct GoBgp {
    child: Child,
    /// The ironbgpd `bgp_port` it dials.
    daemon_port: u16,
    api_port: u16,
    /// Where the daemon dials `GoBGP`, which does not listen there.
    peer_port: u16,
    dir: tempfile::TempDir,
}

impl GoBgp {
    /// How many End-of-RIB markers `GoBGP` has logged receiving.
    fn end_of_ribs(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("gobgpd.log"))
            .unwrap_or_default()
            .matches("EOR received")
            .count()
    }

    fn start() -> Self {
        Self::start_with("")
    }

    /// [`GoBgp::start`], with `policy` appended to the config: the
    /// `apply-policy` of the one neighbor, then any top-level tables.
    fn start_with(policy: &str) -> Self {
        // Without the address `GoBGP` would only fail to connect, and the test
        // time out.
        std::net::TcpListener::bind((ROUTE_PEER, 0)).unwrap_or_else(|e| {
            panic!(
                "cannot use {ROUTE_PEER}: {e}\n\
                 On macOS add it first: sudo ifconfig lo0 alias {ROUTE_PEER} up"
            )
        });
        // Distinct: chosen together. The daemon's port is fixed in `GoBGP`'s
        // config, so it cannot be replaced if another process takes it.
        let [daemon_port, api_port, peer_port] = free_ports();
        let transport = format!(
            "local-address = \"{ROUTE_PEER}\"\nremote-port = {daemon_port}\n\
             [neighbors.timers.config]\nconnect-retry = 1\n\
             idle-hold-time-after-reset = 1\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let family = |name: &str| {
            format!(
                "[[neighbors.afi-safis]]\n\
                 [neighbors.afi-safis.config]\nafi-safi-name = \"{name}\"\n\
                 [neighbors.afi-safis.mp-graceful-restart.config]\nenabled = true\n"
            )
        };
        let families = family("ipv4-unicast") + &family("ipv6-unicast");
        let config = dir.path().join("gobgpd.toml");
        std::fs::write(
            &config,
            format!(
                "[global.config]\nas = {PEER_AS}\nrouter-id = \"10.0.0.2\"\nport = -1\n\
                 [[neighbors]]\n\
                 [neighbors.config]\nneighbor-address = \"127.0.0.1\"\npeer-as = 65001\n\
                 [neighbors.transport.config]\n{transport}\
                 [neighbors.graceful-restart.config]\nenabled = true\nrestart-time = 120\n\
                 {families}{policy}"
            ),
        )
        .unwrap();
        let child = Command::new(binary("GOBGPD", "gobgpd"))
            .arg("-f")
            .arg(&config)
            .arg(format!("--api-hosts=127.0.0.1:{api_port}"))
            .arg("--log-level=debug")
            .stdout(std::fs::File::create(dir.path().join("gobgpd.log")).unwrap())
            .stderr(Stdio::null())
            .spawn()
            .expect("these tests need gobgpd (PATH or GOBGPD)");
        Self {
            child,
            daemon_port,
            api_port,
            peer_port,
            dir,
        }
    }

    fn query(&self, args: &[&str]) -> String {
        let out = Command::new(binary("GOBGP", "gobgp"))
            .args(["-p", &self.api_port.to_string()])
            .args(args)
            .output()
            .expect("these tests need gobgp (PATH or GOBGP)");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Which of [`ROUTES`] `GoBGP` holds, and which of those it marks stale
    /// (an `S` before the prefix).
    fn rib_with_stale(&self) -> (BTreeSet<String>, BTreeSet<String>) {
        let table = self.query(&["global", "rib", "-a", "ipv4"]);
        let (mut held, mut stale) = (BTreeSet::new(), BTreeSet::new());
        for line in table.lines() {
            // A retained route is printed as `S*>198.51.100.0/24`.
            for route in ROUTES.iter().filter(|r| line.contains(*r)) {
                held.insert((*route).to_owned());
                if line.trim_start().starts_with('S') {
                    stale.insert((*route).to_owned());
                }
            }
        }
        (held, stale)
    }

    fn rib(&self) -> BTreeSet<String> {
        self.rib_with_stale().0
    }

    fn established(&self) -> bool {
        self.query(&["neighbor", "127.0.0.1"])
            .lines()
            .any(|l| l.contains("BGP state") && l.contains("ESTABLISHED"))
    }

    /// An ironbgpd site with this `GoBGP` as its peer.
    fn site(&self) -> Site {
        // `GoBGP` does not listen: the daemon's own dials are refused.
        let mut site = Site::new(format!(
            "[[peers]]\naddress = \"{ROUTE_PEER}\"\nport = {}\nremote_as = {PEER_AS}\n\
             export_default = \"accept\"\nconnect_retry_time = 1\n",
            self.peer_port
        ));
        site.bgp_port = self.daemon_port;
        site
    }
}

impl Drop for GoBgp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn set(prefixes: &[&str]) -> BTreeSet<String> {
    prefixes.iter().map(|p| (*p).to_owned()).collect()
}

async fn originate(daemon: &mut Daemon, prefixes: &[&str]) {
    daemon
        .client
        .originate_routes(prefixes.iter().map(|p| route(p)).collect())
        .await
        .unwrap();
}

/// Brings the daemon up, originates [`ROUTES`], kills it and checks that
/// `GoBGP` retains them while the session is down.
async fn retained_after_a_crash(gobgp: &GoBgp, site: &Site) {
    let mut daemon = site.start().await;
    until("the session", || gobgp.established()).await;
    originate(&mut daemon, &ROUTES).await;
    until("the routes", || gobgp.rib() == set(&ROUTES)).await;
    daemon.kill();
    until("the session to drop", || !gobgp.established()).await;
    assert_eq!(
        gobgp.rib(),
        set(&ROUTES),
        "retained while the daemon is down"
    );
}

/// Controller absent, then a partial replay, then a full one: the peer holds
/// exactly what has been replayed.
#[tokio::test]
#[ignore = "needs gobgpd and gobgp"]
async fn the_peer_holds_only_what_has_been_replayed() {
    let gobgp = GoBgp::start();
    let site = gobgp.site();
    retained_after_a_crash(&gobgp, &site).await;

    let mut daemon = site.start().await;
    until("the session", || gobgp.established()).await;
    // No controller: nothing is left.
    until("the retained routes to go", || gobgp.rib().is_empty()).await;

    originate(&mut daemon, &ROUTES[..1]).await;
    until("the partial replay", || gobgp.rib() == set(&ROUTES[..1])).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(gobgp.rib(), set(&ROUTES[..1]), "only what was replayed");

    originate(&mut daemon, &ROUTES[1..]).await;
    until("the full replay", || gobgp.rib() == set(&ROUTES)).await;
}

/// With End-of-RIB held back (a second, unreachable peer and
/// `selection_deferral_time`), `GoBGP` still holds the retained routes after the
/// session is back, although RFC 4724 §4.2 has them removed at once. They go
/// when End-of-RIB arrives.
///
/// This records a deviation of the peer that ironbgpd must not rely on.
#[tokio::test]
#[ignore = "needs gobgpd and gobgp"]
async fn gobgp_keeps_retained_routes_until_end_of_rib() {
    let gobgp = GoBgp::start();
    let mut site = gobgp.site();
    retained_after_a_crash(&gobgp, &site).await;
    site.daemon_lines = "selection_deferral_time = 10\n".to_owned();
    site.peers
        .push_str("[[peers]]\naddress = \"192.0.2.9\"\nremote_as = 65009\n");
    let seen = gobgp.end_of_ribs();
    assert!(
        seen > 0,
        "End-of-RIB from the first process must be visible"
    );

    let _daemon = site.start().await;
    until("the session", || gobgp.established()).await;
    tokio::time::sleep(QUIET).await;

    assert_eq!(gobgp.end_of_ribs(), seen, "End-of-RIB is still deferred");
    assert_eq!(gobgp.rib_with_stale(), (set(&ROUTES), set(&ROUTES)));

    until("the deferral to end", || gobgp.end_of_ribs() > seen).await;
    until("the retained routes to go", || gobgp.rib().is_empty()).await;
}

/// The daemon and its replay do not arrive within the Restart Time: the peer
/// drops the routes. With no `replay_timeout`, this is the only timeout there
/// is.
#[tokio::test]
#[ignore = "needs gobgpd and gobgp"]
async fn retained_routes_expire_with_the_restart_time() {
    let gobgp = GoBgp::start();
    let mut site = gobgp.site();
    site.graceful_restart_time = 5;
    retained_after_a_crash(&gobgp, &site).await;

    until("the Restart Time to pass", || gobgp.rib().is_empty()).await;

    let mut daemon = site.start().await;
    until("the session", || gobgp.established()).await;
    assert!(gobgp.rib().is_empty());
    originate(&mut daemon, &ROUTES).await;
    until("the late replay", || gobgp.rib() == set(&ROUTES)).await;
}

/// A daemon restarted with `replay_timeout`, after a crash that left `gobgp`
/// retaining [`ROUTES`].
async fn restarted_holding(site: &mut Site, replay_timeout: u16) -> Daemon {
    site.daemon_lines = format!("replay_timeout = {replay_timeout}\n");
    site.start().await
}

async fn complete_replay(daemon: &mut Daemon) -> ReplayOutcome {
    let (instance, _) = daemon.originated().await;
    daemon.client.complete_replay(&instance).await.unwrap()
}

/// Several times `GoBGP`'s one-second retry, when it is the one dialling.
const HELD_FOR: Duration = Duration::from_secs(8);

/// While the sessions are held, the retained routes stay as they were, and a
/// partial replay changes nothing at the peer. After `CompleteReplay` the peer
/// holds what was replayed. Returns the daemon.
async fn held_until_the_replay_is_complete(gobgp: &GoBgp, site: &mut Site) -> Daemon {
    let mut daemon = restarted_holding(site, 60).await;
    originate(&mut daemon, &ROUTES[..2]).await;
    tokio::time::sleep(HELD_FOR).await;
    assert!(!gobgp.established(), "no session while held");
    assert_eq!(
        gobgp.rib_with_stale(),
        (set(&ROUTES), set(&ROUTES)),
        "the retained routes are untouched, replayed or not"
    );

    assert_eq!(complete_replay(&mut daemon).await, ReplayOutcome::Released);

    until("the session", || gobgp.established()).await;
    // The route left out of the replay goes; the others are current again.
    until("the replayed routes", || {
        gobgp.rib_with_stale() == (set(&ROUTES[..2]), BTreeSet::new())
    })
    .await;
    daemon
}

#[tokio::test]
#[ignore = "needs gobgpd and gobgp"]
async fn held_sessions_leave_retained_routes_until_the_replay() {
    let gobgp = GoBgp::start();
    let mut site = gobgp.site();
    retained_after_a_crash(&gobgp, &site).await;
    held_until_the_replay_is_complete(&gobgp, &mut site).await;
}

/// And the peer did keep dialling while held: each connection is accepted by
/// the daemon's host and closed without an OPEN, and the peer goes on
/// retaining.
#[tokio::test]
#[ignore = "needs gobgpd and gobgp"]
async fn held_sessions_refuse_a_dialling_peer_which_keeps_its_routes() {
    let gobgp = GoBgp::start();
    let mut site = gobgp.site();
    // The refusals are logged at debug level.
    site.log_filter = "info,ironbgp_session=debug";
    retained_after_a_crash(&gobgp, &site).await;
    let daemon = held_until_the_replay_is_complete(&gobgp, &mut site).await;
    let log = daemon.log_text();
    assert!(
        log.contains("rejecting incoming connection: session is Idle"),
        "the peer never dialled while held:\n{log}"
    );
}

/// No controller: the timeout opens the sessions, but End-of-RIB waits for
/// `CompleteReplay` (ADR-062), however long that takes; the call then sends
/// it. F is clear here (a crash), so RFC 4724 §4.2 has the peer remove what
/// it retained at the OPEN; whether it does is the peer's (see the module
/// documentation), and is not asserted.
#[tokio::test]
#[ignore = "needs gobgpd and gobgp"]
async fn held_sessions_open_at_the_timeout_without_a_controller() {
    let gobgp = GoBgp::start();
    let mut site = gobgp.site();
    retained_after_a_crash(&gobgp, &site).await;
    let seen = gobgp.end_of_ribs();

    let mut daemon = restarted_holding(&mut site, 5).await;
    assert_eq!(gobgp.rib(), set(&ROUTES));
    until("the timeout to open the session", || gobgp.established()).await;
    tokio::time::sleep(HELD_FOR).await;
    assert!(gobgp.established());
    assert_eq!(gobgp.end_of_ribs(), seen, "no End-of-RIB without the call");

    assert_eq!(complete_replay(&mut daemon).await, ReplayOutcome::TimedOut);
    until("End-of-RIB", || gobgp.end_of_ribs() > seen).await;
    until("the retained routes to go", || gobgp.rib().is_empty()).await;
}

/// RFC 4724 §4.2: "If the session does not get re-established within the
/// "Restart Time" that the peer advertised previously, the Receiving Speaker
/// MUST delete all the stale routes". Holding the session does not stop that
/// clock.
#[tokio::test]
#[ignore = "needs gobgpd and gobgp"]
async fn held_sessions_do_not_extend_the_restart_time() {
    let gobgp = GoBgp::start();
    let mut site = gobgp.site();
    site.graceful_restart_time = 5;
    retained_after_a_crash(&gobgp, &site).await;

    let mut daemon = restarted_holding(&mut site, 60).await;
    originate(&mut daemon, &ROUTES).await;
    until("the Restart Time to pass", || gobgp.rib().is_empty()).await;
    assert!(!gobgp.established(), "still held");

    assert_eq!(complete_replay(&mut daemon).await, ReplayOutcome::Released);
    until("the routes, anew", || gobgp.rib() == set(&ROUTES)).await;
}

// ── RFC 4724 §4.1: the restarting speaker defers route selection (#546) ──────
//
// "Once the session between the Restarting Speaker and the Receiving Speaker
// is re-established, the Restarting Speaker will receive and process BGP
// messages from its peers. However, it MUST defer route selection for an
// address family until it either (a) receives the End-of-RIB marker from all
// its peers [...] or (b) the Selection_Deferral_Timer referred to below has
// expired." (ADR-089.)

/// What `GoBGP` announces to the daemon: not one of [`ROUTES`].
const LEARNED: &str = "198.51.100.64/26";

/// `GoBGP` would send its own address, 127.0.0.2, as NEXT_HOP, which the
/// daemon rejects (RFC 1122 §3.2.1.3: the loopback network "MUST NOT appear
/// outside a host"); this export policy sends a documentation address.
const LEARNED_NEXT_HOP_POLICY: &str = "[neighbors.apply-policy.config]\n\
     export-policy-list = [\"next-hop\"]\ndefault-export-policy = \"accept-route\"\n\
     [[policy-definitions]]\nname = \"next-hop\"\n\
     [[policy-definitions.statements]]\nname = \"next-hop\"\n\
     [policy-definitions.statements.actions]\nroute-disposition = \"accept-route\"\n\
     [policy-definitions.statements.actions.bgp-actions]\nset-next-hop = \"192.0.2.77\"\n";

impl GoBgp {
    /// Puts [`LEARNED`] in `GoBGP`'s table, to be sent to the daemon when the
    /// session comes up.
    async fn announce_learned(&self) {
        until("GoBGP's API", || {
            self.query(&["global", "rib", "add", "-a", "ipv4", LEARNED]);
            self.query(&["global", "rib", "-a", "ipv4"])
                .contains(LEARNED)
        })
        .await;
    }
}

/// The daemon's peer `GoBGP`, accepting what it is sent, and the daemon
/// deferring selection for `deferral` seconds; `blocker` adds a configured
/// peer that never connects, so only the timer releases the gate.
fn deferring_site(gobgp: &GoBgp, deferral: u16, blocker: bool) -> Site {
    let mut site = gobgp.site();
    site.peers = site.peers.replace(
        "export_default",
        "import_default = \"accept\"\nexport_default",
    );
    if blocker {
        site.peers
            .push_str("[[peers]]\naddress = \"192.0.2.9\"\nremote_as = 65009\n");
    }
    site.daemon_lines = format!("selection_deferral_time = {deferral}\n");
    site
}

/// Whether the daemon's Loc-RIB has selected [`LEARNED`].
async fn selected(daemon: &mut Daemon) -> bool {
    daemon
        .client
        .list_routes(None)
        .await
        .unwrap()
        .iter()
        .any(|r| r.prefix == LEARNED)
}

/// `GoBGP`'s route and End-of-RIB have arrived (the daemon counts the route
/// in `GoBGP`'s Adj-RIB-In and has the End-of-RIB), and the gate is held by a
/// configured peer that never connects: the route is not selected until the
/// Selection_Deferral_Timer expires, then it is.
#[tokio::test]
#[ignore = "needs gobgpd and gobgp"]
async fn a_learned_route_is_selected_only_when_the_deferral_timer_expires() {
    let gobgp = GoBgp::start_with(LEARNED_NEXT_HOP_POLICY);
    gobgp.announce_learned().await;
    let deferral = 15;
    let site = deferring_site(&gobgp, deferral, true);
    let started = Instant::now();
    let mut daemon = site.start().await;
    until("the session", || gobgp.established()).await;

    let deadline = Instant::now() + TIMEOUT;
    loop {
        let peer = daemon.client.get_peer(ROUTE_PEER).await.unwrap();
        if peer.prefixes_received == 1 && peer.eor_ipv4_received {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "GoBGP's route and End-of-RIB: {peer:?}\nGoBGP sent:\n{}",
            gobgp.query(&["neighbor", "127.0.0.1", "adj-out", "-a", "ipv4"])
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        started.elapsed() < Duration::from_secs(u64::from(deferral)),
        "precondition: observed before the timer could have expired"
    );
    assert!(
        !selected(&mut daemon).await,
        "selected before the Selection_Deferral_Timer expired"
    );

    let deadline = Instant::now() + TIMEOUT;
    while !selected(&mut daemon).await {
        assert!(Instant::now() < deadline, "never selected");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        started.elapsed() >= Duration::from_secs(u64::from(deferral)),
        "selected after {:?}, before the {deferral} s timer",
        started.elapsed()
    );
}

/// With `GoBGP` the only peer, its End-of-RIB releases the gate: the route is
/// selected well before the timer.
#[tokio::test]
#[ignore = "needs gobgpd and gobgp"]
async fn a_learned_route_is_selected_at_the_peers_end_of_rib() {
    let gobgp = GoBgp::start_with(LEARNED_NEXT_HOP_POLICY);
    gobgp.announce_learned().await;
    let deferral = 120;
    let site = deferring_site(&gobgp, deferral, false);
    let started = Instant::now();
    let mut daemon = site.start().await;
    until("the session", || gobgp.established()).await;

    let deadline = Instant::now() + TIMEOUT;
    while !selected(&mut daemon).await {
        assert!(Instant::now() < deadline, "never selected");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(started.elapsed() < Duration::from_secs(u64::from(deferral)));
    let peer = daemon.client.get_peer(ROUTE_PEER).await.unwrap();
    assert!(peer.eor_ipv4_received, "selected only after End-of-RIB");
}
