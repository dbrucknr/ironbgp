//! How long a session stays in Idle before it starts again by itself.
//!
//! RFC 4271 §8.1.1, Group 1: "If the BGP implementation supports
//! `AllowAutomaticStart`, the peer may be repeatedly restarted. Three other
//! options control the rate at which the automatic restart occurs:
//! `DampPeerOscillations`, `IdleHoldTime`, and the `IdleHoldTimer`." "`IdleHoldTime`
//! specifies the length of time the BGP peer is held in the Idle state prior
//! to allowing the next automatic restart." "An example of `DampPeerOscillations`
//! logic is an increase of the `IdleHoldTime` value if a BGP peer oscillates
//! connectivity (connected/disconnected) repeatedly within a time period."
//!
//! This session always damps (`DampPeerOscillations` is TRUE): each automatic
//! restart that follows a short-lived or failed session doubles the
//! `IdleHoldTime`, up to `IdleHoldPolicy::max`. A session that stays
//! Established for [`DAMPING_RESET_AFTER`] has not oscillated, so the next
//! restart waits `IdleHoldPolicy::initial` again.
//!
//! What counts is an attempt to recover the peer, not a connection: one that a
//! collision (§6.8) discards while the session carries on over the other adds
//! nothing, and if the other then fails too, the two are one failure (#611,
//! [`Damping::attempt_goes_on`]). The bound below counts the same way (#647).
//!
//! RFC 4486 §4 adds a bound for peers that refuse the session: "It is
//! RECOMMENDED that a BGP speaker behave as though the `DampPeerOscillations`
//! attribute [BGP-4] were true for this peer when re-trying a BGP connection
//! after the speaker receives a Cease NOTIFICATION message with a subcode of
//! "Administrative Shutdown", "Peer De-configured", "Connection Rejected", or
//! "Out of Resources". An implementation SHOULD impose an upper bound on the
//! number of consecutive automatic retries. Once this bound is reached, the
//! implementation would stop re-trying any BGP connections until some
//! administrative intervention". Here that intervention is a `ManualStart`.
//!
//! Pure: the caller passes the time in.

use std::num::NonZeroU32;
use std::time::Duration;

use tokio::time::Instant;

use crate::message::{CeaseError, NotificationError, NotificationMessage};

/// The shortest `IdleHoldTime`, whatever [`IdleHoldPolicy`] says.
///
/// Every failure enters Idle again, so a zero hold would let a peer that
/// refuses each session at once drive a busy loop of dials before damping
/// has doubled anything.
pub const MIN_IDLE_HOLD_TIME: Duration = Duration::from_secs(1);

/// How long a session must stay Established for the next automatic restart
/// to wait only `IdleHoldPolicy::initial` again.
///
/// A session that ends sooner counts as an oscillation (RFC 4271 §8.1.1:
/// "connected/disconnected repeatedly within a time period").
pub const DAMPING_RESET_AFTER: Duration = Duration::from_secs(60);

/// The automatic-restart policy of one session (RFC 4271 §8.1.1
/// `IdleHoldTime` with `DampPeerOscillations`, and RFC 4486 §4's retry bound).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleHoldPolicy {
    /// The `IdleHoldTime` before the first automatic restart after a stable
    /// session, and after a `ManualStart`. Raised to [`MIN_IDLE_HOLD_TIME`]
    /// if lower.
    pub initial: Duration,
    /// The largest `IdleHoldTime` damping grows to. Raised to `initial` if
    /// lower.
    pub max: Duration,
    /// RFC 4486 §4: the most consecutive automatic restarts after the peer
    /// ends the session with a Cease of subcode Administrative Shutdown, Peer
    /// De-configured, Connection Rejected or Out of Resources. Once that many
    /// have been made and the peer refuses again, the session stays in Idle
    /// until a `ManualStart`. An attempt with two colliding connections (RFC
    /// 4271 §6.8) is one, however many of them the peer refuses, and none if
    /// the session establishes over the other. `None` retries without bound.
    pub cease_retry_limit: Option<NonZeroU32>,
}

impl IdleHoldPolicy {
    /// Default `IdleHoldPolicy::initial`.
    pub const DEFAULT_INITIAL: Duration = Duration::from_secs(1);
    /// Default `IdleHoldPolicy::max`.
    pub const DEFAULT_MAX: Duration = Duration::from_secs(60);
    /// Default `IdleHoldPolicy::cease_retry_limit`.
    pub const DEFAULT_CEASE_RETRY_LIMIT: NonZeroU32 = NonZeroU32::new(10).unwrap();

