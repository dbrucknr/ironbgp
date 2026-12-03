//! End-to-end tests for management API security (issue #232).
//!
//! The daemon runs in a container with `[daemon.management.tls]`, peered with
//! GoBGP, and is called over its mapped port. "Cannot mutate" is checked at
//! the GoBGP peer and through a permitted client, not just by the refused
//! call's own status.

use std::{
    net::{IpAddr, Ipv4Addr},
    process::Command,
    time::Duration,
};

use pathvector_client::{
    ClientTls, DaemonClient, PathvectorClient,
    test_pki::{Issued, TestCa},
    types::{
        AddPeerParams, DaemonInstanceId, Origin, OriginateRouteParams, PolicyDirection,
        ReplayOutcome, SessionState,
    },
};
use pathvector_e2e::{
    ContainerGuard, DockerNetwork, GOBGPD_IMAGE, PATHVECTORD_GRPC_PORT, PATHVECTORD_IMAGE,
    alloc_grpc_port, alloc_test_id, container_network_ip, docker_start, wait_container_healthy,
    wait_for_established, wait_for_gobgp_rib_entry, wait_for_gobgp_rib_withdrawn,
    write_gobgp_config,
};
use tempfile::{NamedTempFile, TempDir};

/// Originated by the operator before the negative cases.
const KEPT: &str = "198.51.100.0/24";
/// What the refused callers try to originate.
const REFUSED: &str = "192.0.2.0/24";
/// Originated afterwards: once GoBGP has it, anything an earlier call had
/// caused would have arrived too.
const SENTINEL: &str = "203.0.113.0/24";

struct Pki {
    ca: TestCa,
    server: Issued,
}

impl Pki {
    fn new() -> Self {
        let ca = TestCa::new("e2e management CA");
        let server = ca.server(&["127.0.0.1"]);
        Self { ca, server }
    }

    /// A client for the daemon at `port` that presents `identity`.
    fn client(&self, port: u16, identity: &Issued) -> PathvectorClient {
        let tls = ClientTls::from_pem(
            self.ca.certificate(),
            identity.certificate.clone(),
            identity.private_key.clone(),
        );
        PathvectorClient::connect_tls(format!("https://127.0.0.1:{port}"), &tls)
            .expect("connect_tls")
    }
}

/// One GoBGP and one pathvectord, with `management` as the daemon's
/// `[daemon.management]` tables.
struct Setup {
    // Dropped in declaration order: containers before the network.
    gobgpd: ContainerGuard,
    _pathvectord: ContainerGuard,
    _gobgpd_config: NamedTempFile,
    _config_dir: TempDir,
    _network: DockerNetwork,
    peer: Ipv4Addr,
    port: u16,
}

impl Setup {
    fn start(management: &str, pki: &Pki) -> Self {
        let test_id = alloc_test_id();
        let port = alloc_grpc_port();
        let network_name = format!("pathvector-mgmt-test-{test_id}");
        let subnet = format!("10.{}.{}.0/24", (test_id >> 8) & 0xff, test_id & 0xff);
        let network = DockerNetwork::create_with_subnet(network_name.clone(), &subnet);

        let gobgpd_config = write_gobgp_config();
        let gobgpd = docker_start(
            &format!("gobgpd-mgmt-{test_id}"),
            GOBGPD_IMAGE,
            &network_name,
            None,
            false,
            gobgpd_config.path().to_str().expect("UTF-8 path"),
            "/etc/gobgp/gobgpd.conf",
            None,
            None,
        );
        wait_container_healthy(&gobgpd.0, Duration::from_secs(30));
        let peer = container_network_ip(&gobgpd.0, &network_name);

        // The configuration and the certificates it names, in one mounted
        // directory: relative paths are taken from the file's directory.
        let config_dir = tempfile::tempdir().expect("config dir");
        let write = |name: &str, contents: &str| {
            std::fs::write(config_dir.path().join(name), contents).expect("write config file");
        };
        write("ca.pem", pki.ca.certificate());
        write("server.pem", &pki.server.certificate);
        write("server.key", &pki.server.private_key);
        write(
            "pathvectord.toml",
            &format!(
                r#"
[daemon]
local_as  = 65002
bgp_id    = "10.0.0.2"
hold_time = 9
grpc_port = {PATHVECTORD_GRPC_PORT}
{management}

[[peers]]
address        = "{peer}"
remote_as      = 65001
import_default = "accept"
export_default = "accept"
"#
            ),
        );

        let pathvectord = docker_start(
            &format!("pathvectord-mgmt-{test_id}"),
            PATHVECTORD_IMAGE,
            &network_name,
            None,
            false,
            config_dir.path().to_str().expect("UTF-8 path"),
            "/etc/pathvector",
            Some(port),
            Some("/etc/pathvector/pathvectord.toml"),
        );
        wait_container_healthy(&pathvectord.0, Duration::from_secs(30));

        Self {
            gobgpd,
            _pathvectord: pathvectord,
            _gobgpd_config: gobgpd_config,
            _config_dir: config_dir,
            _network: network,
            peer,
            port,
        }
    }

