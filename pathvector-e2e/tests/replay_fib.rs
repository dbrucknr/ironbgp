//! `[daemon] replay_timeout` with kernel route installation and a resolving
//! table apart from the installation table, against a real kernel and GoBGP.
//!
//! The daemon installs into table 100 (`fib_table`) and resolves next hops in
//! `main` (`next_hop_table`). It has two iBGP peers, one for each direction of
//! dialling: one only listens, so the daemon has to dial it; the other dials
//! the daemon, whose own dials to it go to a port nothing listens on. What is
//! sent is read at those peers.
//!
//! The expectations:
//!
//! - RFC 4271 §8.2.2, Idle: "In this state, BGP FSM refuses all incoming BGP
//!   connections for this peer." A held session is not started.
//! - RFC 4271 §9.1.2: a route whose `NEXT_HOP` "depicts an address that is not
//!   resolvable" MUST be excluded from route selection, so it is not
//!   advertised either (§9.1.3). §9.1.2.1: resolvable means the Routing Table
//!   holds a route matching the `NEXT_HOP`; BGP routes resolve "through the
//!   routes in the Routing Table", IGP, static and connected ones.
//! - `pathvectord/README.md`, "Kernel routing tables": that table is
//!   `next_hop_table`; a `blackhole` route makes what it covers unresolvable,
//!   even beneath a covering unicast route; and `next_hop_table` decides "the
//!   gateway and interface the installed route gets", while `fib_table` is
//!   where it is installed.
//!
//! Nothing here asserts what an originated route does to a kernel table
//! (issue #280).
//!
//! Linux only in effect: it runs in containers. No sleep decides a result: the
//! hold is observed until the dialling peer has tried more than once, and the
//! initial dump is over when its End-of-RIB (RFC 4724 §2) has arrived.

use std::{collections::BTreeSet, io::Write as _, time::Duration};

use pathvector_client::{
    DaemonClient, PathvectorClient,
    types::{Origin, OriginateRouteParams, ReplayOutcome},
};
use pathvector_e2e::{
    ContainerGuard, DockerNetwork, GOBGPD_IMAGE, PATHVECTORD_GRPC_PORT, PATHVECTORD_IMAGE,
    alloc_grpc_port, alloc_test_id, docker_output, docker_start, wait_container_healthy,
};
use serde_json::Value;
use tempfile::NamedTempFile;

const AS: u32 = 65002;
/// Nothing listens here.
const DEAD_PORT: u16 = 9;
const TIMEOUT: Duration = Duration::from_secs(60);

/// Eligible when replayed; its next hop stops resolving during the hold.
const LOSES: (&str, &str) = ("198.51.100.0/25", "100.64.1.1");
/// Not eligible when replayed; its next hop starts resolving during the hold.
const GAINS: (&str, &str) = ("198.51.100.128/25", "100.65.1.1");
/// Eligible throughout, by a route that changes during the hold.
const KEEPS: (&str, &str) = ("192.0.2.0/24", "100.66.1.1");
/// Never eligible.
const NEVER: (&str, &str) = ("203.0.113.0/25", "100.67.1.1");

/// Learned from a peer after the release, with the next hop of [`KEEPS`], so
/// the daemon has already resolved it by the route that is later replaced.
const LEARNED: &str = "203.0.113.128/25";
/// The gateway and interface that resolve it at the end. The interface does
/// not exist when the daemon starts.
const GATEWAY: &str = "10.99.0.2";
const INTERFACE: &str = "v0";

struct Site {
    daemon: ContainerGuard,
    /// Listens; the daemon dials it.
    dialled: ContainerGuard,
    /// Dials the daemon.
    dialling: ContainerGuard,
    daemon_ip: String,
    dialled_ip: String,
    client: PathvectorClient,
    _configs: Vec<NamedTempFile>,
    // Dropped after the containers on it.
    _network: DockerNetwork,
}

fn config_file(text: &str) -> NamedTempFile {
    let mut file = NamedTempFile::new().expect("create a config file");
    file.write_all(text.as_bytes())
        .expect("write a config file");
    file
}

fn gobgp_config(router_id: &str, daemon_ip: &str, passive: bool) -> NamedTempFile {
    config_file(&format!(
        r#"
[global.config]
  as        = {AS}
  router-id = "{router_id}"

[[neighbors]]
  [neighbors.config]
    neighbor-address = "{daemon_ip}"
    peer-as          = {AS}
  [neighbors.timers.config]
    hold-time          = 9
    keepalive-interval = 3
    connect-retry      = 5
  [neighbors.transport.config]
    passive-mode = {passive}
  [neighbors.graceful-restart.config]
    enabled      = true
    restart-time = 120
  [[neighbors.afi-safis]]
    [neighbors.afi-safis.config]
      afi-safi-name = "ipv4-unicast"
    [neighbors.afi-safis.mp-graceful-restart.config]
      enabled = true
"#
    ))
}

