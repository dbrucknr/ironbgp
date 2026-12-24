//! What a stop, a crash and the next start do to the kernel routes, with the
//! real binary and a real kernel (issue #342).
//!
//! The expectations are the operator's documentation, not the code:
//!
//! - `crates/ironbgpd/README.md`, "Stopping ironbgpd". `withdraw`: "Every
//!   route the daemon installed, including null routes, is removed, and the
//!   journal is emptied". `retain`: "the routes stay", and "the next start
//!   removes them". Exit status 0 when every step finished; 1 when "a kernel
//!   change could not be applied (`retain`)". SIGKILL "leaves its kernel
//!   routes for the next start".
//! - The same file, "Routes the daemon did not add": "the daemon never
//!   replaces or deletes a kernel route it did not add: [...] another BGP
//!   speaker's, survives even with the same prefix, table and `fib_metric`
//!   [...] through announcements, updates, withdrawals and restarts", and "At
//!   startup exactly the recorded routes are removed".
//! - `docs/src/how/restart.md`: what a previous process installed is
//!   "removed at startup, before any session".
//! - ADR-109: an originated route is not installed, in either family.
//!
//! The daemon runs in the network namespace of a second container, the host,
//! which outlives it: a container's own namespace goes with its routes when
//! it stops. The kernel table is read there with `ip`, so the daemon has no
//! part in it. After each stop and start the whole table is compared, both
//! families, with what the documentation says it holds.
//!
//! Another program's routes share the table and the protocol number. Some have
//! prefixes of their own, some a prefix of the daemon's at another metric, and
//! some are equal in every field to a route the daemon wanted or once had, so
//! only the daemon's own record can tell them apart.

use std::{collections::BTreeSet, io::Write as _, process::Command, time::Duration};

use ironbgp_client::{
    IronbgpClient,
    types::{NextHopRequirement, Origin, OriginateRouteParams},
};
use ironbgp_e2e::{
    ContainerGuard, DockerNetwork, GOBGPD_IMAGE, IRONBGPD_GRPC_PORT, IRONBGPD_IMAGE,
    IRONBGPD_METRICS_PORT, SubnetPool, alloc_test_id, docker_output, docker_run, docker_start,
    image_reference, management_url, publish_argument, published_port, scrape_metrics_text,
    wait_container_healthy, wait_for_route, write_gobgp_config,
};
use serde_json::Value;
use tempfile::{NamedTempFile, TempDir};
use tokio::time::Instant;

const TIMEOUT: Duration = Duration::from_secs(60);
const TABLE: &str = "100";
/// `fib_metric`, the metric of every route the daemon installs.
const METRIC: u32 = 20;
const OTHER_METRIC: u32 = 50;

/// The IPv6 next hops are on a link of the host's own, since Docker turns IPv6
/// off on an interface to a network without it. Nobody has the addresses.
const HOST_V6: &str = "fd00:342::2/64";
const GATEWAYS_V6: [&str; 2] = ["fd00:342::3", "fd00:342::4"];

// What the peer announces, one prefix of each family.

/// Announced throughout; through the second gateway once the daemon is down.
const KEPT: [&str; 2] = ["203.0.113.0/24", "2001:db8:1::/48"];
/// Withdrawn while the daemon is down.
const GONE: [&str; 2] = ["198.51.100.0/25", "2001:db8:2::/48"];
/// A null route (RFC 7999), withdrawn while the daemon is down.
const NULL: [&str; 2] = ["192.0.2.66/32", "2001:db8:bad::66/128"];
/// Withdrawn while the daemon runs. The other program then adds the route the
/// daemon had.
const PAST: [&str; 2] = ["198.51.100.128/25", "2001:db8:3::/48"];
/// Announced when the other program already has the very route the daemon
/// would install.
const BLOCKED: [&str; 2] = ["192.0.2.128/25", "2001:db8:4::/48"];

/// Originated through the management API.
const ORIGINATED: [&str; 2] = ["203.0.113.64/26", "2001:db8:5::/48"];

// Prefixes only the other program has.
const OTHERS: [&str; 2] = ["10.200.0.0/16", "2001:db8:6::/48"];
const OTHERS_NULL: [&str; 2] = ["10.201.0.0/16", "2001:db8:7::/48"];

/// A kernel table, one line per route: every field that matters, in a fixed
/// order.
type Table = BTreeSet<String>;

