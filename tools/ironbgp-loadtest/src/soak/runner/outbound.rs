//! What a peer that stops reading is owed, and how its session may end.
//!
//! The contract these judge (#281 part 2, PR #379; `ironbgpd`'s
//! `daemon/outbound_queue.rs` and `pump.rs`):
//!
//! - a full outbound queue never ends a session: the work waits for room, and
//!   a prefix leaves the pending set only once its UPDATE is accepted, built
//!   from the Adj-RIB-Out at that moment;
//! - a peer that stops reading is closed only by the RFC 9687
//!   `SendHoldTimer`.
//!
//! RFC 9687, quoted where each rule is applied:
//!
//! - §4.3: "Each time the local system sends a BGP message, it restarts the
//!   `SendHoldTimer`", and on `SendHoldTimer_Expires` the local system
//!   "(optionally) sends a NOTIFICATION message with the BGP Error Code \"Send
//!   Hold Timer Expired\"", "logs an error message", and "drops the TCP
//!   connection".
//! - §5: "a NOTIFICATION message with the \"Send Hold Timer Expired\" Error
//!   Code MAY be sent and the BGP connection MUST be closed. Additionally, an
//!   error MUST be logged in the local system, indicating the \"Send Hold Timer
//!   Expired\" Error Code."
//! - §6: "The default value of `SendHoldTime` for a BGP connection SHOULD be
//!   the greater of: 8 minutes or 2 times the negotiated `HoldTime`", and "The
//!   subcode for NOTIFICATION message \"Send Hold Timer Expired\" is set to 0".
//! - §7: "BGP speakers SHOULD provide this reason (\"Send Hold Timer
//!   Expired\") as part of their operational state".
//! - §9: the Error Code is 8.

use std::{
    fmt::Write as _,
    time::{Duration, Instant},
};

use crate::promtext::Snapshot;

use super::super::{checks::HookOutcome, topology::HOLD};

/// RFC 9687 §9: "Send Hold Timer Expired" is Error Code 8; §6: its subcode is 0.
pub(super) const SEND_HOLD_NOTIFICATION: (u8, u8) = (8, 0);

/// Cease / Out of Resources (RFC 4271 §6.7, subcode 8 in RFC 4486 §4): how a
/// full queue reset the peer before PR #379.
pub(super) const OUT_OF_RESOURCES: (u8, u8) = (6, 8);

/// The text RFC 9687 §5 requires the error logged with names.
pub(super) const SEND_HOLD_LOGGED: &str = "Send Hold Timer Expired";

/// Allows for the once-a-second polling and a loaded host, after
/// [`send_hold_bound`].
pub(super) const SEND_HOLD_MARGIN: Duration = Duration::from_secs(30);

/// How long after the session ends, by a NOTIFICATION or otherwise, the
/// peer may see its TCP connection end (RFC 9687 §5: it MUST be closed),
/// measured between recorded event times: the first sign of the end (the
/// daemon no longer reporting it Established, or the NOTIFICATION read) and
/// the end-of-file or reset on the peer's socket. RFC 9687 gives no time;
/// closing follows the NOTIFICATION at once in the state machine (RFC 4271
/// §8.2.2), so this only absorbs a loaded host and the once-a-second polling.
pub(super) const CLOSE_AFTER_END: Duration = Duration::from_secs(10);

/// Awaits `poll` and stamps what it observed once, after it returned: the
/// instant `clock` gives then, and the same instant measured from `stopped`.
/// One observation, one clock reading, so a deadline fixed from the instant
/// and a verdict judged from the duration cannot disagree however long the
/// poll took.
pub(super) async fn observe<T>(
    clock: impl Fn() -> Instant,
    stopped: Instant,
    poll: impl Future<Output = T>,
) -> (T, Instant, Duration) {
    let value = poll.await;
    let at = clock();
    (value, at, at.saturating_duration_since(stopped))
}

