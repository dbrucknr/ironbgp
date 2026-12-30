//! Deadline and budget policy for the session loop.
//!
//! Pure: no sockets, no channels, no clock reads. The caller passes `now` in
//! and acts on the answer, so every bound stated here can be tested without a
//! runtime.
//!
//! The session loop must keep supervising its timers (RFC 4271 §8.2.2 Events
//! 9 to 11) however much input is ready and however slow its peer and its
//! consumer are. Two rules give that:
//!
//! * [`Turns`] alternates between overdue timers and ready input, so neither
//!   starves the other.
//! * [`HoldGrace`] bounds how much already-received input an overdue
//!   `HoldTimer` reads before it expires.

use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use tokio::time::Instant;

/// A timer the session loop supervises.
///
/// Declaration order breaks ties between timers with the same deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Timer {
    /// RFC 9687 §4.2 Event 29.
    SendHold,
    /// Look at what the peer has acknowledged while a message is
    /// outstanding, so that the `SendHoldTimer` restarts close to when it
    /// was sent (ADR-067).
    SendHoldCheck,
    /// RFC 4271 §8.1.3 Event 11.
    Keepalive,
    /// RFC 4271 §8.1.3 Event 10.
    Hold,
    /// RFC 4271 §8.1.3 Event 9.
    ConnectRetry,
    /// RFC 4271 §8.1.3 Event 13.
    IdleHold,
    /// Waiting for a staged collision candidate's OPEN.
    CandidateOpen,
    /// Waiting for a closing connection to take its last bytes.
    CloseFlush,
    /// The summary of the malformed path attributes not logged one by one
    /// (`MalformedLog`).
    MalformedSummary,
    /// The summary of the refused connections not logged one by one
    /// (`RefusalLog`).
    RefusalSummary,
}

impl Timer {
    pub(super) const ALL: [Self; 10] = [
        Self::SendHold,
        Self::SendHoldCheck,
        Self::Keepalive,
        Self::Hold,
        Self::ConnectRetry,
        Self::IdleHold,
        Self::CandidateOpen,
        Self::CloseFlush,
        Self::MalformedSummary,
        Self::RefusalSummary,
    ];
}

/// The running timers. A timer with no deadline is stopped.
#[derive(Debug, Default)]
pub(super) struct Deadlines([Option<Instant>; Timer::ALL.len()]);

impl Deadlines {
    pub(super) fn arm(&mut self, timer: Timer, at: Instant) {
        self.0[timer as usize] = Some(at);
    }

    pub(super) fn cancel(&mut self, timer: Timer) {
        self.0[timer as usize] = None;
    }

    pub(super) fn get(&self, timer: Timer) -> Option<Instant> {
        self.0[timer as usize]
    }

    /// The next moment any timer needs attention.
    pub(super) fn earliest(&self) -> Option<Instant> {
        self.0.iter().flatten().min().copied()
    }

    /// The most overdue timer: earliest deadline first, so a timer that is
    /// re-armed with a very short interval cannot keep the others waiting.
    /// (With a zero interval it can tie with a timer that falls due at that
    /// same instant, and goes ahead of it once if declared earlier.)
    pub(super) fn due(&self, now: Instant) -> Option<Timer> {
        Timer::ALL
            .into_iter()
            .filter_map(|t| self.get(t).filter(|at| *at <= now).map(|at| (at, t)))
            .min_by_key(|(at, _)| *at)
            .map(|(_, t)| t)
    }
}

/// Alternates between overdue timers and ready input.
///
/// After handing out a timer, the next call returns `None` whatever is due, so
/// the loop looks at its inputs once. Hence at most one input is processed
/// ahead of each overdue timer, and at most one timer between inputs.
///
/// Except that [`Timer::SendHoldCheck`] may be followed by one more timer. It
/// is no event of the FSM, only a look at the connection, and after a stall it
/// is often overdue together with the `HoldTimer`, which it would put behind
/// one more input. So there are never more than two timers between inputs,
/// however soon either is re-armed.
#[derive(Debug, Default)]
pub(super) struct Turns {
    input_owed: bool,
    /// The last call handed out a look that took no turn.
    looked: bool,
}

