//! Issue #206, RFC 4271 §10: "jitter SHOULD be applied to the timers
//! associated with [...] `KeepaliveTimer`, [...] and `ConnectRetryTimer`. [...]
//! multiplying the base value of the appropriate timer by a random factor,
//! which is uniformly distributed in the range from 0.75 to 1.0. A new random
//! value SHOULD be picked each time the timer is set."
//!
//! Every expected time is worked out by hand from that and the base values:
//! a third of the `HoldTime` for the `KeepaliveTimer` (§10), and the
//! configured `ConnectRetryTime`. The clock is paused, and the session's
//! draws are the test's own.

use proptest::prelude::*;
use tokio::time::Instant;

use super::failed_connection_log::{Dial, spawn_held_dials_with};
use super::*;
use crate::fsm::FsmOutput;
use crate::transport::{TimerJitter, spawn_with_jitter};

/// The draw that gives a factor of 1.0.
const FULL: u32 = 0;
/// The draw that gives a factor of 0.75.
const SHORTEST: u32 = u32::MAX;

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

/// Draws that alternate between the two ends of the range.
fn alternating() -> TimerJitter {
    let mut next = SHORTEST;
    TimerJitter::from_source(move || {
        next = !next;
        next
    })
}

// ── The factor ───────────────────────────────────────────────────────────────

/// Whether `wait` is `base` times a factor from 0.75 to 1.0. In whole
/// nanoseconds, so that it shares no rounding with the code.
fn in_range(base: Duration, wait: Duration) -> bool {
    wait <= base && wait.as_nanos() * 4 >= base.as_nanos() * 3
}

fn wait_for(draw: u32, base: Duration) -> Duration {
    TimerJitter::from_source(move || draw).apply(base, Duration::ZERO)
}

proptest! {
    /// Whatever the source gives, and for any interval a timer can have (a
    /// 16-bit number of seconds, or a caller's milliseconds).
    #[test]
    fn the_factor_is_from_three_quarters_to_one(
        draw in any::<u32>(),
        base in 1..=65_535_000_u64,
    ) {
        let wait = wait_for(draw, ms(base));
        prop_assert!(in_range(ms(base), wait), "{base} ms gave {wait:?}");
    }

    /// Evenly mapped: half way through the source's range is half way through
    /// the factor's, and so on, to within a nanosecond a second.
    #[test]
    fn the_draw_is_mapped_evenly(draw in any::<u32>()) {
        let taken_off = secs(400).saturating_sub(wait_for(draw, secs(400)));
        // A quarter of 400 s, times draw / u32::MAX.
        let expected = 100_000_000_000 * u128::from(draw) / u128::from(u32::MAX);
        prop_assert!(taken_off.as_nanos().abs_diff(expected) <= 400);
    }
}

#[test]
fn both_ends_of_the_range_are_reached() {
    assert_eq!(wait_for(FULL, secs(120)), secs(120));
    assert_eq!(wait_for(SHORTEST, secs(120)), secs(90));
}

#[test]
fn control_a_factor_out_of_range_is_caught() {
    let _mutant = activate(Mutant::JitterFactorOutOfRange);
    assert!(!in_range(secs(120), wait_for(SHORTEST, secs(120))));
}

/// The source every session of the daemon uses. Each quarter of the range
/// gets about a quarter of the draws; the chance that a uniform source fails
/// this is below 10^-60.
#[test]
fn the_random_source_covers_the_range_and_differs_between_sessions() {
    let waits = || -> Vec<Duration> {
        let mut jitter = TimerJitter::random();
        (0..4_000)
            .map(|_| jitter.apply(secs(100), Duration::ZERO))
            .collect()
    };
    let (one, other) = (waits(), waits());
    assert!(one.iter().all(|w| in_range(secs(100), *w)));
    let mut quarters = [0; 4];
    for wait in &one {
        let taken_off = secs(100).saturating_sub(*wait).as_millis();
        quarters[usize::try_from(taken_off / 6_250).unwrap().min(3)] += 1;
    }
    assert!(
        quarters.iter().all(|n| (600..1_400).contains(n)),
        "{quarters:?}"
    );
    assert_ne!(one, other);
}

// ── KeepaliveTimer ───────────────────────────────────────────────────────────

/// An Established session with the negotiated `hold` time.
async fn established(
    hold: u16,
    jitter: TimerJitter,
) -> (SpawnedSessionHandle, MockPeer, mpsc::Sender<UpdateMessage>) {
    let (mock, mut peer) = MockTransport::pair();
    let mut config = test_config();
    config.hold_time = hold;
    let mut handle = spawn_with_jitter(config, mock, jitter);
    handle.start().await;
    let BgpMessage::Open(mut open) = peer_open() else {
        unreachable!()
    };
    open.hold_time = hold;
    let updates = complete_handshake(&mut handle, &mut peer, BgpMessage::Open(open)).await;
    (handle, peer, updates)
}

