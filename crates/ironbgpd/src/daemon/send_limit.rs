//! How many prefixes a second a session may be sent in bulk
//! (`send_rate_limit`, ADR-123).
//!
//! *Bulk* is walked prefixes and later changes. Single changes, urgent ones and
//! End-of-RIB pass the limit: they never wait for it, but what they carry is
//! [`passed`](SendLimit::passed), and leaves bulk less.
//!
//! The allowance grows at the limit, to at most [`MOST_SAVED`]'s worth, and an
//! UPDATE of bulk may go while it is above zero. It is charged whole, so the
//! allowance goes below zero by at most one UPDATE, and the next waits until that
//! is made good. So over any time `t`, bulk is at most `limit × (t + MOST_SAVED)`
//! prefixes and one UPDATE.
//!
//! What passed is held as a debt, paid from at most three quarters of what the
//! allowance grows by. So bulk always has a quarter of the limit, and an initial
//! update always gets to its End-of-RIB (RFC 4724 §4), however much passes.
//!
//! Amounts are in billionths of a prefix: a limit of `n` a second grows by `n` of
//! them each nanosecond, exactly, with nothing lost to rounding however often it
//! is read.

use std::num::NonZeroU32;
use std::time::{Duration, Instant};

#[cfg(test)]
use super::mutants::{Mutant, active};

/// The most unused rate that is kept: a session that was idle does not start
/// with a burst. Provisional until measured (ADR-123).
pub(crate) const MOST_SAVED: Duration = Duration::from_millis(20);

/// One prefix, in the unit amounts are kept in.
const PREFIX: i128 = 1_000_000_000;

#[cfg(test)]
thread_local! {
    /// For [`Mutant::AllowanceShared`]: what was sent and no session has paid.
    static SHARED: std::cell::Cell<i128> = const { std::cell::Cell::new(0) };
}

/// One session's allowance. See the module documentation.
#[derive(Debug, Clone)]
pub(crate) struct SendLimit {
    per_second: NonZeroU32,
    /// What bulk may send. Below zero after an UPDATE larger than what was left.
    allowance: i128,
    /// What passed the limit and is not yet taken from bulk's growth.
    debt: i128,
    grown_at: Instant,
}

impl SendLimit {
    /// A new session's, at `now`: it may send at once.
    pub(crate) fn new(per_second: NonZeroU32, now: Instant) -> Self {
        let mut limit = Self {
            per_second,
            allowance: 0,
            debt: 0,
            grown_at: now,
        };
        limit.allowance = limit.most();
        limit
    }

    /// [`MOST_SAVED`]'s worth, or one prefix if that is more: a low limit must
    /// still get above zero.
    fn most(&self) -> i128 {
        self.growth(MOST_SAVED).max(PREFIX)
    }

    fn growth(&self, over: Duration) -> i128 {
        i128::from(self.per_second.get())
            .saturating_mul(i128::try_from(over.as_nanos()).unwrap_or(i128::MAX))
    }

    fn grow(&mut self, now: Instant) {
        #[cfg(test)]
        if active(Mutant::AllowanceShared) {
            self.allowance -= SHARED.replace(0);
        }
        let grown = self.growth(now.saturating_duration_since(self.grown_at));
        // An earlier `now` changes nothing, and is not counted twice later.
        self.grown_at = self.grown_at.max(now);
        let share = grown / 4 * 3;
        #[cfg(test)]
        let share = if active(Mutant::PassedTakesAll) {
            grown
        } else {
            share
        };
        let paid = self.debt.min(share);
        self.debt -= paid;
        let most = self.most();
        #[cfg(test)]
        let most = if active(Mutant::UnusedRateSaved) {
            i128::MAX
        } else {
            most
        };
        self.allowance = self.allowance.saturating_add(grown - paid).min(most);
    }

    /// Whether an UPDATE of bulk may go at `now`.
    pub(crate) fn allows(&mut self, now: Instant) -> bool {
        self.grow(now);
        self.allowance > 0
    }

    /// An UPDATE of bulk with `prefixes` went.
    pub(crate) fn sent(&mut self, prefixes: usize) {
        #[cfg(test)]
        if active(Mutant::AllowanceShared) {
            SHARED.set(SHARED.get() + amount(prefixes));
        }
        self.allowance = self.allowance.saturating_sub(amount(prefixes));
    }

    /// An UPDATE of what passes the limit, with `prefixes`, went.
    pub(crate) fn passed(&mut self, prefixes: usize) {
        #[cfg(test)]
        if active(Mutant::PassedNotCounted) {
            return;
        }
        self.debt = self.debt.saturating_add(amount(prefixes));
    }

    /// The first time bulk may go if nothing more is sent, not before `now`.
    pub(crate) fn next(&mut self, now: Instant) -> Instant {
        self.grow(now);
        if self.allowance > 0 {
            return now;
        }
        // Above zero, not at it.
        let missing = 1 - self.allowance;
        let rate = i128::from(self.per_second.get());
        // While there is debt a quarter of the growth is bulk's; `grow` rounds
        // the debt's part down, so this is never too early by more than that.
        let quarter = ceil_div(missing.saturating_mul(4), rate);
        let debt_lasts = ceil_div(self.debt.saturating_mul(4), rate.saturating_mul(3));
        let nanos = if quarter <= debt_lasts {
            quarter
        } else {
            ceil_div(missing.saturating_add(self.debt), rate)
        };
        now + Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX / 4))
    }
}

