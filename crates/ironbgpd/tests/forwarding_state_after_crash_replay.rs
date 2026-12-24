//! `[daemon] forwarding_state_after_crash = "replay"` (ADR-073's amendment,
//! option 2, #569), on the real binary, seen from a peer on loopback: the
//! Forwarding State (F) bit of the first OPEN after a crash (SIGKILL), and
//! what precedes End-of-RIB, for each way the replay hold can end.
//!
//! The expectations come from the RFC and the ADRs, not from the code:
//!
//! - RFC 4724 §4.1: "Unless allowed via configuration, the "Forwarding State"
//!   bit for an address family in the capability can be set only if the
//!   forwarding state has indeed been preserved for that address family
//!   during the restart." The setting is the configuration. RFC 4724 is
//!   updated only by RFC 8538, which leaves this clause alone.
//! - ADR-073's amendment, option 2, and issue #569: F = 1 after a crash "only
//!   with the setting, and with a replay before any session"; "A release by
//!   timeout gives F = 0"; "End-of-RIB is never sent without
//!   `CompleteReplay`" (ADR-062 decision 1, which holds whatever started the
//!   session).
//! - RFC 4724 §4.2: with F set the peer keeps what it retained, and "Once the
//!   End-of-RIB marker ... is received ... immediately remove any routes from
//!   the peer that are still marked as stale". So what precedes End-of-RIB
//!   must be the whole replay, and a block the controller did not replay is
//!   absent from it: the peer's sweep withdraws it. Without End-of-RIB, the
//!   peer's stale timer (RFC 8538 §4.1, mandatory) bounds it.
//!
//! What a real Graceful Restart peer does with the bit is the
//! restart scenarios' of `ironbgp-lab judge` (#283); this file reads the bit and the
//! updates only.
//!
//! Negative controls, run by hand against the binary (recorded in the PR):
//! the timeout letting End-of-RIB go fails
//! `a_release_by_the_timeout_clears_f_and_end_of_rib_waits_for_complete_replay`
//! and `a_controller_gone_mid_replay_gets_no_end_of_rib_until_one_completes`;
//! the replay ignoring the setting fails
//! `without_the_setting_the_same_replay_claims_nothing`; the claim not given
//! at the release fails
//! `after_a_crash_complete_replay_before_the_sessions_claims_preserved_forwarding`;
//! the `replay_timeout` check removed fails
//! `replay_mode_without_a_replay_timeout_is_refused_at_start`; R from
//! `restarting` alone (before #531) fails
//! `after_a_crash_complete_replay_before_the_sessions_claims_preserved_forwarding`,
//! `a_release_by_the_timeout_clears_f_and_end_of_rib_waits_for_complete_replay`
//! and `a_reconnect_within_the_process_is_not_a_restart`.
//!
//! The Restart State (R) bit, #531: RFC 4724 §4.1, "To re-establish the
//! session with its peer, the Restarting Speaker MUST set the "Restart State"
//! bit"; §4.2, it "MUST NOT be set unless the Receiving Speaker has
//! restarted". R comes from the restart marker, not from this setting: clear
//! on the first start, set on the first OPEN to each peer after the crash
//! however the replay hold ends, and clear on a reconnection within the
//! process (ADR-027's amendment; `tests/restart_marker.rs`).

mod common;

use common::*;
use ironbgp_client::{DaemonClient as _, IronbgpClient, types::ReplayOutcome};

/// Replayed after the restart.
const KEPT: [&str; 2] = ["192.0.2.128/25", "198.51.100.0/24"];
/// Originated before the crash and not replayed: the controller withdrew it
/// while the daemon was down.
const WITHDRAWN_WHILE_DOWN: &str = "203.0.113.0/24";

const EXPORTING: &str = "export_default = \"accept\"\nconnect_retry_time = 1\n";