fn daemon_config(dialled_ip: &str, dialling_ip: &str) -> NamedTempFile {
    let peer = |address: &str, port: u16| {
        format!(
            r#"
[[peers]]
address            = "{address}"
port               = {port}
remote_as          = {AS}
connect_retry_time = 1
import_default     = "accept"
export_default     = "accept"
"#
        )
    };
    config_file(&format!(
        r#"
[daemon]
local_as              = {AS}
bgp_id                = "10.0.0.2"
hold_time             = 9
grpc_port             = {PATHVECTORD_GRPC_PORT}
management            = {{ address = "0.0.0.0", allow_insecure = true }}
graceful_restart_time = 120
replay_timeout        = 600
fib_table             = 100
next_hop_table        = 254
{}{}"#,
        peer(dialled_ip, 179),
        peer(dialling_ip, DEAD_PORT),
    ))
}

impl Site {
    /// Both peers up first, so that a daemon that did not hold its sessions
    /// would reach them at once.
    fn start() -> Self {
        let id = alloc_test_id();
        let third = id % 256;
        let ip = |host: u8| format!("10.231.{third}.{host}");
        let (daemon_ip, dialled_ip, dialling_ip) = (ip(2), ip(3), ip(4));
        let network_name = format!("pathvector-replay-fib-{id}");
        let network = DockerNetwork::create_with_subnet(
            network_name.clone(),
            &format!("10.231.{third}.0/24"),
        );

        let configs = vec![
            gobgp_config("1.0.0.3", &daemon_ip, true),
            gobgp_config("1.0.0.4", &daemon_ip, false),
            daemon_config(&dialled_ip, &dialling_ip),
        ];
        let path = |n: usize| configs[n].path().to_str().expect("UTF-8 path").to_owned();
        let gobgp = |name: &str, ip: &str, config: &str| {
            let container = docker_start(
                &format!("{name}-{id}"),
                GOBGPD_IMAGE,
                &network_name,
                Some(ip),
                false,
                config,
                "/etc/gobgp/gobgpd.conf",
                None,
                None,
            );
            wait_container_healthy(&container.0, Duration::from_secs(30));
            container
        };
        let dialled = gobgp("gobgpd-dialled", &dialled_ip, &path(0));
        let dialling = gobgp("gobgpd-dialling", &dialling_ip, &path(1));

        let grpc_port = alloc_grpc_port();
        // CAP_NET_ADMIN: the daemon installs routes, and the test changes
        // them.
        let daemon = docker_start(
            &format!("pathvectord-replay-fib-{id}"),
            PATHVECTORD_IMAGE,
            &network_name,
            Some(&daemon_ip),
            true,
            &path(2),
            "/etc/pathvectord.toml",
            Some(grpc_port),
            Some("/etc/pathvectord.toml"),
        );
        let client = PathvectorClient::connect(format!("http://127.0.0.1:{grpc_port}"))
            .expect("connect the client");

        Self {
            daemon,
            dialled,
            dialling,
            daemon_ip,
            dialled_ip,
            client,
            _configs: configs,
            _network: network,
        }
    }

    /// Runs `ip` in the daemon's network namespace.
    fn ip(&self, args: &str) -> String {
        let args: Vec<&str> = std::iter::once("ip")
            .chain(args.split_whitespace())
            .collect();
        docker_output(&self.daemon.0, &args)
    }

    /// The peer's view of its session with the daemon.
    fn neighbor(&self, peer: &ContainerGuard) -> Value {
        let json = docker_output(&peer.0, &["gobgp", "neighbor", &self.daemon_ip, "-j"]);
        serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"))
    }

    /// The prefixes the peer holds as received from the daemon.
    fn received(&self, peer: &ContainerGuard) -> BTreeSet<String> {
        let json = docker_output(
            &peer.0,
            &["gobgp", "neighbor", &self.daemon_ip, "adj-in", "-j"],
        );
        let routes: serde_json::Map<String, Value> =
            serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
        routes.keys().cloned().collect()
    }

