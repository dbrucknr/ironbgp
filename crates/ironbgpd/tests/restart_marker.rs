//! The restart marker (#531, ADR-027's amendment), on the real binary, seen
//! from a peer on loopback: the Restart State (R) bit of the first OPEN after
//! each kind of start.
//!
//! The expectations come from the RFC and the owner's contract, not from the
//! code:
//!
//! - RFC 4724 §4.1: "To re-establish the session with its peer, the
//!   Restarting Speaker MUST set the "Restart State" bit in the Graceful
//!   Restart Capability of the OPEN message." A Restarting Speaker is "a
//!   router whose BGP has restarted" (§4), planned or not: a clean stop and a
//!   SIGKILL alike. RFC 8538 does not amend the clause.
//! - RFC 4724 §4.2: the bit "MUST NOT be set unless the Receiving Speaker has
//!   restarted": not on a first start, and not on a reconnection within the
//!   process.
//! - The contract: the marker means "a previous BGP instance of this speaker
//!   ran"; read once at startup, created durably before any session, never
//!   removed; R = 1 on each peer's OPENs until the first Established with it;
//!   a marker that cannot be read or created gives R = 0 with detection
//!   reported unavailable. A start refused at its configuration creates no
//!   marker; one that gets past it creates the marker before it binds its
//!   listeners, so a start that then fails leaves it (`restart_marker.rs`).
//!
//! Negative controls, run by hand against the binary (recorded in the PR):
//! the marker ignored (R from `restarting` alone) fails the restart tests; R
//! set without a marker fails the first-start and refused-start tests; the
//! marker created after the listeners are bound fails
//! `a_start_that_fails_after_its_configuration_still_counts`; R set when
//! detection is unavailable fails the unavailable tests.
//!
//! A flush failure cannot be provoked from outside the process: it is
//! `restart_marker::tests::a_marker_that_cannot_be_flushed_makes_detection_unavailable`,
//! and it reaches the same unavailable path as the failures here.

mod common;

use common::*;

/// The R bit of the session's OPEN.
fn restart_bit(session: &Session) -> bool {
    session.restart_flags() & 0b1000 != 0
}

/// A daemon that dials `peer`, with Graceful Restart and its metrics on.
fn site(peer: &RoutePeer, daemon_lines: &str) -> Site {
    let mut site = peer.site("connect_retry_time = 1\n");
    daemon_lines.clone_into(&mut site.daemon_lines);
    site.choose_metrics_port = true;
    site
}

/// The `ironbgpd_gr_restart_detection` gauge for `state`.
async fn detection(daemon: &Daemon, state: &str) -> Option<f64> {
    metric_value(
        LOOPBACK,
        daemon.metrics_port,
        &format!("ironbgpd_gr_restart_detection{{state=\"{state}\"}}"),
    )
    .await
}

/// One run: start, the first OPEN's R bit, and the daemon.
async fn run(site: &Site, peer: &RoutePeer) -> (Daemon, Session) {
    let daemon = site.start().await;
    let session = peer.accept(&daemon).await;
    (daemon, session)
}

/// A first start: no marker, R clear (§4.2), and the marker is then on disk.
#[tokio::test]
async fn a_first_start_clears_r_and_leaves_the_marker() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, "");
    assert!(!site.restart_marker().exists());
    let (daemon, session) = run(&site, &peer).await;
    assert!(!restart_bit(&session), "RFC 4724 §4.2: R on a first start");
    assert!(
        site.restart_marker().is_file(),
        "the first start creates it"
    );
    assert_eq!(detection(&daemon, "available").await, Some(1.0));
    assert_eq!(detection(&daemon, "unavailable").await, Some(0.0));
    daemon.kill();
}

/// A clean stop (SIGTERM) leaves the marker, and the next start is a restart
/// (RFC 4724 §4.1, a planned restart).
#[tokio::test]
async fn a_clean_restart_sets_r() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, "");
    let (mut daemon, mut session) = run(&site, &peer).await;
    assert!(!restart_bit(&session), "first start");
    daemon.signal("TERM");
    // Read the Cease and end the connection, so that the stop is clean.
    session.notification().await;
    drop(session);
    let status = daemon.exit_status(TIMEOUT).await;
    assert!(status.success(), "{status}:\n{}", daemon.log_text());
    assert!(site.restart_marker().is_file(), "a clean stop keeps it");

    let (daemon, session) = run(&site, &peer).await;
    assert!(
        restart_bit(&session),
        "RFC 4724 §4.1: R after a clean restart"
    );
    daemon.kill();
}

