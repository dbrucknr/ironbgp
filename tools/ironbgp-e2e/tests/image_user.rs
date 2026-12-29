//! The ironbgpd image as it ships: not root, and with no capability the
//! container runtime did not grant (#239, gate PR-9 in
//! `PRODUCTION_READINESS.md`).
//!
//! Every harness runs the daemon so, with its configuration where the image
//! expects it ([`IMAGE_CONFIG_PATH`]); these tests check what that user is and
//! what it holds.
//!
//! The expected capabilities come from capabilities(7), not from the daemon:
//! the binary's file capabilities are `cap_net_admin,cap_net_bind_service=p`,
//! so at execve(2) a process that is not root gets `P'(permitted) =
//! F(permitted) & P(bounding)` (its inheritable and ambient sets are empty
//! under Docker) and an empty effective set, which the daemon then raises to
//! its permitted set. Each thread must end with permitted = bounding &
//! {`CAP_NET_BIND_SERVICE`, `CAP_NET_ADMIN`}, whatever the runtime's
//! defaults, and effective the same (none for jemalloc's threads, which start
//! before the raise; see [`JEMALLOC_THREAD`]).

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    process::Command,
    time::{Duration, Instant},
};

use ironbgp_e2e::{
    ContainerGuard, FibHarness, IMAGE_CONFIG_PATH, IRONBGPD_IMAGE, alloc_test_id,
    container_logs_plain, docker_output, docker_run, image_reference, wait_for_kernel_route,
    wait_for_route,
};
use tempfile::TempDir;

/// The image's user and group, as the deploy guide (`docs/src/deploy/index.md`,
/// "Privileges") documents them for operators who set a volume's owner.
const IMAGE_USER: &str = "10179:10179";

const CAP_NET_BIND_SERVICE: u64 = 1 << 10;
const CAP_NET_ADMIN: u64 = 1 << 12;

/// The image's configured user is the documented fixed, numeric one, and not
/// root. An image without `USER` has `Config.User` empty, which is root.
#[test]
fn the_image_runs_as_a_fixed_numeric_user_other_than_root() {
    let image = image_reference(IRONBGPD_IMAGE);
    let output = Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Config.User}}", &image])
        .output()
        .expect("docker image inspect");
    assert!(
        output.status.success(),
        "docker image inspect {image}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let user = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert_eq!(user, IMAGE_USER, "{image}'s configured user");
}

/// A daemon with no peers and no network, started as the image ships with
/// `options` for `docker run`. Waits until the image's health check passes,
/// and fails at once, with the log, if the container stops instead.
fn shipped_daemon(options: &[&str]) -> (ContainerGuard, TempDir) {
    let (container, dir) = start_shipped_daemon(options);
    match settle(&container.0) {
        Settled::Healthy => (container, dir),
        Settled::Stopped(state, logs) => {
            panic!("{options:?}: the daemon did not become healthy ({state}):\n{logs}")
        }
    }
}

enum Settled {
    Healthy,
    /// The container's state, and its log.
    Stopped(String, String),
}