    fn gobgp_rib(&self) -> String {
        let output = Command::new("docker")
            .args(["exec", &self.gobgpd.0, "gobgp", "global", "rib"])
            .output()
            .expect("docker exec gobgp");
        assert!(output.status.success(), "gobgp global rib failed");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}

const MUTUAL_TLS: &str = r#"
[daemon.management]
address = "0.0.0.0"

[daemon.management.tls]
certificate   = "server.pem"
private_key   = "server.key"
client_ca     = "ca.pem"
read_clients  = ["dns:viewer.example"]
write_clients = ["dns:operator.example"]
"#;

fn params(prefix: &str) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: "10.0.0.2".to_owned(),
        origin: Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: pathvector_client::types::NextHopRequirement::default(),
    }
}

/// Makes every mutating call as `client`, each of which must fail. There must
/// be a stored export change for `peer`, so that `ClearStoredPolicy` has
/// something to refuse.
async fn every_mutation_fails(
    who: &str,
    client: &mut PathvectorClient,
    peer: Ipv4Addr,
    instance: &DaemonInstanceId,
) {
    let peer_ip = IpAddr::V4(peer);
    let peer = peer.to_string();
    let add = AddPeerParams {
        address: "10.255.255.1".parse().expect("address"),
        remote_as: 65009,
        port: None,
        import_default: None,
        export_default: None,
        md5_password: None,
        originated_next_hop_v4: pathvector_client::types::OriginatedNextHop::default(),
        originated_next_hop_v6: pathvector_client::types::OriginatedNextHop::default(),
    };
    let outcomes = [
        (
            "OriginateRoute",
            client.originate_route(params(REFUSED)).await.is_err(),
        ),
        (
            "OriginateRoutes",
            client
                .originate_routes(vec![params(REFUSED)])
                .await
                .is_err(),
        ),
        (
            "WithdrawOriginatedRoute",
            client.withdraw_originated_route(KEPT).await.is_err(),
        ),
        (
            "WithdrawOriginatedRoutes",
            client
                .withdraw_originated_routes(vec![KEPT.to_owned()])
                .await
                .is_err(),
        ),
        (
            "ClearStoredPolicy",
            client
                .clear_stored_policy(peer_ip, PolicyDirection::Export)
                .await
                .is_err(),
        ),
        (
            "SetExportDefault",
            client.set_export_default(&peer, false).await.is_err(),
        ),
        (
            "SetImportDefault",
            client.set_import_default(&peer, false).await.is_err(),
        ),
        (
            "SoftReset",
            client.soft_reset(peer_ip, "ipv4").await.is_err(),
        ),
        (
            "AddPeer",
            DaemonClient::add_peer(client, add).await.is_err(),
        ),
        ("RemovePeer", client.remove_peer(peer_ip).await.is_err()),
        // With this process's ID, which a caller let through would have
        // accepted.
        (
            "CompleteReplay",
            client.complete_replay(instance).await.is_err(),
        ),
    ];
    for (method, failed) in outcomes {
        assert!(failed, "{who}: {method} succeeded");
    }
}