impl Turns {
    /// The timer to service now, or `None` to go and wait for input.
    pub(super) fn next(&mut self, deadlines: &Deadlines, now: Instant) -> Option<Timer> {
        let looked = std::mem::take(&mut self.looked);
        if std::mem::take(&mut self.input_owed) {
            return None;
        }
        let due = deadlines.due(now);
        self.looked = due == Some(Timer::SendHoldCheck) && !looked;
        self.input_owed = due.is_some() && !self.looked;
        due
    }
}

/// How many already-received messages an overdue `HoldTimer` may read before it
/// expires anyway.
///
/// A peer's KEEPALIVE can be waiting unread because this side was busy or had
/// stopped reading. Reading it is how the `HoldTimer` learns the peer is alive;
/// the bound is what keeps a peer that only sends messages which do not
/// restart the timer (ROUTE-REFRESH) from postponing expiry for ever.
///
/// What counts as already received is what the runtime has seen: a socket
/// is read only once its reactor has reported it readable. A starved process
/// can find the timer overdue before the reactor has looked at the socket
/// since the KEEPALIVE arrived (#253). So once per expiry the session first
/// lets the reactor turn ([`Self::turn_reactor_first`]).
#[derive(Debug)]
pub(super) struct HoldGrace {
    limit: NonZeroU32,
    used: u32,
    reactor_turned: bool,
}

impl HoldGrace {
    pub(super) const DEFAULT_LIMIT: NonZeroU32 = NonZeroU32::new(16).expect("non-zero");

    pub(super) fn new(limit: NonZeroU32) -> Self {
        Self {
            limit,
            used: 0,
            reactor_turned: false,
        }
    }

    /// Whether the overdue timer should wait for the reactor to turn before
    /// it reads: `true` once after each restart of the timer.
    pub(super) fn turn_reactor_first(&mut self) -> bool {
        !std::mem::replace(&mut self.reactor_turned, true)
    }

    /// Take one read from the allowance. `false` once it is used up.
    pub(super) fn take(&mut self) -> bool {
        let left = self.used < self.limit.get();
        if left {
            self.used += 1;
        }
        left
    }

    /// The `HoldTimer` was restarted.
    pub(super) fn reset(&mut self) {
        self.used = 0;
        self.reactor_turned = false;
    }
}

/// How many bytes of UPDATEs are encoded into the write buffer at a time.
///
/// The session takes no more UPDATEs from the daemon until the batch has been
/// written, so this (plus one message) bounds its write buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WriteBatch(NonZeroUsize);

impl WriteBatch {
    /// 8 KiB: many small UPDATEs per system call, and small enough that a slow
    /// but working peer finishes a batch well inside any BGP timer.
    pub(super) const DEFAULT: Self = Self(NonZeroUsize::new(8 * 1024).expect("non-zero"));

    #[cfg(test)]
    pub(super) fn new(bytes: usize) -> Option<Self> {
        NonZeroUsize::new(bytes).map(Self)
    }

    /// Whether a batch that already holds `queued` bytes may take another
    /// message.
    pub(super) fn has_room(self, queued: usize) -> bool {
        queued < self.0.get()
    }
}

/// How many events the session holds for a consumer that is not taking them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct EventBacklogLimit(NonZeroUsize);

impl EventBacklogLimit {
    pub(super) const DEFAULT: Self = Self(NonZeroUsize::new(64).expect("non-zero"));

    pub(super) fn is_reached_by(self, held: usize) -> bool {
        held >= self.0.get()
    }
}

