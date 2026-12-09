//! Issue #360: RFC 8538 §4's non-Hard-Reset NOTIFICATION path, through the
//! real `pathvectord` binary, against a scripted peer on loopback. The daemon
//! is the Receiving Speaker; the peer ends the session.
//!
//! The clauses, read from rfc-editor.org on 2026-12-09:
//!
//! - RFC 8538 §4: "When such a BGP speaker has received the "N" bit from its
//!   peer, and receives from that peer a BGP NOTIFICATION message other than a
//!   Hard Reset, it MUST follow the rules for the Receiving Speaker mentioned
//!   in Section 4.1." "Such a BGP speaker" is one that advertises the bit:
//!   "A BGP speaker that is willing to receive and send BGP NOTIFICATION
//!   messages according to the procedures of this document MUST advertise the
//!   "N" bit". §3: "When the "N" bit has been exchanged by two peers,
//!   NOTIFICATION messages other than Hard Reset messages are referred to as
//!   "Graceful"".
//! - RFC 4724 §4.2, those rules: the Receiving Speaker "MUST retain the routes
//!   received from the peer" and "MUST mark them as stale"; "If the session
//!   does not get re-established within the "Restart Time" that the peer
//!   advertised previously, the Receiving Speaker MUST delete all the stale
//!   routes from the peer that it is retaining." RFC 8538 §4.1 adds the stale
//!   timer, set here well past the Restart Time so that the Restart Time
//!   alone decides when the route goes.
//! - RFC 4724 §4, without the bit: "the normal BGP procedures MUST be
//!   followed when the TCP session terminates due to the sending or receiving
//!   of a BGP NOTIFICATION message": the routes are deleted (RFC 4271 §8.2.2).
//! - RFC 8538 §3.2: "Whenever a BGP speaker receives a Hard Reset, the speaker
//!   MUST terminate the BGP session following the standard procedures in
//!   [RFC4271]": deleted, with or without the bit.
//!
//! What a test sees of the classification is
//! `pathvectord_bgp_sessions_terminated_total{reason}`: `notification` for a
//! session a received NOTIFICATION ended, `unclean` for a TCP termination.
//! RFC 4724 §4.2 keeps the routes on a TCP termination too, so retention alone
//! cannot tell that the NOTIFICATION branch was taken; the counter can
//! (`a_tcp_termination_is_counted_unclean_and_also_retains`).
//!
//! The daemon's management API has no stale flag, so retention is observed as
//! the route staying in its Loc-RIB.

mod common;

use std::time::{Duration, Instant};

use common::*;
use pathvector_client::{DaemonClient as _, types::SessionState};
use pathvector_session::message::{CeaseError, NotificationError, NotificationMessage};

/// RFC 8538 §2: the Restart Flags' "N" bit.
const N_BIT: u8 = 0b0100;
/// The Restart Time the peer advertises (RFC 4724 §3): the deadline under
/// test. Long enough to tell a flush at once from a removal at the deadline
/// on a busy machine, short enough for a test.
const RESTART_TIME: u16 = 5;
/// RFC 8538 §4.1's stale timer for the peer, far past [`RESTART_TIME`].
const STALE_ROUTE_TIME: u16 = 60;
/// How late after the deadline the removal may be seen: the daemon's timer,
/// the event loop and a poll of the management API, on a loaded runner.
const SLACK: Duration = Duration::from_secs(3);
/// How often the Loc-RIB is read.
const POLL: Duration = Duration::from_millis(20);
/// How close to the Restart Time a read must find the route still present.
/// A removal earlier than the Restart Time by less than this is not caught.
/// The daemon starts the time when it takes the session's end, after the peer
/// sent its NOTIFICATION, so a retained route is still there throughout the
/// last `RESOLUTION` before `notified + RESTART_TIME`. A read has to start in
/// that window, and at one read every [`POLL`] many do; a reader held off for
/// all of it fails the check rather than passing it.
const RESOLUTION: Duration = Duration::from_millis(250);
const PREFIX: &str = "198.51.100.0/24";

fn restart_time() -> Duration {
    Duration::from_secs(u64::from(RESTART_TIME))
}

fn site(peer: &FakePeer) -> Site {
    let mut site = Site::new(peer.table(&format!(
        "import_default = \"accept\"\nstale_route_time = {STALE_ROUTE_TIME}"
    )));
    site.choose_metrics_port = true;
    site
}