    fn initial(&self) -> Duration {
        self.initial.max(MIN_IDLE_HOLD_TIME)
    }

    fn max(&self) -> Duration {
        self.max.max(self.initial())
    }
}

impl Default for IdleHoldPolicy {
    fn default() -> Self {
        Self {
            initial: Self::DEFAULT_INITIAL,
            max: Self::DEFAULT_MAX,
            cease_retry_limit: Some(Self::DEFAULT_CEASE_RETRY_LIMIT),
        }
    }
}

/// Whether `notification`, received from the peer, is one RFC 4486 §4 asks to
/// damp and bound retries after: a Cease with subcode Administrative Shutdown,
/// Peer De-configured, Connection Rejected or Out of Resources.
///
/// A Cease / Hard Reset is judged by the NOTIFICATION it carries: RFC 8538
/// §3.1, its data field holds the "`ErrCode`" and "Subcode" of the message it
/// wraps.
#[must_use]
pub fn refuses_retry(notification: &NotificationMessage) -> bool {
    let carried = notification.encapsulated().map(|(error, _)| error);
    matches!(
        carried.as_ref().unwrap_or(&notification.error),
        NotificationError::Cease(
            CeaseError::AdministrativeShutdown
                | CeaseError::PeerDeconfigured
                | CeaseError::ConnectionRejected
                | CeaseError::OutOfResources
        )
    )
}

/// The damping state of one session.
#[derive(Debug)]
pub(crate) struct Damping {
    policy: IdleHoldPolicy,
    /// The `IdleHoldTime` of the next automatic restart.
    next: Duration,
    /// When the current or last session reached Established, until the next
    /// automatic restart looks at it.
    established_at: Option<Instant>,
    /// Consecutive attempts ended by a Cease [`refuses_retry`] matches, since
    /// the last Established session or `ManualStart`.
    refused: u32,
    /// The peer has refused the current attempt on one connection, and it goes
    /// on over the other. If that fails too, whatever the reason, the attempt
    /// was refused.
    refused_already: bool,
    /// `next` and `refused` as they were before the last failure, for
    /// [`Self::attempt_goes_on`].
    before_failure: Option<(Duration, u32)>,
}

impl Damping {
    pub(crate) fn new(policy: IdleHoldPolicy) -> Self {
        Self {
            next: policy.initial(),
            policy,
            established_at: None,
            refused: 0,
            refused_already: false,
            before_failure: None,
        }
    }

    /// A `ManualStart`: the administrative intervention RFC 4486 §4 ends the
    /// retry bound with. Damping starts over too.
    pub(crate) fn manual_start(&mut self) {
        *self = Self::new(self.policy);
    }

    /// The session reached Established. Retries after it are no longer
    /// consecutive with those before.
    pub(crate) fn established(&mut self, now: Instant) {
        self.established_at = Some(now);
        self.refused = 0;
        self.refused_already = false;
        self.before_failure = None;
    }

    /// The session has gone to Idle and wants to start again by itself. The
    /// `IdleHoldTime` to wait, or `None` if RFC 4486 §4's bound is reached
    /// and it must stay in Idle until a `ManualStart`.
    ///
    /// `refused` is whether the session ended with a NOTIFICATION from the
    /// peer that [`refuses_retry`] matches.
    ///
    /// The answer is for an attempt that is over. One that can go on over the
    /// other connection of a collision is settled later: see
    /// [`Self::attempt_goes_on`].
    pub(crate) fn idle_hold(&mut self, now: Instant, refused: bool) -> Option<Duration> {
        if let Some(at) = self.established_at.take()
            && now.saturating_duration_since(at) >= DAMPING_RESET_AFTER
        {
            self.next = self.policy.initial();
        }
        self.before_failure = Some((self.next, self.refused));
        // Settled with this attempt, whichever way it ended.
        let refused_already = std::mem::take(&mut self.refused_already);
        if refused || refused_already {
            self.refused = self.refused.saturating_add(1);
        }
        if self.bound_reached() {
            return None;
        }
        let hold = self.next;
        self.next = self.next.saturating_mul(2).min(self.policy.max());
        Some(hold)
    }

    /// The peer has refused the current attempt on the connection that is not
    /// the session's own. The attempt goes on, and if it fails, whatever the
    /// reason, it was refused.
    pub(crate) fn refused_on_the_other_connection(&mut self) {
        self.refused_already = true;
    }

