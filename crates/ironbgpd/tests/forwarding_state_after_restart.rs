//! `[daemon] forwarding_state_after_restart` (ADR-027), on the real binary,
//! seen from a peer on loopback: the Forwarding State (F) bit of the first
//! OPEN after each kind of stop, and what precedes End-of-RIB.
//!
//! The expectations come from the RFC text:
//!
//! - RFC 4724 §4.1: "If one wants to apply graceful restart only when the
//!   restart is planned (as opposed to both planned and unplanned restart),
//!   then one way to accomplish this would be to set the Forwarding State bit
//!   to 1 after a planned restart, and to 0 in all other cases." Here a
//!   planned restart is a SIGTERM stop with `shutdown_mode = "retain"`; a
//!   SIGKILL is the unplanned case.
//! - RFC 4724 §4.1: "Unless allowed via configuration, the "Forwarding State"
//!   bit ... can be set only if the forwarding state has indeed been
//!   preserved", so without the setting F stays 0 after any restart.
//! - RFC 4724 §4.2: with F set the peer keeps what it retained and "Once the
//!   End-of-RIB marker for an address family is received from the peer, it
//!   MUST immediately remove any routes from the peer that are still marked
//!   as stale". So what precedes End-of-RIB must be the whole replayed set,
//!   and a block the controller did not replay must be absent from it; the
//!   peer's sweep at End-of-RIB is then what withdraws that block.
//!
//! What a real Graceful Restart peer does with the bit is in
//! `tools/ironbgp-e2e/tests/forwarding_state_bird.rs`.

mod common;

use std::fmt::Write as _;

use common::*;
use ironbgp_client::{DaemonClient as _, types::ReplayOutcome};

/// Replayed after the restart.
const KEPT: [&str; 2] = ["192.0.2.128/25", "198.51.100.0/24"];
/// Originated before the restart and not replayed: the controller withdrew it
/// while the daemon was down.
const WITHDRAWN_WHILE_DOWN: &str = "203.0.113.0/24";

const EXPORTING: &str = "export_default = \"accept\"\nconnect_retry_time = 1\n";

/// A daemon that may set F after a planned restart, with every condition
/// validation asks for. `setting` turns the setting itself on or off.
fn site(peer: &RoutePeer, setting: bool) -> Site {
    let mut site = Site::new(peer.table(EXPORTING));
    site.graceful_restart_time = 300;
    site.daemon_lines = format!(
        "replay_timeout = 60\nfib_install = false\nshutdown_mode = \"retain\"\n\
         forwarding_state_after_restart = {setting}\n"
    );
    RoutePeer::listen_for(&mut site);
    site
}

fn record(site: &Site) -> std::path::PathBuf {
    let mut path = site.config().into_os_string();
    path.push(".planned-restart");
    path.into()
}

fn set(prefixes: &[&str]) -> Announced {
    prefixes.iter().map(|p| (*p).to_owned()).collect()
}

/// Originates `prefixes`, completes the replay and establishes the session.
async fn replay_and_accept(daemon: &mut Daemon, peer: &RoutePeer, prefixes: &[&str]) -> Session {
    daemon
        .client
        .originate_routes(prefixes.iter().map(|p| route(p)).collect())
        .await
        .unwrap();
    let (instance, _) = daemon.originated().await;
    assert_eq!(
        daemon.client.complete_replay(&instance).await.unwrap(),
        ReplayOutcome::Released
    );
    peer.accept(daemon).await
}

/// The first process: F is 0 (nothing was preserved, there was no previous
/// process), and the peer learns all three blocks.
async fn first_run(site: &Site, peer: &RoutePeer) -> (Daemon, Session) {
    let mut daemon = site.start().await;
    let all = [KEPT[0], KEPT[1], WITHDRAWN_WHILE_DOWN];
    let mut session = replay_and_accept(&mut daemon, peer, &all).await;
    assert_eq!(
        session.forwarding_state_bits(),
        [false, false],
        "first start"
    );
    // No record and no crash setting: not a restart (RFC 4724 §4.2).
    assert_eq!(session.restart_flags() & 0b1000, 0, "R on the first start");
    assert_eq!(session.initial_update().await, set(&all));
    (daemon, session)
}

