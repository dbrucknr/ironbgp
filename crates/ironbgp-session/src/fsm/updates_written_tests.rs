//! How a reader learns that the count has grown. The expectations are ADR-121
//! decision 4's: "It only grows, so a later value replaces an earlier one and
//! nothing queues. It wakes the daemon at most once until the daemon has read
//! it." And no wake-up may be lost, or a peer's routes would never be
//! reported.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Wake, Waker};

use futures::FutureExt;

use super::UpdatesWritten;

/// Counts the times it is woken.
#[derive(Default)]
struct Wakes(AtomicUsize);

impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn is_ready(written: &UpdatesWritten) -> bool {
    written.changed().now_or_never().is_some()
}

#[test]
fn a_reader_is_woken_once_until_it_has_read() {
    let written = UpdatesWritten::default();
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut cx = Context::from_waker(&waker);
    let woken = || wakes.0.load(Ordering::SeqCst);

    {
        let mut waiting = pin!(written.changed());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        for _ in 0..3 {
            written.add(2);
        }
        assert_eq!(woken(), 1);
        assert!(waiting.as_mut().poll(&mut cx).is_ready());
    }
    // It waits again without having read: no wake-up, whatever is written.
    {
        let mut waiting = pin!(written.changed());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        written.add(1);
        assert_eq!(woken(), 1);
    }
    // One read gets all of it, and the next growth wakes again.
    assert_eq!(written.read(), 7);
    let mut waiting = pin!(written.changed());
    assert!(waiting.as_mut().poll(&mut cx).is_pending());
    written.add(1);
    assert_eq!(woken(), 2);
    assert!(waiting.as_mut().poll(&mut cx).is_ready());
    assert_eq!(written.read(), 8);
}

#[test]
fn growth_nobody_waited_for_is_not_lost() {
    let written = UpdatesWritten::default();
    assert!(!is_ready(&written), "nothing has been written");
    written.add(1);
    assert!(is_ready(&written));
}

/// A reader that looked without waiting knows the count already.
#[test]
fn growth_already_read_wakes_nobody() {
    let written = UpdatesWritten::default();
    written.add(1);
    assert_eq!(written.read(), 1);
    assert!(!is_ready(&written));
    written.add(1);
    assert!(is_ready(&written));
}

/// `select!` drops the futures that lose.
#[test]
fn a_wake_up_given_to_a_dropped_wait_goes_to_the_next() {
    let written = UpdatesWritten::default();
    {
        let mut waiting = pin!(written.changed());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        written.add(1);
    }
    assert!(is_ready(&written));
}

#[test]
fn only_handles_on_one_count_are_equal() {
    let written = UpdatesWritten::default();
    assert_eq!(written, written.clone());
    assert_ne!(written, UpdatesWritten::default());
}

/// The writer adds one at the moment the reader reads, over and over. Whenever
/// the read missed it, a wake-up must be waiting: with none, the reader would
/// not look again until something else is written, which may be never.
#[test]
fn a_read_that_misses_an_addition_is_followed_by_a_wake_up() {
    const ROUNDS: u64 = 100_000;
    let written = UpdatesWritten::default();
    let (started, added) = (AtomicU64::new(0), AtomicU64::new(0));
    // Spins, since a thread that has to be woken comes too late to meet the
    // other one. Yields, in case there is only one CPU.
    let reach = |step: &AtomicU64, round| {
        let mut spins = 0_u32;
        while step.load(Ordering::Acquire) < round {
            spins += 1;
            if spins.is_multiple_of(1000) {
                std::thread::yield_now();
            }
            std::hint::spin_loop();
        }
    };
    std::thread::scope(|threads| {
        threads.spawn(|| {
            for round in 1..=ROUNDS {
                reach(&started, round);
                written.add(1);
                added.store(round, Ordering::Release);
            }
        });
        let mut lost = 0;
        for round in 1..=ROUNDS {
            started.store(round, Ordering::Release);
            // The other thread sees that a little later: read at different
            // moments after it.
            for _ in 0..round % 64 {
                std::hint::spin_loop();
            }
            let seen = written.read();
            reach(&added, round);
            if seen < round && !is_ready(&written) {
                lost += 1;
            }
            assert_eq!(written.read(), round);
        }
        // Judged at the end, so that the writer is never left waiting.
        assert_eq!(lost, 0, "additions neither read nor announced");
    });
}