/// How long after a peer took its last message the daemon may close it. It
/// looks for acknowledgements every eighth of the `SendHoldTime`, and so may
/// restart the timer that much late: "between `SendHoldTime` and
/// `SendHoldTime × 9/8` after the last one it took" (ADR-067). RFC 9687 has
/// the connection closed when the timer expires, and leaves its precision
/// open.
fn send_hold_bound() -> Duration {
    send_hold_time() * 9 / 8
}

/// How long after a peer stopped reading the harness watches its session, as
/// a function of when its queue was first seen backed up: the
/// [`send_hold_bound`] and the margin after that. A queue never seen backed up
/// gets the bound it would have had if it backed up at once, so the watch
/// always ends.
#[must_use]
pub(super) fn watch_until(backed_up: Option<Duration>) -> Duration {
    backed_up.unwrap_or(Duration::ZERO) + send_hold_bound() + SEND_HOLD_MARGIN
}

/// RFC 9687 §6: "the greater of: 8 minutes or 2 times the negotiated
/// `HoldTime`". Every peer offers [`HOLD`] and so does the daemon's
/// configuration, so that is the negotiated `HoldTime`. `ironbgpd` has no
/// setting for it, so the default is what it must use.
#[must_use]
pub(super) fn send_hold_time() -> Duration {
    Duration::from_secs(8 * 60).max(Duration::from_secs(2 * u64::from(HOLD)))
}

/// How much earlier than one `SendHoldTime` after the harness stopped reading
/// the session may legitimately end: the daemon's last message may have gone
/// out up to one KEEPALIVE interval (a third of the `HoldTime`, RFC 4271 §10)
/// before, plus a second for the polling.
#[must_use]
pub(super) fn early_slack() -> Duration {
    Duration::from_secs(u64::from(HOLD / 3) + 1)
}

/// What `ironbgpd`'s metrics say about one peer's outbound work (#379).
/// Counters it has not created yet read as 0.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Outbound {
    /// `ironbgpd_bgp_outbound_queue_full_total`: times work was left
    /// waiting for room.
    pub queue_full: f64,
    /// `ironbgpd_bgp_outbound_pending_prefixes`, both families.
    pub pending: f64,
    /// `ironbgpd_bgp_outbound_oldest_pending_seconds`, the older family.
    pub oldest_pending_secs: f64,
    /// `ironbgpd_bgp_sessions_terminated_total{reason="send_hold_timer_expired"}`.
    pub send_hold_expired: f64,
    /// `ironbgpd_bgp_initial_export_seconds` samples, both families: one per
    /// End-of-RIB sent.
    pub initial_exports: f64,
}

impl Outbound {
    #[must_use]
    pub(super) fn of(snap: &Snapshot, peer: &str) -> Self {
        let value = |name: &str, extra: &[(&str, &str)]| {
            let mut labels = vec![("peer", peer)];
            labels.extend_from_slice(extra);
            snap.value(name, &labels).unwrap_or(0.0)
        };
        let families = ["ipv4", "ipv6"];
        Self {
            queue_full: value("ironbgpd_bgp_outbound_queue_full_total", &[]),
            pending: families
                .iter()
                .map(|afi| value("ironbgpd_bgp_outbound_pending_prefixes", &[("afi", afi)]))
                .sum(),
            oldest_pending_secs: families
                .iter()
                .map(|afi| {
                    value(
                        "ironbgpd_bgp_outbound_oldest_pending_seconds",
                        &[("afi", afi)],
                    )
                })
                .fold(0.0, f64::max),
            send_hold_expired: value(
                "ironbgpd_bgp_sessions_terminated_total",
                &[("reason", "send_hold_timer_expired")],
            ),
            initial_exports: snap
                .histograms("ironbgpd_bgp_initial_export_seconds")
                .iter()
                .filter(|h| h.labels.get("peer").is_some_and(|p| p == peer))
                .map(|h| h.count)
                .sum(),
        }
    }

    /// Whether, since `start`, work for the peer was left waiting for room:
    /// the queue really backed up. What is still pending is not part of it,
    /// so that a daemon that drops the work is caught by what arrives rather
    /// than excused as never having been tested.
    #[must_use]
    pub(super) fn backed_up_since(&self, start: &Self) -> bool {
        self.queue_full > start.queue_full
    }
}

