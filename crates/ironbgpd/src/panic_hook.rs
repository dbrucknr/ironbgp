//! Reports a panic as one ERROR line in the daemon's log (ADR-098, issue
//! #650): its message, thread, location and backtrace.
//!
//! The default hook writes several lines to standard error. Under systemd each
//! line of output is its own journal entry, so that report arrives in pieces,
//! with no time or level. Hence, here:
//!
//! - the message in its `Debug` form, which escapes its newlines, as the field
//!   `panic_message` (`message` is `tracing`'s name for the line's own text);
//! - the backtrace in its `Debug` form, which is one line. It is captured
//!   whatever `RUST_BACKTRACE` says. A release build names the functions and
//!   has no line numbers; `location` is exact either way.
//!
//! The hook runs on the thread that panicked, before anything is unwound, so
//! with every lock that thread holds. A panic inside it aborts the process. So
//! it waits for nothing without a deadline, takes no lock the thread could
//! already hold, and unwraps nothing. Where the log cannot take the line, it
//! goes to standard error.
//!
//! What the panic does to the process is as without the hook.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::panic::PanicHookInfo;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::{FormatTime as _, SystemTime};

use crate::{log_output, log_queue};

const TARGET: &str = "ironbgpd::panic";
const TEXT: &str = "ironbgpd panicked";

/// The longest line, its newline included. Docker's log drivers and containerd
/// split a longer one (16 KiB), and so does the journal (`LineMax=`, 48 KiB).
const MAX_LINE: usize = 16 * 1024;

/// The most of `MAX_LINE` the message may take.
const MAX_MESSAGE: usize = 4 * 1024;

const MAX_THREAD: usize = 128;

/// Kept free for the rest of the line: time, level, names and spans. If the
/// spans need more, the line goes without them.
const OVERHEAD: usize = 1024;

/// One place in the code reports at most `REPORTS` panics in each `WINDOW`,
/// the rest being counted. For each place, so that one that repeats cannot
/// hide another.
const REPORTS: u32 = 10;
const WINDOW: Duration = Duration::from_secs(60);

/// How long the hook waits for its line to be written. An abort may follow (a
/// panic while unwinding), and then nothing else writes the log out.
const WRITTEN_WITHIN: Duration = Duration::from_millis(100);

/// How long the hook waits for standard error to take a line.
const STDERR_WITHIN: Duration = Duration::from_secs(1);

/// Lines that may wait for a standard error nobody reads: some 256 KiB.
const STDERR_WAITING: usize = 16;

static PANICS: AtomicU64 = AtomicU64::new(0);

/// By location. There are only as many as places in the program that panic.
static REPEATS: Mutex<BTreeMap<String, Repeats>> = Mutex::new(BTreeMap::new());

/// Replaces the process's panic hook.
///
/// # Panics
///
/// If its thread cannot be started, before anything else has been.
pub(crate) fn install() {
    let to_write = stderr_writer().expect("the thread for panic reports starts");
    let prefix = |journal| if journal { "<3>" } else { "" };
    let stdout = prefix(log_output::is_the_journal(std::io::stdout()));
    let stderr = prefix(log_output::is_the_journal(std::io::stderr()));
    std::panic::set_hook(Box::new(move |info| {
        PANICS.fetch_add(1, Ordering::Relaxed);
        let location = info
            .location()
            .map_or_else(|| "unknown".to_owned(), ToString::to_string);
        let Some(not_logged) = may_report(&location) else {
            return;
        };
        let report = Report::new(info, location, not_logged);
        if !report.log(stdout) {
            to_stderr(&to_write, report.plain(stderr));
        }
    }));
}

/// Publishes the number of panics. Called by the heartbeat, not by the hook,
/// which stays out of the metrics recorder's locks.
pub(crate) fn publish_metrics() {
    crate::metrics::set_panics(PANICS.load(Ordering::Relaxed));
}

/// Whether a panic at `location` is reported now; if so, how many there were
/// not reported since the last one that was.
fn may_report(location: &str) -> Option<u64> {
    // Only the hook takes this lock, and a panic in the hook is an abort.
    let mut all = REPEATS.lock().unwrap_or_else(PoisonError::into_inner);
    let now = Instant::now();
    all.entry(location.to_owned())
        .or_insert_with(|| Repeats::new(now))
        .next(now)
}

struct Repeats {
    window: Instant,
    reported: u32,
    not_logged: u64,
}

impl Repeats {
    fn new(now: Instant) -> Self {
        Self {
            window: now,
            reported: 0,
            not_logged: 0,
        }
    }

    fn next(&mut self, now: Instant) -> Option<u64> {
        if now.saturating_duration_since(self.window) >= WINDOW {
            self.window = now;
            self.reported = 0;
        }
        if self.reported == REPORTS {
            self.not_logged += 1;
            return None;
        }
        self.reported += 1;
        Some(std::mem::take(&mut self.not_logged))
    }
}

/// The line's fields, as text that is already escaped and bounded.
struct Report {
    message: String,
    thread: String,
    location: String,
    backtrace: String,
    /// Panics at `location` since its last report that were only counted.
    not_logged: Option<u64>,
}

