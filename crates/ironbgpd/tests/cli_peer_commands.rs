//! The real `ironbgp` CLI against the real `ironbgpd`: `peer add` and
//! `peer remove` reach the daemon and change its peers.
//!
//! The CLI's `--address` is the daemon's endpoint, on every subcommand. `peer
//! add --address <PEER>` and `peer remove <PEER>` once took the peer's address
//! for it too, dialled that, and failed with `gRPC error Unknown error:
//! transport error`, without a word reaching the daemon. The CLI's own tests
//! could not see it: they parse the command line, or run it against a mock
//! that ignores where it is told to connect.
//!
//! Each case asks the daemon, over the management API, whether it has the
//! peer, rather than trusting what the CLI printed.

mod common;

use std::{
    path::PathBuf,
    process::{Command, Output},
    sync::OnceLock,
};

use common::*;

/// Where the CLI is: built now, so that it is this checkout's and not a
/// leftover. `cargo test -p ironbgpd` builds only the daemon, and cargo
/// gives a test the path of its own package's binaries alone.
fn cli_binary() -> &'static PathBuf {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let build = Command::new(cargo)
            .args(["build", "--package", "ironbgp", "--message-format=json"])
            .output()
            .expect("run cargo to build the CLI");
        assert!(
            build.status.success(),
            "building the CLI failed:\n{}",
            String::from_utf8_lossy(&build.stderr)
        );
        String::from_utf8(build.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|message| message["reason"] == "compiler-artifact")
            .filter(|message| message["target"]["name"] == "ironbgp")
            .find_map(|message| message["executable"].as_str().map(PathBuf::from))
            .expect("cargo reports the CLI's executable")
    })
}

/// Where on the command line the daemon's endpoint is given.
#[derive(Clone, Copy, Debug)]
enum Endpoint {
    /// `IRONBGP_ADDRESS`.
    Environment,
    /// `ironbgp --address URL peer ...`
    BeforeSubcommand,
    /// `ironbgp peer ... --address URL`
    AfterSubcommand,
}

const ENDPOINTS: [Endpoint; 3] = [
    Endpoint::Environment,
    Endpoint::BeforeSubcommand,
    Endpoint::AfterSubcommand,
];

/// Runs `ironbgp <args>` with the daemon's endpoint `url` given as `how`.
fn ironbgp(how: Endpoint, url: &str, args: &[&str]) -> Output {
    let mut command = Command::new(cli_binary());
    command.env_remove("IRONBGP_ADDRESS");
    match how {
        Endpoint::Environment => {
            command.env("IRONBGP_ADDRESS", url).args(args);
        }
        Endpoint::BeforeSubcommand => {
            command.args(["--address", url]).args(args);
        }
        Endpoint::AfterSubcommand => {
            command.args(args).args(["--address", url]);
        }
    }
    command.output().unwrap()
}

fn succeeded(how: Endpoint, output: &Output) {
    assert!(
        output.status.success(),
        "{how:?}: {:?}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A peer the CLI adds is in the daemon with the AS it was given, however the
/// daemon's endpoint was passed, for either family; and one it removes is gone.
#[tokio::test]
async fn peer_add_and_remove_reach_the_daemon_however_its_endpoint_is_given() {
    let site = Site::new("");
    let mut daemon = site.start().await;
    let url = format!("http://127.0.0.1:{}", daemon.grpc_port);

    for (how, (peer, remote_as)) in ENDPOINTS.into_iter().zip([
        ("192.0.2.50", 65050_u32),
        ("192.0.2.51", 65051),
        ("2001:db8::52", 65052),
    ]) {
        let asn = remote_as.to_string();
        let out = ironbgp(how, &url, &["peer", "add", peer, "--remote-as", &asn]);
        succeeded(how, &out);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(&format!("Peer {peer} added.")),
            "{how:?}: {out:?}"
        );
        daemon.wait_for_peer(ip(peer), true).await;
        assert!(
            daemon.peers().await.contains(&(ip(peer), remote_as)),
            "{how:?}: the daemon has {:?}",
            daemon.peers().await
        );
    }

    for (how, peer) in ENDPOINTS
        .into_iter()
        .zip(["192.0.2.50", "192.0.2.51", "2001:db8::52"])
    {
        let out = ironbgp(how, &url, &["peer", "remove", peer]);
        succeeded(how, &out);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(&format!("Peer {peer} removed.")),
            "{how:?}: {out:?}"
        );
        daemon.wait_for_peer(ip(peer), false).await;
    }
    assert!(daemon.peers().await.is_empty());
}