#[tokio::test]
async fn unauthorized_callers_cannot_change_routing() {
    let pki = Pki::new();
    let h = Setup::start(MUTUAL_TLS, &pki);
    let mut operator = pki.client(h.port, &pki.ca.client("operator.example"));
    let peer_ip = IpAddr::V4(h.peer);
    wait_for_established(&mut operator, h.peer, Duration::from_secs(30))
        .await
        .expect("BGP session did not establish");

    operator
        .originate_route(params(KEPT))
        .await
        .expect("operator originates");
    wait_for_gobgp_rib_entry(&h.gobgpd.0, KEPT, Duration::from_secs(15))
        .await
        .expect("permitted origination reaches GoBGP");

    // A stored change that repeats what the config file says.
    operator
        .set_export_default(&h.peer.to_string(), true)
        .await
        .expect("operator stores a policy change");
    let instance = operator
        .originated_routes()
        .await
        .expect("read the instance ID")
        .daemon_instance_id
        .expect("the daemon names itself");

    // No certificate and no TLS.
    let mut plaintext = PathvectorClient::connect(format!("http://127.0.0.1:{}", h.port))
        .expect("plaintext client");
    assert!(
        plaintext.list_peers().await.is_err(),
        "plaintext was served"
    );
    every_mutation_fails("plaintext", &mut plaintext, h.peer, &instance).await;

    // The operator's name, signed by a CA the daemon does not trust.
    let forged = TestCa::new("another CA").client("operator.example");
    let mut wrong_ca = pki.client(h.port, &forged);
    assert!(wrong_ca.list_peers().await.is_err(), "wrong CA was served");
    every_mutation_fails("wrong CA", &mut wrong_ca, h.peer, &instance).await;

    // The right CA, a name that is not listed.
    let mut stranger = pki.client(h.port, &pki.ca.client("stranger.example"));
    assert!(stranger.list_peers().await.is_err(), "stranger was served");
    every_mutation_fails("unlisted", &mut stranger, h.peer, &instance).await;

    let mut viewer = pki.client(h.port, &pki.ca.client("viewer.example"));
    assert_eq!(viewer.list_peers().await.expect("viewer reads").len(), 1);
    every_mutation_fails("read-only", &mut viewer, h.peer, &instance).await;

    // Nothing changed: the same peer, still established; the same originated
    // route; and GoBGP saw neither a withdrawal nor the refused prefix.
    let peers = operator.list_peers().await.expect("list peers");
    assert_eq!(peers.len(), 1, "{peers:?}");
    assert_eq!(peers[0].address, peer_ip);
    assert_eq!(peers[0].session_state, SessionState::Established);
    let originated: Vec<String> = operator
        .list_originated_routes()
        .await
        .expect("list originated")
        .into_iter()
        .map(|route| route.prefix)
        .collect();
    assert_eq!(originated, [KEPT]);
    let stored: Vec<_> = operator
        .list_stored_policies()
        .await
        .expect("list stored policies")
        .into_iter()
        .map(|p| (p.peer, p.direction, p.accept))
        .collect();
    assert_eq!(stored, [(peer_ip, PolicyDirection::Export, true)]);

    operator
        .originate_route(params(SENTINEL))
        .await
        .expect("operator originates the sentinel");
    wait_for_gobgp_rib_entry(&h.gobgpd.0, SENTINEL, Duration::from_secs(15))
        .await
        .expect("export policy still accepts, and the session still carries routes");
    let rib = h.gobgp_rib();
    assert!(rib.contains(KEPT), "{rib}");
    assert!(!rib.contains(REFUSED), "{rib}");

    // And the permitted client can still withdraw.
    operator
        .withdraw_originated_route(KEPT)
        .await
        .expect("operator withdraws");
    wait_for_gobgp_rib_withdrawn(&h.gobgpd.0, KEPT, Duration::from_secs(15))
        .await
        .expect("permitted withdrawal reaches GoBGP");
    // The call the others were refused is one the daemon would have made.
    operator
        .clear_stored_policy(peer_ip, PolicyDirection::Export)
        .await
        .expect("operator clears the stored change");
    assert_eq!(
        operator
            .complete_replay(&instance)
            .await
            .expect("operator completes the replay"),
        ReplayOutcome::NotEnabled
    );
}

/// Without `[daemon.management]` the API listens on loopback inside the
/// container, so a mapped port reaches nothing.
#[tokio::test]
async fn the_default_listener_is_not_reachable_from_outside() {
    let pki = Pki::new();
    let h = Setup::start("", &pki);
    let mut client = PathvectorClient::connect(format!("http://127.0.0.1:{}", h.port))
        .expect("plaintext client");

    let listed = tokio::time::timeout(Duration::from_secs(10), client.list_peers())
        .await
        .expect("the call returns");
    assert!(listed.is_err(), "reachable from outside: {listed:?}");
    assert!(client.originate_route(params(REFUSED)).await.is_err());
}