impl Report {
    fn new(info: &PanicHookInfo<'_>, location: String, not_logged: u64) -> Self {
        let payload = info.payload();
        // `PanicHookInfo::payload_as_str` is newer than the minimum Rust.
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("(not a string)");
        let message = bounded(format_args!("{message:?}"), MAX_MESSAGE, "...\" (cut)");
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("(unnamed)");
        let thread = bounded(format_args!("{name:?}"), MAX_THREAD, "...\" (cut)");
        let room =
            MAX_LINE.saturating_sub(OVERHEAD + message.len() + thread.len() + location.len());
        Self {
            backtrace: backtrace(room),
            message,
            thread,
            location,
            not_logged: (not_logged > 0).then_some(not_logged),
        }
    }

    /// Puts the line in the log's queue. False if it cannot go there.
    fn log(&self, prefix: &str) -> bool {
        if log_queue::in_use_here() {
            return false;
        }
        let Some(queue) = log_output::queue() else {
            return false;
        };
        let mut line = Vec::new();
        if !log_output::formatting_here() {
            line = log_queue::formatted(|| {
                tracing::error!(
                    target: TARGET,
                    panic_message = %self.message,
                    thread = %self.thread,
                    location = %self.location,
                    not_logged = self.not_logged,
                    backtrace = %self.backtrace,
                    "{TEXT}"
                );
            });
        }
        // `RUST_LOG` filters it out, or its spans are too long.
        if line.is_empty() || line.len() > MAX_LINE {
            line = self.plain(prefix);
        }
        let queued = queue.offer(&line);
        if queued {
            queue.flush(WRITTEN_WITHIN);
        }
        queued
    }

    /// The line as `tracing` formats it, but for the spans, without `tracing`.
    fn plain(&self, prefix: &str) -> Vec<u8> {
        let mut line = prefix.to_owned();
        let _ = SystemTime.format_time(&mut Writer::new(&mut line));
        let _ = write!(
            line,
            " ERROR {TARGET}: {TEXT} panic_message={} thread={} location={}",
            self.message, self.thread, self.location
        );
        if let Some(not_logged) = self.not_logged {
            let _ = write!(line, " not_logged={not_logged}");
        }
        let _ = writeln!(line, " backtrace={}", self.backtrace);
        line.into_bytes()
    }
}

/// The stack of this thread, the innermost frames first, in at most `max`
/// bytes of whole frames.
fn backtrace(max: usize) -> String {
    let backtrace = std::backtrace::Backtrace::force_capture();
    let mut text = Bounded::new(max);
    if write!(text, "{backtrace:?}").is_ok() {
        return text.text;
    }
    let end = text.text.rfind(" }, ").map_or(text.text.len(), |at| at + 2);
    text.text.truncate(end);
    text.text + ", ...] (cut)"
}

/// `text`, or its first `max` bytes and `mark`.
fn bounded(text: fmt::Arguments<'_>, max: usize, mark: &str) -> String {
    let mut out = Bounded::new(max);
    if out.write_fmt(text).is_err() {
        out.text.push_str(mark);
    }
    out.text
}

/// Keeps the first `max` bytes written to it, in whole characters, and fails
/// the write that goes past them.
struct Bounded {
    text: String,
    max: usize,
}

impl Bounded {
    fn new(max: usize) -> Self {
        Self {
            text: String::new(),
            max,
        }
    }
}

impl fmt::Write for Bounded {
    fn write_str(&mut self, more: &str) -> fmt::Result {
        let mut end = more.len().min(self.max - self.text.len());
        while !more.is_char_boundary(end) {
            end -= 1;
        }
        self.text.push_str(&more[..end]);
        if end < more.len() {
            return Err(fmt::Error);
        }
        Ok(())
    }
}

/// A line for standard error, and where to say that it is written.
type ForStderr = (Vec<u8>, mpsc::Sender<()>);

/// Starts the thread that writes reports to standard error, so that nobody
/// reading it cannot hold up the thread that panicked. One thread, started
/// before it is needed: however long standard error is stalled and however
/// many panics there are, it is one blocked thread and [`STDERR_WAITING`]
/// lines, and it needs no new thread when the process can have no more.
///
/// It writes to the descriptor: the lock in [`std::io::Stderr`] could be held
/// by the thread that panicked.
fn stderr_writer() -> std::io::Result<mpsc::SyncSender<ForStderr>> {
    use std::os::fd::AsFd as _;
    let mut stderr = std::fs::File::from(std::io::stderr().as_fd().try_clone_to_owned()?);
    let (lines, waiting) = mpsc::sync_channel::<ForStderr>(STDERR_WAITING);
    std::thread::Builder::new()
        .name("panic-report".to_owned())
        .spawn(move || {
            for (line, written) in waiting {
                let _ = stderr.write_all(&line);
                let _ = written.send(());
            }
        })?;
    Ok(lines)
}

/// Writes `line` to standard error, waiting at most [`STDERR_WITHIN`]. With
/// [`STDERR_WAITING`] lines waiting already it is lost, though counted.
fn to_stderr(stderr: &mpsc::SyncSender<ForStderr>, line: Vec<u8>) {
    let (done, written) = mpsc::channel();
    if stderr.try_send((line, done)).is_ok() {
        let _ = written.recv_timeout(STDERR_WITHIN);
    }
}

#[cfg(test)]
#[path = "panic_hook_tests.rs"]
pub(crate) mod tests;