/// What was seen of a session that stopped reading for less than its
/// `SendHoldTime`, then read again.
#[derive(Debug, Clone)]
pub(super) struct ShortStall {
    /// Before it read again: the daemon still reported it Established and the
    /// harness had seen no end.
    pub kept_while_stalled: bool,
    /// Once it had caught up: still the same session, by both accounts.
    pub kept_after: bool,
    /// Any NOTIFICATION the harness read from the daemon on it.
    pub notification: Option<(u8, u8)>,
    /// The daemon's account just before reading resumed, and at the start.
    pub start: Outbound,
    pub stalled: Outbound,
    /// How it differed from the current table, if it never caught up.
    pub caught_up: Result<(), String>,
    /// What the daemon still had pending for it once it matched.
    pub pending_after: f64,
}

impl ShortStall {
    fn describe(&self) -> String {
        let mut detail = format!(
            "queue full {} times while stalled, {} prefixes pending (oldest {:.1} s)",
            self.stalled.queue_full - self.start.queue_full,
            self.stalled.pending,
            self.stalled.oldest_pending_secs
        );
        if let Some(n) = self.notification {
            let _ = write!(detail, "; NOTIFICATION {}/{} read", n.0, n.1);
        }
        detail
    }

    /// The session did not outlast the stall.
    fn ended(&self) -> Option<String> {
        (!self.kept_while_stalled || !self.kept_after || self.notification.is_some()).then(|| {
            format!(
                "the session ended although it stopped reading for less than its SendHoldTime \
                 ({:?}): {}",
                send_hold_time(),
                self.describe()
            )
        })
    }

    /// Something it was owed did not arrive once it read again.
    fn undelivered(&self) -> Option<String> {
        if let Err(diff) = &self.caught_up {
            return Some(format!(
                "changes made while it was not reading did not all arrive: {diff}; {}",
                self.describe()
            ));
        }
        (self.pending_after > 0.0).then(|| {
            format!(
                "its table matched, but the daemon still reports {} prefixes pending: {}",
                self.pending_after,
                self.describe()
            )
        })
    }
}

/// A stall shorter than the `SendHoldTime` (PR #379's contract): the session
/// stays up, the queue backs up without losing anything, and once the peer
/// reads again it reaches the current table, withdrawals included, on the same
/// session.
pub(super) fn short_stall_verdict(s: &ShortStall) -> Result<String, String> {
    if let Some(why) = s.ended() {
        return Err(why);
    }
    if !s.stalled.backed_up_since(&s.start) {
        return Err(format!(
            "its queue never backed up, so nothing was shown: {}",
            s.describe()
        ));
    }
    if let Some(why) = s.undelivered() {
        return Err(why);
    }
    Ok(format!(
        "kept the session, then delivered the current table with withdrawals: {}",
        s.describe()
    ))
}

/// Whether a peer that is not reading has a queue with no room left: work was
/// left waiting for room since `start`, and none of it went out between two
/// readings a while apart. One full queue on its own is not enough, since the
/// session may still empty it into the socket's buffers.
#[must_use]
pub(super) fn no_room(start: &Outbound, first: &Outbound, second: &Outbound) -> bool {
    second.backed_up_since(start) && first.pending > 0.0 && second.pending >= first.pending
}

/// What was seen of one batch, each route needing its own UPDATE, sent while
/// one peer was not reading and the others were.
#[derive(Debug, Clone)]
pub(super) struct DistinctBatch {
    pub count: usize,
    /// Whether the stopped peer's queue had [`no_room`] when it was sent.
    pub no_room: bool,
    /// The reading peers: how one differed from the table with the batch.
    pub reading: Result<(), String>,
    /// The stopped peer, whose table must end with the batch too.
    pub stopped: ShortStall,
}