/// SIGTERM, and the wait for a clean exit.
async fn stop(mut daemon: Daemon) {
    daemon.signal("TERM");
    let status = daemon.exit_status(TIMEOUT).await;
    assert!(status.success(), "{status}:\n{}", daemon.log_text());
}

/// The planned restart: F is 1 for both families on the first OPEN, and what
/// precedes End-of-RIB is exactly the replayed set, without the block the
/// controller withdrew while the daemon was down.
#[tokio::test]
async fn after_a_planned_restart_the_first_open_claims_preserved_forwarding() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, true);
    let (daemon, _session) = first_run(&site, &peer).await;
    stop(daemon).await;
    assert!(record(&site).exists(), "a retain stop records the restart");

    let mut daemon = site.start().await;
    assert!(!record(&site).exists(), "the start removes the record");
    let mut session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(
        session.forwarding_state_bits(),
        [true, true],
        "RFC 4724 §4.1: F after a planned restart, when configuration allows it"
    );
    // #531: the record is evidence of a restart, and RFC 4724 §4.1 has the
    // Restarting Speaker set R (`restarting` is false here).
    assert_eq!(session.restart_flags() & 0b1000, 0b1000, "R");
    assert_eq!(
        session.initial_update().await,
        set(&KEPT),
        "End-of-RIB follows the replayed set, and only it"
    );
}

/// Issue #282, ADR-062: a planned restart whose replay takes longer than
/// `replay_timeout`. The timeout starts the session, with F set, before the
/// controller has replayed everything. RFC 4724 §4.2 has the peer keep the
/// routes it retained, "replace the stale routes by the routing updates
/// received from the peer", and "Once the End-of-RIB marker ... is received
/// ... immediately remove any routes from the peer that are still marked as
/// stale". So an End-of-RIB before the replay is complete would remove every
/// block the controller has yet to send. The peer must see none until
/// `CompleteReplay`, every replayed block before it, and no withdrawal of
/// one; the block withdrawn while down is never re-announced, and goes at
/// the End-of-RIB.
#[tokio::test]
async fn a_planned_restart_whose_replay_outlasts_the_timeout_withholds_end_of_rib() {
    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, true);
    let (daemon, _session) = first_run(&site, &peer).await;
    stop(daemon).await;

    // The next process times its hold out after 1 s; the controller is
    // slower than that.
    site.daemon_lines = site
        .daemon_lines
        .replace("replay_timeout = 60", "replay_timeout = 1");
    let mut daemon = site.start().await;
    daemon
        .client
        .originate_routes(vec![route(KEPT[0])])
        .await
        .unwrap();
    let mut session = peer.accept(&daemon).await;
    assert_eq!(session.forwarding_state_bits(), [true, true]);
    let mut seen = Observed::default();
    session
        .observe_until_announced(&set(&KEPT[..1]), &mut seen)
        .await;
    seen.extend(session.observe(QUIET).await);
    assert_eq!(
        seen.end_of_rib,
        [],
        "an End-of-RIB now would sweep {}, retained and not yet replayed",
        KEPT[1]
    );

    daemon
        .client
        .originate_routes(vec![route(KEPT[1])])
        .await
        .unwrap();
    session
        .observe_until_announced(&set(&KEPT), &mut seen)
        .await;
    seen.extend(session.observe(QUIET).await);
    assert_eq!(seen.end_of_rib, [], "End-of-RIB before CompleteReplay");

    let (instance, _) = daemon.originated().await;
    assert_eq!(
        daemon.client.complete_replay(&instance).await.unwrap(),
        ReplayOutcome::TimedOut
    );
    session.observe_until_end_of_rib(&mut seen).await;
    assert_eq!(
        seen.announced,
        set(&KEPT),
        "every replayed block, then End-of-RIB"
    );
    assert_eq!(seen.withdrawn, set(&[]), "no replayed block withdrawn");
}

