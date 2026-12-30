//! Issue #233: SIGTERM and SIGINT stop the real daemon in an orderly way.
//!
//! A peer is told what RFC 4486 §4 says to tell it when a peering is
//! administratively shut down — "Cease" with subcode 2, "Administrative
//! Shutdown" — carrying the reason that RFC 9003 §2 puts in it, and the process
//! exits 0 within the configured deadline.
//!
//! RFC 8538 §3.1: between speakers that have exchanged the "N" bit, "a Hard
//! Reset message is used to indicate to the peer that the session is to be fully
//! terminated", and any other NOTIFICATION leaves it to retain the routes
//! (§4). So `withdraw` mode, which ends the peering for good, sends a Hard
//! Reset that carries the Cease; `retain` sends the Cease alone.
//!
//! Issue #340: a Graceful Restart peer **without** "N" flushes on any
//! NOTIFICATION (RFC 4724 §4: "the normal BGP procedures MUST be followed when
//! the TCP session terminates due to the sending or receiving of a BGP
//! NOTIFICATION message") and retains on a TCP failure (§4.2: "When the
//! Receiving Speaker detects termination of the TCP session for a BGP session
//! with a peer that has advertised the Graceful Restart Capability, it MUST
//! retain the routes"). So `retain` closes its connection with no NOTIFICATION
//! at all. That a real Graceful Restart implementation then keeps the routes
//! is shown with GoBGP in `ironbgp-e2e`
//! (`graceful_restart_phase2.rs`, `retain_shutdown_*`).
//!
//! What these cannot show: that the daemon removes the kernel routes it
//! installed. That needs `CAP_NET_ADMIN`, which `common` refuses to run with
//! (it would write the main routing table), and a kernel to write to. It is
//! tested with a recording kernel in `src/daemon/supervision_tests.rs`.

mod common;

use std::time::Duration;

use common::*;
use futures::{SinkExt as _, StreamExt as _};
use ironbgp_client::{DaemonClient as _, types::SessionState};
use ironbgp_session::message::{
    BgpMessage, CeaseError, NotificationError, NotificationMessage, decode_shutdown_message,
};

/// RFC 8538 §2: the Restart Flags' "N" bit.
const N_BIT: u8 = 0b0100;
/// Well under what a test would wait for, well over what the shutdown needs.
const DEADLINE: u16 = 5;
const REASON: &str = "maintenance window 02:00";

fn site(peer: &FakePeer, daemon: &str) -> Site {
    let mut site = Site::new(peer.table("import_default = \"accept\""));
    site.daemon_lines = format!("shutdown_deadline = {DEADLINE}\n{daemon}\n");
    site
}

fn within_the_deadline() -> Duration {
    // The deadline, and a little for the process to start and end.
    Duration::from_secs(u64::from(DEADLINE) + 3)
}

/// RFC 4486 §4, RFC 9003 §2.
fn assert_administrative_shutdown(notification: &NotificationMessage, reason: &str) {
    assert_eq!(
        notification.error,
        NotificationError::Cease(CeaseError::AdministrativeShutdown),
        "{notification:?}"
    );
    assert_eq!(
        decode_shutdown_message(&notification.data).as_deref(),
        Some(reason),
        "{notification:?}"
    );
}

