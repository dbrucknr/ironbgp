//! End-to-end tests for the health endpoints and the container health check.
//!
//! The daemon's failure cases are covered in `pathvectord`'s unit tests. What
//! only a container can show is what the image's `HEALTHCHECK` does: with a
//! health listener it asks `/readyz`, and without one it looks for the gRPC
//! listener on whichever address it is bound to.

use std::{process::Command, time::Duration};

use pathvector_e2e::{
    Harness, PATHVECTORD_GRPC_PORT, PATHVECTORD_HEALTH_PORT, PATHVECTORD_IMAGE, alloc_test_id,
    docker_start, wait_container_healthy,
};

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

/// `[daemon.management] address` need not include 127.0.0.1. 127.0.0.2 stands
/// in for any such address: it is on every Linux loopback interface.
#[test]
fn without_a_health_listener_any_management_address_is_healthy() {
    let config = tempfile::NamedTempFile::new().expect("config file");
    std::fs::write(
        config.path(),
        format!(
            r#"
[daemon]
local_as   = 65002
bgp_id     = "10.0.0.2"
grpc_port  = {PATHVECTORD_GRPC_PORT}
management = {{ address = "127.0.0.2" }}
"#
        ),
    )
    .expect("write config");
    let pathvectord = docker_start(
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