/// The unplanned case: a crash (SIGKILL) leaves no record, and F is 0.
#[tokio::test]
async fn after_a_crash_the_first_open_claims_nothing() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, true);
    let (daemon, _session) = first_run(&site, &peer).await;
    daemon.kill();
    assert!(!record(&site).exists());

    let mut daemon = site.start().await;
    let mut session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(
        session.forwarding_state_bits(),
        [false, false],
        "RFC 4724 §4.1: F is 0 in all cases but a planned restart"
    );
    assert_eq!(session.initial_update().await, set(&KEPT));
}

/// A record serves one start: a crash after the start that used it is
/// unplanned again.
#[tokio::test]
async fn a_crash_after_a_planned_restart_claims_nothing() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, true);
    let (daemon, _session) = first_run(&site, &peer).await;
    stop(daemon).await;

    let mut daemon = site.start().await;
    let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(session.forwarding_state_bits(), [true, true]);
    drop(session);
    daemon.kill();

    let mut daemon = site.start().await;
    let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
}

/// ADR-116: a record with a line this version does not know, as a later one
/// might write to limit its claim, is not believed. RFC 4724 §4.1: the bit
/// "can be set only if the forwarding state has indeed been preserved".
#[tokio::test]
async fn a_record_with_an_unknown_line_claims_nothing() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, true);
    let (daemon, _session) = first_run(&site, &peer).await;
    stop(daemon).await;
    let mut text = std::fs::read_to_string(record(&site)).unwrap();
    text.push_str("families = ipv4\n");
    std::fs::write(record(&site), text).unwrap();

    let mut daemon = site.start().await;
    assert!(!record(&site).exists(), "it is removed all the same");
    let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
}

/// The failed upgrade of the operator's guide: the new version refuses the
/// configuration, and the old one is started again. The refused start used
/// nothing up, so the one that comes up is still the first after the planned
/// stop.
#[tokio::test]
async fn a_start_refused_at_its_configuration_does_not_use_up_the_record() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, true);
    let (daemon, _session) = first_run(&site, &peer).await;
    stop(daemon).await;

    let good = std::fs::read_to_string(site.config()).unwrap();
    std::fs::write(site.config(), format!("no_such_key = 1\n{good}")).unwrap();
    let refused = site.command().output().unwrap();
    assert_eq!(refused.status.code(), Some(1));
    assert!(record(&site).exists());

    let mut daemon = site.start().await;
    let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(session.forwarding_state_bits(), [true, true]);
}

/// The first start after a planned stop, made to find its management port
/// taken: the port is held on loopback and offered to the harness first.
/// The daemon removes the record before it binds that port (ADR-027), so
/// the attempt uses it up, and the harness starts the daemon again on other
/// ports. Returns the session of the start that came up.
async fn planned_restart_after_a_port_retry(site: &Site, peer: &RoutePeer) -> Session {
    let (daemon, _session) = first_run(site, peer).await;
    stop(daemon).await;
    assert!(record(site).exists(), "a retain stop records the restart");

    let held = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let taken = held.local_addr().unwrap().port();
    site.offer_first([taken]);
    let mut daemon = site.start().await;
    assert_ne!(
        daemon.grpc_port, taken,
        "the first attempt found its management port taken, and was retried"
    );
    assert!(!record(site).exists(), "the start removes the record");
    replay_and_accept(&mut daemon, peer, &KEPT).await
}

/// Issue #455: a harness retry on other ports, after a start that could not
/// bind its management port, is still the first start after the planned
/// stop, and claims preserved forwarding (RFC 4724 §4.1). The harness puts
/// back the record the failed attempt used up (`RecordBeforeStart`).
#[tokio::test]
async fn a_planned_restart_survives_a_harness_port_retry() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, true);
    let session = planned_restart_after_a_port_retry(&site, &peer).await;
    assert_eq!(
        session.forwarding_state_bits(),
        [true, true],
        "RFC 4724 §4.1: F after a planned restart, a harness port retry notwithstanding"
    );
}

/// The control for the test above: without the record put back, the forced
/// conflict leaves the retry unplanned, so that test's F = 1 is the
/// harness's doing, and its conflict reaches the record. This is also
/// ADR-027's rule seen from outside: a start that removed the record and
/// then failed leaves none for the next.
#[tokio::test]
async fn a_port_retry_without_the_record_put_back_claims_nothing() {
    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, true);
    site.record_on_retry = RecordOnRetry::LeaveUsedUp;
    let session = planned_restart_after_a_port_retry(&site, &peer).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
}

