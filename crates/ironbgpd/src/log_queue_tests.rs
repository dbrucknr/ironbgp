//! ADR-094's contract, judged at an output the test opens, closes and breaks:
//! what comes out, in what order, and what is counted when it cannot.

use std::sync::Arc;
use std::time::Instant;

use super::*;

/// Long enough for any wait that is going to end; a wait that fails is a
/// wait that never would.
const SOON: Duration = Duration::from_secs(20);

/// An output whose writes wait while it is closed and fail while it is broken.
#[derive(Clone, Default)]
struct Pipe(Arc<(Mutex<PipeState>, Condvar)>);

#[derive(Default)]
struct PipeState {
    closed: bool,
    /// A write is waiting for the pipe to open.
    blocked: bool,
    /// Errors for the next writes, before anything is taken.
    errors: Vec<ErrorKind>,
    /// The most bytes a write takes; 0 is no limit.
    at_most: usize,
    /// Writes still taken before the pipe closes again; 0 is no limit.
    closes_after: usize,
    /// Bytes still taken before every write fails.
    space: Option<usize>,
    writes: usize,
    /// The write that starts with this panics, once.
    panics_on: Option<&'static str>,
    text: Vec<u8>,
}

impl Pipe {
    fn closed() -> Self {
        let pipe = Self::default();
        pipe.set(|p| p.closed = true);
        pipe
    }

    fn set(&self, change: impl FnOnce(&mut PipeState)) {
        change(&mut self.0.0.lock().unwrap());
        self.0.1.notify_all();
    }

    fn get<T>(&self, read: impl FnOnce(&PipeState) -> T) -> T {
        read(&self.0.0.lock().unwrap())
    }

    /// Waits until the writing thread is stuck in a write.
    fn wait_until_blocked(&self) {
        let (state, changed) = &*self.0;
        let (_p, waited) = changed
            .wait_timeout_while(state.lock().unwrap(), SOON, |p| !p.blocked)
            .unwrap();
        assert!(!waited.timed_out(), "nothing was written");
    }

    /// Waits until the pipe has closed again (`closes_after`).
    fn wait_until_closed(&self) {
        let (state, changed) = &*self.0;
        let (_p, waited) = changed
            .wait_timeout_while(state.lock().unwrap(), SOON, |p| !p.closed)
            .unwrap();
        assert!(!waited.timed_out(), "nothing was taken");
    }