/// The next KEEPALIVE, answered with the peer's own, so that the session's
/// `HoldTimer` does not expire.
async fn next_keepalive(peer: &mut MockPeer) -> Instant {
    let sent = peer.send_rx.recv().await;
    assert_eq!(sent, Some(BgpMessage::Keepalive));
    peer.recv_tx.send(Ok(BgpMessage::Keepalive)).unwrap();
    Instant::now()
}

/// The times between `n + 1` KEEPALIVEs in a row.
async fn keepalive_gaps(peer: &mut MockPeer, n: usize) -> Vec<Duration> {
    let mut gaps = vec![];
    let mut last = next_keepalive(peer).await;
    for _ in 0..n {
        let at = next_keepalive(peer).await;
        gaps.push(at - last);
        last = at;
    }
    gaps
}

/// The `KeepaliveTimer`'s base is 90 / 3 = 30 s; 30 × 0.75 = 22.5.
async fn redrawn_keepalive_gaps() -> bool {
    let (_handle, mut peer, _updates) = established(90, alternating()).await;
    let gaps = keepalive_gaps(&mut peer, 6).await;
    let (long, short) = (ms(30_000), ms(22_500));
    gaps == [long, short, long, short, long, short]
        || gaps == [short, long, short, long, short, long]
}

#[tokio::test(start_paused = true)]
async fn each_keepalive_has_a_new_factor() {
    assert!(redrawn_keepalive_gaps().await);
}

#[tokio::test(start_paused = true)]
async fn control_a_factor_drawn_once_is_caught_on_the_keepalive_timer() {
    let _mutant = activate(Mutant::JitterDrawnOnce);
    assert!(!redrawn_keepalive_gaps().await);
}

/// How long after the last of `n` UPDATEs, sent 10 s apart before any KEEPALIVE
/// is due, the KEEPALIVE comes.
async fn keepalive_after_updates(n: usize) -> Duration {
    let (_handle, mut peer, updates) = established(90, alternating()).await;
    for _ in 0..n {
        tokio::time::sleep(secs(10)).await;
        updates.send(announcement()).await.unwrap();
        let sent = peer.send_rx.recv().await;
        assert!(matches!(sent, Some(BgpMessage::Update(_))), "{sent:?}");
    }
    let last_update = Instant::now();
    next_keepalive(&mut peer).await - last_update
}

/// §8.2.2: sending an UPDATE "restarts its `KeepaliveTimer`", which is setting
/// it, so that draws a factor too: one UPDATE more moves the alternating draws
/// on by one.
#[tokio::test(start_paused = true)]
async fn an_update_restarts_the_keepalive_timer_with_a_new_factor() {
    let mut waits = vec![];
    for n in 1..=3 {
        waits.push(keepalive_after_updates(n).await);
    }
    waits.sort();
    let (long, short) = (ms(30_000), ms(22_500));
    assert!(
        waits == [short, long, long] || waits == [short, short, long],
        "{waits:?}"
    );
}

/// The gap at the shortest factor for each negotiated `HoldTime`, by hand:
/// a third of it, in whole seconds, times 0.75, but RFC 4271 §4.4 has
/// KEEPALIVEs sent no "more frequently than one per second".
async fn shortest_gaps() -> Vec<(u16, Duration)> {
    let mut gaps = vec![];
    for hold in [3, 4, 5, 6, 9, 90] {
        let (_handle, mut peer, _updates) =
            established(hold, TimerJitter::from_source(|| SHORTEST)).await;
        for gap in keepalive_gaps(&mut peer, 3).await {
            gaps.push((hold, gap));
        }
    }
    gaps.dedup();
    gaps
}

