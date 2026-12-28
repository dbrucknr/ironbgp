//! Issue #335: pmacct's BMP collector, `pmbmpd`, reads what ironbgpd sends.
//!
//! The judge is pmbmpd's own message log, not our decoder: it names every
//! message it understood and what was in it. The other ends are checked with
//! `ironbgp-bmp` in `crates/ironbgpd/tests/bmp.rs`.

use std::{
    io::Write as _,
    process::Command,
    time::{Duration, Instant},
};

use ironbgp_e2e::{
    DockerNetwork, GOBGPD_IMAGE, HARNESS_DAEMON_USER, IRONBGPD_IMAGE, alloc_test_id,
    container_logs_plain, container_network_ip, docker_run, image_reference, write_gobgp_config,
};
use serde_json::Value;
use tempfile::NamedTempFile;

/// pmbmpd 1.8.0-git (20260109-0, 77fd693a), by digest: the project tags its
/// images `latest` only.
const PMBMPD: &str =
    "pmacct/pmbmpd@sha256:ee63256fd15c31c9db72f503bfb652b1eafa79bdff98288c9aebaf8991d95078";
const PREFIX: &str = "203.0.113.0/24";
const BMP_PORT: u16 = 1790;
const TIMEOUT: Duration = Duration::from_secs(60);

fn config(text: &str) -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(text.as_bytes()).unwrap();
    // pmbmpd's image may run as another user.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let readable = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(file.path(), readable).unwrap();
    }
    file
}

fn mount(file: &NamedTempFile, at: &str) -> String {
    format!("{}:{at}:ro", file.path().display())
}

fn docker(args: &[&str]) {
    let status = Command::new("docker").args(args).status().unwrap();
    assert!(status.success(), "docker {args:?}: {status}");
}

fn announce(gobgpd: &str, prefix: &str) {
    docker(&[
        "exec",
        gobgpd,
        "gobgp",
        "global",
        "rib",
        "add",
        prefix,
        "nexthop",
        "192.0.2.77",
        "med",
        "50",
    ]);
}

/// The BMP messages of type `kind` that pmbmpd has logged. `kind` is pmacct's
/// `bmp_msg_type`.
fn logged(pmbmpd: &str, kind: &str) -> Vec<Value> {
    container_logs_plain(pmbmpd)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(|message| message["bmp_msg_type"] == kind)
        .collect()
}

