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
//! - **The end of the process.** [`LogQueue::flush`] waits for what has been
//!   logged to be written, up to a deadline.

use std::cell::{Cell, RefCell};
use std::io::{ErrorKind, Write};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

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

/// How much of a queue of `limit` bytes a line of `level` may fill: all of it
/// for ERROR, three quarters for WARN, half for the rest.
fn room_for(level: Level, limit: usize) -> usize {
    match level {
        Level::ERROR => limit,
        Level::WARN => limit / 4 * 3,
        _ => limit / 2,
    }
}

/// Lines that were logged and not written.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Lost {
    /// Dropped because the queue was full.
    pub(crate) queue_full: u64,
    /// In a write that failed (a closed pipe, a full disk).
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
    lost: Lost,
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
/// any other.
///
/// For a bulk of lines an operator asked for, written off the async workers
/// and with no lock held (the per-route lines of a batch, ADR-080): they are
/// produced faster than the journal takes them, and without this most would be
/// dropped with the reader in good health.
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
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `line`, or drops and counts it. Never waits for the output,
    /// unless this thread is in [`with_back_pressure`].
    fn push(&self, level: Level, line: &[u8]) {
        let fits = |q: &Queue| {
            q.lines.is_empty() || q.lines.len() + line.len() <= room_for(level, self.limit)
        };
        let mut q = self.lock();
        while BACK_PRESSURE.get() && !fits(&q) {
            let seen = q.progress;
            let (after, waited) = self
                .moved
                .wait_timeout_while(q, STALLED, |q| q.progress == seen)
                .unwrap_or_else(PoisonError::into_inner);
            q = after;
            if waited.timed_out() {
                BACK_PRESSURE.set(false);
            }
        }
        if !fits(&q) {
            let lines = count_lines(line);
            q.dropped += lines;
            q.lost.queue_full += lines;
            return;
        }
        let was_empty = q.lines.is_empty();
        q.lines.extend_from_slice(line);
        q.queued += line.len() as u64;
        drop(q);
        // The writing thread waits only while `lines` is empty.
        if was_empty {
            self.arrived.notify_one();
        }
    }

    /// Waits for lines and moves them into `batch`. Returns how many were
    /// dropped after the first of them was queued.
    fn take(&self, batch: &mut Vec<u8>) -> u64 {
        batch.clear();
        // One line longer than the limit must not keep its memory for good.
        batch.shrink_to(self.limit);
        let mut q = self
            .arrived
            .wait_while(self.lock(), |q| q.lines.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::swap(&mut q.lines, batch);
        q.progress += 1;
        self.moved.notify_all();
        std::mem::take(&mut q.dropped)
    }

    /// The output took something.
    fn progressed(&self) {
        self.lock().progress += 1;
        self.moved.notify_all();
    }

    /// `bytes` of lines are dealt with, `write_failed` lines of them lost.
    fn finished(&self, bytes: usize, write_failed: u64) {
        let mut q = self.lock();
        q.done += bytes as u64;
        q.lost.write_failed += write_failed;
        self.moved.notify_all();
    }

    /// Waits until every line logged before this call has been written, or
    /// lost to a failed write, and whatever was dropped among them reported.
    /// False if that took longer than `within`.
    pub(crate) fn flush(&self, within: Duration) -> bool {
        let q = self.lock();
        let last = q.queued;
        let (_q, waited) = self
            .moved
            .wait_timeout_while(q, within, |q| q.done < last)
            .unwrap_or_else(PoisonError::into_inner);
        !waited.timed_out()
    }

    pub(crate) fn usage(&self) -> Usage {
        let q = self.lock();
        Usage {
            waiting: q.queued - q.done,
            lost: q.lost,
        }
    }

    /// Writes the queue to `out` for as long as the process runs. `report`
    /// gives the line that says what was lost; it is written where the lines
    /// are missing, or as soon after as the output takes it.
    pub(crate) fn write_to(&self, out: impl Write, report: impl Fn(Lost) -> Vec<u8>) -> ! {
        let mut out = Output { out, torn: false };
        let mut batch = Vec::with_capacity(self.limit);
        let mut unreported = Lost::default();
        loop {
            let dropped = self.take(&mut batch);
            // Lost to a write that failed, before these lines.
            out.report(&mut unreported, &report);
            let write_failed = out.write(&batch, || self.progressed());
            unreported.add(Lost {
                queue_full: dropped,
                write_failed,
            });
            out.report(&mut unreported, &report);
            self.finished(batch.len(), write_failed);
        }
    }
}

struct Output<W> {
    out: W,
    /// The last line written was cut short by an error.
    torn: bool,
}

impl<W: Write> Output<W> {
    /// Writes `lines`, calling `progressed` as the output takes them. Returns
    /// how many lines were not written whole: an error gives up on the rest,
    /// so an output that is gone costs one failed write each time.
    fn write(&mut self, lines: &[u8], progressed: impl Fn()) -> u64 {
        if self.torn && self.write_some(b"\n").is_err() {
            return count_lines(lines);
        }
        self.torn = false;
        let mut written = 0;
        while written < lines.len() {
            let chunk = &lines[written..lines.len().min(written + CHUNK)];
            let Ok(n) = self.write_some(chunk) else {
                self.torn = written > 0 && lines[written - 1] != b'\n';
                return count_lines(&lines[written..]);
            };
            written += n;
            progressed();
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
        if *unreported != Lost::default() && self.write(&report(*unreported), || {}) == 0 {
            *unreported = Lost::default();
        }
    }
}

fn count_lines(text: &[u8]) -> u64 {
    text.split_inclusive(|byte| *byte == b'\n').count() as u64
}

thread_local! {
    /// On the writing thread, while it formats its report: where the line goes
    /// instead of the queue.
    static OWN_LINE: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

/// The line that says what was lost, formatted as every other line is. Empty
/// if the filter does not let a WARN from this target through.
pub(crate) fn report_line(lost: Lost) -> Vec<u8> {
    OWN_LINE.set(Some(Vec::new()));
    tracing::warn!(
        target: "ironbgpd::log",
        queue_full = lost.queue_full,
        write_failed = lost.write_failed,
        "log lines were lost: standard output was not read fast enough, or could not be written"
    );
    OWN_LINE.take().unwrap_or_default()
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
#[path = "log_queue_tests.rs"]
mod tests;