#[tokio::test(start_paused = true)]
async fn jitter_never_sends_more_than_one_keepalive_a_second() {
    assert_eq!(
        shortest_gaps().await,
        [
            (3, ms(1_000)),
            (4, ms(1_000)),
            (5, ms(1_000)),
            (6, ms(1_500)),
            (9, ms(2_250)),
            (90, ms(22_500)),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn control_a_keepalive_interval_under_a_second_is_caught() {
    let _mutant = activate(Mutant::KeepaliveJitterHasNoFloor);
    assert!(shortest_gaps().await.contains(&(3, ms(750))));
}

/// §4.4: "If the negotiated Hold Time interval is zero, then periodic
/// KEEPALIVE messages MUST NOT be sent." Nor does an UPDATE start the timer.
#[tokio::test(start_paused = true)]
async fn a_hold_time_of_zero_still_sends_no_keepalives() {
    let (_handle, mut peer, updates) = established(0, TimerJitter::from_source(|| SHORTEST)).await;
    updates.send(announcement()).await.unwrap();
    let sent = peer.send_rx.recv().await;
    assert!(matches!(sent, Some(BgpMessage::Update(_))), "{sent:?}");
    let quiet = tokio::time::timeout(secs(24 * 3600), peer.send_rx.recv()).await;
    assert!(quiet.is_err(), "sent {quiet:?}");
}

// ── ConnectRetryTimer ────────────────────────────────────────────────────────

/// The times between `n + 1` dials that nobody answers.
async fn dial_gaps(retry: Duration, jitter: TimerJitter, n: usize) -> Vec<Duration> {
    let mut config = test_config();
    config.connect_retry_time = retry;
    let (handle, mut dials) = spawn_held_dials_with(config, jitter);
    handle.start().await;
    let mut unanswered: Vec<Dial> = vec![dials.recv().await.unwrap()];
    let mut last = Instant::now();
    let mut gaps = vec![];
    for _ in 0..n {
        unanswered.push(dials.recv().await.unwrap());
        gaps.push(last.elapsed());
        last = Instant::now();
    }
    gaps
}

/// 120 × 0.75 = 90.
#[tokio::test(start_paused = true)]
async fn each_connect_retry_has_a_new_factor() {
    assert_eq!(
        dial_gaps(secs(120), alternating(), 4).await,
        [secs(120), secs(90), secs(120), secs(90)]
    );
}

#[tokio::test(start_paused = true)]
async fn control_a_factor_drawn_once_is_caught_on_the_connect_retry_timer() {
    let _mutant = activate(Mutant::JitterDrawnOnce);
    let gaps = dial_gaps(secs(120), alternating(), 4).await;
    assert_eq!(gaps, [secs(120); 4]);
}

/// §8.2.2: the value "SHOULD be sufficiently large to allow TCP
/// initialization"; [`MIN_CONNECT_RETRY_TIME`] holds after jitter too.
#[tokio::test(start_paused = true)]
async fn jitter_keeps_the_shortest_connect_retry_time() {
    for (retry, expected) in [(0, 1_000), (1_000, 1_000), (2_000, 1_500)] {
        let gaps = dial_gaps(ms(retry), TimerJitter::from_source(|| SHORTEST), 2).await;
        assert_eq!(gaps, [ms(expected); 2], "{retry} ms");
    }
}

// ── The other timers ─────────────────────────────────────────────────────────

/// How long after the peer's last message the session gives it up, with every
/// draw at the shortest factor. §6.5: "within the period specified in the Hold
/// Time field of the OPEN message".
async fn hold_expiry() -> Duration {
    let (_handle, mut peer, _updates) =
        established(90, TimerJitter::from_source(|| SHORTEST)).await;
    // The handshake took no time, so the peer's KEEPALIVE came now.
    let last_heard = Instant::now();
    loop {
        match peer.send_rx.recv().await.expect("the session ended") {
            BgpMessage::Keepalive => {}
            BgpMessage::Notification(n) => {
                assert_eq!(n.error, NotificationError::HoldTimerExpired);
                return last_heard.elapsed();
            }
            other => panic!("sent {other:?}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_hold_timer_gets_no_jitter() {
    assert_eq!(hold_expiry().await, secs(90));
}

#[tokio::test(start_paused = true)]
async fn control_jitter_on_the_hold_timer_is_caught() {
    let _mutant = activate(Mutant::JitterOnHoldTimer);
    assert_eq!(hold_expiry().await, ms(67_500));
}

/// §10 names neither the `HoldTimer`, the `IdleHoldTimer` nor RFC 9687's
/// `SendHoldTimer`: setting one draws nothing and takes the whole value,
/// started by the FSM or, for the `SendHoldTimer`, restarted by a message.
#[tokio::test(start_paused = true)]
async fn no_other_timer_draws_a_factor() {
    let drawn = || TimerJitter::from_source(|| panic!("a factor was drawn"));
    let now = Instant::now();

    let (mut session, _handle) = Session::<MockTransport>::new(test_config());
    session.jitter = drawn();
    session.execute(vec![
        FsmOutput::StartHoldTimer(secs(90)),
        FsmOutput::StartSendHoldTimer(secs(480)),
        FsmOutput::StartIdleHoldTimer,
    ]);
    for (timer, wait) in [
        (Timer::Hold, secs(90)),
        (Timer::SendHold, secs(480)),
        // The default policy's first `IdleHoldTime`.
        (Timer::IdleHold, secs(1)),
    ] {
        assert_eq!(session.deadlines.get(timer), Some(now + wait), "{timer:?}");
    }

    let (mut session, peer, _handle) = acking_session(secs(480));
    session.jitter = drawn();
    tokio::time::advance(secs(100)).await;
    peer.acknowledge(1);
    assert!(session.restart_send_hold_timer(true));
    assert_eq!(
        session.deadlines.get(Timer::SendHold),
        Some(now + secs(580))
    );
}