/// Waits until pmbmpd has logged `count` messages of type `kind`.
async fn wait_for(pmbmpd: &str, daemon: &str, kind: &str, count: usize) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let messages = logged(pmbmpd, kind);
        if messages.len() >= count {
            return messages;
        }
        assert!(
            start.elapsed() < TIMEOUT,
            "no {count} of {kind}\n--- pmbmpd ---\n{}\n--- ironbgpd ---\n{}",
            container_logs_plain(pmbmpd),
            container_logs_plain(daemon)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn pmbmpd_reads_every_message_ironbgpd_sends() {
    let id = alloc_test_id();
    let network = DockerNetwork::create(format!("ironbgp-pmacct-test-{id}"));
    let on = |name: &str| {
        [
            "--name".to_owned(),
            format!("{name}-pmacct-{id}"),
            "--network".to_owned(),
            network.name().to_owned(),
        ]
    };

    let collector_config = config(&format!(
        "bmp_daemon_ip: 0.0.0.0\nbmp_daemon_port: {BMP_PORT}\n\
         bmp_daemon_msglog_file: /dev/stdout\nbmp_daemon_msglog_output: json\n"
    ));
    let mut args = on("pmbmpd").to_vec();
    args.extend([
        "--volume".to_owned(),
        mount(&collector_config, "/etc/pmacct/pmbmpd.conf"),
        PMBMPD.to_owned(),
    ]);
    let pmbmpd = docker_run(&args);
    let collector = container_network_ip(&pmbmpd.0, network.name());

    let gobgp_config = write_gobgp_config();
    let mut args = on("gobgpd").to_vec();
    args.extend([
        "--volume".to_owned(),
        mount(&gobgp_config, "/etc/gobgp/gobgpd.conf"),
        image_reference(GOBGPD_IMAGE),
    ]);
    let gobgpd = docker_run(&args);
    let peer = container_network_ip(&gobgpd.0, network.name());

    let daemon_config = config(&format!(
        "[daemon]\nlocal_as = 65002\nbgp_id = \"10.0.0.2\"\nhold_time = 9\n\
         [[peers]]\naddress = \"{peer}\"\nremote_as = 65001\nconnect_retry_time = 2\n\
         import_default = \"accept\"\n\
         [[bmp_station]]\naddress = \"{collector}\"\nport = {BMP_PORT}\n\
         system_name = \"router-under-test\"\nviews = [\"loc-rib\"]\n"
    ));
    let mut args = on("ironbgpd").to_vec();
    args.extend([
        "--user".to_owned(),
        HARNESS_DAEMON_USER.to_owned(),
        "--volume".to_owned(),
        mount(&daemon_config, "/etc/ironbgpd.toml"),
        image_reference(IRONBGPD_IMAGE),
        "/etc/ironbgpd.toml".to_owned(),
    ]);
    let ironbgpd = docker_run(&args);
    let local = container_network_ip(&ironbgpd.0, network.name());

    let init = &wait_for(&pmbmpd.0, &ironbgpd.0, "init", 1).await[0];
    assert_eq!(init["bmp_init_info_sysname"], "router-under-test");
    let description = init["bmp_init_info_sysdescr"].as_str().unwrap();
    assert!(description.starts_with("ironbgpd "), "{description}");
    // RFC 9069: the Loc-RIB is a peer of its own, "global". The session's Peer
    // Up comes first if it was up before the daemon reached the collector, and
    // otherwise before or after the Loc-RIB's End-of-RIBs.
    let ups = wait_for(&pmbmpd.0, &ironbgpd.0, "peer_up", 2).await;
    let (tables, sessions): (Vec<_>, Vec<_>) = ups.iter().partition(|up| up["peer_type"] == 3);
    let ([table], [up]) = (&tables[..], &sessions[..]) else {
        panic!("not one Loc-RIB and one session: {ups:?}");
    };
    assert_eq!(table["is_filtered"], 0);
    assert_eq!(table["bmp_peer_up_info_vrf_table_name"], "global");
    assert_eq!(table["peer_asn"], 65002, "our own AS");
    assert_eq!(table["bgp_id"], "10.0.0.2", "our own identifier");
    assert_eq!(up["peer_ip"], peer.to_string());
    assert_eq!(up["peer_asn"], 65001);
    assert_eq!(up["local_ip"], local.to_string());
    // The daemon dials, so its peer's port is BGP's.
    assert_eq!(up["remote_port"], 179);
    assert_eq!(up["bgp_id"], "1.0.0.1", "GoBGP's router-id");

    // End-of-RIB of IPv4 and IPv6, then the route GoBGP announces.
    wait_for(&pmbmpd.0, &ironbgpd.0, "route_monitor", 2).await;
    announce(&gobgpd.0, PREFIX);
    let routes = wait_for(&pmbmpd.0, &ironbgpd.0, "route_monitor", 3).await;
    let families: Vec<_> = routes[..2]
        .iter()
        .map(|m| (m["log_type"].as_str(), m["afi"].as_u64()))
        .collect();
    let end = Some("end-of-rib");
    assert_eq!(families, [(end, Some(1)), (end, Some(2))]);
    let route = &routes[2];
    assert_eq!(route["log_type"], "update");
    assert_eq!(route["bmp_rib_type"], "Loc-Rib");
    assert_eq!(route["ip_prefix"], PREFIX);
    assert_eq!(route["bgp_nexthop"], "192.0.2.77");
    assert_eq!(route["as_path"], "65001");
    assert_eq!(route["med"], 50);
    let time = route["timestamp"].as_str().unwrap();
    assert!(!time.starts_with("0000"), "a change has a time: {time}");

    // GoBGP falls silent, so the daemon's hold timer expires and it is the one to
    // send a NOTIFICATION: reason 1 (RFC 7854 §4.9). Not a GoBGP that stops: it
    // sometimes closes the connection without the NOTIFICATION it logs as sent.
    docker(&["pause", &gobgpd.0]);
    let down = &wait_for(&pmbmpd.0, &ironbgpd.0, "peer_down", 1).await[0];
    assert_eq!(down["peer_ip"], peer.to_string());
    assert_eq!(down["reason_type"], 1);
    // Its route leaves the table with it.
    let routes = wait_for(&pmbmpd.0, &ironbgpd.0, "route_monitor", 4).await;
    assert_eq!(routes[3]["log_type"], "withdraw");
    assert_eq!(routes[3]["ip_prefix"], PREFIX);

    docker(&["stop", &ironbgpd.0]);
    let term = &wait_for(&pmbmpd.0, &ironbgpd.0, "term", 1).await[0];
    let reason = "Session administratively closed";
    assert_eq!(term["bmp_term_info_reason"], reason);
}