/// PR #379's contract for one batch that does not fit a session's queue: it
/// waits for room, and every peer, reading or not, ends with all of it on the
/// session it already had. A failure is one whether or not the queue was full;
/// without one, a queue that had room shows nothing.
pub(super) fn distinct_batch_verdict(b: &DistinctBatch) -> HookOutcome {
    let count = b.count;
    if let Err(why) = &b.reading {
        return HookOutcome::Fail(format!(
            "one batch of {count} routes with distinct attributes, to reading peers: {why}"
        ));
    }
    if let Some(why) = b.stopped.ended().or_else(|| b.stopped.undelivered()) {
        return HookOutcome::Fail(format!(
            "one batch of {count} routes with distinct attributes, to a peer with a full queue: \
             {why}"
        ));
    }
    if !b.no_room {
        return HookOutcome::NotMet(format!(
            "every observer received {count} distinct routes, but the queue of the peer that was \
             not reading still had room, so nothing was shown about a batch that exceeds it: {}",
            b.stopped.describe()
        ));
    }
    HookOutcome::Xpass(format!(
        "one batch of {count} distinct routes reached the reading observers while another's queue \
         was full, and that one once it read again, each on the session it had: {}",
        b.stopped.describe()
    ))
}

/// What was seen of a session that stopped reading for good.
#[derive(Debug, Clone)]
pub(super) struct LongStall {
    /// When its queue was first seen backed up, from when it stopped reading.
    pub backed_up: Option<Duration>,
    /// When the daemon stopped reporting it Established, from the same point.
    pub ended: Option<Duration>,
    /// When the peer read a NOTIFICATION, from the same point.
    pub notified: Option<Duration>,
    /// When the peer saw the TCP connection itself end, from the same point:
    /// end-of-file or a reset on its socket. Reading a NOTIFICATION is not
    /// it: the daemon could send one and leave the connection open. `None` if
    /// not seen by [`CLOSE_AFTER_END`] after the first sign of the end.
    pub closed: Option<Duration>,
    /// How long the harness watched for that.
    pub watched: Duration,
    pub notification: Option<(u8, u8)>,
    /// Change in `sessions_terminated_total{reason="send_hold_timer_expired"}`.
    pub send_hold_expired: f64,
    /// Whether the daemon logged an error naming "Send Hold Timer Expired".
    pub logged: bool,
    /// The other observers kept receiving changes meanwhile.
    pub others: Result<(), String>,
    /// It came back and received the current table.
    pub recovered: Result<(), String>,
}

