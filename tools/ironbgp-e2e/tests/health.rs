//! End-to-end tests for the health endpoints and the container health check.
//!
//! The daemon's failure cases are covered in `ironbgpd`'s unit tests. What
//! only a container can show is what the image's `HEALTHCHECK` does
//! (`ironbgpd-healthcheck.sh`): with a health listener it asks `/livez` at the
//! address that listener is bound to, and without one it asks the management
//! API. Healthy means started and answering, not ready, because an
//! orchestrator may replace an unhealthy container (#516).

use std::{
    process::Command,
    time::{Duration, Instant},
};

use ironbgp_e2e::{
    ContainerGuard, Harness, IRONBGPD_GRPC_PORT, IRONBGPD_HEALTH_PORT, IRONBGPD_IMAGE,
    alloc_test_id, image_reference, wait_container_healthy,
};
use tempfile::NamedTempFile;

/// `grpc_port` when the configuration does not set it, as documented in
/// `crates/ironbgpd/README.md` ("Configuration").
const DEFAULT_GRPC_PORT: u16 = 50_051;

fn exec(container: &str, script: &str) -> String {
    let output = Command::new("docker")
        .args(["exec", container, "sh", "-c", script])
        .output()
        .expect("docker exec");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Runs the image's health check once, now: whether it passed, and its output.
fn check(container: &str) -> (bool, String) {
    let output = Command::new("docker")
        .args(["exec", container, "ironbgpd-healthcheck"])
        .output()
        .expect("docker exec");
    // Not 126 or 127: the check ran, and gave this verdict.
    assert!(
        matches!(output.status.code(), Some(0 | 1)),
        "the check did not run: {output:?}"
    );
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// What listens on `port` in the container, as `ss` prints it.
fn listening(container: &str, port: u16) -> String {
    exec(container, &format!("ss -Hltn \"sport = :{port}\""))
}

fn inspect(object: &str, format: &str) -> String {
    let output = Command::new("docker")
        .args(["inspect", "--format", format, object])
        .output()
        .expect("docker inspect");
    assert!(output.status.success(), "docker inspect {object}");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn wait_for_health_status(container: &str, wanted: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let status = inspect(container, "{{.State.Health.Status}}");
        if status == wanted {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "still {status:?}, not {wanted:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn run(args: &[&str]) -> ContainerGuard {
    let output = Command::new("docker")
        .args(["run", "--detach", "--network=none"])
        .arg(format!("--name=ironbgpd-health-{}", alloc_test_id()))
        .args(args)
        .output()
        .expect("docker run");
    assert!(
        output.status.success(),
        "docker run {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    ContainerGuard(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// A daemon with no peers and no network but its own loopback, with `daemon`
/// as the rest of its `[daemon]` table and `options` for `docker run`. Also
/// returns the configuration file the container mounts.
fn lone_daemon(daemon: &str, options: &[&str]) -> (ContainerGuard, NamedTempFile) {
    let config = NamedTempFile::new().expect("config file");
    std::fs::write(
        config.path(),
        format!("[daemon]\nlocal_as = 65002\nbgp_id = \"10.0.0.2\"\n{daemon}\n"),
    )
    .expect("write config");
    let volume = format!(
        "--volume={}:/etc/ironbgpd.toml",
        config.path().to_str().expect("UTF-8 path")
    );
    let image = image_reference(IRONBGPD_IMAGE);
    let mut args = options.to_vec();
    args.extend([volume.as_str(), &image, "/etc/ironbgpd.toml"]);
    (run(&args), config)
}

/// A configuration with only what the daemon requires: the port the image
/// exposes and checks has to be the one the daemon opens (#516).
#[test]
fn the_default_configuration_is_healthy() {
    let (ironbgpd, _config) = lone_daemon("", &[]);
    wait_container_healthy(&ironbgpd.0, Duration::from_secs(30));

    // The premise: the management API decided it, on loopback only.
    let grpc = listening(&ironbgpd.0, DEFAULT_GRPC_PORT);
    assert!(
        grpc.contains(&format!("127.0.0.1:{DEFAULT_GRPC_PORT} ")) && grpc.lines().count() == 1,
        "{grpc:?}"
    );
    assert_eq!(listening(&ironbgpd.0, IRONBGPD_HEALTH_PORT), "");

    assert_eq!(
        inspect(&ironbgpd.0, "{{json .Config.ExposedPorts}}"),
        format!(r#"{{"{DEFAULT_GRPC_PORT}/tcp":{{}}}}"#)
    );
}

/// A port the image does not know needs `IRONBGP_GRPC_PORT`, and the failed
/// check says so.
#[test]
fn another_grpc_port_is_found_through_its_variable() {
    let (named, _config) = lone_daemon("grpc_port = 50999", &["--env=IRONBGP_GRPC_PORT=50999"]);
    wait_container_healthy(&named.0, Duration::from_secs(30));

    let (unnamed, _config) = lone_daemon("grpc_port = 50999", &["--health-retries=1"]);
    wait_for_health_status(&unnamed.0, "unhealthy", Duration::from_secs(30));
    // The daemon itself is up: the verdict is about the port.
    assert!(listening(&unnamed.0, 50_999).contains("127.0.0.1:50999 "));
    let (passed, why) = check(&unnamed.0);
    assert!(!passed && why.contains("IRONBGP_GRPC_PORT"), "{why:?}");
}

/// A daemon that is frozen serves nobody, though the kernel still accepts
/// connections to its ports: both checks have to need an answer.
#[test]
fn a_daemon_that_does_not_answer_is_unhealthy() {
    for (config, port) in [
        (String::new(), DEFAULT_GRPC_PORT),
        (
            format!("health_port = {IRONBGPD_HEALTH_PORT}"),
            IRONBGPD_HEALTH_PORT,
        ),
    ] {
        let (ironbgpd, _config) = lone_daemon(&config, &[]);
        wait_container_healthy(&ironbgpd.0, Duration::from_secs(30));

        let stopped = Command::new("docker")
            .args(["kill", "--signal=STOP", &ironbgpd.0])
            .output()
            .expect("docker kill");
        assert!(stopped.status.success(), "{stopped:?}");

        let (passed, why) = check(&ironbgpd.0);
        assert!(!passed, "port {port}: {why:?}");
        assert!(
            !listening(&ironbgpd.0, port).is_empty(),
            "port {port} is no longer listening, so this shows nothing"
        );
    }
}

#[tokio::test]
async fn a_ready_daemon_is_healthy() {
    let h = Harness::new().await;

    let readyz = exec(
        &h.ironbgpd_id,
        &format!(
            "printf 'GET /readyz HTTP/1.0\\r\\n\\r\\n' | nc -w 2 127.0.0.1 {IRONBGPD_HEALTH_PORT}"
        ),
    );
    assert!(readyz.starts_with("HTTP/1.1 200 "), "{readyz}");
    assert!(readyz.contains(r#""ready":true"#), "{readyz}");

    // The probe the HEALTHCHECK uses to choose between /livez and gRPC.
    let listening = listening(&h.ironbgpd_id, IRONBGPD_HEALTH_PORT);
    assert!(
        listening.contains(&format!("127.0.0.1:{IRONBGPD_HEALTH_PORT}")),
        "health listener not seen on loopback: {listening:?}"
    );
    wait_container_healthy(&h.ironbgpd_id, Duration::from_secs(30));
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
        let (ironbgpd, _config) = lone_daemon(
            &format!("health_port = {IRONBGPD_HEALTH_PORT}\nhealth_address = \"{address}\""),
            &[],
        );
        wait_container_healthy(&ironbgpd.0, Duration::from_secs(30));

        // The premise: healthy was decided by /livez on this listener.
        let health = listening(&ironbgpd.0, IRONBGPD_HEALTH_PORT);
        assert!(
            health.contains(&format!("{listens}:{IRONBGPD_HEALTH_PORT} ")),
            "health_address {address}: {health:?}"
        );
    }
}

/// An orchestrator may replace an unhealthy container, and a restart drops every
/// session and withdraws every originated route. So a daemon that lacks
/// something it requires is for an alert on `/readyz`, not unhealthy.
#[test]
fn a_started_daemon_that_is_not_ready_is_healthy() {
    // RPKI rejection with no cache to load from: never ready.
    let (ironbgpd, _config) = lone_daemon(
        &format!(
            "health_port = {IRONBGPD_HEALTH_PORT}\n\
             [daemon.rpki]\nhost = \"127.0.0.1\"\nport = 1\nreject_invalid = true"
        ),
        &[],
    );
    wait_container_healthy(&ironbgpd.0, Duration::from_secs(30));

    // The premise, after the verdict: it still is not ready, and has started.
    let readyz = exec(
        &ironbgpd.0,
        &format!(
            "printf 'GET /readyz HTTP/1.0\\r\\n\\r\\n' | nc -w 2 127.0.0.1 {IRONBGPD_HEALTH_PORT}"
        ),
    );
    assert!(readyz.starts_with("HTTP/1.1 503 "), "{readyz}");
    assert!(
        readyz.contains(r#""not_ready":[{"reason":"rpki_data_unavailable""#),
        "{readyz}"
    );
}

/// `/livez` answers 200 from the first moment, before the management API or
/// any BGP listener is bound. Startup is too short to catch, so `nc` gives the
/// answer (`ARCHITECTURE.md`, "States") in the daemon's place. The second
/// answer is the control: not ready for a reason that only a started daemon has
/// alone.
#[test]
fn a_daemon_that_is_starting_is_not_healthy_yet() {
    for (reason, healthy) in [("starting", false), ("rpki_data_unavailable", true)] {
        let body = format!(
            r#"{{"status":"not_ready","live":true,"ready":false,"failed":[],"not_ready":[{{"reason":"{reason}"}}],"degraded":[]}}"#
        );
        let script = format!(
            "while :; do printf 'HTTP/1.1 200 OK\\r\\nConnection: close\\r\\n\\r\\n{body}' \
             | nc -l -N 127.0.0.1 {IRONBGPD_HEALTH_PORT}; done"
        );
        let image = image_reference(IRONBGPD_IMAGE);
        let standin = run(&["--no-healthcheck", "--entrypoint=sh", &image, "-c", &script]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while listening(&standin.0, IRONBGPD_HEALTH_PORT).is_empty() {
            assert!(Instant::now() < deadline, "nc does not listen");
            std::thread::sleep(Duration::from_millis(50));
        }
        let (passed, why) = check(&standin.0);
        assert_eq!(passed, healthy, "{reason}: {why:?}");
        if !healthy {
            assert!(why.contains("starting"), "{why:?}");
        }
    }
}

/// `[daemon.management] address` need not include 127.0.0.1. 127.0.0.2 stands
/// in for any such address: it is on every Linux loopback interface. The port is
/// the one the image documented until #516, which is found without a variable.
#[test]
fn without_a_health_listener_any_management_address_is_healthy() {
    let (ironbgpd, _config) = lone_daemon(
        &format!("grpc_port = {IRONBGPD_GRPC_PORT}\nmanagement = {{ address = \"127.0.0.2\" }}"),
        &[],
    );
    wait_container_healthy(&ironbgpd.0, Duration::from_secs(30));

    // The premise: nothing on 127.0.0.1, and no health listener to ask.
    let grpc = listening(&ironbgpd.0, IRONBGPD_GRPC_PORT);
    assert!(
        grpc.contains(&format!("127.0.0.2:{IRONBGPD_GRPC_PORT}")),
        "{grpc:?}"
    );
    assert!(!grpc.contains("127.0.0.1:"), "{grpc:?}");
    let health = listening(&ironbgpd.0, IRONBGPD_HEALTH_PORT);
    assert!(health.trim().is_empty(), "{health:?}");
}