    /// The peer has refused the attempt whose failure [`Self::idle_hold`]
    /// counted last, on the connection that outlived it. The attempt then was
    /// a refused one, whichever connection ended first, and still one attempt.
    ///
    /// `false` if RFC 4486 §4's bound is reached with that. An attempt that
    /// has started since is the last, unless it reaches Established.
    ///
    /// A `ManualStart` or an Established session since then has reset more
    /// than that, and stands.
    pub(crate) fn failed_attempt_was_refused(&mut self) -> bool {
        if let Some((_, refused)) = self.before_failure
            && self.refused == refused
        {
            self.refused = self.refused.saturating_add(1);
        }
        !self.bound_reached()
    }

    fn bound_reached(&self) -> bool {
        self.policy
            .cease_retry_limit
            .is_some_and(|limit| self.refused > limit.get())
    }

    /// The attempt whose failure [`Self::idle_hold`] counted last has not
    /// failed after all: the session carries on over the other connection of a
    /// collision. Takes that failure back, and nothing before it. If the peer
    /// refused the attempt, that is remembered until it settles.
    ///
    /// A `ManualStart` since then has reset more than that, and stands.
    pub(crate) fn attempt_goes_on(&mut self) {
        if let Some((next, refused)) = self.before_failure.take() {
            self.next = next;
            self.refused_already = self.refused > refused;
            self.refused = refused;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn cease(subcode: CeaseError) -> NotificationMessage {
        NotificationMessage {
            error: NotificationError::Cease(subcode),
            data: vec![],
        }
    }

    /// RFC 4271 §8.1.1: "An example of `DampPeerOscillations` logic is an
    /// increase of the `IdleHoldTime` value if a BGP peer oscillates
    /// connectivity (connected/disconnected) repeatedly within a time
    /// period." Each restart with no stable session in between doubles the
    /// hold, up to the configured maximum.
    #[test]
    fn repeated_failures_double_the_hold_up_to_the_maximum() {
        let mut d = Damping::new(IdleHoldPolicy {
            initial: secs(1),
            max: secs(10),
            cease_retry_limit: None,
        });
        let now = Instant::now();
        let holds: Vec<_> = (0..6).map(|_| d.idle_hold(now, false).unwrap()).collect();
        assert_eq!(
            holds,
            [secs(1), secs(2), secs(4), secs(8), secs(10), secs(10)]
        );
    }

    /// A session that stayed Established for `DAMPING_RESET_AFTER` did not
    /// oscillate: the next restart is prompt again. One that ended sooner did.
    #[test]
    fn a_stable_session_resets_damping_and_a_short_one_does_not() {
        let mut d = Damping::new(IdleHoldPolicy::default());
        let t0 = Instant::now();
        for _ in 0..4 {
            d.idle_hold(t0, false);
        }
        d.established(t0);
        assert_eq!(
            d.idle_hold(t0 + DAMPING_RESET_AFTER - Duration::from_millis(1), false),
            Some(secs(16)),
            "a session shorter than DAMPING_RESET_AFTER is an oscillation"
        );
        d.established(t0);
        assert_eq!(
            d.idle_hold(t0 + DAMPING_RESET_AFTER, false),
            Some(IdleHoldPolicy::DEFAULT_INITIAL)
        );
    }

    /// The default first restart after a stable session is prompt, and the
    /// default maximum stays well inside a 120 s Restart Time: RFC 4724 §4.2,
    /// "If the session does not get re-established within the "Restart Time"
    /// that the peer advertised previously, the Receiving Speaker MUST delete
    /// all the stale routes from the peer that it is retaining."
    #[test]
    fn defaults_are_prompt_and_bounded() {
        let mut d = Damping::new(IdleHoldPolicy::default());
        let now = Instant::now();
        assert_eq!(d.idle_hold(now, false), Some(secs(1)));
        let worst = (0..20).filter_map(|_| d.idle_hold(now, false)).max();
        assert_eq!(worst, Some(secs(60)));
    }

    /// The hold is never below `MIN_IDLE_HOLD_TIME`, and a maximum below the
    /// initial value does not shorten it.
    #[test]
    fn zero_and_inverted_settings_are_raised() {
        let mut d = Damping::new(IdleHoldPolicy {
            initial: Duration::ZERO,
            max: Duration::ZERO,
            cease_retry_limit: None,
        });
        let now = Instant::now();
        assert_eq!(d.idle_hold(now, false), Some(MIN_IDLE_HOLD_TIME));
        assert_eq!(d.idle_hold(now, false), Some(MIN_IDLE_HOLD_TIME));
    }

    /// RFC 4486 §4: "An implementation SHOULD impose an upper bound on the
    /// number of consecutive automatic retries. Once this bound is reached,
    /// the implementation would stop re-trying any BGP connections until some
    /// administrative intervention". A limit of 3 allows three retries; the
    /// fourth refusal stops them, and a `ManualStart` lifts the bound.
    #[test]
    fn consecutive_refusals_stop_retries_until_a_manual_start() {
        let mut d = Damping::new(IdleHoldPolicy {
            cease_retry_limit: NonZeroU32::new(3),
            ..IdleHoldPolicy::default()
        });
        let now = Instant::now();
        for retry in 1..=3 {
            assert!(d.idle_hold(now, true).is_some(), "retry {retry}");
        }
        assert_eq!(d.idle_hold(now, true), None);
        assert_eq!(d.idle_hold(now, true), None, "stays stopped");
        d.manual_start();
        assert_eq!(
            d.idle_hold(now, true),
            Some(IdleHoldPolicy::DEFAULT_INITIAL)
        );
    }

    /// The bound counts *consecutive* retries: an Established session in
    /// between starts the count again. Failures of other kinds do not count
    /// towards it.
    #[test]
    fn the_bound_counts_only_consecutive_refusals() {
        let mut d = Damping::new(IdleHoldPolicy {
            cease_retry_limit: NonZeroU32::new(2),
            ..IdleHoldPolicy::default()
        });
        let now = Instant::now();
        assert!(d.idle_hold(now, true).is_some());
        assert!(d.idle_hold(now, false).is_some());
        assert!(d.idle_hold(now, true).is_some());
        d.established(now);
        assert!(d.idle_hold(now, true).is_some());
        assert!(d.idle_hold(now, true).is_some());
        assert_eq!(d.idle_hold(now, true), None);
    }

    /// #611: an attempt that goes on was counted too early. Only its own
    /// failure is taken back, not those before it, and not a reset since.
    #[test]
    fn an_attempt_that_goes_on_is_not_a_failure() {
        let mut d = Damping::new(IdleHoldPolicy::default());
        let now = Instant::now();
        for hold in [1, 2] {
            assert_eq!(d.idle_hold(now, false), Some(secs(hold)));
        }
        assert_eq!(d.idle_hold(now, false), Some(secs(4)));
        d.attempt_goes_on();
        assert_eq!(d.idle_hold(now, false), Some(secs(4)));
        assert_eq!(d.idle_hold(now, false), Some(secs(8)));
        d.manual_start();
        d.attempt_goes_on();
        assert_eq!(d.idle_hold(now, false), Some(secs(1)));
    }

    /// #647: the same for the bound. With a limit of 2, a refused attempt that
    /// goes on counts once when it is refused again or fails otherwise, not at
    /// all if it establishes, and can be the last one allowed.
    #[test]
    fn an_attempt_that_goes_on_is_refused_at_most_once() {
        let now = Instant::now();
        let policy = IdleHoldPolicy {
            cease_retry_limit: NonZeroU32::new(2),
            ..IdleHoldPolicy::default()
        };
        for refused_again in [true, false] {
            let mut d = Damping::new(policy);
            for retry in 1..=3 {
                // What it answers while the attempt can go on is provisional.
                let _ = d.idle_hold(now, true);
                d.attempt_goes_on();
                let retries = d.idle_hold(now, refused_again).is_some();
                assert_eq!(retries, retry <= 2, "{refused_again}, retry {retry}");
            }
        }
        let mut d = Damping::new(policy);
        for _ in 0..2 {
            assert!(d.idle_hold(now, true).is_some());
        }
        assert_eq!(d.idle_hold(now, true), None);
        d.attempt_goes_on();
        d.established(now);
        assert!(d.idle_hold(now, false).is_some(), "a plain loss");
        for _ in 0..2 {
            assert!(d.idle_hold(now, true).is_some());
        }
        assert_eq!(d.idle_hold(now, true), None);
    }

    /// A refusal remembered from one connection of an attempt is settled with
    /// that attempt, whether the other connection was refused or failed: it
    /// does not turn the next attempt's plain failure into a refusal.
    #[test]
    fn a_remembered_refusal_does_not_outlive_its_attempt() {
        let now = Instant::now();
        for refused_again in [true, false] {
            let mut d = Damping::new(IdleHoldPolicy {
                cease_retry_limit: NonZeroU32::new(1),
                ..IdleHoldPolicy::default()
            });
            assert!(d.idle_hold(now, true).is_some());
            d.attempt_goes_on();
            assert!(d.idle_hold(now, refused_again).is_some(), "one refusal");
            for _ in 0..3 {
                assert!(
                    d.idle_hold(now, false).is_some(),
                    "a plain failure is no refusal ({refused_again})"
                );
            }
        }
    }

    /// The connection that outlives a failed attempt is refused. With a limit
    /// of 1, the attempt counts as refused once: not again if it was refused
    /// already, and not at all after a `ManualStart` or a session.
    #[test]
    fn a_refusal_after_the_failure_counts_for_that_attempt_once() {
        let now = Instant::now();
        let new = || {
            Damping::new(IdleHoldPolicy {
                cease_retry_limit: NonZeroU32::new(1),
                ..IdleHoldPolicy::default()
            })
        };
        for refused in [true, false] {
            let mut d = new();
            assert!(d.idle_hold(now, refused).is_some());
            assert!(d.failed_attempt_was_refused(), "one refusal ({refused})");
            assert!(d.idle_hold(now, false).is_some(), "a plain failure");
            assert!(!d.failed_attempt_was_refused(), "the second refusal");
            // The attempt under way when it came was the last.
            assert_eq!(d.idle_hold(now, false), None);
        }
        for reset in [
            Damping::manual_start as fn(&mut Damping),
            |d: &mut Damping| d.established(Instant::now()),
        ] {
            let mut d = new();
            assert!(d.idle_hold(now, false).is_some());
            reset(&mut d);
            assert!(d.failed_attempt_was_refused());
            assert!(d.idle_hold(now, true).is_some(), "the first since");
            assert_eq!(d.idle_hold(now, true), None);
        }
    }

    /// Without a limit, refusals are damped but never stop retries.
    #[test]
    fn no_limit_never_stops() {
        let mut d = Damping::new(IdleHoldPolicy {
            cease_retry_limit: None,
            ..IdleHoldPolicy::default()
        });
        let now = Instant::now();
        assert!((0..1000).all(|_| d.idle_hold(now, true).is_some()));
    }

    /// A received Hold Timer Expired or FSM Error is kept with the peer's
    /// subcode (an unregistered one in `NotificationError::Unknown`), and is
    /// judged as subcode 0 is: neither starts the RFC 4486 §4 bound, alone or
    /// inside a Hard Reset.
    #[test]
    fn an_unregistered_hold_timer_or_fsm_subcode_refuses_retry_as_subcode_0_does() {
        let received = |code, subcode| NotificationMessage {
            error: NotificationError::from_codes(code, subcode),
            data: vec![],
        };
        for (code, subcode) in [(4, 0), (4, 1), (4, 255), (5, 0), (5, 4), (5, 255)] {
            let n = received(code, subcode);
            assert_eq!(n.error.codes(), (code, subcode));
            assert!(!refuses_retry(&n), "({code}, {subcode})");
            assert!(
                !refuses_retry(&n.into_hard_reset()),
                "Hard Reset wrapping ({code}, {subcode})"
            );
        }
    }

    /// RFC 4486 §4 names four subcodes; no other Cease, and no other error,
    /// starts the bound. RFC 8538 §3.1: a Hard Reset carries the "`ErrCode`"
    /// and "Subcode" of the message it wraps, which decides.
    #[test]
    fn only_the_four_rfc4486_subcodes_refuse_retry() {
        for subcode in [
            CeaseError::AdministrativeShutdown,
            CeaseError::PeerDeconfigured,
            CeaseError::ConnectionRejected,
            CeaseError::OutOfResources,
        ] {
            assert!(refuses_retry(&cease(subcode)), "{subcode:?}");
            assert!(
                refuses_retry(&cease(subcode).into_hard_reset()),
                "Hard Reset wrapping {subcode:?}"
            );
        }
        for subcode in [
            CeaseError::MaximumNumberOfPrefixesReached,
            CeaseError::AdministrativeReset,
            CeaseError::OtherConfigurationChange,
            CeaseError::ConnectionCollisionResolution,
            CeaseError::HardReset,
            CeaseError::BfdDown,
            CeaseError::Unknown(77),
        ] {
            assert!(!refuses_retry(&cease(subcode)), "{subcode:?}");
            assert!(
                !refuses_retry(&cease(subcode).into_hard_reset()),
                "Hard Reset wrapping {subcode:?}"
            );
        }
        assert!(!refuses_retry(&NotificationMessage {
            error: NotificationError::HoldTimerExpired,
            data: vec![],
        }));
        let hard_reset_of = |data: Vec<u8>| NotificationMessage {
            error: NotificationError::Cease(CeaseError::HardReset),
            data,
        };
        assert!(!refuses_retry(&hard_reset_of(vec![])), "empty Hard Reset");
        assert!(
            !refuses_retry(&hard_reset_of(vec![4, 0])),
            "Hard Reset of a non-Cease"
        );
    }
}
