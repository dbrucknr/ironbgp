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