/// A planned stop that cannot write its record (here the temporary file it
/// writes first is in the way as a directory) is logged, the stop still
/// succeeds, and the next start counts as unplanned: the failure falls back
/// to F = 0, never to a claim.
#[tokio::test]
async fn a_planned_restart_that_cannot_be_recorded_claims_nothing() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, true);
    let (daemon, _session) = first_run(&site, &peer).await;
    let in_the_way = site.dir.path().join("config.toml.tmp");
    std::fs::create_dir(&in_the_way).unwrap();
    let log = daemon.log.clone();
    stop(daemon).await;
    assert!(!record(&site).exists());
    let text = std::fs::read_to_string(log).unwrap();
    assert!(text.contains("cannot record the planned restart"), "{text}");
    std::fs::remove_dir(&in_the_way).unwrap();

    let mut daemon = site.start().await;
    let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
}

/// `/readyz`'s status line and body, or `None` if nothing answered.
fn readyz(port: u16) -> Option<String> {
    use std::io::{Read as _, Write as _};
    let address = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    let mut stream =
        std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_millis(200))
            .ok()?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .ok()?;
    stream
        .write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
}

#[cfg(unix)]
fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The record's directory cannot be written by the daemon's user, as when
/// the configuration sits in a root-owned `/etc` directory: the setting
/// cannot work, and the daemon says so at startup (a validation warning, a
/// WARN log line and `planned_restart_record_unwritable` on `/readyz`)
/// instead of only at the stop. It still starts and stays ready, and the
/// next restart clears F, as with the setting off.
#[cfg(unix)]
#[tokio::test]
async fn an_unwritable_record_directory_is_reported_at_startup() {
    let state = tempfile::tempdir().unwrap();
    let read_only = state.path().join("ro");
    std::fs::create_dir(&read_only).unwrap();
    set_mode(&read_only, 0o500);
    if std::fs::write(read_only.join("probe"), "").is_ok() {
        // Root ignores the mode bits; there is nothing to observe.
        set_mode(&read_only, 0o700);
        eprintln!("skipped: permission bits do not bind for this user");
        return;
    }
    let path = read_only.join("planned-restart");

    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, true);
    writeln!(
        site.daemon_lines,
        "planned_restart_record = \"{}\"",
        path.display()
    )
    .unwrap();
    site.choose_health_port = true;
    let mut daemon = site.start().await;
    let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    drop(session);

    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let health = loop {
        match readyz(daemon.health_port) {
            Some(r) if r.contains("planned_restart_record_unwritable") => break r,
            last => assert!(
                tokio::time::Instant::now() < deadline,
                "never reported: {last:?}"
            ),
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert!(
        health.starts_with("HTTP/1.1 200"),
        "degraded, not unready: {health}"
    );
    assert!(health.contains("\"status\":\"degraded\""), "{health}");
    let log = daemon.log_text();
    assert!(
        log.contains("cannot take effect")
            && log.contains("forwarding_state_after_restart has no effect"),
        "the validation warning and the startup WARN: {log}"
    );

    stop(daemon).await;
    assert!(!path.exists());
    set_mode(&read_only, 0o700);
    let mut daemon = site.start().await;
    let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
}

/// `/readyz` once it answers and holds `code`, or `None` if it never does.
async fn readyz_with(port: u16, code: &str) -> Option<String> {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if let Some(r) = readyz(port).filter(|r| r.contains(code)) {
            return Some(r);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    None
}

/// The owner's rule for a record that cannot be removed (ADR-027): the
/// daemon starts anyway, with F = 0 and `planned_restart_record_stuck` on
/// `/readyz` for its lifetime, naming the path and the error; and, once
/// tainted, the record is not reused as evidence of a planned restart by a
/// later start, the one that can finally remove it included. Here the
/// directory is read-only and the file writable, so the taint (a rewrite in
/// place) succeeds; a record that can be neither removed nor tainted is the
/// accepted limit in ADR-027, which this test does not cover.
///
/// The sequence:
/// 1. A planned stop writes the record, and its directory becomes read-only.
/// 2. Two starts in a row, each killed, give F = 0 and degraded.
/// 3. The directory is writable again, and the start that removes the
///    record still gives F = 0, with nothing degraded.
/// 4. A new planned stop and start give F = 1 again.
#[cfg(unix)]
#[tokio::test]
async fn a_record_that_cannot_be_removed_is_not_reused_once_tainted() {
    const STUCK: &str = "planned_restart_record_stuck";
    let state = tempfile::tempdir().unwrap();
    let dir = state.path().join("state");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("planned-restart");

    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, true);
    writeln!(
        site.daemon_lines,
        "planned_restart_record = \"{}\"",
        path.display()
    )
    .unwrap();
    site.choose_health_port = true;
    let (daemon, _session) = first_run(&site, &peer).await;
    stop(daemon).await;
    assert!(path.exists());

    set_mode(&dir, 0o500);
    if std::fs::remove_file(&path).is_ok() {
        // Root ignores the mode bits; there is nothing to observe.
        set_mode(&dir, 0o700);
        eprintln!("skipped: permission bits do not bind for this user");
        return;
    }
    for start in 1..=2 {
        let mut daemon = site.start().await;
        let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
        assert_eq!(
            session.forwarding_state_bits(),
            [false, false],
            "stuck start {start}: F is cleared before the first OPEN"
        );
        let health = readyz_with(daemon.health_port, STUCK).await;
        let health = health.unwrap_or_else(|| panic!("start {start}: {STUCK} never reported"));
        assert!(
            health.starts_with("HTTP/1.1 200"),
            "degraded, not unready: {health}"
        );
        assert!(
            health.contains(&path.display().to_string()) && health.contains("ermission denied"),
            "the reason names the path and the error: {health}"
        );
        let log = daemon.log_text();
        assert!(
            log.contains(STUCK) && log.contains("cannot be removed"),
            "a structured log line: {log}"
        );
        drop(session);
        daemon.kill();
        assert!(path.exists());
    }

    set_mode(&dir, 0o700);
    let mut daemon = site.start().await;
    assert!(!path.exists(), "cleanup succeeds");
    let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(
        session.forwarding_state_bits(),
        [false, false],
        "a record an earlier start could not remove is not evidence"
    );
    let health = readyz(daemon.health_port).unwrap_or_default();
    assert!(!health.contains(STUCK), "{health}");
    drop(session);
    stop(daemon).await;

    let mut daemon = site.start().await;
    let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(
        session.forwarding_state_bits(),
        [true, true],
        "a new planned stop is evidence again"
    );
}

/// A record path that is the configuration file under another spelling is
/// refused with the setting off too, by `ironbgpd check` and at startup,
/// with the configuration named by a relative path (Codex on #394). Without
/// the check, every start would delete the configuration file.
#[tokio::test]
async fn a_record_that_is_the_config_file_is_refused_and_deletes_nothing() {
    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, false);
    std::fs::create_dir(site.dir.path().join("sub")).unwrap();
    site.daemon_lines
        .push_str("planned_restart_record = \"sub/../config.toml\"\n");
    site.write_config(0);
    let config = site.config();
    let before = std::fs::read_to_string(&config).unwrap();

    let checked = std::process::Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
        .args(["check", "config.toml"])
        .current_dir(site.dir.path())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&checked.stdout).into_owned()
        + &String::from_utf8_lossy(&checked.stderr);
    assert_eq!(checked.status.code(), Some(1), "{text}");
    assert!(
        text.contains("planned-restart record") && text.contains("the configuration file"),
        "{text}"
    );

    let started = std::process::Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
        .arg("config.toml")
        .current_dir(site.dir.path())
        .output()
        .unwrap();
    assert_eq!(started.status.code(), Some(1));
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        before,
        "untouched"
    );
}

