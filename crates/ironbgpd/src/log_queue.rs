//! Log lines on their way to standard output (ADR-094, issue #623).
//!
//! Whoever logs a line only puts it in a queue in memory. One thread writes
//! the queue out, so a reader that stops reading (journald, a container
//! runtime, a pipe) blocks that thread and nothing else: no async worker, and
//! no holder of the state lock.
//!
//! - **The bound** is in bytes, [`LIMIT`] for the lines waiting and as much
//!   again for the ones being written. At the bound a line is dropped, counted
//!   in `ironbgpd_log_lines_dropped_total`, and reported in the log once the
//!   reader is back.
//! - **Severity** decides how much of the queue a line may use ([`room_for`]),
//!   so that a flood of INFO leaves room for a WARN, and one of WARN for an
//!   ERROR.
//! - **Whole lines.** A line is queued in one step and written by one thread,
//!   so lines never interleave. A line a failed write cut short is ended
//!   before the next one starts.
//! - **A panic on the writing thread** costs the lines it was writing: they are
//!   counted and reported as lost, and the thread carries on (ADR-098).
//! - **The end of the process.** [`LogQueue::flush`] waits for what has been
//!   logged to be written, up to a deadline.

use std::cell::{Cell, RefCell};
use std::io::{ErrorKind, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tracing::{Level, Metadata};
use tracing_subscriber::fmt::MakeWriter;

/// The most bytes of lines that wait to be written. It sets how long a stall
/// or a burst is ridden out without loss, nothing else: at any value of at
/// least one a line is written whole or dropped and counted. A line longer
/// than this is taken when no other is waiting.
pub(crate) const LIMIT: usize = 4 * 1024 * 1024;

/// The most that is written at a time. A blocking write returns only once all
/// of it is taken, so this is how much a slow reader must take before it is
/// seen to read. Linux's `PIPE_BUF`: a full pipe takes it as soon as one page
/// of it has been read.
const CHUNK: usize = 4096;

/// How long a writer that asked for back-pressure waits while the reader takes
/// nothing at all, before it goes on without (see [`with_back_pressure`]).
const STALLED: Duration = Duration::from_secs(1);

/// How long to leave an output that says it would block (standard output
/// shared with a process that made it non-blocking) before trying it again.
const WOULD_BLOCK_RETRY: Duration = Duration::from_millis(10);

/// How long the writing thread pauses after a panic, so that one that repeats
/// on every batch cannot keep a CPU busy. The queue rides the pause out.
const AFTER_PANIC: Duration = Duration::from_millis(500);

/// How much of a queue of `limit` bytes a line of `level` may fill: all of it
/// for ERROR, three quarters for WARN, half for the rest.
fn room_for(level: Level, limit: usize) -> usize {
    match level {
        Level::ERROR => limit,
        Level::WARN => limit / 4 * 3,
        _ => limit / 2,
    }
}

/// How much of it a line under back-pressure may fill: half of what its level
/// may. Such lines wait for room and refill it as soon as there is any, so a
/// level's whole room would stay full for as long as a batch logs, and a line
/// that does not wait (a peer going down, "ironbgpd stopped") would be dropped
/// with the reader in good health.
fn room_waiting_for(level: Level, limit: usize) -> usize {
    room_for(level, limit) / 2
}

/// Lines that were logged and not written.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Lost {
    /// Dropped because the queue was full.
    pub(crate) queue_full: u64,
    /// In a write that failed (a closed pipe, a full disk), or that the
    /// writing thread panicked in.
    pub(crate) write_failed: u64,
}

impl Lost {
    fn add(&mut self, other: Self) {
        self.queue_full += other.queue_full;
        self.write_failed += other.write_failed;
    }
}

/// What [`LogQueue::usage`] reports, for the metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Usage {
    /// Bytes logged and not yet written.
    pub(crate) waiting: u64,
    /// Since the daemon started.
    pub(crate) lost: Lost,
}

#[derive(Default)]
struct Queue {
    /// Whole lines, in the order they were logged.
    lines: Vec<u8>,
    /// Dropped since `lines` was last taken.
    dropped: u64,
    /// Bytes ever put in `lines`.
    queued: u64,
    /// Bytes of them dealt with: written, or lost to a failed write.
    done: u64,
    /// Moves whenever the output takes anything.
    progress: u64,
    /// `progress` when a line under back-pressure last gave up on the reader.
    /// Until it moves, the reader is still stalled, and no other such line
    /// waits for it: without this each batch's lines waited `STALLED` again,
    /// and a reader that stopped for a minute cost every batch a second
    /// (#709).
    stalled_at: Option<u64>,
    lost: Lost,
    /// The last batch was not all written.
    failing: bool,
}