/// A SIGKILL, and the next start is a restart (§4.1, an unplanned one).
#[tokio::test]
async fn a_restart_after_sigkill_sets_r() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, "");
    let (daemon, session) = run(&site, &peer).await;
    assert!(!restart_bit(&session), "first start");
    daemon.kill();

    let (daemon, session) = run(&site, &peer).await;
    assert!(restart_bit(&session), "RFC 4724 §4.1: R after a crash");
    daemon.kill();
}

/// Contract item 3: R = 1 on the first OPEN after a restart, and clear once
/// this process has had an Established session with the peer (§4.2): the
/// peer ends the connection (no NOTIFICATION) and the daemon reconnects.
#[tokio::test]
async fn a_reconnect_within_the_process_clears_r() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, "");
    let (daemon, _session) = run(&site, &peer).await;
    daemon.kill();

    let (daemon, mut session) = run(&site, &peer).await;
    assert!(restart_bit(&session), "the first OPEN after the restart");
    session.close_without_notification().await;
    let session = peer.accept(&daemon).await;
    assert!(
        !restart_bit(&session),
        "RFC 4724 §4.2: a reconnection within the process is not a restart"
    );
    daemon.kill();
}

/// A start refused at its configuration creates no marker: the next start is
/// still a first start.
#[tokio::test]
async fn a_start_refused_at_its_configuration_leaves_no_marker() {
    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, "no_such_setting = 1\n");
    let out = site.run_to_exit();
    assert!(!out.status.success());
    assert!(
        !site.restart_marker().exists(),
        "a refused start ran nothing"
    );

    site.daemon_lines = String::new();
    let (daemon, session) = run(&site, &peer).await;
    assert!(!restart_bit(&session), "still a first start");
    daemon.kill();
}

/// A start that gets past its configuration and then fails (here, its
/// health port is taken) has created the marker, before it bound anything,
/// and the next start counts as a restart: the marker is never removed.
#[tokio::test]
async fn a_start_that_fails_after_its_configuration_still_counts() {
    let peer = RoutePeer::bind().await;
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let health = taken.local_addr().unwrap().port();
    let mut site = site(&peer, &format!("health_port = {health}\n"));
    let out = site.run_to_exit();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        site.restart_marker().is_file(),
        "created before the listeners"
    );
    drop(taken);

    site.daemon_lines = String::new();
    let (daemon, session) = run(&site, &peer).await;
    assert!(restart_bit(&session), "the failed start counted as a run");
    daemon.kill();
}

/// Detection unavailable: R clear on every start, the restart included, the
/// gauge and `/readyz` say so, and the start goes on. `marker` is the
/// `restart_marker` setting, made unusable by `site`'s directory.
async fn unavailable(path: impl Fn(&Site) -> String, why: &str) {
    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, "");
    site.choose_health_port = true;
    site.daemon_lines = format!("restart_marker = \"{}\"\n", path(&site));
    for start in ["first start", "restart after SIGKILL"] {
        let (daemon, session) = run(&site, &peer).await;
        assert!(
            !restart_bit(&session),
            "{why}, {start}: R is the fallback 0"
        );
        assert_eq!(detection(&daemon, "unavailable").await, Some(1.0), "{why}");
        assert_eq!(detection(&daemon, "available").await, Some(0.0), "{why}");
        let log = daemon.log_text();
        assert!(
            log.contains("WARN") && log.contains("restart detection is unavailable"),
            "{why}: {log}"
        );
        let readyz = http_get(daemon.health_port, "/readyz").await;
        assert!(
            readyz.starts_with("HTTP/1.1 200 "),
            "{why}: still ready: {readyz}"
        );
        assert!(
            readyz.contains("restart_detection_unavailable"),
            "{why}: {readyz}"
        );
        daemon.kill();
    }
}

/// Creation failure: the marker's directory does not exist.
#[tokio::test]
async fn a_marker_that_cannot_be_created_leaves_r_clear() {
    unavailable(
        |site| {
            site.config()
                .with_file_name("missing")
                .join("marker")
                .display()
                .to_string()
        },
        "create",
    )
    .await;
}

/// Read failure: the path goes through a regular file (ENOTDIR).
#[tokio::test]
async fn a_marker_that_cannot_be_read_leaves_r_clear() {
    unavailable(
        |site| site.config().join("marker").display().to_string(),
        "read",
    )
    .await;
}

/// A GET on `port`, the whole response.
async fn http_get(port: u16, path: &str) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = tokio::net::TcpStream::connect((LOOPBACK, port))
        .await
        .unwrap();
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).await.unwrap();
    text
}