/// A daemon with every condition validation asks for; `mode` is the value of
/// `forwarding_state_after_crash`. The planned-restart setting stays off, so
/// a claim can only come from this one.
fn site(peer: &RoutePeer, mode: &str) -> Site {
    let mut site = Site::new(peer.table(EXPORTING));
    site.graceful_restart_time = 300;
    site.daemon_lines = format!(
        "replay_timeout = 60\nfib_install = false\nshutdown_mode = \"retain\"\n\
         forwarding_state_after_crash = {mode}\n"
    );
    RoutePeer::listen_for(&mut site);
    site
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

/// The R bit of the session's OPEN.
fn restart_bit(session: &Session) -> bool {
    session.restart_flags() & 0b1000 != 0
}

/// The first process, then a crash. The peer learns all three blocks.
/// Returns the first OPEN's F bits.
async fn run_then_crash(site: &Site, peer: &RoutePeer) -> Vec<bool> {
    let mut daemon = site.start().await;
    let all = [KEPT[0], KEPT[1], WITHDRAWN_WHILE_DOWN];
    let mut session = replay_and_accept(&mut daemon, peer, &all).await;
    let bits = session.forwarding_state_bits();
    // #531: a first start, whatever the setting: no restart marker, so R is
    // clear (RFC 4724 §4.2), even where F is set (ADR-027's amendment).
    assert!(!restart_bit(&session), "R on the first start");
    assert_eq!(session.initial_update().await, set(&all));
    daemon.kill();
    bits
}

/// #569: with the setting, a crash, and `CompleteReplay` before the
/// sessions start, the first OPEN claims preserved forwarding for both
/// families, and End-of-RIB follows exactly the replayed set.
#[tokio::test]
async fn after_a_crash_complete_replay_before_the_sessions_claims_preserved_forwarding() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, "\"replay\"");
    // The first start claims it too: the replay came first, and a peer that
    // retains nothing from an earlier process loses nothing by it.
    assert_eq!(run_then_crash(&site, &peer).await, [true, true]);

    let mut daemon = site.start().await;
    let mut session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(
        session.forwarding_state_bits(),
        [true, true],
        "RFC 4724 §4.1: F after a crash, allowed via configuration"
    );
    assert!(
        restart_bit(&session),
        "RFC 4724 §4.1: the Restarting Speaker MUST set the Restart State bit (#531)"
    );
    assert_eq!(
        session.initial_update().await,
        set(&KEPT),
        "End-of-RIB follows the replayed set, and only it"
    );
}

/// The negative control for the setting: off, the same crash and replay give
/// F = 0.
#[tokio::test]
async fn without_the_setting_the_same_replay_claims_nothing() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, "false");
    assert_eq!(run_then_crash(&site, &peer).await, [false, false]);

    let mut daemon = site.start().await;
    let mut session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(
        session.forwarding_state_bits(),
        [false, false],
        "RFC 4724 §4.1, without the configuration F only if preserved"
    );
    assert_eq!(session.initial_update().await, set(&KEPT));
}

/// A second crash after a completed replay claims it again, and End-of-RIB
/// follows the new replay only: a peer's sweep (RFC 4724 §4.2) removes what
/// the controller withdrew between the two.
#[tokio::test]
async fn consecutive_crashes_each_claim_preserved_forwarding() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, "\"replay\"");
    run_then_crash(&site, &peer).await;
    for replayed in [&KEPT[..], &KEPT[..1]] {
        let mut daemon = site.start().await;
        let mut session = replay_and_accept(&mut daemon, &peer, replayed).await;
        assert_eq!(session.forwarding_state_bits(), [true, true]);
        assert_eq!(session.initial_update().await, set(replayed));
        daemon.kill();
    }
}

/// A planned restart (SIGTERM, `retain`) with only the crash setting on is
/// covered by it: the setting is for any restart. The planned-restart record
/// is not written (that setting is off) and plays no part.
#[tokio::test]
async fn a_planned_restart_is_covered_too() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, "\"replay\"");
    let mut daemon = site.start().await;
    let all = [KEPT[0], KEPT[1], WITHDRAWN_WHILE_DOWN];
    let mut session = replay_and_accept(&mut daemon, &peer, &all).await;
    assert_eq!(session.initial_update().await, set(&all));
    daemon.signal("TERM");
    let status = daemon.exit_status(TIMEOUT).await;
    assert!(status.success(), "{status}:\n{}", daemon.log_text());
    assert!(!site.planned_restart_record().exists());

    let mut daemon = site.start().await;
    let mut session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(session.forwarding_state_bits(), [true, true]);
    assert_eq!(session.initial_update().await, set(&KEPT));
}

/// #569: "A release by timeout gives F = 0", and ADR-062: End-of-RIB is
/// never sent without `CompleteReplay`. The controller is slower than a 1 s
/// hold: the session starts at the timeout with F = 0, carries the replay
/// as it comes, and gets End-of-RIB only after the late `CompleteReplay`.
#[tokio::test]
async fn a_release_by_the_timeout_clears_f_and_end_of_rib_waits_for_complete_replay() {
    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, "\"replay\"");
    run_then_crash(&site, &peer).await;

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
    assert_eq!(
        session.forwarding_state_bits(),
        [false, false],
        "the timeout started the session before the replay was complete"
    );
    assert!(
        restart_bit(&session),
        "#531: R says the speaker restarted, whatever F says"
    );
    let mut seen = Observed::default();
    session
        .observe_until_announced(&set(&KEPT[..1]), &mut seen)
        .await;
    seen.extend(session.observe(QUIET).await);
    assert_eq!(seen.end_of_rib, [], "End-of-RIB at the timeout");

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
    assert_eq!(seen.withdrawn, set(&[]));
    assert!(
        daemon
            .log_text()
            .contains("their first OPENs clear the Forwarding State bit"),
        "the timeout says what it did to the claim"
    );
}

