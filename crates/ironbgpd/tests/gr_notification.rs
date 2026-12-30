//! Issue #360: RFC 8538 §4's non-Hard-Reset NOTIFICATION path, through the
//! real `ironbgpd` binary, against a scripted peer on loopback. The daemon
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
//! `ironbgpd_bgp_sessions_terminated_total{reason}`: `notification` for a
//! session a received NOTIFICATION ended, `unclean` for a TCP termination.
//! RFC 4724 §4.2 keeps the routes on a TCP termination too, so retention alone
//! cannot tell that the NOTIFICATION branch was taken; the counter can
//! (`a_tcp_termination_is_counted_unclean_and_also_retains`).
//!
//! The daemon's management API has no stale flag, so retention is observed as
//! the route staying in its Loc-RIB.
//!
//! When the route left is judged from the daemon's own record: the time of the
//! log line that says the restart window expired, with how many routes the
//! Loc-RIB held then, or of the one that says the session ended and its routes
//! were withdrawn. The Loc-RIB is also read over the management API, and a read
//! can contradict the record and fail the test, but no verdict needs a read at
//! a particular moment: on a loaded machine the reader may get no CPU then
//! (#630). The `with_the_reader_held_off` tests hold it off on purpose.

mod common;

use std::time::{Duration, Instant};

use common::*;
use ironbgp_client::{DaemonClient as _, types::SessionState};
use ironbgp_session::message::{CeaseError, NotificationError, NotificationMessage};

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
/// A removal earlier than the Restart Time by less than this is not caught.
/// The daemon starts the time after the peer began to send its NOTIFICATION,
/// so by one clock it never removes the route early at all. This allows for
/// the wall clock of the log being adjusted against the test's monotonic one.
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

/// `ironbgpd_bgp_sessions_terminated_total` for the peer and `reason`; 0
/// before the first.
async fn terminations(daemon: &Daemon, reason: &str) -> u64 {
    let text = scrape(LOOPBACK, daemon.metrics_port)
        .await
        .expect("the metrics endpoint answers");
    let peer = format!("peer=\"{LOOPBACK}\"");
    let reason = format!("reason=\"{reason}\"");
    text.lines()
        .filter(|line| line.starts_with("ironbgpd_bgp_sessions_terminated_total{"))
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
/// recorded times, never from when the judging runs: a read delayed past the
/// deadline that finds the route gone does not show when it went.
#[derive(Debug, PartialEq, Eq)]
enum ByDeadline {
    /// Known to be gone by the deadline.
    Shown,
    /// Present in a read that started at or after the deadline.
    Late,
    /// The observations straddle the deadline: the last read that found the
    /// route started before it, and the first sign that it was gone came after.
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

/// Reads the Loc-RIB until [`PREFIX`] is gone. Fails if a read that started at
/// or after `until` still finds it.
async fn removal(daemon: &mut Daemon, until: Instant) -> Removal {
    let mut last_present = None;
    loop {
        let start = Instant::now();
        if !holds(daemon).await {
            return Removal {
                last_present,
                first_absent: Instant::now(),
            };
        }
        last_present = Some(start);
        assert_ne!(
            judge(last_present, None, until),
            ByDeadline::Late,
            "the route was still in the Loc-RIB {:?} after the deadline under test:\n{}",
            start - until,
            daemon.log_text()
        );
        tokio::time::sleep(POLL).await;
    }
}

/// The one line of the daemon's log about the peer that contains `message`,
/// waited for: the log is written by a thread of its own, after the event.
async fn logged(daemon: &Daemon, message: &str) -> String {
    let peer = format!("peer={LOOPBACK} ");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let log = daemon.log_text();
        // Whole lines only: the last one may still be being written.
        let whole = log.rfind('\n').map_or("", |end| &log[..end]);
        let lines: Vec<&str> = whole
            .lines()
            .filter(|l| l.contains(message) && l.contains(&peer))
            .collect();
        match lines[..] {
            [line] => return line.to_owned(),
            [] => {}
            _ => panic!("{message:?} was logged more than once:\n{log}"),
        }
        assert!(
            Instant::now() < deadline,
            "{message:?} was never logged:\n{log}"
        );
        tokio::time::sleep(POLL).await;
    }
}

/// The value of `name=` in a log line.
fn field<'a>(line: &'a str, name: &str) -> &'a str {
    line.split_whitespace()
        .find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("no {name}= in {line:?}"))
        .trim_matches('"')
}

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The time of day (UTC) at the start of a log line, `2026-12-23T15:38:39.5Z`.
fn time_of_day(line: &str) -> Duration {
    let time = line
        .split_whitespace()
        .next()
        .and_then(|stamp| stamp.split_once('T'))
        .and_then(|(_, time)| time.strip_suffix('Z'))
        .unwrap_or_else(|| panic!("no timestamp at the start of {line:?}"));
    let parts: Vec<f64> = time.split(':').map(|n| n.parse().unwrap()).collect();
    let [hours, minutes, seconds] = parts[..] else {
        panic!("no time of day in {line:?}");
    };
    Duration::from_secs_f64((hours * 60.0 + minutes) * 60.0 + seconds)
}