/// The form the README documented, `peer add --address <PEER>`, is refused
/// before anything is dialled, and says what to write. It changes nothing in
/// the daemon.
#[tokio::test]
async fn the_old_peer_add_spelling_is_refused_and_says_what_to_use() {
    let site = Site::new("");
    let mut daemon = site.start().await;
    let url = format!("http://127.0.0.1:{}", daemon.grpc_port);

    let out = ironbgp(
        Endpoint::Environment,
        &url,
        &[
            "peer",
            "add",
            "--address",
            "192.0.2.50",
            "--remote-as",
            "65050",
        ],
    );

    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("peer add 192.0.2.50 --remote-as"),
        "the error does not say what to use:\n{stderr}"
    );
    assert!(
        !stderr.contains("transport error"),
        "it dialled something:\n{stderr}"
    );
    assert!(daemon.peers().await.is_empty());
}

/// Issue #182: a peer the daemon cannot save is not added, and the CLI says so
/// and fails. The sidecar's temporary file cannot be created because a
/// directory has its name, which holds for any user, root included.
#[tokio::test]
async fn a_peer_the_daemon_refuses_fails_the_command_and_says_why() {
    let site = Site::new("");
    let mut daemon = site.start().await;
    let url = format!("http://127.0.0.1:{}", daemon.grpc_port);
    let in_the_way = site.sidecar().with_extension("tmp");
    std::fs::create_dir(&in_the_way).unwrap();
    let add = ["peer", "add", "192.0.2.50", "--remote-as", "65050"];

    let out = ironbgp(Endpoint::Environment, &url, &add);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("192.0.2.50 was not added") && stderr.contains("could not be saved"),
        "the error does not say why:\n{stderr}"
    );
    assert!(out.stdout.is_empty(), "{out:?}");
    assert!(daemon.peers().await.is_empty());

    std::fs::remove_dir(&in_the_way).unwrap();
    succeeded(
        Endpoint::Environment,
        &ironbgp(Endpoint::Environment, &url, &add),
    );
    assert!(daemon.peers().await.contains(&(ip("192.0.2.50"), 65050)));
}

/// Issue #170: every option of `peer add` reaches the daemon as the setting of
/// that name, which the saved peer shows, and what `ironbgpd check` would warn
/// about is printed without failing the command. The `Site`'s
/// `graceful_restart_time` of 120 s with the default 120 s between dials is one
/// such warning, `max_prefixes_v4 = 0` another.
#[tokio::test]
async fn every_option_of_peer_add_is_saved_and_its_warnings_are_printed() {
    let mut site = Site::new("");
    site.daemon_lines = "confederation_id = 64500".into();
    let mut daemon = site.start().await;
    let url = format!("http://127.0.0.1:{}", daemon.grpc_port);
    let add = |args: &str| {
        let args: Vec<&str> = ["peer", "add"].into_iter().chain(args.split(' ')).collect();
        ironbgp(Endpoint::Environment, &url, &args)
    };
    let warnings = |out: &Output| -> Vec<String> {
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter_map(|line| line.strip_prefix("warning: "))
            .map(|warning| warning.split_once(": ").unwrap().0.to_owned())
            .collect()
    };

    let external = add(
        "192.0.2.50 --remote-as 65050 --hold-time 30 --connect-retry-time 5 \
         --stale-route-time 0 --role customer --blackhole-authorized-prefixes \
         198.51.100.0/24,2001:db8:100::/40 --ebgp-multihop 4 --import-default-v6 reject \
         --shutdown-message moving --idle-hold-time 2 --max-idle-hold-time 50 \
         --automatic-retry-limit 0",
    );
    succeeded(Endpoint::Environment, &external);
    assert!(warnings(&external).is_empty(), "{external:?}");
    let member = add(
        "192.0.2.51 --remote-as 65051 --confederation-member --ttl-security-hops 1 \
         --next-hop-self --max-prefixes-v4 0",
    );
    succeeded(Endpoint::Environment, &member);
    assert_eq!(
        warnings(&member),
        ["connect_retry_time", "max_prefixes_v4"],
        "{member:?}"
    );

    let saved: toml::Table = site.sidecar_text().parse().unwrap();
    let peers = saved["peers"].as_array().unwrap();
    let expected: [toml::Table; 2] = [
        "address = \"192.0.2.50\"\nremote_as = 65050\nhold_time = 30\nconnect_retry_time = 5\n\
         stale_route_time = 0\nrole = \"customer\"\n\
         blackhole_authorized_prefixes = [\"198.51.100.0/24\", \"2001:db8:100::/40\"]\n\
         ebgp_multihop = 4\nimport_default_v6 = \"reject\"\nshutdown_message = \"moving\"\n\
         idle_hold_time = 2\nmax_idle_hold_time = 50\nautomatic_retry_limit = 0"
            .parse()
            .unwrap(),
        "address = \"192.0.2.51\"\nremote_as = 65051\nconfederation_member = true\n\
         ttl_security_hops = 1\nnext_hop_self = true\nmax_prefixes_v4 = 0"
            .parse()
            .unwrap(),
    ];
    assert_eq!(peers.len(), expected.len());
    for (saved, expected) in peers.iter().zip(&expected) {
        for (key, value) in expected {
            assert_eq!(saved.get(key), Some(value), "{key} in {saved}");
        }
    }
    assert_eq!(daemon.peers().await.len(), 2);
}