/// A Cease with `subcode` and no data.
fn cease(subcode: CeaseError) -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    }
}

/// RFC 8538 §3.1: a Hard Reset carries the NOTIFICATION it replaces in its
/// data, "ErrCode", "Subcode", then that one's data: here Cease (6, RFC 4271
/// §4.5) / Other Configuration Change (6, RFC 4486 §4), with none.
fn hard_reset_of_other_configuration_change() -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(CeaseError::HardReset),
        data: vec![6, 6],
    }
}

/// A daemon with one Established session to a peer that advertised
/// `restart_flags` and [`RESTART_TIME`], holding the peer's [`PREFIX`].
async fn established(restart_flags: u8) -> (Daemon, Session, FakePeer, Site) {
    let peer = FakePeer::bind().await;
    let site = site(&peer);
    let mut daemon = site.start().await;
    let mut session = peer.accept_graceful(restart_flags, RESTART_TIME).await;
    // RFC 8538 §4 turns on what both OPENs carried: read the daemon's from the
    // wire, not from its configuration.
    assert_eq!(
        session.restart_flags() & N_BIT,
        N_BIT,
        "the daemon's OPEN does not set the \"N\" bit: {:?}",
        session.daemon_open
    );
    wait_until_established(&mut daemon).await;
    session.announce(PREFIX).await;
    let deadline = Instant::now() + TIMEOUT;
    while !holds(&mut daemon).await {
        assert!(
            Instant::now() < deadline,
            "the peer's route never reached the Loc-RIB:\n{}",
            daemon.log_text()
        );
        tokio::time::sleep(POLL).await;
    }
    (daemon, session, peer, site)
}