    /// The daemon selects exactly these of the replayed prefixes.
    async fn wait_for_selection(&mut self, selected: &[&str], held_back: &[&str]) {
        let wanted: Vec<(&str, bool)> = selected
            .iter()
            .map(|p| (*p, true))
            .chain(held_back.iter().map(|p| (*p, false)))
            .collect();
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        loop {
            let mut seen = Vec::new();
            for (prefix, _) in &wanted {
                let best = self.client.get_best_route(prefix).await;
                seen.push((*prefix, best.expect("get_best_route").is_some()));
            }
            if seen == wanted {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "selected: {seen:?}, expected {wanted:?}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn wait_until(&self, what: &str, mut done: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        while !done() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}\nroutes: {}\nneighbor at the dialled peer: {}\n\
                 neighbor at the dialling peer: {}",
                self.ip("route show table all"),
                self.neighbor(&self.dialled),
                self.neighbor(&self.dialling),
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// How many messages of any kind the peer counts in one direction. GoBGP
/// leaves out a count of zero.
fn messages(neighbor: &Value, direction: &str) -> u64 {
    neighbor["state"]["messages"][direction]
        .as_object()
        .map_or(0, |counts| counts.values().filter_map(Value::as_u64).sum())
}

fn established(neighbor: &Value) -> bool {
    // SessionState::SESSION_STATE_ESTABLISHED in GoBGP's API.
    neighbor["state"]["session_state"] == 6
}

fn end_of_rib_received(neighbor: &Value) -> bool {
    neighbor["afi_safis"][0]["mp_graceful_restart"]["state"]["end_of_rib_received"] == true
}

fn originated((prefix, next_hop): (&str, &str)) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: next_hop.parse().expect("next hop"),
        origin: Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: pathvector_client::types::NextHopRequirement::default(),
    }
}

#[tokio::test]
async fn held_replay_follows_the_kernel_and_a_learned_route_uses_the_current_next_hop() {
    let mut site = Site::start();

    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let instance = loop {
        match site.client.originated_routes().await {
            Ok(listed) => break listed.daemon_instance_id.expect("an instance ID"),
            Err(e) => assert!(tokio::time::Instant::now() < deadline, "{e}"),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    // `main` after startup. The container's default route would resolve any
    // next hop, so everything under 100.64.0.0/10 is discarded unless a more
    // specific route says otherwise.
    let via_peer = site.dialled_ip.clone();
    site.ip("route add blackhole 100.64.0.0/10");
    site.ip(&format!("route add 100.64.0.0/16 via {via_peer}"));
    site.ip(&format!("route add 100.66.0.0/16 via {via_peer}"));

    // The controller replays while the sessions are held.
    let replay = [LOSES, GAINS, KEEPS, NEVER].map(originated).to_vec();
    site.client
        .originate_routes(replay)
        .await
        .expect("originate_routes");
    site.wait_for_selection(&[LOSES.0, KEEPS.0], &[GAINS.0, NEVER.0])
        .await;

    // Then `main` changes: one next hop stops resolving, another starts, and
    // a third is reached by a new gateway on a new interface.
    site.ip("route del 100.64.0.0/16");
    site.ip(&format!("route add 100.65.0.0/16 via {via_peer}"));
    site.ip(&format!("link add {INTERFACE} type veth peer name v1"));
    site.ip(&format!("addr add 10.99.0.1/24 dev {INTERFACE}"));
    site.ip(&format!("link set {INTERFACE} up"));
    site.ip("link set v1 up");
    site.ip(&format!(
        "route replace 100.66.0.0/16 via {GATEWAY} dev {INTERFACE}"
    ));
    site.wait_for_selection(&[GAINS.0, KEEPS.0], &[LOSES.0, NEVER.0])
        .await;

    // Still held. The dialling peer has connected and sent its OPEN more than
    // once, so the daemon has had the chance to answer; neither peer has had
    // a message of any kind from it.
    site.wait_until("two attempts by the dialling peer", || {
        let neighbor = site.neighbor(&site.dialling);
        neighbor["state"]["messages"]["sent"]["open"].as_u64() >= Some(2)
            || messages(&neighbor, "received") > 0
    })
    .await;
    for (direction, peer) in [("dialled", &site.dialled), ("dialling", &site.dialling)] {
        let neighbor = site.neighbor(peer);
        assert_eq!(
            messages(&neighbor, "received"),
            0,
            "the {direction} peer was sent a message while held: {neighbor}"
        );
        assert!(!established(&neighbor), "{direction}: {neighbor}");
    }
    let dialled = site.neighbor(&site.dialled);
    assert_eq!(
        messages(&dialled, "sent"),
        0,
        "dialled while held: {dialled}"
    );

    assert_eq!(
        site.client
            .complete_replay(&instance)
            .await
            .expect("complete_replay"),
        ReplayOutcome::Released
    );

    // Each peer's first update is over at its End-of-RIB.
    let eligible = BTreeSet::from([GAINS.0.to_owned(), KEEPS.0.to_owned()]);
    for peer in [&site.dialled, &site.dialling] {
        site.wait_until("End-of-RIB", || end_of_rib_received(&site.neighbor(peer)))
            .await;
        assert_eq!(site.received(peer), eligible);
    }

    let _ = docker_output(
        &site.dialled.0,
        &[
            "gobgp", "global", "rib", "add", LEARNED, "nexthop", KEEPS.1, "origin", "igp",
        ],
    );
    let everywhere = format!("route show table all exact {LEARNED}");
    site.wait_until("the learned route in a kernel table", || {
        !site.ip(&everywhere).trim().is_empty()
    })
    .await;
    let installed = site.ip(&everywhere);
    let lines: Vec<&str> = installed.lines().collect();
    assert_eq!(lines.len(), 1, "{installed}");
    for part in [
        format!("via {GATEWAY} dev {INTERFACE} "),
        "table 100 ".to_owned(),
        "proto bgp ".to_owned(),
    ] {
        assert!(lines[0].contains(&part), "no {part:?} in {installed}");
    }

    // Nothing was added to what the peers hold.
    for peer in [&site.dialled, &site.dialling] {
        assert_eq!(site.received(peer), eligible);
    }
}