/// When a line logged less than a day ago was written, on the test's clock.
fn written_at(line: &str) -> Instant {
    let now = Instant::now();
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let today = Duration::from_nanos((wall.as_nanos() % DAY.as_nanos()).try_into().unwrap());
    let logged = time_of_day(line);
    // Midnight may have passed since.
    let age = today
        .checked_sub(logged)
        .or_else(|| (today + DAY).checked_sub(logged))
        .expect("a time of day is less than a day");
    now.checked_sub(age).expect("logged since this host booted")
}

#[test]
fn a_log_lines_time_of_day_is_read() {
    let line = "2026-12-23T15:38:39.511449Z  WARN ironbgpd: x peer=127.0.0.1 routes=\"stale\"";
    let at = time_of_day(line);
    let expected = Duration::from_micros(((15 * 60 + 38) * 60 + 39) * 1_000_000 + 511_449);
    assert!(at.abs_diff(expected) < Duration::from_micros(1), "{at:?}");
    assert_eq!(field(line, "routes"), "stale");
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

/// The daemon's record of the restart window's end.
#[derive(Debug, Clone, Copy)]
struct Expiry {
    /// When it began to remove the peer's routes.
    at: Instant,
    /// How many of them the Loc-RIB held at that moment.
    held: u64,
}

async fn expiry(daemon: &Daemon) -> Expiry {
    let line = logged(daemon, "GR restart window expired").await;
    Expiry {
        at: written_at(&line),
        held: field(&line, "routes_ipv4").parse().unwrap(),
    }
}

/// Whether the route was kept until `lower` and gone by `until`: the daemon
/// still held it when it ended the window, and did that between the two. A
/// read that finished before `lower` without the route contradicts the record.
/// One that ended later shows nothing, however late it was.
fn kept_between(
    first_absent: Instant,
    expiry: Expiry,
    lower: Instant,
    until: Instant,
) -> Result<(), &'static str> {
    if first_absent < lower {
        Err("a read found the route gone before the Restart Time")
    } else if expiry.held != 1 {
        Err("the route had already left the Loc-RIB when the restart window expired")
    } else if expiry.at < lower {
        Err("the restart window expired before the Restart Time")
    } else if expiry.at > until {
        Err("the restart window expired too long after the Restart Time")
    } else {
        Ok(())
    }
}

/// The verdict on synthetic observations. Only the daemon's record, and a read
/// that ended too early, decide it.
#[test]
fn retention_is_judged_from_the_daemons_record() {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let (lower, until) = (at(4750), at(8000));
    let judge = |absent, expired, held| {
        let expiry = Expiry {
            at: at(expired),
            held,
        };
        kept_between(at(absent), expiry, lower, until).is_ok()
    };
    assert!(judge(5020, 5000, 1));
    // The reader got no CPU until long after (#630).
    assert!(judge(12_000, 5000, 1));
    // The window ended early, whether or not a read saw it.
    assert!(!judge(4020, 4000, 1));
    assert!(!judge(5100, 4000, 1));
    // Or late.
    assert!(!judge(12_000, 11_000, 1));
    // The route went before the window did, whether or not a read saw it.
    assert!(!judge(3000, 5000, 0));
    assert!(!judge(5100, 5000, 0));
    // The record is contradicted.
    assert!(!judge(3000, 5000, 1));
}

/// Whether the Loc-RIB is read all along, or only once the Restart Time is
/// well past, as when the machine gives this process no CPU until then.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reader {
    Running,
    HeldOff,
}

impl Reader {
    async fn wait(self, ended: Instant) {
        if self == Self::HeldOff {
            let resume = ended + restart_time() + Duration::from_secs(1);
            tokio::time::sleep_until(resume.into()).await;
        }
    }
}

/// RFC 8538 §4 with RFC 4724 §4.2: a Graceful Cease from a peer that
/// exchanged "N" keeps its route, stale, until the Restart Time it advertised,
/// and then removes it. The peer does not reconnect.
#[tokio::test]
async fn a_graceful_cease_retains_the_route_until_the_restart_time() {
    graceful_cease(Reader::Running).await;
}

/// #630: the same verdict when nothing is read during the window.
#[tokio::test]
async fn a_graceful_cease_is_judged_with_the_reader_held_off() {
    graceful_cease(Reader::HeldOff).await;
}