fn amount(prefixes: usize) -> i128 {
    i128::try_from(prefixes)
        .unwrap_or(i128::MAX)
        .saturating_mul(PREFIX)
}

fn ceil_div(a: i128, b: i128) -> i128 {
    a / b + i128::from(a % b > 0)
}

#[cfg(test)]
mod tests {
    //! Expected amounts are from ADR-123's decisions 4 and 5, not from the code.

    use super::*;
    use proptest::prelude::*;

    fn limit(per_second: u32, now: Instant) -> SendLimit {
        SendLimit::new(NonZeroU32::new(per_second).unwrap(), now)
    }

    /// Sends bulk UPDATEs of `size` whenever allowed for `time`, waking only when
    /// [`SendLimit::next`] says, with `urgent` prefixes passing every 10 ms.
    /// Returns the bulk prefixes sent.
    fn bulk_sent(per_second: u32, size: usize, time: Duration, urgent: usize) -> usize {
        let start = Instant::now();
        let mut l = limit(per_second, start);
        let (mut now, mut sent) = (start, 0);
        let mut tick = start;
        while now < start + time {
            if now >= tick {
                l.passed(urgent);
                tick += Duration::from_millis(10);
            }
            while l.allows(now) {
                l.sent(size);
                sent += size;
            }
            let next = l.next(now);
            assert!(next > now, "a wake-up that does not move is a busy loop");
            now = next.min(tick);
        }
        sent
    }

    #[test]
    fn bulk_goes_at_the_limit() {
        // 10 s at 10,000: 100,000, and at most 20 ms' worth and one UPDATE more.
        let sent = bulk_sent(10_000, 800, Duration::from_secs(10), 0);
        assert!((100_000..=101_000).contains(&sent), "{sent}");
    }

    #[test]
    fn an_idle_session_saves_up_twenty_milliseconds_and_no_more() {
        let start = Instant::now();
        let mut l = limit(10_000, start);
        let later = start + Duration::from_secs(3600);
        let mut burst = 0;
        while l.allows(later) {
            l.sent(1);
            burst += 1;
        }
        assert_eq!(burst, 200);
    }

    #[test]
    fn what_passes_is_taken_from_bulk() {
        // 5,000 a second pass; bulk has the other 5,000.
        let sent = bulk_sent(10_000, 100, Duration::from_secs(10), 50);
        assert!((49_000..=51_500).contains(&sent), "{sent}");
    }

    #[test]
    fn bulk_keeps_a_quarter_however_much_passes() {
        // Ten times the limit passes; bulk still has 2,500 a second.
        let sent = bulk_sent(10_000, 100, Duration::from_secs(10), 1_000);
        assert!((24_900..=25_500).contains(&sent), "{sent}");
    }

    #[test]
    fn a_limit_of_one_still_sends() {
        let sent = bulk_sent(1, 1, Duration::from_secs(10), 0);
        assert!((10..=11).contains(&sent), "{sent}");
    }

    #[test]
    fn a_clock_that_goes_back_gives_nothing() {
        let start = Instant::now() + Duration::from_secs(10);
        let mut l = limit(1_000, start);
        l.sent(1_000);
        for _ in 0..100 {
            assert!(!l.allows(start.checked_sub(Duration::from_secs(5)).unwrap()));
            assert!(!l.allows(start));
        }
    }

    proptest! {
        /// Decision 5, over any run: no more than the limit's worth of the time,
        /// 20 ms' worth, and one UPDATE.
        #[test]
        fn never_faster_than_the_limit(
            per_second in 1_u32..200_000,
            steps in prop::collection::vec((0_u64..50_000_000, 1_usize..5_000, 0_usize..2_000), 1..200),
        ) {
            let start = Instant::now();
            let mut l = limit(per_second, start);
            let (mut now, mut sent, mut last) = (start, 0_u128, 0_u128);
            for (wait, size, pass) in steps {
                now += Duration::from_nanos(wait);
                l.passed(pass);
                if l.allows(now) {
                    l.sent(size);
                    sent += size as u128;
                    last = size as u128;
                }
                let worth = u128::from(per_second) * (now - start + MOST_SAVED).as_nanos();
                prop_assert!((sent - last) * 1_000_000_000 <= worth.max(1_000_000_000));
            }
        }

        /// The wake-up is neither early (a busy loop) nor late (rate lost).
        #[test]
        fn wakes_when_bulk_may_go(
            per_second in 1_u32..200_000, sent in 1_usize..20_000, passed in 0_usize..20_000,
        ) {
            let now = Instant::now();
            let mut l = limit(per_second, now);
            l.sent(sent);
            l.passed(passed);
            let next = l.next(now);
            prop_assert!(l.clone().allows(next + Duration::from_nanos(8)));
            if next > now + Duration::from_nanos(8) {
                prop_assert!(!l.allows(next.checked_sub(Duration::from_nanos(8)).unwrap()));
            }
        }
    }
}