pub(crate) struct LogQueue {
    limit: usize,
    queue: Mutex<Queue>,
    /// `lines` is no longer empty.
    arrived: Condvar,
    /// `progress`, `done` or the room in `lines` changed.
    moved: Condvar,
}

thread_local! {
    /// This thread waits for room rather than lose a line.
    static BACK_PRESSURE: Cell<bool> = const { Cell::new(false) };
}

/// Runs `log`, whose lines wait for room in the queue instead of being
/// dropped, as long as the log's reader keeps reading. Once it has taken
/// nothing for a second (`STALLED`) the rest of `log`'s lines are treated as
/// any other, and so are the lines of later calls until the reader takes
/// something again.
///
/// For a bulk of lines an operator asked for, written off the async workers
/// and with no lock held (the per-route lines of a batch, ADR-080): they are
/// produced faster than the journal takes them, and without this most would be
/// dropped with the reader in good health. They fill only part of the queue
/// ([`room_waiting_for`]), so that the lines of others still get in.
pub(crate) fn with_back_pressure(log: impl FnOnce()) {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            BACK_PRESSURE.set(self.0);
        }
    }
    let _restore = Restore(BACK_PRESSURE.replace(true));
    log();
}

thread_local! {
    /// This thread is in the queue's code; see [`in_use_here`].
    static IN_USE: Cell<bool> = const { Cell::new(false) };
}

/// Sets [`IN_USE`] for as long as it lives.
struct InUse(bool);

impl InUse {
    fn enter() -> Self {
        Self(IN_USE.replace(true))
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        IN_USE.set(self.0);
    }
}

/// Whether this thread holds the queue's lock, or is the one that empties the
/// queue. Asked by the panic hook, which runs before anything is unwound: such
/// a thread would wait for itself, or leave its report to a writer that may
/// not write again.
pub(crate) fn in_use_here() -> bool {
    IN_USE.get()
}