/// How long a closing connection may take, from the close, to accept its last
/// bytes (the NOTIFICATION) and then for the peer to end its side. A
/// connection that has not taken them by then is reset; one whose peer has
/// not ended its side is dropped with its data unread, which may reset it
/// too. A retired session's connection gets the same bound, in a
/// [`CloseDrains`](super::CloseDrains) (ADR-058).
pub(super) const CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn due_is_earliest_deadline_first_and_ignores_future_timers() {
        let base = Instant::now();
        let mut d = Deadlines::default();
        assert_eq!(d.due(base), None);
        assert_eq!(d.earliest(), None);
        d.arm(Timer::Keepalive, at(base, 20));
        d.arm(Timer::Hold, at(base, 10));
        d.arm(Timer::ConnectRetry, at(base, 50));
        assert_eq!(d.earliest(), Some(at(base, 10)));
        assert_eq!(d.due(at(base, 9)), None);
        assert_eq!(d.due(at(base, 10)), Some(Timer::Hold));
        assert_eq!(d.due(at(base, 100)), Some(Timer::Hold));
        d.cancel(Timer::Hold);
        assert_eq!(d.due(at(base, 100)), Some(Timer::Keepalive));
    }

    #[test]
    fn equal_deadlines_are_taken_in_declaration_order() {
        let base = Instant::now();
        let mut d = Deadlines::default();
        for t in Timer::ALL.into_iter().rev() {
            d.arm(t, base);
        }
        for expected in Timer::ALL {
            assert_eq!(d.due(base), Some(expected));
            d.cancel(expected);
        }
    }

    /// After a stall, the look at the connection and the `HoldTimer` are both
    /// overdue: no input goes between them, and one still follows the
    /// `HoldTimer`.
    #[test]
    fn a_look_at_the_connection_takes_no_input_turn() {
        let base = Instant::now();
        let mut deadlines = Deadlines::default();
        let mut turns = Turns::default();
        deadlines.arm(Timer::SendHoldCheck, at(base, 2));
        deadlines.arm(Timer::Hold, at(base, 3));
        let now = at(base, 4);

        assert_eq!(turns.next(&deadlines, now), Some(Timer::SendHoldCheck));
        deadlines.cancel(Timer::SendHoldCheck);
        assert_eq!(turns.next(&deadlines, now), Some(Timer::Hold));
        assert_eq!(turns.next(&deadlines, now), None);
    }

    #[test]
    fn a_due_timer_is_followed_by_an_input_turn() {
        let base = Instant::now();
        let mut d = Deadlines::default();
        let mut turns = Turns::default();
        d.arm(Timer::Hold, base);
        assert_eq!(turns.next(&d, base), Some(Timer::Hold));
        assert_eq!(turns.next(&d, base), None);
        assert_eq!(turns.next(&d, base), Some(Timer::Hold));
    }

    #[test]
    fn hold_grace_is_bounded_and_refilled_by_a_restart() {
        let mut grace = HoldGrace::new(NonZeroU32::new(2).unwrap());
        assert!(grace.take());
        assert!(grace.take());
        assert!(!grace.take());
        assert!(!grace.take());
        grace.reset();
        assert!(grace.take());
    }

    /// One reactor turn per expiry, not one per check: a peer that keeps the
    /// timer overdue cannot postpone the expiry by a turn each time.
    #[test]
    fn hold_grace_turns_the_reactor_once_per_restart() {
        let mut grace = HoldGrace::new(HoldGrace::DEFAULT_LIMIT);
        assert!(grace.turn_reactor_first());
        assert!(!grace.turn_reactor_first());
        assert!(!grace.turn_reactor_first());
        grace.reset();
        assert!(grace.turn_reactor_first());
        assert!(!grace.turn_reactor_first());
    }

    #[test]
    fn write_batch_rejects_zero_and_bounds_a_batch() {
        assert_eq!(WriteBatch::new(0), None);
        let batch = WriteBatch::new(100).unwrap();
        assert!(batch.has_room(0));
        assert!(batch.has_room(99));
        assert!(!batch.has_room(100));
    }

    #[test]
    fn event_backlog_limit() {
        assert!(!EventBacklogLimit::DEFAULT.is_reached_by(63));
        assert!(EventBacklogLimit::DEFAULT.is_reached_by(64));
    }

    /// Calls to [`Turns::next`] that always suffice to service every timer
    /// already overdue: a timer turn for each, plus one for a tie, with an
    /// input turn between consecutive ones.
    ///
    /// The tie: the first timer handed out, if re-armed with a zero interval,
    /// gets the current instant as its deadline. That equals the deadline of a
    /// timer falling due at that instant, and declaration order may favour the
    /// re-armed one. Later re-arms are later than every overdue deadline, so
    /// this happens at most once.
    const SERVICE_BOUND: usize = 2 * Timer::ALL.len() + 1;

    /// Calls [`Turns::next`] once a millisecond from `now`, re-arming each
    /// timer it hands out after that timer's `rearm_ms`. Returns the number of
    /// the call that serviced the last timer overdue at the start.
    fn calls_to_service_overdue(
        mut d: Deadlines,
        rearm_ms: &[u64],
        mut now: Instant,
    ) -> Option<usize> {
        let mut waiting: Vec<Timer> = Timer::ALL
            .into_iter()
            .filter(|t| d.get(*t).is_some_and(|a| a <= now))
            .collect();
        let mut turns = Turns::default();
        let mut since_input: Vec<Timer> = Vec::new();
        // Run past the bound, so that exceeding it is seen as such.
        for call in 1..=2 * SERVICE_BOUND {
            if waiting.is_empty() {
                return Some(call - 1);
            }
            match turns.next(&d, now) {
                Some(timer) => {
                    assert!(
                        matches!(since_input[..], [] | [Timer::SendHoldCheck]),
                        "{timer:?} after {since_input:?} with no input turn between"
                    );
                    since_input.push(timer);
                    waiting.retain(|t| *t != timer);
                    d.arm(timer, at(now, rearm_ms[timer as usize]));
                }
                None => since_input.clear(),
            }
            now = at(now, 1);
        }
        None
    }

    /// A look that is overdue again at once still lets the inputs have a turn.
    #[test]
    fn looks_that_never_stop_do_not_starve_the_inputs() {
        let now = Instant::now();
        let mut d = Deadlines::default();
        d.arm(Timer::SendHoldCheck, now);
        let mut turns = Turns::default();
        let look = Some(Timer::SendHoldCheck);
        let handed_out: Vec<_> = (0..6).map(|_| turns.next(&d, now)).collect();
        assert_eq!(handed_out, [look, look, None, look, look, None]);
    }

    /// The look falls due at the first call. `SendHold`, serviced there and
    /// re-armed for the same instant, goes ahead of it a second time. The look
    /// comes last, so that it saves no input turn.
    #[test]
    fn a_zero_interval_rearm_can_delay_an_overdue_timer_by_one_turn() {
        let base = Instant::now();
        let mut d = Deadlines::default();
        for (t, off) in Timer::ALL.into_iter().zip([0, 96, 6, 6, 6, 6, 6, 6, 6, 6]) {
            d.arm(t, at(base, off));
        }
        assert_eq!(
            calls_to_service_overdue(d, &[0; Timer::ALL.len()], at(base, 96)),
            Some(SERVICE_BOUND),
        );
    }

    proptest! {
        /// Whatever is armed, and however fast serviced timers are re-armed,
        /// every timer that is overdue at the start is serviced within
        /// [`SERVICE_BOUND`] calls, while inputs never lose two turns in a row,
        /// but for a look and the timer after it.
        #[test]
        fn every_overdue_timer_is_serviced_within_a_bounded_number_of_turns(
            offsets in proptest::collection::vec(
                proptest::option::of(0u64..100),
                Timer::ALL.len(),
            ),
            rearm in proptest::collection::vec(0u64..3, Timer::ALL.len()),
            now_ms in 0u64..100,
        ) {
            let base = Instant::now();
            let mut d = Deadlines::default();
            for (t, off) in Timer::ALL.into_iter().zip(&offsets) {
                if let Some(off) = off {
                    d.arm(t, at(base, *off));
                }
            }
            let calls = calls_to_service_overdue(d, &rearm, at(base, now_ms));
            prop_assert!(
                calls.is_some_and(|c| c <= SERVICE_BOUND),
                "overdue timers took {calls:?} calls"
            );
        }
    }
}