/// RFC 9687 for a peer that stopped reading: up until its `SendHoldTime`
/// runs out, closed then, never Cease / Out of Resources.
pub(super) fn long_stall_verdict(s: &LongStall) -> Result<String, String> {
    let hold = send_hold_time();
    s.others
        .as_ref()
        .map_err(|e| format!("another observer was affected: {e}"))?;
    let notification = s
        .notification
        .map_or_else(|| "none read".to_string(), |(c, sc)| format!("{c}/{sc}"));
    if let Some(ended) = s.ended {
        // The first sign of the end, whichever was recorded first.
        let end = s.notified.map_or(ended, |n| n.min(ended));
        match s.closed {
            Some(closed) if closed <= end + CLOSE_AFTER_END => {}
            Some(closed) => {
                return Err(format!(
                    "the session ended at {end:?} (NOTIFICATION {notification}), but the peer saw \
                     the connection end only at {closed:?}, more than {CLOSE_AFTER_END:?} later \
                     (RFC 9687 §5: the BGP connection MUST be closed)"
                ));
            }
            None => {
                return Err(format!(
                    "the session ended at {end:?} (NOTIFICATION {notification}), but the \
                     connection stayed open: the peer saw no end-of-file or reset within \
                     {CLOSE_AFTER_END:?} (RFC 9687 §5: the BGP connection MUST be closed)"
                ));
            }
        }
    }
    // An early end is the failure whatever else was seen: a daemon that resets
    // a full queue at once may not get as far as reporting it full.
    if let Some(ended) = s.ended
        && ended + early_slack() < hold
    {
        return Err(format!(
            "ended {ended:?} after it stopped reading, before its SendHoldTime of {hold:?} \
             (NOTIFICATION {notification})"
        ));
    }
    let Some(backed_up) = s.backed_up else {
        return Err(format!(
            "its queue was never seen backed up in {:?}, so nothing was shown",
            s.watched
        ));
    };
    let Some(ended) = s.ended else {
        return Err(format!(
            "still Established {:?} after it stopped reading, its queue backed up since {:?}: \
             nothing closed it at its SendHoldTime of {hold:?} (RFC 9687 §5: the connection \
             MUST be closed)",
            s.watched, backed_up
        ));
    };
    if ended > backed_up + send_hold_bound() + SEND_HOLD_MARGIN {
        return Err(format!(
            "ended {ended:?} after it stopped reading, more than {SEND_HOLD_MARGIN:?} past the \
             {:?} the daemon may take from when its queue backed up, at {backed_up:?} \
             (SendHoldTime {hold:?}, ADR-067)",
            send_hold_bound()
        ));
    }
    if let Some(n) = s.notification
        && n != SEND_HOLD_NOTIFICATION
    {
        let old = if n == OUT_OF_RESOURCES {
            ", the reset a full queue caused before PR #379"
        } else {
            ""
        };
        return Err(format!(
            "closed after {ended:?} with NOTIFICATION {}/{}{old}, not Send Hold Timer Expired \
             8/0 (RFC 9687 §6, §9)",
            n.0, n.1
        ));
    }
    if s.send_hold_expired < 1.0 {
        return Err(format!(
            "closed after {ended:?}, but the daemon does not give Send Hold Timer Expired as the \
             reason (RFC 9687 §7; sessions_terminated_total reason=send_hold_timer_expired \
             rose by {})",
            s.send_hold_expired
        ));
    }
    if !s.logged {
        return Err(format!(
            "closed after {ended:?}, but no error naming \"{SEND_HOLD_LOGGED}\" was logged \
             (RFC 9687 §5: MUST)"
        ));
    }
    s.recovered
        .as_ref()
        .map_err(|e| format!("closed correctly after {ended:?}, but did not recover: {e}"))?;
    Ok(format!(
        "closed {ended:?} after it stopped reading (SendHoldTime {hold:?}, queue backed up at \
         {backed_up:?}), NOTIFICATION {notification}, reason send_hold_timer_expired, error \
         logged; others unaffected; it reconnected and received the current table"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_hold_time_is_the_rfc_9687_default_for_the_harness_hold_time() {
        // HOLD is 9 s, so 2 × HoldTime is 18 s and 8 minutes is the greater.
        assert_eq!(send_hold_time(), Duration::from_secs(480));
    }

    /// The watch is bounded whether or not the queue is ever seen backed up.
    #[test]
    fn the_watch_ends_even_if_the_queue_never_backs_up() {
        assert_eq!(watch_until(None), Duration::from_secs(540 + 30));
        assert_eq!(
            watch_until(Some(Duration::from_secs(91))),
            Duration::from_secs(91 + 540 + 30)
        );
    }

    #[test]
    fn metrics_are_read_per_peer_and_absent_ones_are_zero() {
        let snap = Snapshot::parse(
            "ironbgpd_bgp_outbound_queue_full_total{peer=\"127.0.0.6\"} 3\n\
             ironbgpd_bgp_outbound_queue_full_total{peer=\"127.0.0.4\"} 9\n\
             ironbgpd_bgp_outbound_pending_prefixes{peer=\"127.0.0.6\",afi=\"ipv4\"} 120\n\
             ironbgpd_bgp_outbound_pending_prefixes{peer=\"127.0.0.6\",afi=\"ipv6\"} 0\n\
             ironbgpd_bgp_outbound_oldest_pending_seconds{peer=\"127.0.0.6\",afi=\"ipv4\"} 2.5\n\
             ironbgpd_bgp_sessions_terminated_total{peer=\"127.0.0.6\",reason=\"notification_sent\"} 4\n\
             ironbgpd_bgp_initial_export_seconds_bucket{peer=\"127.0.0.6\",afi=\"ipv4\",le=\"+Inf\"} 2\n\
             ironbgpd_bgp_initial_export_seconds_sum{peer=\"127.0.0.6\",afi=\"ipv4\"} 0.2\n\
             ironbgpd_bgp_initial_export_seconds_count{peer=\"127.0.0.6\",afi=\"ipv4\"} 2\n",
        );
        let o = Outbound::of(&snap, "127.0.0.6");
        assert_eq!(o.queue_full, 3.0);
        assert_eq!(o.pending, 120.0);
        assert_eq!(o.oldest_pending_secs, 2.5);
        assert_eq!(o.send_hold_expired, 0.0, "another reason is not this one");
        assert_eq!(o.initial_exports, 2.0);
        assert_eq!(Outbound::of(&snap, "127.0.0.9"), Outbound::default());
    }

    fn short_ok() -> ShortStall {
        ShortStall {
            kept_while_stalled: true,
            kept_after: true,
            notification: None,
            start: Outbound::default(),
            stalled: Outbound {
                queue_full: 5.0,
                pending: 300.0,
                oldest_pending_secs: 3.0,
                ..Outbound::default()
            },
            caught_up: Ok(()),
            pending_after: 0.0,
        }
    }

    /// Negative controls for the short stall: each way a daemon can break
    /// PR #379's contract is rejected.
    #[test]
    fn a_short_stall_passes_only_if_the_session_is_kept_and_nothing_is_lost() {
        assert!(short_stall_verdict(&short_ok()).is_ok());
        // The old behaviour: a full queue resets the peer.
        let reset = ShortStall {
            kept_while_stalled: false,
            notification: Some(OUT_OF_RESOURCES),
            ..short_ok()
        };
        assert!(short_stall_verdict(&reset).is_err());
        // Kept, but pending work dropped when the queue was full.
        let lost = ShortStall {
            caught_up: Err("100 missing, 900 stale".to_string()),
            ..short_ok()
        };
        assert!(short_stall_verdict(&lost).is_err());
        // Ended once it read again.
        let ended_after = ShortStall {
            kept_after: false,
            ..short_ok()
        };
        assert!(short_stall_verdict(&ended_after).is_err());
        // A stall that never filled the queue shows nothing.
        let idle = ShortStall {
            stalled: Outbound::default(),
            ..short_ok()
        };
        assert!(short_stall_verdict(&idle).is_err());
        let left = ShortStall {
            pending_after: 4.0,
            ..short_ok()
        };
        assert!(short_stall_verdict(&left).is_err());
    }

    /// RFC 9687 §5 bounded from recorded event times: the close is measured
    /// from the first sign of the end, not from when the harness looked.
    /// #609: a run in which the queue had room is told apart from one in which
    /// the daemon broke the contract, and the contract is judged either way.
    #[test]
    fn a_batch_that_met_no_full_queue_is_neither_a_pass_nor_a_failure() {
        let ok = DistinctBatch {
            count: 1000,
            no_room: true,
            reading: Ok(()),
            stopped: short_ok(),
        };
        let label = |b: &DistinctBatch| distinct_batch_verdict(b).label();
        assert_eq!(label(&ok), "XPASS");
        for (no_room, otherwise) in [(true, "XPASS"), (false, "NOT MET")] {
            let ok = DistinctBatch {
                no_room,
                ..ok.clone()
            };
            assert_eq!(label(&ok), otherwise);
            let with = |stopped| DistinctBatch {
                stopped,
                ..ok.clone()
            };
            // Work dropped at a full queue; a reset for one; what is left over.
            let lost = with(ShortStall {
                caught_up: Err("744 missing".into()),
                ..short_ok()
            });
            let reset = with(ShortStall {
                kept_while_stalled: false,
                notification: Some(OUT_OF_RESOURCES),
                ..short_ok()
            });
            let left = with(ShortStall {
                pending_after: 3.0,
                ..short_ok()
            });
            let reader = DistinctBatch {
                reading: Err("744 missing".into()),
                ..ok.clone()
            };
            for broken in [lost, reset, left, reader] {
                assert_eq!(label(&broken), "FAIL", "{broken:?}");
            }
        }
    }

    #[test]
    fn a_queue_has_no_room_only_if_nothing_leaves_it() {
        let at = |queue_full, pending| Outbound {
            queue_full,
            pending,
            ..Outbound::default()
        };
        let start = at(5.0, 0.0);
        assert!(no_room(&start, &at(6.0, 80.0), &at(6.0, 80.0)));
        // Still going out, into the socket's buffers.
        assert!(!no_room(&start, &at(6.0, 80.0), &at(6.0, 40.0)));
        // Emptied, and never full since the start.
        assert!(!no_room(&start, &at(6.0, 0.0), &at(6.0, 0.0)));
        assert!(!no_room(&start, &at(5.0, 80.0), &at(5.0, 80.0)));
    }

    #[test]
    fn the_connection_must_close_within_the_bound_of_the_end() {
        let ended = Duration::from_secs(483);
        let at = |after: u64| LongStall {
            closed: Some(ended + Duration::from_secs(after)),
            ..long_ok()
        };
        // No NOTIFICATION; the socket closed 5 s after the daemon stopped
        // reporting it Established.
        assert!(long_stall_verdict(&at(5)).is_ok());
        // The same, 20 s after: late, though inside the 30 s the harness may
        // take to see the session end.
        let why = long_stall_verdict(&at(20)).unwrap_err();
        assert!(why.contains("more than 10s later"), "{why}");
        // Exactly at the bound.
        assert!(long_stall_verdict(&at(10)).is_ok());
        // A NOTIFICATION read before the end was polled is the reference.
        let notified_first = LongStall {
            notified: ended.checked_sub(Duration::from_secs(8)),
            ..at(5)
        };
        let why = long_stall_verdict(&notified_first).unwrap_err();
        assert!(why.contains("more than 10s later"), "{why}");
        // A NOTIFICATION read after it does not move the reference later.
        let notified_later = LongStall {
            notified: Some(ended + Duration::from_secs(15)),
            ..at(20)
        };
        assert!(long_stall_verdict(&notified_later).is_err());
    }

    /// One observation, one clock reading: an end seen through a poll that
    /// took 12 s (started at 480 s, returned at 492 s), with the connection
    /// closed right as the end was seen, passes.
    #[tokio::test]
    async fn an_end_seen_through_a_slow_poll_is_stamped_once() {
        let stopped = Instant::now();
        let clock = std::cell::Cell::new(stopped + Duration::from_secs(480));
        let slow_poll = async {
            clock.set(clock.get() + Duration::from_secs(12));
            None::<u64>
        };
        let (uptime, ended_at, ended) = observe(|| clock.get(), stopped, slow_poll).await;
        assert_eq!(uptime, None);
        // The end-of-file recorded at the observation itself.
        let closed = ended_at.saturating_duration_since(stopped);
        let s = LongStall {
            ended: Some(ended),
            closed: Some(closed),
            ..long_ok()
        };
        assert!(
            long_stall_verdict(&s).is_ok(),
            "{:?}",
            long_stall_verdict(&s)
        );
        assert_eq!(ended, Duration::from_secs(492));
    }

    /// ADR-067: the daemon closes the session 480 to 540 s after the peer took
    /// its last message, so a close at 540 s is no failure, on a loaded host
    /// either. One well past it is.
    #[test]
    fn a_close_within_the_documented_bound_passes() {
        let ended = |secs: u64| {
            let at = Some(Duration::from_secs(2 + secs));
            long_stall_verdict(&LongStall {
                backed_up: Some(Duration::from_secs(2)),
                ended: at,
                closed: at,
                ..long_ok()
            })
        };
        for secs in [480, 511, 540, 570] {
            assert!(ended(secs).is_ok(), "{secs}: {:?}", ended(secs));
        }
        let late = ended(571).unwrap_err();
        assert!(late.contains("540s"), "{late}");
    }

    fn long_ok() -> LongStall {
        LongStall {
            backed_up: Some(Duration::from_secs(2)),
            ended: Some(Duration::from_secs(483)),
            notified: None,
            closed: Some(Duration::from_secs(484)),
            watched: Duration::from_secs(483),
            notification: None,
            send_hold_expired: 1.0,
            logged: true,
            others: Ok(()),
            recovered: Ok(()),
        }
    }

    /// Negative controls for the long stall.
    #[test]
    fn a_long_stall_passes_only_if_the_send_hold_timer_closes_it() {
        assert!(long_stall_verdict(&long_ok()).is_ok());
        // The NOTIFICATION is optional (RFC 9687 §4.3, §5); if read it is 8/0.
        let with_notification = LongStall {
            notification: Some(SEND_HOLD_NOTIFICATION),
            ..long_ok()
        };
        assert!(long_stall_verdict(&with_notification).is_ok());
        // The old behaviour: reset at once with Cease / Out of Resources.
        let old = LongStall {
            ended: Some(Duration::from_secs(3)),
            closed: Some(Duration::from_secs(3)),
            notification: Some(OUT_OF_RESOURCES),
            send_hold_expired: 0.0,
            logged: false,
            ..long_ok()
        };
        assert!(long_stall_verdict(&old).is_err());
        // As seen at 4c20663, whose queue metric did not exist yet: the early
        // end is what is reported.
        let older = LongStall {
            backed_up: None,
            ..old
        };
        let why = long_stall_verdict(&older).unwrap_err();
        assert!(why.contains("before its SendHoldTime"), "{why}");
        // Right time, wrong NOTIFICATION.
        let wrong = LongStall {
            notification: Some(OUT_OF_RESOURCES),
            ..long_ok()
        };
        assert!(long_stall_verdict(&wrong).is_err());
        // Never closed: a daemon without a SendHoldTimer.
        let never = LongStall {
            ended: None,
            watched: Duration::from_secs(512),
            ..long_ok()
        };
        assert!(long_stall_verdict(&never).is_err());
        // Closed well after the timer should have run out.
        let late = LongStall {
            ended: Some(Duration::from_secs(600)),
            closed: Some(Duration::from_secs(600)),
            ..long_ok()
        };
        assert!(long_stall_verdict(&late).is_err());
        // Just inside the slack for a KEEPALIVE sent after the stall began.
        let edge = LongStall {
            ended: send_hold_time().checked_sub(early_slack()),
            closed: send_hold_time().checked_sub(early_slack()),
            ..long_ok()
        };
        assert!(long_stall_verdict(&edge).is_ok());
        // Ended at the right time, but the socket stayed open: with no
        // NOTIFICATION, and with the right one, 8/0, read on a connection the
        // daemon then left open.
        for (notification, notified) in [
            (None, None),
            (Some(SEND_HOLD_NOTIFICATION), Some(Duration::from_secs(484))),
        ] {
            let open = LongStall {
                closed: None,
                notification,
                notified,
                ..long_ok()
            };
            let why = long_stall_verdict(&open).unwrap_err();
            assert!(why.contains("connection stayed open"), "{why}");
        }
        // A queue never seen backed up, and a session never closed: the
        // watch ended at its fixed bound, and the run fails.
        let idle = LongStall {
            backed_up: None,
            ended: None,
            closed: None,
            watched: watch_until(None),
            ..long_ok()
        };
        let why = long_stall_verdict(&idle).unwrap_err();
        assert!(why.contains("never seen backed up"), "{why}");
        for bad in [
            LongStall {
                send_hold_expired: 0.0,
                ..long_ok()
            },
            LongStall {
                logged: false,
                ..long_ok()
            },
            LongStall {
                backed_up: None,
                ..long_ok()
            },
            LongStall {
                others: Err("observer-ebgp: 100 missing".to_string()),
                ..long_ok()
            },
            LongStall {
                recovered: Err("no session".to_string()),
                ..long_ok()
            },
        ] {
            assert!(long_stall_verdict(&bad).is_err(), "{bad:?}");
        }
    }
}