    fn lines(&self) -> Vec<String> {
        self.get(|p| String::from_utf8(p.text.clone()).unwrap())
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

impl Write for Pipe {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let (state, changed) = &*self.0;
        let mut p = state.lock().unwrap();
        p.writes += 1;
        while p.closed {
            p.blocked = true;
            changed.notify_all();
            p = changed.wait(p).unwrap();
        }
        p.blocked = false;
        if p.panics_on
            .is_some_and(|text| bytes.starts_with(text.as_bytes()))
        {
            p.panics_on = None;
            drop(p);
            panic!("injected in the log writer");
        }
        if !p.errors.is_empty() {
            return Err(p.errors.remove(0).into());
        }
        let mut n = bytes.len();
        if p.at_most > 0 {
            n = n.min(p.at_most);
        }
        if let Some(space) = p.space {
            if space == 0 {
                return Err(ErrorKind::StorageFull.into());
            }
            n = n.min(space);
            p.space = Some(space - n);
        }
        p.text.extend_from_slice(&bytes[..n]);
        if p.closes_after > 0 {
            p.closes_after -= 1;
            p.closed = p.closes_after == 0;
            changed.notify_all();
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A queue whose thread writes to `pipe` and reports losses as
/// `lost <queue_full> <write_failed>`.
fn queue(limit: usize, pipe: &Pipe) -> Arc<LogQueue> {
    let queue = Arc::new(LogQueue::new(limit));
    let (writing, out) = (Arc::clone(&queue), pipe.clone());
    std::thread::spawn(move || {
        writing.write_to(out, |lost| {
            format!("lost {} {}\n", lost.queue_full, lost.write_failed).into_bytes()
        });
    });
    queue
}

fn log(queue: &LogQueue, level: Level, line: &str) {
    queue.push(level, format!("{line}\n").as_bytes());
}

fn lost(queue_full: u64, write_failed: u64) -> Lost {
    Lost {
        queue_full,
        write_failed,
    }
}

/// With a reader that keeps up, every line comes out whole and each thread's
/// in order, whatever sizes the output takes them in.
#[test]
fn lines_from_many_threads_come_out_whole_and_in_order() {
    let pipe = Pipe::default();
    pipe.set(|p| p.at_most = 7);
    let queue = queue(LIMIT, &pipe);
    std::thread::scope(|threads| {
        for thread in 0..4 {
            let queue = &queue;
            threads.spawn(move || {
                for n in 0..500 {
                    log(queue, Level::INFO, &format!("{thread} {n}"));
                }
            });
        }
    });
    assert!(queue.flush(SOON));

    let lines = pipe.lines();
    assert_eq!(lines.len(), 2000);
    for thread in 0..4 {
        let of_thread: Vec<&String> = lines
            .iter()
            .filter(|l| l.starts_with(&format!("{thread} ")))
            .collect();
        let expected: Vec<String> = (0..500).map(|n| format!("{thread} {n}")).collect();
        assert!(of_thread.into_iter().eq(&expected), "thread {thread}");
    }
    assert_eq!(
        queue.usage(),
        Usage {
            waiting: 0,
            lost: Lost::default()
        }
    );
}

/// A stalled reader: logging never waits; INFO may fill half the queue, WARN
/// three quarters, ERROR all; what does not fit is counted; and when the
/// reader is back, the lines come out with the loss reported where it
/// happened, once.
#[test]
fn a_full_queue_drops_the_less_severe_first_counts_and_reports() {
    let pipe = Pipe::closed();
    let queue = queue(100, &pipe);
    log(&queue, Level::INFO, "writing..");
    pipe.wait_until_blocked();

    // Ten bytes a line.
    for (level, name) in [
        (Level::DEBUG, "debug"),
        (Level::INFO, "info"),
        (Level::WARN, "warn"),
        (Level::ERROR, "error"),
    ] {
        for n in 0..4 {
            log(&queue, level, &format!("{name:.<8}{n}"));
        }
    }
    // Half is 5 lines (4 DEBUG, 1 INFO), three quarters 7, all of it 10.
    let kept = [
        "debug...0",
        "debug...1",
        "debug...2",
        "debug...3",
        "info....0",
        "warn....0",
        "warn....1",
        "error...0",
        "error...1",
        "error...2",
    ];
    assert_eq!(
        queue.usage(),
        Usage {
            waiting: 110,
            lost: lost(6, 0)
        }
    );
    assert!(pipe.lines().is_empty());

    pipe.set(|p| p.closed = false);
    assert!(queue.flush(SOON));
    log(&queue, Level::INFO, "after");
    assert!(queue.flush(SOON));

    let mut expected = vec!["writing.."];
    expected.extend(kept);
    expected.extend(["lost 6 0", "after"]);
    assert_eq!(pipe.lines(), expected);
    assert_eq!(
        queue.usage(),
        Usage {
            waiting: 0,
            lost: lost(6, 0)
        }
    );
}

/// The limit decides how much is kept, never whether a line is whole or a
/// loss is counted: at a limit of one, a line is still written when none is
/// waiting, and dropped and counted when one is.
#[test]
fn a_limit_of_one_byte_still_writes_whole_lines_and_counts_the_rest() {
    let pipe = Pipe::closed();
    let queue = queue(1, &pipe);
    log(&queue, Level::DEBUG, "being written");
    pipe.wait_until_blocked();
    log(&queue, Level::DEBUG, "longer than the limit");
    log(&queue, Level::ERROR, "dropped");
    pipe.set(|p| p.closed = false);
    assert!(queue.flush(SOON));
    assert_eq!(
        pipe.lines(),
        ["being written", "longer than the limit", "lost 1 0"]
    );
}

/// `flush` waits for what was logged before it and gives up at its deadline.
#[test]
fn flush_waits_for_the_reader_but_not_past_its_deadline() {
    let pipe = Pipe::closed();
    let queue = queue(LIMIT, &pipe);
    assert!(queue.flush(SOON), "nothing logged, nothing to wait for");
    log(&queue, Level::INFO, "line");
    pipe.wait_until_blocked();

    let within = Duration::from_millis(50);
    let start = Instant::now();
    assert!(!queue.flush(within), "flushed into a closed pipe");
    assert!(start.elapsed() >= within, "gave up early");

    std::thread::scope(|threads| {
        let flushed = threads.spawn(|| {
            let flushed = queue.flush(SOON);
            (flushed, pipe.lines())
        });
        pipe.set(|p| p.closed = false);
        assert_eq!(flushed.join().unwrap(), (true, vec!["line".to_owned()]));
    });
}

/// A closed pipe or a full disk loses lines, counts them and costs one write
/// per batch (and one for the report); the report is made once writing works,
/// before the next lines.
#[test]
fn failed_writes_are_counted_and_reported_when_writing_works_again() {
    let pipe = Pipe::default();
    pipe.set(|p| p.space = Some(0));
    let queue = queue(LIMIT, &pipe);
    for line in ["one", "two"] {
        log(&queue, Level::INFO, line);
        assert!(queue.flush(SOON), "a failed write is the end of its lines");
    }
    assert_eq!(
        queue.usage(),
        Usage {
            waiting: 0,
            lost: lost(0, 2)
        }
    );
    // One batch and its report, then the report again, a batch and a report.
    assert_eq!(pipe.get(|p| p.writes), 5);

    pipe.set(|p| p.space = None);
    log(&queue, Level::INFO, "three");
    assert!(queue.flush(SOON));
    assert_eq!(pipe.lines(), ["lost 0 2", "three"]);
}

/// A failed write loses every line it held, and each is counted.
#[test]
fn each_line_of_a_failed_write_is_counted() {
    let pipe = Pipe::default();
    pipe.set(|p| p.space = Some(0));
    let queue = queue(LIMIT, &pipe);
    queue.push(Level::INFO, b"one\ntwo\nthree\n");
    assert!(queue.flush(SOON));
    assert_eq!(queue.usage().lost, lost(0, 3));
}

/// A line that a full disk cuts short is ended before the next one starts, so
/// the next one is whole. One that was whole is not followed by an empty line.
#[test]
fn a_line_cut_short_does_not_run_into_the_next() {
    for (space, expected) in [
        (6, vec!["abc", "de", "lost 0 1", "next"]),
        (4, vec!["abc", "lost 0 1", "next"]),
    ] {
        let pipe = Pipe::default();
        let queue = queue(LIMIT, &pipe);
        pipe.set(|p| p.space = Some(space));
        queue.push(Level::INFO, b"abc\ndefg\n");
        assert!(queue.flush(SOON));
        assert_eq!(queue.usage().lost, lost(0, 1));
        pipe.set(|p| p.space = None);
        log(&queue, Level::INFO, "next");
        assert!(queue.flush(SOON));
        assert_eq!(pipe.lines(), expected, "{space} bytes of space");
    }
}

/// While a cut-short line cannot even be ended, every line after it is lost
/// and counted.
#[test]
fn lines_after_one_cut_short_on_a_full_disk_are_counted() {
    let pipe = Pipe::default();
    pipe.set(|p| p.space = Some(2));
    let queue = queue(LIMIT, &pipe);
    for line in ["first", "second", "third"] {
        log(&queue, Level::INFO, line);
        assert!(queue.flush(SOON));
    }
    assert_eq!(queue.usage().lost, lost(0, 3));
    pipe.set(|p| p.space = None);
    log(&queue, Level::INFO, "next");
    assert!(queue.flush(SOON));
    assert_eq!(pipe.lines(), ["fi", "lost 0 3", "next"]);
}

/// An interrupted write, or one that would block, is made again: nothing is
/// lost.
#[test]
fn an_interrupted_write_is_made_again() {
    let pipe = Pipe::default();
    pipe.set(|p| {
        p.errors = vec![
            ErrorKind::WouldBlock,
            ErrorKind::Interrupted,
            ErrorKind::WouldBlock,
        ];
    });
    let queue = queue(LIMIT, &pipe);
    let start = Instant::now();
    log(&queue, Level::INFO, "line");
    assert!(queue.flush(SOON));
    assert_eq!(pipe.lines(), ["line"]);
    assert_eq!(pipe.get(|p| p.writes), 4);
    assert!(
        start.elapsed() >= 2 * WOULD_BLOCK_RETRY,
        "it was retried without a pause"
    );
}

/// Back-pressure: lines that overfill the queue many times over wait for a
/// reader that reads, and none is lost.
#[test]
fn back_pressure_loses_nothing_while_the_reader_reads() {
    let pipe = Pipe::default();
    pipe.set(|p| p.at_most = 64);
    let queue = queue(200, &pipe);
    with_back_pressure(|| {
        for n in 0..5000 {
            log(&queue, Level::DEBUG, &format!("line {n}"));
        }
    });
    assert!(!BACK_PRESSURE.get(), "it outlived its scope");
    assert!(queue.flush(SOON));
    assert_eq!(queue.usage().lost, Lost::default());
    let expected: Vec<String> = (0..5000).map(|n| format!("line {n}")).collect();
    assert_eq!(pipe.lines(), expected);
}

/// Lines that wait for room leave some for lines that do not: a batch that
/// logs as fast as the reader takes it must not cost the daemon's other lines
/// (ADR-094, "Per-route lines wait for a slow reader").
#[test]
fn lines_that_wait_leave_room_for_one_that_does_not() {
    let pipe = Pipe::closed();
    let queue = queue(400, &pipe);
    log(&queue, Level::INFO, "writing");
    pipe.wait_until_blocked();
    std::thread::scope(|threads| {
        threads.spawn(|| {
            with_back_pressure(|| {
                for n in 0..100 {
                    log(&queue, Level::DEBUG, &format!("route {n:04}"));
                }
            });
        });
        // The batch has queued all it may once it stops adding.
        let mut before = 0;
        loop {
            std::thread::sleep(STALLED / 20);
            let waiting = queue.usage().waiting;
            if waiting == before && waiting > 8 {
                break;
            }
            before = waiting;
        }
        log(&queue, Level::INFO, "ironbgpd stopped");
        pipe.set(|p| p.closed = false);
    });
    assert!(queue.flush(SOON));
    assert_eq!(queue.usage().lost, Lost::default());
    let lines = pipe.lines();
    assert_eq!(lines.len(), 102);
    assert!(lines.contains(&"ironbgpd stopped".to_owned()));
}

/// With a reader that has stopped, back-pressure waits once, for `STALLED`,
/// and the rest of the lines are dropped and counted without waiting.
#[test]
fn back_pressure_gives_up_on_a_reader_that_has_stopped() {
    let pipe = Pipe::closed();
    let queue = queue(20, &pipe);
    log(&queue, Level::DEBUG, "writing");
    pipe.wait_until_blocked();
    let start = Instant::now();
    with_back_pressure(|| {
        for n in 0..100 {
            log(&queue, Level::DEBUG, &format!("line {n:04}"));
        }
    });
    let waited = start.elapsed();
    assert!(waited >= STALLED, "did not wait: {waited:?}");
    assert!(waited < 10 * STALLED, "waited for each line: {waited:?}");
    assert_eq!(queue.usage().lost, lost(99, 0));
}

/// Once back-pressure has given up on a stalled reader, later calls do not
/// wait for it again until it takes something: each batch of per-route lines
/// waited a second of its own, so a reader stalled for a minute cost every
/// batch a second and filled the API's in-flight slots (#709).
#[test]
fn back_pressure_gives_up_on_a_stalled_reader_once_and_not_per_call() {
    let pipe = Pipe::closed();
    let queue = queue(20, &pipe);
    log(&queue, Level::DEBUG, "writing");
    pipe.wait_until_blocked();
    let first = Instant::now();
    with_back_pressure(|| log(&queue, Level::DEBUG, "line 0001"));
    with_back_pressure(|| log(&queue, Level::DEBUG, "line 0002"));
    assert!(first.elapsed() >= STALLED, "the first call did not wait");
    let later = Instant::now();
    for n in 0..5 {
        with_back_pressure(|| log(&queue, Level::DEBUG, &format!("line {n:04}")));
    }
    let waited = later.elapsed();
    assert!(waited < STALLED / 2, "later calls waited again: {waited:?}");
    assert_eq!(queue.usage().lost, lost(6, 0));

    // Once the reader takes something, back-pressure holds again: a reader
    // that reads loses nothing.
    pipe.set(|p| p.closed = false);
    assert!(queue.flush(SOON));
    with_back_pressure(|| {
        for n in 0..50 {
            log(&queue, Level::DEBUG, &format!("again {n:04}"));
        }
    });
    assert!(queue.flush(SOON));
    assert_eq!(queue.usage().lost, lost(6, 0));
}

/// A reader that takes longer than `STALLED` over what is ahead of a line is
/// still a reader: each chunk it takes is progress, and the line waits for it.
#[test]
fn back_pressure_outlasts_a_slow_reader() {
    const CHUNKS: usize = 15;
    let between_chunks = STALLED / 10;
    let pipe = Pipe::closed();
    let queue = queue(2 * CHUNK, &pipe);
    let line = "x".repeat(CHUNK - 1);
    log(&queue, Level::INFO, &vec![line.as_str(); CHUNKS].join("\n"));
    pipe.wait_until_blocked();
    // Waiting behind it: half the queue, so no room for another INFO line.
    log(&queue, Level::INFO, &line);

    std::thread::scope(|threads| {
        let logged = threads.spawn(|| {
            let start = Instant::now();
            with_back_pressure(|| log(&queue, Level::INFO, "last"));
            start.elapsed()
        });
        for _ in 0..CHUNKS {
            std::thread::sleep(between_chunks);
            pipe.set(|p| {
                p.closes_after = 1;
                p.closed = false;
            });
            pipe.wait_until_closed();
        }
        pipe.set(|p| p.closed = false);
        assert!(logged.join().unwrap() > STALLED, "the wait was too short");
    });
    assert!(queue.flush(SOON));
    assert_eq!(queue.usage().lost, Lost::default());
    assert_eq!(pipe.lines().len(), CHUNKS + 2);
}

/// A line waiting for room gets in when the lines ahead of it are taken to be
/// written, before the output takes any of them. An output that then pauses
/// must not be counted as a reader that has stopped, and the thread's next
/// lines dropped. The test takes the lines itself: a writing thread would also
/// report what its output took, and hide whether taking them counted.
#[test]
fn back_pressure_ends_when_the_waiting_lines_are_taken() {
    let queue = LogQueue::new(20);
    log(&queue, Level::INFO, "waiting..");
    std::thread::scope(|threads| {
        let logged = threads.spawn(|| {
            let mut still_waits_for_room = false;
            with_back_pressure(|| {
                log(&queue, Level::INFO, "next");
                still_waits_for_room = BACK_PRESSURE.get();
            });
            still_waits_for_room
        });
        // Lets the line start to wait. If it has not, this test shows less,
        // and still passes.
        std::thread::sleep(STALLED / 10);
        let mut batch = Vec::new();
        queue.take(&mut batch);
        assert_eq!(batch, b"waiting..\n");
        assert!(logged.join().unwrap(), "the reader was given up on");
    });
    assert_eq!(queue.lock().1.lines, b"next\n");
    assert_eq!(queue.usage().lost, lost(0, 0));
}

/// A reader that keeps reading, however slowly, is not one that has stopped,
/// also on a real pipe: there a blocking write returns only once the pipe has
/// taken all of it, so a large one would hide the reader's progress for as
/// long as it lasts.
#[test]
fn back_pressure_outlasts_a_slow_reader_of_a_real_pipe() {
    use std::io::Read as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    const LINES: usize = 320;
    const LINE: usize = 1024;
    let (mut reader, writer) = std::io::pipe().unwrap();
    // Room for 64 of these lines at INFO, so most of them have to wait.
    let queue = Arc::new(LogQueue::new(128 * LINE));
    let writing = Arc::clone(&queue);
    std::thread::spawn(move || writing.write_to(writer, |_| b"lost\n".to_vec()));
    let logged = AtomicBool::new(false);
    std::thread::scope(|threads| {
        threads.spawn(|| {
            with_back_pressure(|| {
                for _ in 0..LINES {
                    log(&queue, Level::INFO, &"x".repeat(LINE - 1));
                }
            });
            logged.store(true, Ordering::Relaxed);
        });
        // 4 KiB ten times in the time after which a reader is given up on.
        let mut taken = 0;
        let mut page = [0; 4096];
        while taken < LINES * LINE && queue.usage().lost == lost(0, 0) {
            if !logged.load(Ordering::Relaxed) {
                std::thread::sleep(STALLED / 10);
            }
            taken += reader.read(&mut page).unwrap();
        }
        assert_eq!(queue.usage().lost, lost(0, 0), "after {taken} bytes");
    });
}

/// A panic on the writing thread costs what it had not written of its batch,
/// counted and reported like any loss, and not the log: later lines come out,
/// a line cut short is ended first, and nothing counts as still waiting. Until
/// a batch has been written again the queue takes no panic report (ADR-098).
#[test]
fn a_panic_of_the_writing_thread_costs_one_batch() {
    let pipe = Pipe::closed();
    let queue = queue(LIMIT, &pipe);
    log(&queue, Level::INFO, "before");
    pipe.wait_until_blocked();
    // One batch. The output takes 15 bytes of it, then panics.
    log(&queue, Level::INFO, "whole line");
    log(&queue, Level::INFO, "torn line");
    log(&queue, Level::INFO, "not begun");
    pipe.set(|p| {
        p.closed = false;
        p.at_most = 15;
        p.panics_on = Some(" line\nnot begun");
    });
    assert!(queue.flush(SOON));
    let after = Usage {
        waiting: 0,
        lost: lost(0, 2),
    };
    assert_eq!(queue.usage(), after);
    assert!(!queue.offer(b"a report\n"));

    log(&queue, Level::INFO, "after");
    assert!(queue.flush(SOON));
    assert_eq!(
        pipe.lines(),
        ["before", "whole line", "torn", "lost 0 2", "after"]
    );
    assert_eq!(queue.usage(), after);
    assert!(queue.offer(b"a report\n"));
    assert!(queue.flush(SOON));
    assert_eq!(pipe.lines().last().unwrap(), "a report");
}

/// A line logged while the batch that panics is being written is not part of
/// it: it still counts as waiting, and a flush waits until it is written.
#[test]
fn a_line_that_waits_behind_a_panic_is_still_flushed() {
    let pipe = Pipe::closed();
    let queue = queue(LIMIT, &pipe);
    log(&queue, Level::INFO, "panics");
    pipe.wait_until_blocked();
    log(&queue, Level::INFO, "waits");
    pipe.set(|p| {
        p.panics_on = Some("panics");
        p.closed = false;
    });
    assert!(queue.flush(SOON));
    assert_eq!(pipe.lines(), ["lost 0 1", "waits"]);
    assert_eq!(
        queue.usage(),
        Usage {
            waiting: 0,
            lost: lost(0, 1)
        }
    );
}

/// The output fails, then panics with the report of that loss half written: the
/// loss is counted and reported once, and the report is written again on a line
/// of its own.
#[test]
fn a_panic_in_the_loss_report_counts_nothing_twice() {
    let pipe = Pipe::default();
    pipe.set(|p| {
        p.errors = vec![ErrorKind::StorageFull];
        p.at_most = 5;
        p.panics_on = Some("0 1");
    });
    let queue = queue(LIMIT, &pipe);
    log(&queue, Level::INFO, "gone");
    assert!(queue.flush(SOON));
    let after = Usage {
        waiting: 0,
        lost: lost(0, 1),
    };
    assert_eq!(queue.usage(), after);
    log(&queue, Level::INFO, "after");
    assert!(queue.flush(SOON));
    assert_eq!(pipe.lines(), ["lost ", "lost 0 1", "after"]);
    assert_eq!(queue.usage(), after);
}

/// `offer` takes a line as an ERROR is taken, up to all of the queue, and
/// refuses the next without counting it as lost or waiting.
#[test]
fn an_offered_line_is_taken_whole_or_refused() {
    let pipe = Pipe::closed();
    let queue = queue(20, &pipe);
    log(&queue, Level::INFO, "writing..");
    pipe.wait_until_blocked();
    assert!(queue.offer(b"123456789\n"));
    assert!(queue.offer(b"123456789\n"));
    assert!(!queue.offer(b"\n"));
    assert_eq!(
        queue.usage(),
        Usage {
            waiting: 30,
            lost: lost(0, 0)
        }
    );
}

/// The mark the panic hook goes by lasts as long as the lock, no longer.
#[test]
fn a_thread_is_marked_while_it_holds_the_lock() {
    let queue = LogQueue::new(LIMIT);
    assert!(!in_use_here());
    let held = queue.lock();
    assert!(in_use_here());
    drop(held);
    assert!(!in_use_here());
    log(&queue, Level::INFO, "a line");
    assert!(!in_use_here());
}

/// After a panic with the queue's lock held, a flush still waits for the lines
/// to be written (ADR-098: the log goes on). `Condvar::wait_timeout_while`
/// returns at the first wake-up once the lock is poisoned, so a flush ended as
/// soon as the writing thread took the lines or wrote part of them, and the
/// process exited with the rest unwritten.
///
/// There is no writing thread: the line stays queued, and the test wakes the
/// flush as the writing thread does, with each piece of progress, until the
/// flush ends.
#[test]
fn after_a_panic_with_the_lock_held_a_flush_still_waits_for_the_lines() {
    let queue = LogQueue::new(LIMIT);
    let panicked = std::panic::catch_unwind(AssertUnwindSafe(|| {
        queue.panic_with_the_lock_held();
    }));
    assert!(panicked.is_err());
    assert!(
        queue.queue.is_poisoned(),
        "the control: the lock is poisoned"
    );
    log(&queue, Level::INFO, "not written");

    let within = Duration::from_millis(200);
    let (flushed, took) = std::thread::scope(|threads| {
        let flush = threads.spawn(|| {
            let start = Instant::now();
            (queue.flush(within), start.elapsed())
        });
        while !flush.is_finished() {
            queue.progressed();
            std::thread::yield_now();
        }
        flush.join().unwrap()
    });
    assert!(!flushed, "flushed a line nothing wrote, after {took:?}");
    assert!(took >= within, "gave up early");
    assert_eq!(queue.usage().waiting, "not written\n".len() as u64);
}