fn via(prefix: &str, gateway: &str, metric: u32) -> String {
    let device = if gateway.contains(':') { "v0" } else { "eth0" };
    format!("unicast {prefix} via {gateway} dev {device} proto bgp metric {metric}")
}

fn null(prefix: &str) -> String {
    format!("blackhole {prefix} proto bgp metric {METRIC}")
}

/// `ip -j route`'s account of one route, as [`via`] and [`null`] write it.
fn line(route: &Value, host_length: &str) -> String {
    let text = |key: &str| route[key].as_str().unwrap_or("?").to_owned();
    let kind = route["type"].as_str().unwrap_or("unicast");
    let mut prefix = text("dst");
    if !prefix.contains('/') {
        prefix.push_str(host_length);
    }
    // The kernel puts an IPv6 null route on `lo`.
    let way = if kind == "blackhole" {
        String::new()
    } else {
        format!(" via {} dev {}", text("gateway"), text("dev"))
    };
    format!(
        "{kind} {prefix}{way} proto {} metric {}",
        text("protocol"),
        route["metric"]
    )
}

fn docker(args: &[&str]) -> String {
    let output = Command::new("docker")
        .args(args)
        .output()
        .expect("run docker");
    assert!(
        output.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

struct Site {
    daemon: ContainerGuard,
    /// Owns the network namespace, and with it the kernel tables.
    host: ContainerGuard,
    peer: ContainerGuard,
    /// The two next hops of each family.
    gateways: [[String; 2]; 2],
    /// The other program's routes, all of which must always be there.
    foreign: Table,
    /// The directory of the route journal.
    state: TempDir,
    _configs: [NamedTempFile; 2],
    // Dropped after the containers on it.
    _network: DockerNetwork,
}

impl Site {
    /// The host with the other program's routes, a peer that announces
    /// nothing yet, and a running daemon.
    fn start(shutdown_mode: &str) -> Self {
        let id = alloc_test_id();
        let name = format!("ironbgp-shutdown-fib-{id}");
        let network = DockerNetwork::create_in(name.clone(), SubnetPool::TEN);
        let ip = |host: u8| network.subnet().host_str(host);
        let (host_ip, peer_ip) = (ip(2), ip(3));
        let gateways = [[ip(3), ip(4)], GATEWAYS_V6.map(str::to_owned)];

        let peer_config = write_gobgp_config();
        let peer = docker_start(
            &format!("gobgpd-shutdown-fib-{id}"),
            GOBGPD_IMAGE,
            &name,
            Some(&peer_ip),
            false,
            peer_config.path().to_str().expect("UTF-8 path"),
            "/etc/gobgp/gobgpd.conf",
            None,
            None,
        );
        wait_container_healthy(&peer.0, Duration::from_secs(30));

        let host = docker_run(&[
            format!("--name=host-shutdown-fib-{id}"),
            format!("--network={name}"),
            format!("--ip={host_ip}"),
            "--user=0:0".into(),
            "--cap-add=NET_ADMIN".into(),
            "--sysctl=net.ipv6.conf.default.disable_ipv6=0".into(),
            "--no-healthcheck".into(),
            publish_argument(IRONBGPD_GRPC_PORT),
            publish_argument(IRONBGPD_METRICS_PORT),
            "--entrypoint=sleep".into(),
            image_reference(IRONBGPD_IMAGE),
            "infinity".into(),
        ]);
        for command in [
            "ip link add v0 type veth peer name v1",
            &format!("ip -6 addr add {HOST_V6} dev v0 nodad"),
            "ip link set v0 up",
            "ip link set v1 up",
        ] {
            let command: Vec<&str> = command.split(' ').collect();
            let _ = docker_output(&host.0, &command);
        }

        let mut config = NamedTempFile::new().expect("create a config file");
        write!(
            config,
            r#"
[daemon]
local_as          = 65002
bgp_id            = "10.0.0.2"
hold_time         = 9
grpc_port         = {IRONBGPD_GRPC_PORT}
management        = {{ address = "0.0.0.0", allow_insecure = true }}
metrics_port      = {IRONBGPD_METRICS_PORT}
metrics_address   = "0.0.0.0"
fib_table         = {TABLE}
fib_metric        = {METRIC}
next_hop_table    = 254
fib_journal       = "/state/routes"
shutdown_mode     = "{shutdown_mode}"
shutdown_deadline = 30

[[peers]]
address            = "{peer_ip}"
remote_as          = 65001
connect_retry_time = 1
import_default     = "accept"
export_default     = "accept"
blackhole_authorized_prefixes = ["{}", "{}"]
"#,
            NULL[0], NULL[1]
        )
        .expect("write the config");
        let state = tempfile::tempdir().expect("create the journal's directory");
        let daemon = docker_run(&[
            format!("--name=ironbgpd-shutdown-fib-{id}"),
            format!("--network=container:{}", host.0),
            "--user=0:0".into(),
            "--cap-add=NET_ADMIN".into(),
            format!("--volume={}:/etc/ironbgpd.toml:ro", config.path().display()),
            format!("--volume={}:/state", state.path().display()),
            image_reference(IRONBGPD_IMAGE),
            "/etc/ironbgpd.toml".into(),
        ]);

        let mut site = Self {
            daemon,
            host,
            peer,
            gateways,
            foreign: Table::new(),
            state,
            _configs: [peer_config, config],
            _network: network,
        };
        for (family, gateways) in site.gateways.clone().iter().enumerate() {
            site.add_foreign(&via(OTHERS[family], &gateways[0], METRIC));
            site.add_foreign(&null(OTHERS_NULL[family]));
            site.add_foreign(&via(KEPT[family], &gateways[0], OTHER_METRIC));
        }
        site
    }

    /// Another program adds `route` to the daemon's table. The kernel refuses
    /// it if the daemon's equal route is still there.
    fn add_foreign(&mut self, route: &str) {
        let family = if route.contains("::") { "-6" } else { "-4" };
        let mut args = vec!["ip", family, "route", "add"];
        args.extend(route.split_whitespace());
        args.extend(["table", TABLE]);
        let _ = docker_output(&self.host.0, &args);
        self.foreign.insert(route.to_owned());
    }

    /// The daemon's table as the kernel has it.
    fn table(&self) -> Table {
        let mut table = Table::new();
        for (family, host_length) in [("-4", "/32"), ("-6", "/128")] {
            let json = docker_output(
                &self.host.0,
                &["ip", "-j", family, "route", "show", "table", TABLE],
            );
            let routes: Vec<Value> =
                serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
            let count = routes.len();
            let before = table.len();
            table.extend(routes.iter().map(|route| line(route, host_length)));
            assert_eq!(table.len(), before + count, "a route twice: {json}");
        }
        table
    }

    /// The other program's routes and `ours`.
    fn with(&self, ours: impl IntoIterator<Item = String>) -> Table {
        self.foreign.iter().cloned().chain(ours).collect()
    }

    #[track_caller]
    fn assert_table(&self, expected: &Table, when: &str) {
        let table = self.table();
        assert!(
            table == *expected,
            "{when}: {}",
            self.report(&table, expected)
        );
    }

    async fn wait_for_table(&self, expected: &Table, what: &str) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let table = self.table();
            if table == *expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {}",
                self.report(&table, expected)
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn report(&self, table: &Table, expected: &Table) -> String {
        format!(
            "\nmissing: {:#?}\nunexpected: {:#?}\n{}",
            expected.difference(table).collect::<Vec<_>>(),
            table.difference(expected).collect::<Vec<_>>(),
            self.log()
        )
    }

    fn log(&self) -> String {
        let output = Command::new("docker")
            .args(["logs", "--tail", "60", &self.daemon.0])
            .output()
            .expect("docker logs");
        format!(
            "daemon log:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    fn gobgp(&self, family: usize, args: &[&str]) {
        let mut command = vec!["gobgp", "global", "rib", "-a", ["ipv4", "ipv6"][family]];
        command.extend(args);
        let _ = docker_output(&self.peer.0, &command);
    }

    /// The peer announces the prefix of each family through the `gateway`th
    /// next hop.
    fn announce(&self, prefixes: [&str; 2], gateway: usize) {
        for (family, prefix) in prefixes.iter().enumerate() {
            let next_hop = &self.gateways[family][gateway];
            self.gobgp(
                family,
                &["add", prefix, "nexthop", next_hop, "origin", "igp"],
            );
        }
    }

    fn announce_null(&self) {
        for (family, prefix) in NULL.iter().enumerate() {
            let next_hop = &self.gateways[family][0];
            self.gobgp(
                family,
                &[
                    "add",
                    prefix,
                    "nexthop",
                    next_hop,
                    "origin",
                    "igp",
                    "community",
                    "65535:666",
                ],
            );
        }
    }

    fn withdraw(&self, prefixes: [&str; 2]) {
        for (family, prefix) in prefixes.iter().enumerate() {
            self.gobgp(family, &["del", prefix]);
        }
    }

    /// The routes for `prefixes` through the `gateway`th next hop, as the
    /// daemon installs them.
    fn installed(&self, prefixes: [&str; 2], gateway: usize) -> [String; 2] {
        [0, 1].map(|family| via(prefixes[family], &self.gateways[family][gateway], METRIC))
    }

    /// What the daemon has in the kernel once [`Site::learn`] is done.
    fn ours(&self) -> Vec<String> {
        [
            self.installed(KEPT, 0),
            self.installed(GONE, 0),
            NULL.map(null),
        ]
        .concat()
    }

    async fn client(&self) -> IronbgpClient {
        let mut client =
            IronbgpClient::connect(management_url(&self.host.0)).expect("connect the client");
        let deadline = Instant::now() + TIMEOUT;
        while let Err(e) = client.originated_routes().await {
            assert!(Instant::now() < deadline, "{e}\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        client
    }

    /// The daemon learns and installs, originates, and sees a route withdrawn.
    async fn learn(&mut self) {
        self.announce(KEPT, 0);
        self.announce(GONE, 0);
        self.announce(PAST, 0);
        self.announce_null();
        let past = self.installed(PAST, 0);
        let installed = self.with(self.ours().into_iter().chain(past.clone()));
        self.wait_for_table(&installed, "the learned routes").await;

        let mut client = self.client().await;
        for (family, prefix) in ORIGINATED.iter().enumerate() {
            let route = OriginateRouteParams {
                prefix: (*prefix).to_owned(),
                next_hop: self.gateways[family][0].parse().expect("next hop"),
                origin: Origin::Igp,
                communities: vec![],
                large_communities: vec![],
                extended_communities: vec![],
                local_pref: None,
                med: None,
                next_hop_requirement: NextHopRequirement::default(),
            };
            client.originate_route(route).await.expect("originate");
            wait_for_route(&mut client, prefix, TIMEOUT)
                .await
                .expect("the originated route is selected");
        }

        // After the originations, so that the kernel writer has passed them.
        self.withdraw(PAST);
        self.wait_for_table(&self.with(self.ours()), "the withdrawal")
            .await;
        for route in past {
            self.add_foreign(&route);
        }
    }

    /// The other program adds a route, and then the peer announces the prefix
    /// with the same next hop. Returns when the daemon has found it blocked,
    /// so it is also done with everything before.
    async fn block(&mut self) {
        for route in self.installed(BLOCKED, 0) {
            self.add_foreign(&route);
        }
        self.announce(BLOCKED, 0);
        self.wait_for_blocked(1).await;
        self.assert_table(&self.with(self.ours()), "with a blocked route");
    }

    /// `count` routes of each family are blocked.
    async fn wait_for_blocked(&self, count: usize) {
        let port = published_port(&self.host.0, IRONBGPD_METRICS_PORT);
        let wanted = ["ipv4", "ipv6"]
            .map(|afi| format!("ironbgpd_bgp_fib_routes_blocked{{afi=\"{afi}\"}} {count}"));
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let metrics = scrape_metrics_text(port);
            if wanted.iter().all(|w| metrics.lines().any(|l| l == w)) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no {wanted:?} in:\n{metrics}\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Sends the daemon `signal`, waits for it to end and returns its exit
    /// status.
    async fn end(&self, signal: &str) -> String {
        docker(&["kill", "--signal", signal, &self.daemon.0]);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let format = "{{.State.Status}} {{.State.ExitCode}}";
            let state = docker(&["inspect", "--format", format, &self.daemon.0]);
            if let Some(status) = state.strip_prefix("exited ") {
                return status.to_owned();
            }
            assert!(
                Instant::now() < deadline,
                "still {state} after {signal}\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// While the daemon is down, the peer moves one route and withdraws the
    /// others, so that a route left behind cannot pass for one learned again.
    fn change_while_down(&self) {
        self.announce(KEPT, 1);
        self.withdraw(GONE);
        self.withdraw(NULL);
    }

    /// Starts the daemon again with the peer's process stopped: a connection
    /// opens, but no OPEN comes, so there is no session until
    /// [`Site::resume_peer`].
    fn start_without_a_session(&self) {
        docker(&["pause", &self.peer.0]);
        docker(&["start", &self.daemon.0]);
    }

    fn resume_peer(&self) {
        docker(&["unpause", &self.peer.0]);
    }

    /// The next start removes what was left behind and nothing else, before
    /// it has a session, and then installs what it learns.
    async fn start_cleans_up_and_learns_again(&self) {
        self.change_while_down();
        self.start_without_a_session();
        self.wait_for_table(&self.foreign, "the start to remove what was left behind")
            .await;
        self.resume_peer();
        let learned = self.with(self.installed(KEPT, 1));
        self.wait_for_table(&learned, "the route learned again")
            .await;
    }
}

#[tokio::test]
async fn a_withdraw_stop_removes_the_daemons_kernel_routes_and_forgets_them() {
    let mut site = Site::start("withdraw");
    site.learn().await;
    site.block().await;

    assert_eq!(site.end("TERM").await, "0", "{}", site.log());
    site.assert_table(&site.foreign, "after a withdraw stop");

    // The journal is emptied: a route the daemon had, added by another
    // program since, is not taken for one it left behind.
    site.change_while_down();
    for route in site.installed(GONE, 0).into_iter().chain(NULL.map(null)) {
        site.add_foreign(&route);
    }
    docker(&["start", &site.daemon.0]);
    // Learned after the start's clean-up.
    let learned = site.with(site.installed(KEPT, 1));
    site.wait_for_table(&learned, "the route learned again")
        .await;
}

#[tokio::test]
async fn a_retain_stop_leaves_the_kernel_routes_and_the_next_start_removes_them() {
    let mut site = Site::start("retain");
    site.learn().await;
    let running = site.with(site.ours());

    assert_eq!(site.end("TERM").await, "0", "{}", site.log());
    site.assert_table(&running, "after a retain stop");
    site.start_cleans_up_and_learns_again().await;

    // "A prefix that still is not as last chosen [...] makes the exit status
    // 1", and the routes stay all the same.
    for route in site.installed(BLOCKED, 0) {
        site.add_foreign(&route);
    }
    site.announce(BLOCKED, 0);
    site.wait_for_blocked(1).await;
    assert_eq!(site.end("TERM").await, "1", "{}", site.log());
    let kept = site.with(site.installed(KEPT, 1));
    site.assert_table(&kept, "after a retain stop with a blocked route");
}

#[tokio::test]
async fn after_a_crash_the_next_start_removes_the_recorded_routes_and_no_other() {
    // The mode does not matter to a process that cannot act on it.
    let mut site = Site::start("withdraw");
    site.learn().await;
    site.block().await;
    let running = site.with(site.ours());

    assert_eq!(site.end("KILL").await, "137", "{}", site.log());
    site.assert_table(&running, "after SIGKILL");
    site.start_cleans_up_and_learns_again().await;

    // The restarted daemon removes what it installed itself.
    assert_eq!(site.end("TERM").await, "0", "{}", site.log());
    site.assert_table(&site.foreign, "after a withdraw stop");
}

/// Routes that no journal names are nobody's: "its routes are not recorded, so
/// they are left in place and block this version from installing those
/// prefixes". Also shows that the clean-up the other tests see is the
/// journal's doing, and that they would notice without it.
#[tokio::test]
async fn without_its_journal_a_start_removes_nothing() {
    let mut site = Site::start("withdraw");
    site.learn().await;
    let running = site.with(site.ours());
    assert_eq!(site.end("KILL").await, "137", "{}", site.log());

    std::fs::remove_file(site.state.path().join("routes")).expect("remove the journal");
    site.change_while_down();
    docker(&["start", &site.daemon.0]);
    // Learned, and blocked by the route the crashed daemon left, so the
    // clean-up is over.
    site.wait_for_blocked(1).await;
    site.assert_table(&running, "after a start without a journal");

    assert_eq!(site.end("TERM").await, "0", "{}", site.log());
    site.assert_table(&running, "after its withdraw stop");
}