/// Codex's reproduction on #394: the record path is a symlink to a writable
/// file, in a directory that blocks removal. Neither `check`, nor a start,
/// nor a planned stop may change the target, with the setting on or off:
/// the symlink is not a record, a start reports
/// `planned_restart_record_not_a_file` and clears F, and `check` warns.
#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_record_changes_nothing_with_the_setting_on_or_off() {
    for setting in [true, false] {
        let outside = tempfile::tempdir().unwrap();
        let precious = outside.path().join("precious.toml");
        std::fs::write(&precious, "[daemon]\nlocal_as = 65001\n# keep me\n").unwrap();
        let before = std::fs::read(&precious).unwrap();
        let blocked = outside.path().join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        let path = blocked.join("planned-restart");
        std::os::unix::fs::symlink(&precious, &path).unwrap();
        set_mode(&blocked, 0o500);
        if std::fs::remove_file(&path).is_ok() {
            set_mode(&blocked, 0o700);
            eprintln!("skipped: permission bits do not bind for this user");
            return;
        }

        let peer = RoutePeer::bind().await;
        let mut site = site(&peer, setting);
        writeln!(
            site.daemon_lines,
            "planned_restart_record = \"{}\"",
            path.display()
        )
        .unwrap();
        site.choose_health_port = true;
        site.write_config(0);
        let checked = std::process::Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
            .arg("check")
            .arg(site.config())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&checked.stdout).into_owned()
            + &String::from_utf8_lossy(&checked.stderr);
        assert!(text.contains("is a symlink"), "setting {setting}: {text}");

        let mut daemon = site.start().await;
        let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
        assert_eq!(
            session.forwarding_state_bits(),
            [false, false],
            "setting {setting}"
        );
        let health = readyz_with(daemon.health_port, "planned_restart_record_not_a_file").await;
        assert!(health.is_some(), "setting {setting}: never reported");
        drop(session);
        stop(daemon).await;

        set_mode(&blocked, 0o700);
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read(&precious).unwrap(),
            before,
            "setting {setting}: the target is unchanged byte for byte"
        );
    }
}

