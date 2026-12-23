//! #598: Docker chooses and binds the host port of every published container
//! port in one step, and the harness reads it back.

use std::{panic::catch_unwind, process::Command, time::Duration};

use ironbgp_client::{IronbgpClient, types::DaemonInstanceId};
use ironbgp_e2e::{
    ContainerGuard, DOCKER_CHOOSES, HARNESS_DAEMON_USER, IRONBGPD_GRPC_PORT, IRONBGPD_IMAGE,
    alloc_test_id, docker_run, docker_start, image_reference, ironbgpd_image, management_url,
    published_port, wait_container_healthy, wait_for_established_or_logs,
};
use tempfile::NamedTempFile;
use testcontainers::{
    ImageExt,
    core::{ContainerPort, Mount, WaitFor, wait::HealthWaitStrategy},
    runners::AsyncRunner,
};

/// More containers of each kind, started at once, than the 4 (CI) or 8
/// (`just e2e`) tests nextest runs side by side.
const BATCH: usize = 10;
const HEALTHY: Duration = Duration::from_secs(60);

/// A daemon with no peers, whose management API is reachable from the host.
fn config() -> NamedTempFile {
    let config = NamedTempFile::new().expect("config file");
    std::fs::write(
        config.path(),
        format!(
            "[daemon]\nlocal_as = 65002\nbgp_id = \"10.0.0.2\"\ngrpc_port = {IRONBGPD_GRPC_PORT}\n\
             management = {{ address = \"0.0.0.0\", allow_insecure = true }}\n"
        ),
    )
    .expect("write config");
    config
}

fn path(config: &NamedTempFile) -> &str {
    config.path().to_str().expect("UTF-8 path")
}

fn start(name: &str, config: &NamedTempFile) -> ContainerGuard {
    docker_start(
        name,
        IRONBGPD_IMAGE,
        "bridge",
        None,
        false,
        path(config),
        "/etc/ironbgpd.toml",
        Some(IRONBGPD_GRPC_PORT),
        Some("/etc/ironbgpd.toml"),
    )
}

/// Which daemon answers on the port published for `container`. Every start of
/// a daemon has an identifier of its own.
async fn instance(container: &str) -> DaemonInstanceId {
    IronbgpClient::connect(management_url(container))
        .expect("client")
        .originated_routes()
        .await
        .expect("the daemon answers on its published port")
        .daemon_instance_id
        .expect("a daemon instance")
}

/// Every container of a batch started at once gets a port, and the port read
/// back for it reaches that container and no other. Covers both ways the
/// harnesses start a container.
#[tokio::test(flavor = "multi_thread")]
async fn containers_started_at_once_each_get_a_port_of_their_own() {
    let config = config();
    let id = alloc_test_id();

    let by_cli = async {
        std::thread::scope(|scope| {
            let starts: Vec<_> = (0..BATCH)
                .map(|n| {
                    let config = &config;
                    scope.spawn(move || start(&format!("ironbgpd-ports-cli-{id}-{n}"), config))
                })
                .collect();
            starts
                .into_iter()
                .map(|start| start.join().expect("docker_start"))
                .collect::<Vec<_>>()
        })
    };
    let by_library = futures::future::join_all((0..BATCH).map(|n| {
        ironbgpd_image()
            .with_wait_for(WaitFor::Healthcheck(HealthWaitStrategy::default()))
            .with_cmd(["/etc/ironbgpd.toml"])
            .with_user(HARNESS_DAEMON_USER)
            .with_container_name(format!("ironbgpd-ports-library-{id}-{n}"))
            .with_mapped_port(DOCKER_CHOOSES, ContainerPort::Tcp(IRONBGPD_GRPC_PORT))
            .with_mount(Mount::bind_mount(path(&config), "/etc/ironbgpd.toml"))
            .start()
    }));
    let (by_library, by_cli) = tokio::join!(by_library, by_cli);
    let by_library: Vec<_> = by_library
        .into_iter()
        .map(|start| start.expect("testcontainers start"))
        .collect();

    let containers: Vec<&str> = by_cli
        .iter()
        .map(|c| c.0.as_str())
        .chain(by_library.iter().map(|c| c.id()))
        .collect();
    let mut ports = vec![];
    let mut instances = vec![];
    for container in &containers {
        wait_container_healthy(container, HEALTHY);
        ports.push(published_port(container, IRONBGPD_GRPC_PORT));
        instances.push(instance(container).await.0);
    }
    for seen in [
        &mut instances,
        &mut ports.iter().map(u16::to_string).collect(),
    ] {
        let all = seen.clone();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 2 * BATCH, "not all distinct: {all:?}");
    }
}

/// Docker chooses the port again when a container starts again, so it is read
/// again. The restarted daemon is a new instance: the old one's answer would
/// not do.
#[tokio::test]
async fn the_port_is_read_again_after_a_restart() {
    let config = config();
    let daemon = start(
        &format!("ironbgpd-ports-restart-{}", alloc_test_id()),
        &config,
    );
    wait_container_healthy(&daemon.0, HEALTHY);
    let before = instance(&daemon.0).await;

    let restarted = Command::new("docker")
        .args(["restart", &daemon.0])
        .output()
        .expect("docker restart");
    assert!(restarted.status.success(), "{restarted:?}");
    wait_container_healthy(&daemon.0, HEALTHY);

    assert_ne!(instance(&daemon.0).await, before);
}

/// A container that Docker creates but cannot start is removed.
#[test]
fn a_container_that_cannot_start_is_not_left_behind() {
    let name = format!("ironbgpd-ports-unstartable-{}", alloc_test_id());
    let args = [
        format!("--name={name}"),
        // Looked up when the container starts, not when it is created.
        format!("--network={name}-no-such-network"),
        image_reference(IRONBGPD_IMAGE),
    ];
    let panic = catch_unwind(|| docker_run(&args))
        .err()
        .expect("no such network");
    let said = panic.downcast_ref::<String>().expect("a message");
    assert!(
        said.contains("docker start") && said.contains("not found"),
        "it failed for another reason: {said}"
    );

    let left = Command::new("docker")
        .args([
            "ps",
            "--all",
            "--quiet",
            "--filter",
            &format!("name={name}"),
        ])
        .output()
        .expect("docker ps");
    assert!(left.status.success(), "{left:?}");
    assert_eq!(String::from_utf8_lossy(&left.stdout), "", "left behind");
}

/// A session that is not established in time is reported with the log of each
/// container named.
#[tokio::test]
async fn a_session_timeout_shows_the_containers_logs() {
    let config = config();
    let daemon = start(&format!("ironbgpd-ports-logs-{}", alloc_test_id()), &config);
    wait_container_healthy(&daemon.0, HEALTHY);
    let mut client = IronbgpClient::connect(management_url(&daemon.0)).expect("client");

    let error = wait_for_established_or_logs(
        &mut client,
        std::net::Ipv4Addr::new(192, 0, 2, 1),
        Duration::from_secs(1),
        &[&daemon.0],
    )
    .await
    .expect_err("there is no such peer");
    let log = error
        .split_once(&format!("docker logs {}", daemon.0))
        .expect("the container's log")
        .1;
    assert!(log.contains("ironbgpd"), "nothing from the daemon: {error}");
}
