//! Jitter on the `KeepaliveTimer` and the `ConnectRetryTimer`.
//!
//! RFC 4271 §10: "To minimize the likelihood that the distribution of BGP
//! messages by a given BGP speaker will contain peaks, jitter SHOULD be
//! applied to the timers associated with `MinASOriginationIntervalTimer`,
//! `KeepaliveTimer`, `MinRouteAdvertisementIntervalTimer`, and
//! `ConnectRetryTimer`. [...] The suggested default amount of jitter SHALL be
//! determined by multiplying the base value of the appropriate timer by a
//! random factor, which is uniformly distributed in the range from 0.75 to
//! 1.0. A new random value SHOULD be picked each time the timer is set."
//!
//! The section names no other timer of the session, so none of the others
//! (`HoldTimer`, RFC 9687 `SendHoldTimer`, `IdleHoldTimer`) gets any.

use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::BuildHasher as _;
use std::time::Duration;

/// How much of a timer's base value jitter can take off: the factor is from
/// `1.0 - MOST_TAKEN_OFF`, 0.75, to 1.0.
const MOST_TAKEN_OFF: f64 = 0.25;

/// The random factor RFC 4271 §10 has a session multiply its `KeepaliveTimer`
/// and `ConnectRetryTimer` by, picked anew each time one is set.
///
/// [`spawn`](super::spawn) and [`spawn_with`](super::spawn_with) use
/// [`TimerJitter::random`]. A test that needs exact times gives
/// [`spawn_with_jitter`](super::spawn_with_jitter) another source.
pub struct TimerJitter {
    source: Box<dyn FnMut() -> u32 + Send>,
    /// `Mutant::JitterDrawnOnce`: the factor drawn first.
    #[cfg(test)]
    first: Option<f64>,
}

impl TimerJitter {
    /// Factors from a generator of this value's own, seeded from the operating
    /// system's random source, so that sessions and daemons that start
    /// together do not stay in step. Not for secrets.
    #[must_use]
    pub fn random() -> Self {
        // `RandomState` is keyed from the operating system's random source,
        // and differently each time.
        let mut state = RandomState::new().hash_one(0_u8);
        Self::from_source(move || split_mix_64(&mut state))
    }

    /// Every timer gets its base value: a factor of 1.0.
    #[must_use]
    pub fn none() -> Self {
        Self::from_source(|| 0)
    }

    /// Factors from `source`, which is called once each time a timer is set.
    /// Its range is mapped evenly onto the factor's: 0 gives 1.0, and
    /// `u32::MAX` 0.75. So no source can give a factor outside the range.
    pub fn from_source(source: impl FnMut() -> u32 + Send + 'static) -> Self {
        Self {
            source: Box::new(source),
            #[cfg(test)]
            first: None,
        }
    }

    /// `base` multiplied by a new factor, but at least `floor`.
    pub(super) fn apply(&mut self, base: Duration, floor: Duration) -> Duration {
        base.mul_f64(self.factor()).max(floor)
    }

    fn factor(&mut self) -> f64 {
        let taken_off = f64::from((self.source)()) / f64::from(u32::MAX);
        let factor = 1.0 - MOST_TAKEN_OFF * taken_off;
        #[cfg(test)]
        {
            use crate::mutants::{Mutant, active};
            if active(Mutant::JitterFactorOutOfRange) {
                return 1.0 - 2.0 * MOST_TAKEN_OFF * taken_off;
            }
            if active(Mutant::JitterDrawnOnce) {
                return *self.first.get_or_insert(factor);
            }
        }
        factor
    }
}

impl fmt::Debug for TimerJitter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TimerJitter").finish_non_exhaustive()
    }
}

/// The high half of the next output of `SplitMix64` (Steele, Lea and Flood,
/// "Fast splittable pseudorandom number generators", 2014).
fn split_mix_64(state: &mut u64) -> u32 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    (z >> 32) as u32
}