/// `planned_restart_record` moves the record out of the configuration's
/// directory: a planned restart works with it there, and nothing is written
/// beside the configuration file.
#[tokio::test]
async fn a_record_elsewhere_serves_the_planned_restart() {
    let state = tempfile::tempdir().unwrap();
    let path = state.path().join("planned-restart");
    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, true);
    writeln!(
        site.daemon_lines,
        "planned_restart_record = \"{}\"",
        path.display()
    )
    .unwrap();
    let (daemon, _session) = first_run(&site, &peer).await;
    stop(daemon).await;
    assert!(path.exists());
    assert!(!record(&site).exists());

    let mut daemon = site.start().await;
    assert!(!path.exists(), "the start removes it");
    let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(session.forwarding_state_bits(), [true, true]);
}

/// A record older than the advertised Restart Time (300 s here) is removed
/// but not believed. Such a record is one an earlier start could not remove,
/// which a later crash would otherwise find; and past the Restart Time the
/// router has deleted the stale routes anyway (RFC 4724 §4.2).
#[tokio::test]
async fn a_record_older_than_the_restart_time_claims_nothing() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, true);
    let (daemon, _session) = first_run(&site, &peer).await;
    stop(daemon).await;
    let stale = std::time::SystemTime::now() - std::time::Duration::from_secs(301);
    std::fs::File::options()
        .write(true)
        .open(record(&site))
        .unwrap()
        .set_modified(stale)
        .unwrap();

    let mut daemon = site.start().await;
    assert!(!record(&site).exists(), "removed all the same");
    let session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
}

/// With the setting off, the same planned restart is unchanged from before
/// ADR-027: no record is written, and F is 0 (RFC 4724 §4.1, "Unless allowed
/// via configuration").
#[tokio::test]
async fn without_the_setting_a_planned_restart_claims_nothing() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, false);
    let (daemon, _session) = first_run(&site, &peer).await;
    stop(daemon).await;
    assert!(
        !record(&site).exists(),
        "nothing is recorded with the setting off"
    );

    let mut daemon = site.start().await;
    let mut session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
    assert_eq!(session.initial_update().await, set(&KEPT));
}

/// A record left from a run with the setting on is removed by a start with
/// it off, so turning the setting on again later cannot revive it after a
/// crash.
#[tokio::test]
async fn a_start_with_the_setting_off_still_removes_the_record() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, false);
    std::fs::write(record(&site), "left over\n").unwrap();
    let _daemon = site.start().await;
    assert!(!record(&site).exists());
}
