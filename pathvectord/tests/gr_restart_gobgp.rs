//! What an independent Graceful Restart peer (`GoBGP`) does with originated
//! routes across a pathvectord restart.
//!
//! These record present behaviour, in which **nothing is preserved by design**.
//! They are ignored by default because they need `gobgpd` and `gobgp`; run
//! them with those on `PATH`, or named by `GOBGPD` and `GOBGP`:
//!
//! ```text
//! cargo test -p pathvectord --test gr_restart_gobgp -- --ignored
//! ```
//!
//! RFC 4724 §4.2, for the peer, once the session is re-established: if the
//! Forwarding State bit for a family is not set in the capability it receives,
//! it "MUST immediately remove all the stale routes from the peer that it is
//! retaining for that address family". pathvectord's first OPEN after a start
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

const ROUTES: [&str; 3] = ["198.51.100.0/24", "203.0.113.0/24", "192.0.2.128/25"];

fn binary(variable: &str, name: &str) -> PathBuf {
    std::env::var_os(variable).map_or_else(|| PathBuf::from(name), PathBuf::from)
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A passive `GoBGP` with Graceful Restart, on loopback.
struct GoBgp {
    child: Child,
    bgp_port: u16,
    api_port: u16,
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
        let dir = tempfile::tempdir().unwrap();
        let (bgp_port, api_port) = (free_port(), free_port());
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
                "[global.config]\nas = {PEER_AS}\nrouter-id = \"10.0.0.2\"\nport = {bgp_port}\n\
                 local-address-list = [\"127.0.0.1\"]\n\
                 [[neighbors]]\n\
                 [neighbors.config]\nneighbor-address = \"127.0.0.1\"\npeer-as = 65001\n\
                 [neighbors.transport.config]\npassive-mode = true\n\
                 [neighbors.graceful-restart.config]\nenabled = true\nrestart-time = 120\n\
                 {families}"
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
            bgp_port,
            api_port,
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

    fn pathvector_peer(&self) -> String {
        format!(
            "[[peers]]\naddress = \"127.0.0.1\"\nport = {}\nremote_as = {PEER_AS}\n\
             export_default = \"accept\"\nconnect_retry_time = 1\n",
            self.bgp_port
        )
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
    let site = Site::new(gobgp.pathvector_peer());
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
/// This records a deviation of the peer that pathvectord must not rely on.
#[tokio::test]
#[ignore = "needs gobgpd and gobgp"]
async fn gobgp_keeps_retained_routes_until_end_of_rib() {
    let gobgp = GoBgp::start();
    let mut site = Site::new(gobgp.pathvector_peer());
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
/// drops the routes. pathvectord has no replay timeout of its own, so this is
/// the only timeout there is.
#[tokio::test]
#[ignore = "needs gobgpd and gobgp"]
async fn retained_routes_expire_with_the_restart_time() {
    let gobgp = GoBgp::start();
    let mut site = Site::new(gobgp.pathvector_peer());
    site.graceful_restart_time = 5;
    retained_after_a_crash(&gobgp, &site).await;

    until("the Restart Time to pass", || gobgp.rib().is_empty()).await;

    let mut daemon = site.start().await;
    until("the session", || gobgp.established()).await;
    assert!(gobgp.rib().is_empty());
    originate(&mut daemon, &ROUTES).await;
    until("the late replay", || gobgp.rib() == set(&ROUTES)).await;
}