async fn graceful_cease(reader: Reader) {
    // Our OPEN and the peer's both carry N.
    let (mut daemon, mut session, _peer, _site) = established(N_BIT).await;

    // Subcode 6, Other Configuration Change: "Graceful Cease" in RFC 8538
    // §5.1's table.
    let ending = Instant::now();
    session
        .notify_and_close(cease(CeaseError::OtherConfigurationChange))
        .await;
    let (reason, counted) = classified(&daemon).await;
    assert_eq!(
        reason,
        "notification",
        "a received NOTIFICATION was not what ended the session:\n{}",
        daemon.log_text()
    );
    assert_kept_until_the_restart_time(&mut daemon, ending, counted, reader).await;
}

/// The route stayed until the Restart Time and then went. The daemon took the
/// session's end, from which the Restart Time runs, after `ending` (just
/// before the peer began to end it) and before `counted`.
async fn assert_kept_until_the_restart_time(
    daemon: &mut Daemon,
    ending: Instant,
    counted: Instant,
    reader: Reader,
) {
    let lower = ending + restart_time().saturating_sub(RESOLUTION);
    let until = counted + restart_time() + SLACK;
    reader.wait(ending).await;
    let removed = removal(daemon, until).await;
    let expiry = expiry(daemon).await;
    let observed = format!(
        "after the peer began to end the session: counted by {:?}; route last seen at {:?}, \
         first missed by {:?}; window expired at {:?} with {} route(s) held; Restart Time \
         {RESTART_TIME} s",
        counted - ending,
        removed.last_present.map(|t| t - ending),
        removed.first_absent - ending,
        expiry.at.saturating_duration_since(ending),
        expiry.held,
    );
    eprintln!("{observed}");
    if let Err(why) = kept_between(removed.first_absent, expiry, lower, until) {
        panic!("{why}: {observed}\n{}", daemon.log_text());
    }
}

/// RFC 4724 §4: without "N" from the peer the daemon is not "such a BGP
/// speaker" of RFC 8538 §4 for this session, so the same Cease ends it by the
/// normal procedures: the route goes at once, not at the Restart Time.
#[tokio::test]
async fn the_same_cease_without_the_peers_n_bit_flushes_at_once() {
    cease_without_n(Reader::Running).await;
}

/// #630: the same verdict when nothing is read before the Restart Time.
#[tokio::test]
async fn a_flush_is_judged_with_the_reader_held_off() {
    cease_without_n(Reader::HeldOff).await;
}

async fn cease_without_n(reader: Reader) {
    let (mut daemon, mut session, _peer, _site) = established(0).await;

    let (notified, _) = session
        .notify_and_close(cease(CeaseError::OtherConfigurationChange))
        .await;
    let (reason, _) = classified(&daemon).await;
    assert_eq!(reason, "notification", "{}", daemon.log_text());

    assert_flushed_at_once(&mut daemon, notified, reader).await;
}

/// The route left the Loc-RIB before the Restart Time could have removed it:
/// no Graceful Restart window was opened. The Restart Time runs from after the
/// daemon has received the NOTIFICATION, so a route that was retained is still
/// there a Restart Time after the daemon says it received it, and this fails
/// on one. (Not after the peer sent it: a daemon short of CPU can take seconds
/// to read it.) That it was gone is shown by a read, or by the daemon's line
/// that the session ended with its routes withdrawn, which it writes once they
/// are.
async fn assert_flushed_at_once(daemon: &mut Daemon, notified: Instant, reader: Reader) {
    let received = written_at(&logged(daemon, "NOTIFICATION received").await);
    let until = received + restart_time();
    reader.wait(received).await;
    let removed = removal(daemon, until).await;
    let down = logged(daemon, "session down").await;
    assert_eq!(field(&down, "routes"), "withdrawn", "{down}");
    let gone = removed.first_absent.min(written_at(&down));
    eprintln!(
        "after the NOTIFICATION was sent: received at {:?}; route gone by {:?}, first missed by \
         {:?}",
        received.saturating_duration_since(notified),
        gone.saturating_duration_since(notified),
        removed.first_absent - notified
    );
    assert_eq!(
        judge(removed.last_present, Some(gone), until),
        ByDeadline::Shown,
        "the route was not shown gone before the Restart Time: {removed:?}\n{}",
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

    assert_flushed_at_once(&mut daemon, notified, Reader::Running).await;
}

/// The classification control. RFC 4724 §4.2: a TCP termination with no
/// NOTIFICATION also retains the route until the Restart Time, so retention
/// alone cannot show which branch was taken. The counter does: `unclean`
/// here, `notification` in
/// [`a_graceful_cease_retains_the_route_until_the_restart_time`].
#[tokio::test]
async fn a_tcp_termination_is_counted_unclean_and_also_retains() {
    let (mut daemon, mut session, _peer, _site) = established(N_BIT).await;

    let ending = Instant::now();
    session.close_without_notification().await;
    let (reason, counted) = classified(&daemon).await;
    assert_eq!(reason, "unclean", "{}", daemon.log_text());

    assert_kept_until_the_restart_time(&mut daemon, ending, counted, Reader::Running).await;
}