impl LogQueue {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            queue: Mutex::new(Queue {
                // All of it now, though untouched until it is used, so that no
                // line is kept waiting while the queue is copied to grow.
                lines: Vec::with_capacity(limit),
                ..Queue::default()
            }),
            arrived: Condvar::new(),
            moved: Condvar::new(),
        }
    }

    /// Nothing that runs under this lock can leave the queue half changed.
    /// Keep the first value for as long as the second.
    fn lock(&self) -> (InUse, MutexGuard<'_, Queue>) {
        let in_use = InUse::enter();
        let queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        (in_use, queue)
    }

    fn fits(&self, q: &Queue, level: Level, line: &[u8]) -> bool {
        let room = if BACK_PRESSURE.get() {
            room_waiting_for(level, self.limit)
        } else {
            room_for(level, self.limit)
        };
        q.lines.is_empty() || q.lines.len() + line.len() <= room
    }

    fn append(&self, mut q: MutexGuard<'_, Queue>, line: &[u8]) {
        let was_empty = q.lines.is_empty();
        q.lines.extend_from_slice(line);
        q.queued += line.len() as u64;
        drop(q);
        // The writing thread waits only while `lines` is empty.
        if was_empty {
            self.arrived.notify_one();
        }
    }

    /// Queues `line`, an ERROR, or returns false: there is no room, or the
    /// last write failed. Never waits for the output.
    pub(crate) fn offer(&self, line: &[u8]) -> bool {
        let (_in_use, q) = self.lock();
        let taken = !q.failing && self.fits(&q, Level::ERROR, line);
        if taken {
            self.append(q, line);
        }
        taken
    }

    /// Queues `line`, or drops and counts it. Never waits for the output,
    /// unless this thread is in [`with_back_pressure`].
    fn push(&self, level: Level, line: &[u8]) {
        let (_in_use, mut q) = self.lock();
        while BACK_PRESSURE.get() && !self.fits(&q, level, line) {
            let seen = q.progress;
            if q.stalled_at == Some(seen) {
                BACK_PRESSURE.set(false);
                break;
            }
            let (after, timed_out) =
                wait_while(&self.moved, q, Some(STALLED), |q| q.progress == seen);
            q = after;
            if timed_out {
                q.stalled_at = Some(seen);
                BACK_PRESSURE.set(false);
            }
        }
        if !self.fits(&q, level, line) {
            let lines = count_lines(line);
            q.dropped += lines;
            q.lost.queue_full += lines;
            return;
        }
        self.append(q, line);
    }

    /// Waits for lines and moves them into `batch`. Returns how many were
    /// dropped after the first of them was queued.
    fn take(&self, batch: &mut Vec<u8>) -> u64 {
        batch.clear();
        // One line longer than the limit must not keep its memory for good.
        batch.shrink_to(self.limit);
        let (_in_use, q) = self.lock();
        let (mut q, _) = wait_while(&self.arrived, q, None, |q| q.lines.is_empty());
        std::mem::swap(&mut q.lines, batch);
        q.progress += 1;
        self.moved.notify_all();
        std::mem::take(&mut q.dropped)
    }

    /// The output took something.
    fn progressed(&self) {
        self.lock().1.progress += 1;
        self.moved.notify_all();
    }

    /// `bytes` of lines are dealt with, `write_failed` lines of them lost.
    fn finished(&self, bytes: usize, write_failed: u64) {
        let (_in_use, mut q) = self.lock();
        q.done += bytes as u64;
        q.lost.write_failed += write_failed;
        q.failing = write_failed > 0;
        self.moved.notify_all();
    }

    /// The writing thread panicked with `write_failed` lines not written:
    /// everything it had taken is dealt with.
    fn abandoned(&self, write_failed: u64) {
        let (_in_use, mut q) = self.lock();
        q.done = q.queued - q.lines.len() as u64;
        q.lost.write_failed += write_failed;
        q.failing = true;
        self.moved.notify_all();
    }

    /// Waits until every line logged before this call has been written, or
    /// lost to a failed write, and whatever was dropped among them reported.
    /// False if that took longer than `within`.
    pub(crate) fn flush(&self, within: Duration) -> bool {
        let (_in_use, q) = self.lock();
        let last = q.queued;
        let (_q, timed_out) = wait_while(&self.moved, q, Some(within), |q| q.done < last);
        !timed_out
    }

    pub(crate) fn usage(&self) -> Usage {
        let (_in_use, q) = self.lock();
        Usage {
            waiting: q.queued - q.done,
            lost: q.lost,
        }
    }

    /// Writes the queue to `out` for as long as the process runs. `report`
    /// gives the line that says what was lost; it is written where the lines
    /// are missing, or as soon after as the output takes it.
    ///
    /// A panic ends only the batch it happened in. Without this, the first one
    /// would be the end of the log: nothing else empties the queue.
    pub(crate) fn write_to(&self, out: impl Write, report: impl Fn(Lost) -> Vec<u8>) -> ! {
        let _in_use = InUse::enter();
        let mut writing = Writing {
            out: Output { out, torn: false },
            batch: Vec::with_capacity(self.limit),
            written: 0,
            dropped: 0,
            failed: 0,
            unreported: Lost::default(),
        };
        loop {
            let batch = AssertUnwindSafe(|| self.write_batch(&mut writing, &report));
            if catch_unwind(batch).is_err() {
                self.abandoned(writing.give_up());
                std::thread::sleep(AFTER_PANIC);
            }
        }
    }

    fn write_batch<W: Write>(&self, w: &mut Writing<W>, report: impl Fn(Lost) -> Vec<u8>) {
        w.written = 0;
        w.dropped = self.take(&mut w.batch);
        // Lost to a write that failed, before these lines.
        w.out.report(&mut w.unreported, &report);
        let written = &mut w.written;
        let write_failed = w.out.write(&w.batch, |n| {
            *written += n;
            self.progressed();
        });
        // All of it is accounted for, should the report panic.
        w.written = w.batch.len();
        w.failed = write_failed;
        w.unreported.add(Lost {
            queue_full: std::mem::take(&mut w.dropped),
            write_failed,
        });
        w.out.report(&mut w.unreported, &report);
        self.finished(w.batch.len(), std::mem::take(&mut w.failed));
    }
}

/// What the writing thread is doing, kept apart from its stack so that a panic
/// does not lose it.
struct Writing<W> {
    out: Output<W>,
    batch: Vec<u8>,
    /// Bytes of `batch` the output took, or whose loss is in `unreported`.
    written: usize,
    /// Lines dropped after `batch`, not yet in `unreported`.
    dropped: u64,
    /// Lines of `batch` in `unreported`, not yet in the metric.
    failed: u64,
    unreported: Lost,
}

impl<W> Writing<W> {
    /// Counts what a panic left unwritten, to be reported with the next batch.
    /// Returns how many lines of the batch are to be added to the metric.
    fn give_up(&mut self) -> u64 {
        let write_failed = count_lines(&self.batch[self.written..]);
        self.unreported.add(Lost {
            queue_full: std::mem::take(&mut self.dropped),
            write_failed,
        });
        write_failed + std::mem::take(&mut self.failed)
    }
}

struct Output<W> {
    out: W,
    /// The last line written was cut short, by an error or a panic.
    torn: bool,
}