#[tokio::test]
async fn sigterm_closes_an_idle_session_with_administrative_shutdown() {
    let peer = FakePeer::bind().await;
    let site = site(&peer, &format!("shutdown_message = \"{REASON}\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;

    daemon.signal("TERM");

    assert_administrative_shutdown(&session.notification().await, REASON);
    assert!(session.closed_by_daemon().await);
    let status = daemon.exit_status(within_the_deadline()).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
    let log = daemon.log_text();
    assert!(log.contains("ironbgpd stopped"), "{log}");
    assert!(log.contains("SIGTERM"), "{log}");
    // The peer ended its side once it had read ours (`closed_by_daemon`).
    assert!(!log.contains("close drain expired"), "{log}");
}

/// Issue #415: a heap-profiling build stops like any other, which the rest of
/// this file shows when it is run with the feature, and still leaves its
/// profile. CI does not build the feature:
/// `cargo nextest run -p ironbgpd --features dhat-heap --test shutdown`.
#[cfg(feature = "dhat-heap")]
#[tokio::test]
async fn a_heap_profiling_build_writes_its_profile_after_the_shutdown() {
    let peer = FakePeer::bind().await;
    let site = site(&peer, &format!("shutdown_message = \"{REASON}\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;

    daemon.signal("TERM");

    assert_administrative_shutdown(&session.notification().await, REASON);
    assert!(session.closed_by_daemon().await);
    let status = daemon.exit_status(within_the_deadline()).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
    let profile = std::fs::read_to_string(site.dir.path().join("dhat-heap.json")).unwrap();
    assert!(profile.contains("\"dhatFileVersion\""), "{profile:.200}");
}

#[tokio::test]
async fn sigint_is_the_same_stop() {
    let peer = FakePeer::bind().await;
    let site = site(&peer, "");
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;

    daemon.signal("INT");

    let notification = session.notification().await;
    assert_eq!(
        notification.error,
        NotificationError::Cease(CeaseError::AdministrativeShutdown)
    );
    assert!(notification.data.is_empty(), "no reason was configured");
    assert!(session.closed_by_daemon().await);
    let status = daemon.exit_status(within_the_deadline()).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
    let log = daemon.log_text();
    assert!(log.contains("SIGINT"), "{log}");
}

/// The peer is still sending its table when the signal arrives, so the daemon
/// has a backlog: shutting down discards it (it is not applied) rather than
/// working through it first.
#[tokio::test]
async fn sigterm_while_a_peer_is_still_sending_its_table() {
    let peer = FakePeer::bind().await;
    let site = site(&peer, &format!("shutdown_message = \"{REASON}\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    for third in 0..8 {
        for second in 0..250 {
            session.announce(&format!("10.{third}.{second}.0/24")).await;
        }
    }

    daemon.signal("TERM");

    assert_administrative_shutdown(&session.notification().await, REASON);
    assert!(session.closed_by_daemon().await);
    let status = daemon.exit_status(within_the_deadline()).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
}

/// RFC 4724 §4: the daemon is the receiving speaker, and its peer's routes are
/// being kept as stale across the peer's restart. A stop does not wait for
/// that: nothing is being kept for a session that no longer exists.
#[tokio::test]
async fn sigterm_while_a_restarted_peers_routes_are_held_stale() {
    let peer = FakePeer::bind().await;
    let site = site(&peer, "");
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    for prefix in ["100.64.0.0/24", "198.51.100.0/24", "203.0.113.0/24"] {
        session.announce(prefix).await;
    }
    wait_for_routes(&mut daemon, 3).await;

    // The peer's end of the connection goes away: it has restarted.
    drop(session);
    wait_until_down(&mut daemon).await;
    // The routes are kept, as stale, while the peer restarts.
    let kept = daemon.client.list_routes(None).await.unwrap();
    assert_eq!(kept.len(), 3, "{kept:?}\n{}", daemon.log_text());

    daemon.signal("TERM");

    let status = daemon.exit_status(within_the_deadline()).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
}

/// The daemon's own graceful restart: it holds its sessions for the
/// controller's replay (`replay_timeout`), and a stop in that window has no
/// session to close and dials nobody on the way out.
#[tokio::test]
async fn sigterm_while_the_daemon_holds_its_sessions_for_the_replay() {
    let peer = FakePeer::bind().await;
    let site = site(&peer, "replay_timeout = 600");
    let mut daemon = site.start().await;
    assert!(!peer.is_dialled_within(QUIET).await, "the peer was dialled");

    daemon.signal("TERM");

    let status = daemon.exit_status(within_the_deadline()).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
    assert!(!peer.is_dialled_within(QUIET).await, "the peer was dialled");
}

/// RFC 8538 §3.1, §4: with "N" exchanged, `withdraw` ends the peering for good,
/// which is what a Hard Reset says, so the peer flushes instead of retaining.
/// The Cease is inside it (the data is the NOTIFICATION it replaces).
#[tokio::test]
async fn withdraw_mode_sends_a_hard_reset_to_a_peer_that_exchanged_the_n_bit() {
    let peer = FakePeer::bind().await;
    let site = site(&peer, &format!("shutdown_message = \"{REASON}\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept_with(N_BIT).await;
    // Which NOTIFICATION is sent depends on the established session's
    // OPENs; the handshake can finish on the peer's side first.
    wait_until_established(&mut daemon).await;

    daemon.signal("TERM");

    let hard_reset = session.notification().await;
    assert_eq!(
        hard_reset.error,
        NotificationError::Cease(CeaseError::HardReset),
        "{hard_reset:?}"
    );
    // Code 6 (Cease), subcode 2 (Administrative Shutdown), then its data.
    assert_eq!(hard_reset.data[..2], [6, 2], "{hard_reset:?}");
    assert_eq!(
        decode_shutdown_message(&hard_reset.data[2..]).as_deref(),
        Some(REASON)
    );
    assert!(session.closed_by_daemon().await);
    let status = daemon.exit_status(within_the_deadline()).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
}

/// And `retain` is the opposite: no Hard Reset, so a peer that exchanged the
/// "N" bit keeps the routes and the daemon's kernel routes stay for the restart.
#[tokio::test]
async fn retain_mode_sends_no_hard_reset_to_a_peer_that_exchanged_the_n_bit() {
    let peer = FakePeer::bind().await;
    let site = site(
        &peer,
        &format!("shutdown_mode = \"retain\"\nshutdown_message = \"{REASON}\""),
    );
    let mut daemon = site.start().await;
    let mut session = peer.accept_with(N_BIT).await;
    // Which NOTIFICATION is sent depends on the established session's
    // OPENs; the handshake can finish on the peer's side first.
    wait_until_established(&mut daemon).await;

    daemon.signal("TERM");

    assert_administrative_shutdown(&session.notification().await, REASON);
    assert!(session.closed_by_daemon().await);
    let status = daemon.exit_status(within_the_deadline()).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
    assert!(
        daemon.log_text().contains("Retained"),
        "{}",
        daemon.log_text()
    );
}

/// What [`retain_mode_sends_no_hard_reset_to_a_peer_that_exchanged_the_n_bit`]
/// shows for a peer with "N", for one without: Graceful Restart negotiated
/// (the test peer always advertises it; the daemon lists both families with
/// `graceful_restart_time = 120`), so the connection ends with nothing before
/// it, and the process still exits 0 (nothing was owed).
#[tokio::test]
async fn retain_mode_closes_without_a_notification_to_a_graceful_restart_peer_without_n() {
    let peer = FakePeer::bind().await;
    let site = site(
        &peer,
        &format!("shutdown_mode = \"retain\"\nshutdown_message = \"{REASON}\""),
    );
    let mut daemon = site.start().await;
    let mut session = peer.accept_with(0).await;
    // Which NOTIFICATION is sent depends on the established session's
    // OPENs; the handshake can finish on the peer's side first.
    wait_until_established(&mut daemon).await;
    assert_eq!(session.restart_flags() & N_BIT, N_BIT, "the daemon sets N");

    daemon.signal("TERM");

    let sent = session.messages_until_closed().await;
    assert!(
        sent.iter()
            .all(|m| !matches!(m, BgpMessage::Notification(_))),
        "a NOTIFICATION was sent: {sent:?}"
    );
    let status = daemon.exit_status(within_the_deadline()).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
    let log = daemon.log_text();
    assert!(log.contains("closing without a NOTIFICATION"), "{log}");
}

/// A peer without Graceful Restart keeps nothing whatever the daemon does, so
/// `retain` tells it, as RFC 4486 §4 asks.
#[tokio::test]
async fn retain_mode_sends_the_cease_to_a_peer_without_graceful_restart() {
    let peer = FakePeer::bind().await;
    let site = site(
        &peer,
        &format!("shutdown_mode = \"retain\"\nshutdown_message = \"{REASON}\""),
    );
    let mut daemon = site.start().await;
    let mut session = peer.accept_without_graceful_restart().await;

    daemon.signal("TERM");

    assert_administrative_shutdown(&session.notification().await, REASON);
    assert!(session.closed_by_daemon().await);
    let status = daemon.exit_status(within_the_deadline()).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
}

/// With `graceful_restart_time = 0` the daemon's capability lists no family, so
/// the peer has nothing to retain (RFC 4724 §4.2: "for all the address families
/// that were previously received in the Graceful Restart Capability"): the
/// Cease is sent.
#[tokio::test]
async fn retain_mode_sends_the_cease_when_the_daemon_lists_no_family() {
    let peer = FakePeer::bind().await;
    let mut site = site(
        &peer,
        &format!("shutdown_mode = \"retain\"\nshutdown_message = \"{REASON}\""),
    );
    site.graceful_restart_time = 0;
    let mut daemon = site.start().await;
    let mut session = peer.accept_with(0).await;

    daemon.signal("TERM");

    assert_administrative_shutdown(&session.notification().await, REASON);
    assert!(session.closed_by_daemon().await);
    let status = daemon.exit_status(within_the_deadline()).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
}

// ── Whether the peer read the Cease (ADR-075, amending ADR-058) ──────────────
//
// After writing its NOTIFICATION and ending its side, the daemon reads each
// connection until the peer ends its own, until a grace (250 ms) before
// `shutdown_deadline`. A Graceful Restart peer without "N" (an IOS-XR peer,
// for one) that sees a reset in place of the Cease keeps our routes as stale
// (RFC 4724 §4.2), so a withdraw stop whose peer had not ended its side by
// then exits with its own status, 3.

/// The deadline for these tests: short, so that waiting it out is cheap, and
/// with the sessions' half (1 s) well below the drains' share (1.75 s).
const DRAIN_DEADLINE: u16 = 2;

fn drain_site(peer: &FakePeer, daemon: &str) -> Site {
    let mut site = Site::new(peer.table("import_default = \"accept\""));
    site.daemon_lines = format!("shutdown_deadline = {DRAIN_DEADLINE}\n{daemon}\n");
    site
}

fn drain_wait() -> Duration {
    Duration::from_secs(u64::from(DRAIN_DEADLINE) + 3)
}

/// A Graceful Restart peer without "N" reads the Cease and then neither reads
/// nor ends its side, as a router busy reading a large table might. The
/// daemon holds the connection open past the sessions' half of the deadline
/// (control for the bound: the exit is not before the drains' share), says
/// so in the log, and exits 3.
#[tokio::test]
async fn withdraw_stop_exits_3_when_a_peer_has_not_ended_its_side_by_the_deadline() {
    let peer = FakePeer::bind().await;
    let site = drain_site(&peer, "");
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;

    let signalled = std::time::Instant::now();
    daemon.signal("TERM");
    let cease = session.notification().await;
    assert_eq!(
        cease.error,
        NotificationError::Cease(CeaseError::AdministrativeShutdown),
        "{cease:?}"
    );

    let status = daemon.exit_status(drain_wait()).await;
    let stopped_after = signalled.elapsed();
    let log = daemon.log_text();
    assert_eq!(status.code(), Some(3), "{log}");
    // The drains' share: the deadline less the 250 ms grace. The process
    // cannot exit before it, whatever the harness's polling adds after.
    assert!(
        stopped_after >= Duration::from_millis(u64::from(DRAIN_DEADLINE) * 1000 - 250),
        "exited after {stopped_after:?}, before the drains' share of the deadline:\n{log}"
    );
    assert!(
        log.contains(
            "close drain expired, NOTIFICATION delivery not confirmed: the peer did not end \
             the connection"
        ),
        "{log}"
    );
    assert!(
        log.contains("ironbgpd stopped, but NOTIFICATION delivery not confirmed"),
        "{log}"
    );
    drop(session);
}

/// The control: the same peer reads the Cease and the end of our side, says
/// one more thing (a KEEPALIVE, as its timer may have it do), then ends its
/// side. The daemon reads the KEEPALIVE, closes once the peer has ended, and
/// exits 0 without waiting out the deadline.
#[tokio::test]
async fn withdraw_stop_exits_0_when_the_peer_speaks_during_the_drain_then_ends_its_side() {
    let peer = FakePeer::bind().await;
    let site = drain_site(&peer, "");
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;

    daemon.signal("TERM");
    let cease = session.notification().await;
    assert_eq!(
        cease.error,
        NotificationError::Cease(CeaseError::AdministrativeShutdown),
        "{cease:?}"
    );
    let end = tokio::time::timeout(drain_wait(), session.reader.next())
        .await
        .expect("the daemon did not end its side");
    assert!(end.is_none(), "{end:?}");
    session.writer.send(BgpMessage::Keepalive).await.unwrap();
    session.writer.close().await.unwrap();

    let status = daemon.exit_status(drain_wait()).await;
    let log = daemon.log_text();
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(!log.contains("close drain expired"), "{log}");
    let stream: &tokio::net::TcpStream = session.writer.get_ref().as_ref();
    assert!(
        stream.take_error().unwrap().is_none(),
        "the peer saw a reset"
    );
}

/// `retain` is not affected: a peer without Graceful Restart that does not
/// end its side is still logged, but the stop exits 0, since the peer drops
/// our routes whether it reads the Cease or sees a reset.
#[tokio::test]
async fn retain_stop_exits_0_when_a_peer_has_not_ended_its_side() {
    let peer = FakePeer::bind().await;
    let site = drain_site(&peer, "shutdown_mode = \"retain\"");
    let mut daemon = site.start().await;
    let mut session = peer.accept_without_graceful_restart().await;

    daemon.signal("TERM");
    session.notification().await;

    let status = daemon.exit_status(drain_wait()).await;
    let log = daemon.log_text();
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(log.contains("close drain expired"), "{log}");
    drop(session);
}

async fn received(daemon: &mut Daemon) -> u32 {
    daemon.client.list_peers().await.unwrap()[0].prefixes_received
}

async fn wait_for_routes(daemon: &mut Daemon, routes: u32) {
    let deadline = std::time::Instant::now() + TIMEOUT;
    while received(daemon).await != routes {
        assert!(std::time::Instant::now() < deadline, "routes never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The daemon has taken the session as Established. The peer's handshake
/// ends when it reads the daemon's KEEPALIVE, which the daemon sends in
/// OpenConfirm, before it has read the peer's: a stop in that window has no
/// established session to choose the NOTIFICATION from (RFC 8538 §3.1 needs
/// "N" to have been exchanged on one), and sends the plain Cease.
async fn wait_until_established(daemon: &mut Daemon) {
    let deadline = std::time::Instant::now() + TIMEOUT;
    while daemon.client.list_peers().await.unwrap()[0].session_state != SessionState::Established {
        assert!(
            std::time::Instant::now() < deadline,
            "session never established"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_until_down(daemon: &mut Daemon) {
    let deadline = std::time::Instant::now() + TIMEOUT;
    while daemon.client.list_peers().await.unwrap()[0].session_state == SessionState::Established {
        assert!(std::time::Instant::now() < deadline, "session never ended");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