/// Waits until `container` is healthy or has stopped, for up to 30 s.
fn settle(container: &str) -> Settled {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let state = Command::new("docker")
            .args([
                "inspect",
                "--format",
                "{{.State.Status}} {{.State.Health.Status}}",
                container,
            ])
            .output()
            .expect("docker inspect");
        let state = String::from_utf8_lossy(&state.stdout).trim().to_owned();
        if state == "running healthy" {
            return Settled::Healthy;
        }
        if !state.starts_with("running") || Instant::now() > deadline {
            let logs = Command::new("docker")
                .args(["logs", container])
                .output()
                .expect("docker logs");
            let logs = format!(
                "{}{}",
                String::from_utf8_lossy(&logs.stdout),
                String::from_utf8_lossy(&logs.stderr)
            );
            return Settled::Stopped(state, logs);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn start_shipped_daemon(options: &[&str]) -> (ContainerGuard, TempDir) {
    let dir = tempfile::tempdir().expect("config dir");
    let config = dir.path().join("ironbgpd.toml");
    // health_port: what the image's HEALTHCHECK asks. fib_install stays at
    // its default, true, so the start needs a writable journal beside the
    // configuration file.
    fs::write(
        &config,
        "[daemon]\nlocal_as = 65002\nbgp_id = \"10.0.0.2\"\nhealth_port = 9180\n",
    )
    .expect("write config");
    // Readable by the image's user, which owns nothing on the host.
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).expect("chmod config");

    let name = format!("ironbgpd-image-user-{}", alloc_test_id());
    let image = image_reference(IRONBGPD_IMAGE);
    let volume = format!(
        "--volume={}:{IMAGE_CONFIG_PATH}:ro",
        config.to_str().expect("UTF-8 path")
    );
    let mut args = vec!["--network=none", "--name", &name];
    args.extend(options);
    args.extend([volume.as_str(), &image, IMAGE_CONFIG_PATH]);
    (docker_run(&args), dir)
}

/// A hexadecimal capability set from a `/proc/<pid>/status` line.
fn capability_set(status: &str, field: &str) -> u64 {
    let line = status
        .lines()
        .find_map(|l| l.strip_prefix(field))
        .unwrap_or_else(|| panic!("no {field} in:\n{status}"));
    u64::from_str_radix(line.trim(), 16).unwrap_or_else(|e| panic!("{field} {line:?}: {e}"))
}

/// jemalloc's background threads: the first starts at an early allocation,
/// before the daemon raises its capabilities, and starts the others, so they
/// keep the effective set execve(2) gave, which is empty. They only return
/// memory to the kernel, which needs neither capability.
const JEMALLOC_THREAD: &str = "jemalloc_bg_thd";

/// Every thread of the daemon (PID 1): its user and group IDs, and its
/// effective and permitted sets measured against its bounding set.
/// Capabilities belong to a thread, so a daemon that raised them only in
/// its main thread, or after the runtime started its workers, fails here.
///
/// All threads are read by one command in the container. The runtime ends a
/// blocking thread that has been idle for 10 s, so one that was listed can be
/// gone before it is read, all the more with a `docker exec` for each (#598).
/// Such a thread is left out; one that exists but cannot be read fails.
fn assert_every_thread(container: &str, options: &[&str], expected_effective: u64) {
    let threads = docker_output(
        container,
        &[
            "sh",
            "-c",
            "for t in /proc/1/task/*; do
                 read=$(cat $t/comm $t/status) || [ -d $t ] || continue
                 printf '@thread %s\\n%s\\n' ${t##*/} \"$read\"
             done",
        ],
    );
    let mut workers = 0;
    let mut main_thread = false;
    for block in threads.split("@thread ").skip(1) {
        let mut lines = block.splitn(3, '\n');
        let thread = lines.next().unwrap_or_default();
        let name = lines.next().unwrap_or_default();
        let status = lines.next().unwrap_or_default();
        workers += usize::from(name == "tokio-rt-worker");
        main_thread |= thread == "1";
        for field in ["Uid:", "Gid:"] {
            let ids: Vec<&str> = status
                .lines()
                .find_map(|l| l.strip_prefix(field))
                .unwrap_or_else(|| panic!("thread {thread}: no {field} in {block:?}"))
                .split_whitespace()
                .collect();
            // Real, effective, saved and filesystem IDs.
            assert_eq!(ids, ["10179"; 4], "{options:?}: thread {thread}'s {field}");
        }
        let bounding = capability_set(status, "CapBnd:");
        let used = bounding & (CAP_NET_BIND_SERVICE | CAP_NET_ADMIN);
        let effective = capability_set(status, "CapEff:");
        let permitted = capability_set(status, "CapPrm:");
        assert_eq!(
            permitted, used,
            "{options:?}: thread {thread} ({name})'s permitted set (bounding {bounding:#x})"
        );
        if name == JEMALLOC_THREAD {
            assert_eq!(effective, 0, "{options:?}: thread {thread} ({name})");
            continue;
        }
        assert_eq!(
            effective, used,
            "{options:?}: thread {thread} ({name})'s effective set (bounding {bounding:#x})"
        );
        assert_eq!(
            effective, expected_effective,
            "{options:?}: thread {thread} ({name})'s effective set"
        );
    }
    assert!(main_thread, "{options:?}: no main thread in {threads:?}");
    assert!(workers > 0, "{options:?}: no runtime worker in {threads:?}");
}

/// With `NET_ADMIN` added, the daemon holds it and `CAP_NET_BIND_SERVICE`
/// (in Docker's default set), and nothing else; its route journal is created
/// beside the configuration, in the directory the image's user owns.
#[test]
fn granted_net_admin_the_unprivileged_daemon_holds_exactly_the_two_it_uses() {
    let options = ["--cap-add=NET_ADMIN"];
    let (daemon, _config) = shipped_daemon(&options);
    assert_every_thread(&daemon.0, &options, CAP_NET_BIND_SERVICE | CAP_NET_ADMIN);
    let journal = docker_output(
        &daemon.0,
        &[
            "stat",
            "-c",
            "%u:%g",
            &format!("{IMAGE_CONFIG_PATH}.fib-journal"),
        ],
    );
    assert_eq!(journal.trim(), IMAGE_USER, "the journal's owner");
}

/// Without `NET_ADMIN` the daemon still starts: the file capabilities are
/// permitted, not effective, so execve(2) does not refuse a binary whose
/// file set the bounding set does not cover (capabilities(7), "Safety
/// checking for capability-dumb binaries"). It holds only what Docker gives
/// by default of the two.
#[test]
fn without_net_admin_the_unprivileged_daemon_still_starts() {
    let options: [&str; 0] = [];
    let (daemon, _config) = shipped_daemon(&options);
    assert_every_thread(&daemon.0, &options, CAP_NET_BIND_SERVICE);
}

/// With every capability dropped it starts with none.
#[test]
fn with_every_capability_dropped_the_daemon_starts_with_none() {
    let options = ["--cap-drop=ALL"];
    let (daemon, _config) = shipped_daemon(&options);
    assert_every_thread(&daemon.0, &options, 0);
}

/// The capabilities the daemon holds, wherever it is among the container's
/// processes: its permitted and effective sets.
fn daemon_sets(container: &str) -> (u64, u64) {
    let status = docker_output(
        container,
        &[
            "sh",
            "-c",
            "for p in /proc/[0-9]*; do
                 [ \"$(cat $p/comm)\" = ironbgpd ] && cat $p/status && exit
             done; exit 1",
        ],
    );
    (
        capability_set(&status, "CapPrm:"),
        capability_set(&status, "CapEff:"),
    )
}

/// With `no-new-privileges`, a process keeps a file capability at execve(2)
/// only if the process that started it held it (Linux `security/commoncap.c`,
/// `cap_bprm_creds_from_file`: `cap_intersect(new->cap_permitted,
/// old->cap_permitted)`). The container runtime does, so the daemon as the
/// container's own command holds both. A process of the image's user in the
/// container holds none, so behind an init the daemon has none: what the deploy
/// guide warns of. Without the option, the init makes no difference.
#[test]
fn no_new_privileges_withholds_the_capabilities_only_behind_another_process() {
    let both = CAP_NET_BIND_SERVICE | CAP_NET_ADMIN;
    let nnp = "--security-opt=no-new-privileges";
    for (options, held) in [
        (vec!["--cap-add=NET_ADMIN", nnp], both),
        (vec!["--cap-add=NET_ADMIN", nnp, "--init"], 0),
        (vec!["--cap-add=NET_ADMIN", "--init"], both),
    ] {
        let (daemon, _config) = shipped_daemon(&options);
        assert_eq!(daemon_sets(&daemon.0), (held, held), "{options:?}");
        // Logged with RUST_LOG unset. Docker leaves no port privileged in a
        // container's own network, so only CAP_NET_ADMIN is missed.
        let log = container_logs_plain(&daemon.0);
        assert_eq!(
            log.contains("the daemon does not hold CAP_NET_ADMIN"),
            held == 0,
            "{options:?}:\n{log}"
        );
        assert!(
            !log.contains("does not hold CAP_NET_BIND_SERVICE"),
            "{options:?}:\n{log}"
        );
    }
}

/// Where ports below 1024 are privileged, as on a host network (Docker sets
/// `net.ipv4.ip_unprivileged_port_start = 0` only in a container's own
/// namespace), the daemon binds 179 with `CAP_NET_BIND_SERVICE`. Without it
/// the same start fails (`no_bgp_listener`), which shows the sysctl is what
/// makes the capability necessary here.
#[test]
fn where_ports_below_1024_are_privileged_the_daemon_binds_179_with_net_bind_service() {
    let privileged_ports = "--sysctl=net.ipv4.ip_unprivileged_port_start=1024";
    let options = [privileged_ports];
    let (daemon, _config) = shipped_daemon(&options);
    assert_every_thread(&daemon.0, &options, CAP_NET_BIND_SERVICE);
    let listening = docker_output(&daemon.0, &["ss", "-Hltn", "sport = :179"]);
    assert!(
        listening.contains("0.0.0.0:179"),
        "no IPv4 BGP listener: {listening:?}"
    );

    let (control, _config) =
        start_shipped_daemon(&[privileged_ports, "--cap-drop=NET_BIND_SERVICE"]);
    match settle(&control.0) {
        Settled::Healthy => panic!("bound 179 without CAP_NET_BIND_SERVICE: the control is void"),
        Settled::Stopped(_, logs) => assert!(
            logs.contains("no_bgp_listener")
                && logs.contains("Permission denied")
                && logs.contains("does not hold CAP_NET_BIND_SERVICE"),
            "{logs}"
        ),
    }
}

/// Not root, with `NET_ADMIN` granted only as `--cap-add`, the daemon still
/// writes kernel routes: a route GoBGP announces is installed (`RTPROT_BGP`,
/// table 254).
#[tokio::test]
async fn as_the_image_user_an_announced_route_is_installed_in_the_kernel() {
    let mut h = FibHarness::new().await;
    h.gobgp_announce("10.100.0.0/24", &h.gobgp_ip.to_string());
    wait_for_route(&mut h.client, "10.100.0.0/24", Duration::from_secs(15))
        .await
        .expect("10.100.0.0/24 did not appear in the Loc-RIB within 15 s");
    wait_for_kernel_route(&h.ironbgpd_id, "10.100.0.0/24", Duration::from_secs(10))
        .await
        .expect("10.100.0.0/24 was not installed in the kernel FIB within 10 s");
    let uid = docker_output(&h.ironbgpd_id, &["stat", "-c", "%u", "/proc/1"]);
    assert_eq!(uid.trim(), "10179", "the daemon's user");
}
