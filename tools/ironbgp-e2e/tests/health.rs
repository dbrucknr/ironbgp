//! End-to-end tests for the health endpoints and the container health check.
//!
//! The daemon's failure cases are covered in `ironbgpd`'s unit tests. What
//! only a container can show is what the image's `HEALTHCHECK` does
//! (`ironbgpd-healthcheck.sh`): with a health listener it asks `/livez` at the
//! address that listener is bound to, and without one it asks the management
//! API. Healthy means started and answering, or, with
//! `IRONBGP_HEALTHCHECK=ready`, also ready (#516).

use std::{
    process::Command,
    time::{Duration, Instant},
};

use ironbgp_e2e::{
    ContainerGuard, HARNESS_DAEMON_USER, Harness, IRONBGPD_GRPC_PORT, IRONBGPD_HEALTH_PORT,
    IRONBGPD_IMAGE, alloc_test_id, image_reference, wait_container_healthy,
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
        .arg(format!("--user={HARNESS_DAEMON_USER}"))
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
        wait_for_health_log(&ironbgpd.0, 1, why.trim_end());
        assert!(
            !listening(&ironbgpd.0, port).is_empty(),
            "port {port} is no longer listening, so this shows nothing"
        );
    }
}

#[tokio::test]
async fn a_ready_daemon_is_healthy() {
    let h = Harness::new().await;

    let readyz = readyz(&h.ironbgpd_id);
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

/// RPKI rejection with no cache to load from: started, and never ready.
const NEVER_READY: &str =
    "health_port = 9180\n[daemon.rpki]\nhost = \"127.0.0.1\"\nport = 1\nreject_invalid = true";

fn readyz(container: &str) -> String {
    exec(
        container,
        &format!(
            "printf 'GET /readyz HTTP/1.0\\r\\n\\r\\n' | nc -w 2 127.0.0.1 {IRONBGPD_HEALTH_PORT}"
        ),
    )
}

/// Waits for Docker's own log of the health check to show `output` with this
/// exit code. Docker records its own text, not the check's, for a check that
/// outlasts the image's timeout.
fn wait_for_health_log(container: &str, exit_code: u8, output: &str) {
    let wanted = format!("[{exit_code}] {output}\n");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let log = inspect(
            container,
            "{{range .State.Health.Log}}[{{.ExitCode}}] {{.Output}}\n{{end}}",
        ) + "\n";
        if log.contains(&wanted) {
            return;
        }
        assert!(Instant::now() < deadline, "no {wanted:?} in {log:?}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Docker Swarm, and some tools beside Docker, replace or restart an unhealthy
/// container, and a restart drops every session and withdraws every originated
/// route. So by default a daemon that lacks something it requires is healthy, and
/// the health log says what it lacks.
#[test]
fn a_started_daemon_that_is_not_ready_is_healthy_and_says_why() {
    let (ironbgpd, _config) = lone_daemon(NEVER_READY, &[]);
    wait_container_healthy(&ironbgpd.0, Duration::from_secs(30));
    wait_for_health_log(
        &ironbgpd.0,
        0,
        "healthy, but not ready: rpki_data_unavailable",
    );

    // The premise, after the verdict: it still is not ready, and has started.
    let readyz = readyz(&ironbgpd.0);
    assert!(readyz.starts_with("HTTP/1.1 503 "), "{readyz}");
    assert!(
        readyz.contains(r#""not_ready":[{"reason":"rpki_data_unavailable""#),
        "{readyz}"
    );
}

#[test]
fn in_strict_mode_a_daemon_that_is_not_ready_is_unhealthy() {
    let (ironbgpd, _config) = lone_daemon(
        NEVER_READY,
        &["--env=IRONBGP_HEALTHCHECK=ready", "--health-retries=2"],
    );
    wait_for_health_log(
        &ironbgpd.0,
        1,
        "unhealthy, not ready: rpki_data_unavailable",
    );
    wait_for_health_status(&ironbgpd.0, "unhealthy", Duration::from_secs(30));
}

/// Strict mode asks for what `/readyz` does, and that is 200 while degraded.
#[test]
fn in_strict_mode_a_ready_daemon_is_healthy_also_when_degraded() {
    for (rpki, status) in [
        ("", "ok"),
        (
            "[daemon.rpki]\nhost = \"127.0.0.1\"\nport = 1\nreject_invalid = false",
            "degraded",
        ),
    ] {
        let (ironbgpd, _config) = lone_daemon(
            &format!("health_port = {IRONBGPD_HEALTH_PORT}\n{rpki}"),
            &["--env=IRONBGP_HEALTHCHECK=ready"],
        );
        wait_container_healthy(&ironbgpd.0, Duration::from_secs(30));
        let readyz = readyz(&ironbgpd.0);
        assert!(readyz.starts_with("HTTP/1.1 200 "), "{readyz}");
        assert!(
            readyz.contains(&format!(r#"{{"status":"{status}""#)),
            "{readyz}"
        );
    }
}

/// A setting the check cannot honour has to be loud, not a silent default.
#[test]
fn a_strict_mode_that_cannot_be_honoured_is_unhealthy_and_says_why() {
    for (mode, why) in [
        (
            "ready",
            "unhealthy: IRONBGP_HEALTHCHECK=ready needs a health listener, and none is on port \
             9180: set health_port = 9180",
        ),
        (
            "strict",
            r#"IRONBGP_HEALTHCHECK must be "live" or "ready", not "strict""#,
        ),
        (
            "",
            r#"IRONBGP_HEALTHCHECK must be "live" or "ready", not """#,
        ),
    ] {
        let (ironbgpd, _config) = lone_daemon("", &[&format!("--env=IRONBGP_HEALTHCHECK={mode}")]);
        wait_for_health_log(&ironbgpd.0, 1, why);
        // The control: the same container is healthy by default.
        let default = Command::new("docker")
            .args(["exec", "--env=IRONBGP_HEALTHCHECK=live", &ironbgpd.0])
            .arg("ironbgpd-healthcheck")
            .output()
            .expect("docker exec");
        assert!(default.status.success(), "{default:?}");
    }
}

/// `nc` in the daemon's place, for answers the daemon gives too briefly or not
/// at all. Serves `answer` on the health port, once per connection.
fn standin(answer: &str) -> ContainerGuard {
    let script = format!(
        "while :; do printf %s \"$ANSWER\" | nc -l -N 127.0.0.1 {IRONBGPD_HEALTH_PORT}; done"
    );
    let image = image_reference(IRONBGPD_IMAGE);
    let standin = run(&[
        "--no-healthcheck",
        &format!("--env=ANSWER={answer}"),
        "--entrypoint=sh",
        &image,
        "-c",
        &script,
    ]);
    wait_until_listening(&standin.0, IRONBGPD_HEALTH_PORT);
    standin
}

fn wait_until_listening(container: &str, port: u16) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while listening(container, port).is_empty() {
        assert!(Instant::now() < deadline, "nothing listens on {port}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The bodies follow `ARCHITECTURE.md`, "States". `/livez` answers 200 from the
/// first moment, before the management API or any BGP listener is bound, so
/// `starting` has to be read from the body.
#[test]
fn the_verdict_and_the_reasons_come_from_the_report() {
    let cases = [
        (
            r#"{"status":"not_ready","live":true,"ready":false,"failed":[],"not_ready":[{"reason":"starting"}],"degraded":[]}"#,
            false,
            "unhealthy: ironbgpd is starting\n",
        ),
        // Every unmet requirement, no optional impairment, and nothing that a
        // detail only quotes.
        (
            r#"{"status":"not_ready","live":true,"ready":false,"failed":[],"not_ready":[{"reason":"event_loop_unresponsive","detail":"x]}],\"degraded\":[ {\"reason\":\"quoted\"} \"ready\":true"},{"reason":"rpki_data_unavailable"}],"degraded":[{"reason":"rpki_cache_disconnected"}]}"#,
            true,
            "healthy, but not ready: event_loop_unresponsive, rpki_data_unavailable\n",
        ),
        // Reasons that cannot be read do not change the verdict.
        (
            "not the report",
            true,
            "healthy, but not ready: the reasons could not be read\n",
        ),
    ];
    for (body, healthy, output) in cases {
        let standin = standin(&format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}"
        ));
        assert_eq!(check(&standin.0), (healthy, output.to_owned()), "{body}");
    }
}

/// The slowest check there is: both default management ports accept and never
/// answer. It still has to end by itself within the image's timeout, or Docker
/// kills it and records that instead of the reason.
#[test]
fn a_check_that_gets_no_answer_still_reports_in_time() {
    // Standard input from `sleep`: neither `nc` ever has anything to send.
    let script = "for p in 50051 51200; do sleep 600 | nc -lk 127.0.0.1 $p & done; wait";
    let image = image_reference(IRONBGPD_IMAGE);
    let silent = run(&["--entrypoint=sh", &image, "-c", script]);
    wait_until_listening(&silent.0, 50_051);
    wait_until_listening(&silent.0, 51_200);
    wait_for_health_log(
        &silent.0,
        1,
        "unhealthy: no answer from the management API on port 50051 or 51200: set \
         IRONBGP_GRPC_PORT to grpc_port, or health_port to 9180",
    );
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
