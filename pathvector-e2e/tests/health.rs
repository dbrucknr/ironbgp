//! End-to-end tests for the health endpoints and the container health check.
//!
//! The daemon's failure cases are covered in `pathvectord`'s unit tests. What
//! only a container can show is what the image's `HEALTHCHECK` does: with a
//! health listener it asks `/readyz` at the address that listener is bound to,
//! and without one it looks for the gRPC listener on whichever address.

use std::{
    process::Command,
    time::{Duration, Instant},
};

use pathvector_e2e::{
    ContainerGuard, Harness, PATHVECTORD_GRPC_PORT, PATHVECTORD_HEALTH_PORT, PATHVECTORD_IMAGE,
    alloc_test_id, docker_start, wait_container_healthy,
};
use tempfile::NamedTempFile;

fn exec(container: &str, script: &str) -> String {
    let output = Command::new("docker")
        .args(["exec", container, "sh", "-c", script])
        .output()
        .expect("docker exec");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[tokio::test]
async fn container_health_follows_readyz() {
    let h = Harness::new().await;

    let readyz = exec(
        &h.pathvectord_id,
        &format!(
            "printf 'GET /readyz HTTP/1.0\\r\\n\\r\\n' | nc -w 2 127.0.0.1 {PATHVECTORD_HEALTH_PORT}"
        ),
    );
    assert!(readyz.starts_with("HTTP/1.1 200 "), "{readyz}");
    assert!(readyz.contains(r#""ready":true"#), "{readyz}");

    // The probe the HEALTHCHECK uses to choose between /readyz and gRPC.
    let listening = exec(
        &h.pathvectord_id,
        "ss -Hltn \"sport = :$PATHVECTOR_HEALTH_PORT\"",
    );
    assert!(
        listening.contains(&format!("127.0.0.1:{PATHVECTORD_HEALTH_PORT}")),
        "health listener not seen on loopback: {listening:?}"
    );
    wait_container_healthy(&h.pathvectord_id, Duration::from_secs(30));
}

fn health_status(container: &str) -> String {
    let output = Command::new("docker")
        .args(["inspect", "--format", "{{.State.Health.Status}}", container])
        .output()
        .expect("docker inspect");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A daemon with no peers and no network but its own loopback, with `daemon`
/// as extra lines of its `[daemon]` table. Also returns the configuration file
/// the container mounts.
fn lone_daemon(daemon: &str) -> (ContainerGuard, NamedTempFile) {
    let config = NamedTempFile::new().expect("config file");
    std::fs::write(
        config.path(),
        format!(
            r#"
[daemon]
local_as   = 65002
bgp_id     = "10.0.0.2"
grpc_port  = {PATHVECTORD_GRPC_PORT}
{daemon}
"#
        ),
    )
    .expect("write config");
    let container = docker_start(
        &format!("pathvectord-health-{}", alloc_test_id()),
        PATHVECTORD_IMAGE,
        "none",
        None,
        false,
        config.path().to_str().expect("UTF-8 path"),
        "/etc/pathvectord.toml",
        None,
        Some("/etc/pathvectord.toml"),
    );
    (container, config)
}

/// `health_address` need not include 127.0.0.1, and the check has to ask where
/// the listener is. `0.0.0.0` and `::` are the wildcards it asks over loopback.
#[test]
fn any_health_address_is_asked_where_it_listens() {
    for (address, listens) in [
        ("127.0.0.2", "127.0.0.2"),
        ("::1", "[::1]"),
        ("0.0.0.0", "0.0.0.0"),
        ("::", "*"),
    ] {
        let (pathvectord, _config) = lone_daemon(&format!(
            "health_port = {PATHVECTORD_HEALTH_PORT}\nhealth_address = \"{address}\""
        ));
        wait_container_healthy(&pathvectord.0, Duration::from_secs(30));

        // The premise: healthy was decided by /readyz on this listener.
        let health = exec(
            &pathvectord.0,
            "ss -Hltn \"sport = :$PATHVECTOR_HEALTH_PORT\"",
        );
        assert!(
            health.contains(&format!("{listens}:{PATHVECTORD_HEALTH_PORT} ")),
            "health_address {address}: {health:?}"
        );
    }
}

/// The other verdict. The gRPC port is listening here, so a check that missed
/// the health listener and fell back would call this daemon healthy.
#[test]
fn a_daemon_that_is_not_ready_is_unhealthy_on_any_health_address() {
    // RPKI rejection (the default) with no cache to load from: never ready.
    let (pathvectord, _config) = lone_daemon(&format!(
        "health_port = {PATHVECTORD_HEALTH_PORT}\nhealth_address = \"127.0.0.2\"\n\
         [daemon.rpki]\nhost = \"127.0.0.1\"\nport = 1"
    ));
    // The image allows 30 failed checks, one a second, before it gives up.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let status = health_status(&pathvectord.0);
        assert_ne!(status, "healthy");
        if status == "unhealthy" {
            break;
        }
        assert!(Instant::now() < deadline, "still {status:?}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// `[daemon.management] address` need not include 127.0.0.1. 127.0.0.2 stands
/// in for any such address: it is on every Linux loopback interface.
#[test]
fn without_a_health_listener_any_management_address_is_healthy() {
    let (pathvectord, _config) = lone_daemon(r#"management = { address = "127.0.0.2" }"#);
    wait_container_healthy(&pathvectord.0, Duration::from_secs(30));

    // The premise: nothing on 127.0.0.1, and no health listener to ask.
    let grpc = exec(
        &pathvectord.0,
        &format!("ss -Hltn \"sport = :{PATHVECTORD_GRPC_PORT}\""),
    );
    assert!(
        grpc.contains(&format!("127.0.0.2:{PATHVECTORD_GRPC_PORT}")),
        "{grpc:?}"
    );
    assert!(!grpc.contains("127.0.0.1:"), "{grpc:?}");
    let health = exec(
        &pathvectord.0,
        "ss -Hltn \"sport = :$PATHVECTOR_HEALTH_PORT\"",
    );
    assert!(health.trim().is_empty(), "{health:?}");
}