async fn wait_until_established(daemon: &mut Daemon) {
    let deadline = Instant::now() + TIMEOUT;
    while daemon.client.list_peers().await.unwrap()[0].session_state != SessionState::Established {
        assert!(Instant::now() < deadline, "session never established");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Whether the daemon's Loc-RIB holds [`PREFIX`] from the peer.
async fn holds(daemon: &mut Daemon) -> bool {
    daemon
        .client
        .list_routes(Some(LOOPBACK))
        .await
        .unwrap()
        .iter()
        .any(|route| route.prefix == *PREFIX)
}

/// `pathvectord_bgp_sessions_terminated_total` for the peer and `reason`; 0
/// before the first.
async fn terminations(daemon: &Daemon, reason: &str) -> u64 {
    let text = scrape(LOOPBACK, daemon.metrics_port)
        .await
        .expect("the metrics endpoint answers");
    let peer = format!("peer=\"{LOOPBACK}\"");
    let reason = format!("reason=\"{reason}\"");
    text.lines()
        .filter(|line| line.starts_with("pathvectord_bgp_sessions_terminated_total{"))
        .filter(|line| line.contains(&peer) && line.contains(&reason))
        .map(|line| {
            line.rsplit(' ')
                .next()
                .unwrap()
                .parse::<u64>()
                .expect("a counter's value is a whole number")
        })
        .sum()
}

/// How the daemon classified the session's end, and when that was seen:
/// waits until it has counted it as either, so that a misclassification fails
/// on the classification rather than on a timeout.
async fn classified(daemon: &Daemon) -> (&'static str, Instant) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let notification = terminations(daemon, "notification").await;
        let unclean = terminations(daemon, "unclean").await;
        let seen = Instant::now();
        let counts = (notification, unclean);
        match counts {
            (1, 0) => return ("notification", seen),
            (0, 1) => return ("unclean", seen),
            (0, 0) => {}
            other => panic!(
                "terminations (notification, unclean) = {other:?}:\n{}",
                daemon.log_text()
            ),
        }
        assert!(
            Instant::now() < deadline,
            "the session's end was never counted:\n{}",
            daemon.log_text()
        );
        tokio::time::sleep(POLL).await;
    }
}

/// When the route was last seen and first missed: it left the Loc-RIB after
/// `last_present` (the start of the last read that found it) and before
/// `first_absent` (the end of the first read that did not).
#[derive(Debug)]
struct Removal {
    last_present: Option<Instant>,
    first_absent: Instant,
}

/// Whether recorded observations show a removal by a deadline. Judged from
/// the bracket the reads recorded, never from when the judging runs: a read
/// delayed past the deadline that finds the route gone does not show when it
/// went.
#[derive(Debug, PartialEq, Eq)]
enum ByDeadline {
    /// Gone before a read that ended by the deadline.
    Shown,
    /// Present in a read that started at or after the deadline.
    Late,
    /// The reads straddle the deadline: the last that found the route started
    /// before it, the first that did not ended after it.
    Unknown,
}

fn judge(
    last_present: Option<Instant>,
    first_absent: Option<Instant>,
    until: Instant,
) -> ByDeadline {
    if last_present.is_some_and(|t| t >= until) {
        ByDeadline::Late
    } else if first_absent.is_some_and(|t| t <= until) {
        ByDeadline::Shown
    } else {
        ByDeadline::Unknown
    }
}

/// Reads the Loc-RIB until [`PREFIX`] is gone, and requires the reads to show
/// that it went by `until` ([`judge`]). A late or unknown verdict fails.
async fn removal(daemon: &mut Daemon, until: Instant) -> Removal {
    let mut last_present = None;
    loop {
        let start = Instant::now();
        let present = holds(daemon).await;
        let end = Instant::now();
        let first_absent = (!present).then_some(end);
        if present {
            last_present = Some(start);
        }
        match judge(last_present, first_absent, until) {
            ByDeadline::Shown => {
                return Removal {
                    last_present,
                    first_absent: end,
                };
            }
            ByDeadline::Late => panic!(
                "the route was still in the Loc-RIB {:?} after the deadline under test:\n{}",
                start - until,
                daemon.log_text()
            ),
            ByDeadline::Unknown if !present => panic!(
                "inconclusive: the read that found the route gone ended {:?} after the deadline \
                 under test and the one before started before it, so when it went is not shown",
                end - until
            ),
            ByDeadline::Unknown => {}
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The verdict on synthetic observations, including a reader delayed across
/// the deadline (the case a check made only on the present branch passed).
#[test]
fn removal_is_judged_from_the_recorded_bracket() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let until = at(8);
    // Seen at 7, the next read delayed until 11, after a removal at 10.
    assert_eq!(judge(Some(at(7)), Some(at(11)), until), ByDeadline::Unknown);
    // Seen present by a read that started at the deadline or later.
    assert_eq!(judge(Some(at(8)), None, until), ByDeadline::Late);
    assert_eq!(judge(Some(at(9)), Some(at(10)), until), ByDeadline::Late);
    // Gone in a read that ended by the deadline.
    assert_eq!(judge(Some(at(7)), Some(at(8)), until), ByDeadline::Shown);
    assert_eq!(judge(None, Some(at(1)), until), ByDeadline::Shown);
    // Still being read, before the deadline.
    assert_eq!(judge(Some(at(7)), None, until), ByDeadline::Unknown);
}

/// The lower bound on synthetic observations: only a read that found the
/// route shows it was kept. A reader delayed across the bound sees it gone
/// late, which shows nothing about when it went.
#[test]
fn retention_is_shown_by_the_presence_side_of_the_bracket() {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let lower = at(4750);
    // Last seen at 3.9 s, removed at 4 s, the next read ending at 5.1 s.
    assert!(!shown_present_at(Some(at(3900)), lower));
    assert!(!shown_present_at(None, lower));
    assert!(shown_present_at(Some(at(4750)), lower));
    assert!(shown_present_at(Some(at(5000)), lower));
}

/// RFC 8538 §4 with RFC 4724 §4.2: a Graceful Cease from a peer that
/// exchanged "N" keeps its route, stale, until the Restart Time it advertised,
/// and then removes it. The peer does not reconnect.
#[tokio::test]
async fn a_graceful_cease_retains_the_route_until_the_restart_time() {
    // Our OPEN and the peer's both carry N.
    let (mut daemon, mut session, _peer, _site) = established(N_BIT).await;

    // Subcode 6, Other Configuration Change: "Graceful Cease" in RFC 8538
    // §5.1's table.
    let (notified, closed) = session
        .notify_and_close(cease(CeaseError::OtherConfigurationChange))
        .await;
    let (reason, counted) = classified(&daemon).await;
    assert_eq!(
        reason,
        "notification",
        "a received NOTIFICATION was not what ended the session:\n{}",
        daemon.log_text()
    );

    // The deadline is the Restart Time from when the daemon took the session's
    // end, which was after the NOTIFICATION was sent and before it was seen
    // counted.
    let removed = removal(&mut daemon, counted + restart_time() + SLACK).await;
    eprintln!(
        "NOTIFICATION sent at 0; daemon's close read at {:?}; counted by {:?}; \
         route last seen at {:?}, first missed by {:?}; Restart Time {RESTART_TIME} s",
        closed - notified,
        counted - notified,
        removed.last_present.map(|t| t - notified),
        removed.first_absent - notified,
    );
    // Retained until the Restart Time, counted from the NOTIFICATION (the
    // daemon took the session's end after it).
    assert_kept_until(&removed, notified, &daemon);
    // And removed by it (`removal` fails a removal not shown by `counted +
    // RESTART_TIME + SLACK`).
}

/// Whether a read that found the route present started at or after `lower`:
/// the presence side of the bracket. A read that found it gone, however late
/// it ended, does not show it was there until then.
fn shown_present_at(last_present: Option<Instant>, lower: Instant) -> bool {
    last_present.is_some_and(|t| t >= lower)
}

/// The route was still in the Loc-RIB at the Restart Time after `from`, less
/// [`RESOLUTION`]: shown by a read that found it, never by the end of a read
/// that did not.
fn assert_kept_until(removed: &Removal, from: Instant, daemon: &Daemon) {
    let lower = from + restart_time().saturating_sub(RESOLUTION);
    assert!(
        shown_present_at(removed.last_present, lower),
        "the route was not shown present {RESOLUTION:?} before the {RESTART_TIME} s Restart \
         Time: last seen {:?} after the session's end, first missed {:?} after it\n{}",
        removed.last_present.map(|t| t - from),
        removed.first_absent - from,
        daemon.log_text()
    );
}

/// RFC 4724 §4: without "N" from the peer the daemon is not "such a BGP
/// speaker" of RFC 8538 §4 for this session, so the same Cease ends it by the
/// normal procedures: the route goes at once, not at the Restart Time.
#[tokio::test]
async fn the_same_cease_without_the_peers_n_bit_flushes_at_once() {
    let (mut daemon, mut session, _peer, _site) = established(0).await;

    let (notified, _) = session
        .notify_and_close(cease(CeaseError::OtherConfigurationChange))
        .await;
    let (reason, _) = classified(&daemon).await;
    assert_eq!(reason, "notification", "{}", daemon.log_text());

    assert_flushed_at_once(&mut daemon, notified).await;
}

/// The route left the Loc-RIB before the Restart Time could have removed it:
/// no Graceful Restart window was opened. A route that was retained cannot be
/// removed before `notified + RESTART_TIME`, so this fails on one.
async fn assert_flushed_at_once(daemon: &mut Daemon, notified: Instant) {
    let removed = removal(daemon, notified + restart_time()).await;
    eprintln!(
        "route first missed {:?} after the NOTIFICATION",
        removed.first_absent - notified
    );
    assert!(
        removed.first_absent < notified + restart_time(),
        "the route was kept until the Restart Time: {removed:?}\n{}",
        daemon.log_text()
    );
}

/// RFC 8538 §3.2: a Hard Reset terminates the session by the RFC 4271
/// procedures even with "N" exchanged: the route goes at once.
#[tokio::test]
async fn a_hard_reset_flushes_at_once_with_the_n_bit() {
    let (mut daemon, mut session, _peer, _site) = established(N_BIT).await;

    let (notified, _) = session
        .notify_and_close(hard_reset_of_other_configuration_change())
        .await;
    let (reason, _) = classified(&daemon).await;
    assert_eq!(reason, "notification", "{}", daemon.log_text());

    assert_flushed_at_once(&mut daemon, notified).await;
}

/// The classification control. RFC 4724 §4.2: a TCP termination with no
/// NOTIFICATION also retains the route until the Restart Time, so retention
/// alone cannot show which branch was taken. The counter does: `unclean`
/// here, `notification` in
/// [`a_graceful_cease_retains_the_route_until_the_restart_time`].
#[tokio::test]
async fn a_tcp_termination_is_counted_unclean_and_also_retains() {
    let (mut daemon, mut session, _peer, _site) = established(N_BIT).await;

    let (closed, _) = session.close_without_notification().await;
    let (reason, counted) = classified(&daemon).await;
    assert_eq!(reason, "unclean", "{}", daemon.log_text());

    let removed = removal(&mut daemon, counted + restart_time() + SLACK).await;
    assert_kept_until(&removed, closed, &daemon);
}
