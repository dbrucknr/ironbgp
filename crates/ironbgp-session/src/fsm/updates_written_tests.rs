//! How a reader learns that the count has grown. The expectations are ADR-121
//! decision 4's: "It only grows, so a later value replaces an earlier one and
//! nothing queues. It wakes the daemon at most once until the daemon has read
//! it." And no wake-up may be lost, or a peer's routes would never be
//! reported.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::task::{Context, Wake, Waker};
use std::time::Duration;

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

/// The writer adds while the reader reads, over and over: the reader always
/// ends with everything. A lost wake-up would leave it waiting for good.
#[test]
fn a_reader_racing_the_writer_never_misses_the_last_growth() {
    const ROUNDS: u64 = 50_000;
    let written = UpdatesWritten::default();
    let (round_over, rounds) = mpsc::channel();
    let reader = written.clone();
    std::thread::spawn(move || {
        futures::executor::block_on(async {
            for round in 1..=ROUNDS {
                // Two a round, so that the second can meet the read of the
                // first.
                while reader.read() < 2 * round {
                    reader.changed().await;
                }
                let _ = round_over.send(());
            }
        });
    });
    for round in 1..=ROUNDS {
        written.add(1);
        written.add(1);
        rounds
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|e| panic!("round {round}: the reader was not woken: {e}"));
    }
    assert_eq!(written.read(), 2 * ROUNDS);
}