impl<W: Write> Output<W> {
    /// Writes `lines`, calling `progressed` with each number of bytes the
    /// output takes. Returns
    /// how many lines were not written whole: an error gives up on the rest,
    /// so an output that is gone costs one failed write each time.
    fn write(&mut self, lines: &[u8], mut progressed: impl FnMut(usize)) -> u64 {
        if self.torn && self.write_some(b"\n").is_err() {
            return count_lines(lines);
        }
        self.torn = false;
        let mut written = 0;
        while written < lines.len() {
            let chunk = &lines[written..lines.len().min(written + CHUNK)];
            let Ok(n) = self.write_some(chunk) else {
                return count_lines(&lines[written..]);
            };
            written += n;
            self.torn = lines[written - 1] != b'\n';
            progressed(n);
        }
        0
    }

    /// One write that took something.
    fn write_some(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        loop {
            match self.out.write(bytes) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(WOULD_BLOCK_RETRY);
                }
                result => return result,
            }
        }
    }

    /// Writes the report of `unreported`, if there is anything to report, and
    /// clears it once it is written.
    fn report(&mut self, unreported: &mut Lost, report: impl Fn(Lost) -> Vec<u8>) {
        if *unreported != Lost::default() && self.write(&report(*unreported), |_| {}) == 0 {
            *unreported = Lost::default();
        }
    }
}

/// Waits on `changed` while `condition` holds, for at most `within` if given.
/// Returns the guard, and whether the time ran out with `condition` still true.
///
/// Not [`Condvar::wait_while`] or [`Condvar::wait_timeout_while`]: once the
/// lock is poisoned (a panic while it was held, ADR-098) they return at the
/// first wake-up, whatever `condition` says, because each wait in their loop
/// returns the poison as an error. A flush would then end when the writing
/// thread took the lines, before it wrote them, and the process exit with them
/// unwritten.
fn wait_while<'a>(
    changed: &Condvar,
    mut q: MutexGuard<'a, Queue>,
    within: Option<Duration>,
    mut condition: impl FnMut(&Queue) -> bool,
) -> (MutexGuard<'a, Queue>, bool) {
    let deadline = within.map(|within| (Instant::now(), within));
    while condition(&q) {
        q = match deadline {
            None => changed.wait(q).unwrap_or_else(PoisonError::into_inner),
            Some((start, within)) => {
                let Some(left) = within.checked_sub(start.elapsed()) else {
                    return (q, true);
                };
                changed
                    .wait_timeout(q, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };
    }
    (q, false)
}

fn count_lines(text: &[u8]) -> u64 {
    text.split_inclusive(|byte| *byte == b'\n').count() as u64
}

thread_local! {
    /// While [`formatted`] runs: where its line goes instead of the queue.
    static OWN_LINE: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

/// The line `log` logs, formatted as every other line is, instead of queueing
/// it. Empty if the filter does not let it through.
pub(crate) fn formatted(log: impl FnOnce()) -> Vec<u8> {
    OWN_LINE.set(Some(Vec::new()));
    log();
    OWN_LINE.take().unwrap_or_default()
}

/// The line that says what was lost. Empty if the filter does not let a WARN
/// from this target through.
pub(crate) fn report_line(lost: Lost) -> Vec<u8> {
    formatted(|| {
        tracing::warn!(
            target: "ironbgpd::log",
            queue_full = lost.queue_full,
            write_failed = lost.write_failed,
            "log lines were lost: standard output was not read fast enough, or could not be written"
        );
    })
}

/// The `fmt` layer's way to the queue.
pub(crate) struct ToQueue(pub(crate) &'static LogQueue);

/// Writes one line to the queue. The `fmt` layer formats a line whole and
/// writes it with one call.
pub(crate) struct LineWriter {
    queue: &'static LogQueue,
    level: Level,
}

impl Write for LineWriter {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        let own = OWN_LINE.with_borrow_mut(|own| {
            own.as_mut()
                .map(|own| own.extend_from_slice(line))
                .is_some()
        });
        if !own {
            self.queue.push(self.level, line);
        }
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for ToQueue {
    type Writer = LineWriter;

    /// For a line of unknown level, which the `fmt` layer never asks for: as
    /// one that must not be lost.
    fn make_writer(&self) -> LineWriter {
        LineWriter {
            queue: self.0,
            level: Level::ERROR,
        }
    }

    fn make_writer_for(&self, meta: &Metadata<'_>) -> LineWriter {
        LineWriter {
            queue: self.0,
            level: *meta.level(),
        }
    }
}

#[cfg(test)]
impl LogQueue {
    /// Panics with the lock held, for the panic hook's tests.
    pub(crate) fn panic_with_the_lock_held(&self) -> ! {
        let (_in_use, _q) = self.lock();
        panic!("injected with the queue locked")
    }
}

#[cfg(test)]
#[path = "log_queue_tests.rs"]
mod tests;
