//! End-to-end tests for the health endpoints and the container health check.
//!
//! The daemon's failure cases are covered in `pathvectord`'s unit tests. What
//! only a container can show is that the image's `HEALTHCHECK` really asks
//! `/readyz`, and does not fall back to probing the gRPC port.

use std::{process::Command, time::Duration};

use pathvector_e2e::{Harness, PATHVECTORD_HEALTH_PORT, wait_container_healthy};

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