/// A controller that goes away part way through its replay: its connection
/// ending is not `CompleteReplay`. The timeout starts the session with
/// F = 0, End-of-RIB is never sent while no controller completes the
/// replay, and a controller that comes back and completes it lets it go.
#[tokio::test]
async fn a_controller_gone_mid_replay_gets_no_end_of_rib_until_one_completes() {
    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, "\"replay\"");
    run_then_crash(&site, &peer).await;

    site.daemon_lines = site
        .daemon_lines
        .replace("replay_timeout = 60", "replay_timeout = 1");
    let mut daemon = site.start().await;
    let address = format!("http://127.0.0.1:{}", daemon.grpc_port);
    {
        let mut controller = IronbgpClient::connect(address.clone()).unwrap();
        controller
            .originate_routes(vec![route(KEPT[0])])
            .await
            .unwrap();
        // Gone before the rest of its replay.
    }
    let mut session = peer.accept(&daemon).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
    let mut seen = Observed::default();
    session
        .observe_until_announced(&set(&KEPT[..1]), &mut seen)
        .await;
    seen.extend(session.observe(QUIET * 2).await);
    assert_eq!(seen.end_of_rib, [], "End-of-RIB without CompleteReplay");

    let mut controller = IronbgpClient::connect(address).unwrap();
    controller
        .originate_routes(vec![route(KEPT[1])])
        .await
        .unwrap();
    let (instance, _) = daemon.originated().await;
    assert_eq!(
        controller.complete_replay(&instance).await.unwrap(),
        ReplayOutcome::TimedOut
    );
    session.observe_until_end_of_rib(&mut seen).await;
    assert_eq!(seen.announced, set(&KEPT));
}

/// ADR-073's amendment: the claim "applies only with `replay_timeout > 0`".
/// The daemon refuses to start, naming the setting and the condition.
#[tokio::test]
async fn replay_mode_without_a_replay_timeout_is_refused_at_start() {
    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, "\"replay\"");
    site.daemon_lines = site.daemon_lines.replace("replay_timeout = 60\n", "");
    let out = site.run_to_exit();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("forwarding_state_after_crash") && stderr.contains("replay_timeout > 0"),
        "{stderr}"
    );
    peer.assert_not_dialled().await;
}

/// #569, an upgrade: the originated-route store an earlier version left beside
/// the configuration is the operator's file now. A start says it is there and
/// what to do, and neither it, a replay, a change, a crash nor a second start
/// touches it; nor does it bear on F, which the replay decides alone (the
/// timeout still gives F = 0).
#[tokio::test]
async fn a_store_left_by_an_earlier_version_is_reported_and_never_touched() {
    let peer = RoutePeer::bind().await;
    let mut site = site(&peer, "\"replay\"");
    // The header of a store that version believed (its "confirmed" byte set).
    let contents = b"IRONBGP-ORIG\0\x02\x01";
    let left = ["", ".corrupt", ".compacting"].map(|suffix| {
        let mut path = site.config().into_os_string();
        path.push(format!(".originated{suffix}"));
        std::path::PathBuf::from(path)
    });
    for path in &left {
        std::fs::write(path, contents).unwrap();
    }
    let untouched = |when: &str| {
        for path in &left {
            let now = std::fs::read(path).unwrap_or_else(|e| panic!("{when}: {path:?}: {e}"));
            assert_eq!(now, contents, "{when}: {path:?}");
        }
    };

    assert_eq!(run_then_crash(&site, &peer).await, [true, true]);
    untouched("after a crash");

    site.daemon_lines = site
        .daemon_lines
        .replace("replay_timeout = 60", "replay_timeout = 1");
    let daemon = site.start().await;
    let session = peer.accept(&daemon).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
    let log = daemon.log_text();
    assert!(
        log.contains(&format!(
            "the originated-route store {}: was left by an earlier version",
            left[0].display()
        )),
        "{log}"
    );
    untouched("after a second start");
}

/// #531: after the crash, R and F are set on the first OPEN. The peer then
/// ends the connection (a TCP termination, no NOTIFICATION) while the process
/// keeps running: the reconnection is not a restart, so R is clear (RFC 4724
/// §4.2, "MUST NOT be set unless the Receiving Speaker has restarted"), and F
/// is set (RFC 8538 §4, nothing was lost).
#[tokio::test]
async fn a_reconnect_within_the_process_is_not_a_restart() {
    let peer = RoutePeer::bind().await;
    let site = site(&peer, "\"replay\"");
    run_then_crash(&site, &peer).await;

    let mut daemon = site.start().await;
    let mut session = replay_and_accept(&mut daemon, &peer, &KEPT).await;
    assert_eq!(
        (restart_bit(&session), session.forwarding_state_bits()),
        (true, vec![true, true]),
        "the first OPEN after the crash: R and F"
    );
    assert_eq!(session.initial_update().await, set(&KEPT));
    session.close_without_notification().await;

    let session = peer.accept(&daemon).await;
    assert_eq!(
        (restart_bit(&session), session.forwarding_state_bits()),
        (false, vec![true, true]),
        "a reconnection within the process: R clear, F set"
    );
}
