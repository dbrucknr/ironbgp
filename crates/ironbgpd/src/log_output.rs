//! How log lines are written to standard output (ADR-080).
//!
//! Under systemd, standard output goes to the journal, and from there to
//! syslog. journald gives every line of a stream one priority (`SyslogLevel=`,
//! by default `info`), unless the line starts with a kernel-style `<N>` prefix,
//! which it reads as the line's priority and removes (`SyslogLevelPrefix=`,
//! on by default; systemd.exec(5)). So when standard output is the journal,
//! each line starts with the syslog severity of its level (RFC 5424 §6.2.1):
//! a WARN line reaches syslog as `warning`, not `info`. systemd tells a service
//! that its standard output is the journal with `JOURNAL_STREAM`, the device
//! and inode of the stream (systemd.exec(5), "Environment Variables Set or
//! Propagated by the Service Manager").
//!
//! Colour escapes are written only to a terminal: in a file or the journal
//! they are noise that a syslog search has to step around.
//!
//! The daemon's lines go through a queue, written out by a thread of its own
//! ([`crate::log_queue`], ADR-094), so the process must end through [`exit`]
//! or with [`FlushOnDrop`] dropped for the last of them to come out.

use std::cell::Cell;
use std::fmt;
use std::io::IsTerminal as _;
use std::sync::OnceLock;
use std::time::Duration;

use tracing::{Event, Level, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::fmt::format::{DefaultFields, Format, Writer};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

use crate::log_queue::{self, LogQueue, ToQueue};

/// How long the end of the process waits for the log to be read. It bounds
/// what a reader that has stopped adds to a stop or a failed start; a reader
/// that reads takes a full queue in well under it.
const FLUSH_WITHIN: Duration = Duration::from_secs(2);

/// The daemon's queue, once [`init_queued`] has run.
static QUEUE: OnceLock<LogQueue> = OnceLock::new();

/// Logs straight to standard output, for the commands that do one thing and
/// end: they have no session to keep, and their lines stay in order with what
/// they print.
pub(crate) fn init_direct(filter: EnvFilter) {
    init(filter, std::io::stdout);
}

/// Logs through the queue, for the daemon.
///
/// # Panics
///
/// If the writing thread cannot be started, before anything else has been.
pub(crate) fn init_queued(filter: EnvFilter) -> FlushOnDrop {
    match unbuffered_stdout() {
        Ok(out) => init_queued_to(out, filter),
        Err(_) => init_queued_to(std::io::stdout(), filter),
    }
}

/// [`init_queued`], writing to `out`.
pub(crate) fn init_queued_to(
    out: impl std::io::Write + Send + 'static,
    filter: EnvFilter,
) -> FlushOnDrop {
    let queue = QUEUE.get_or_init(|| LogQueue::new(log_queue::LIMIT));
    std::thread::Builder::new()
        .name("log-writer".to_owned())
        .spawn(move || queue.write_to(out, log_queue::report_line))
        .expect("the log-writing thread starts");
    init(filter, ToQueue(queue));
    FlushOnDrop
}

/// The daemon's queue, if it has one yet.
pub(crate) fn queue() -> Option<&'static LogQueue> {
    QUEUE.get()
}

/// Standard output without the buffer of [`std::io::Stdout`], which keeps part
/// of what it was given when a write fails.
fn unbuffered_stdout() -> std::io::Result<std::fs::File> {
    use std::os::fd::AsFd as _;
    Ok(std::io::stdout().as_fd().try_clone_to_owned()?.into())
}

fn init<W>(filter: EnvFilter, writer: W)
where
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    let journal = is_the_journal(std::io::stdout());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(colour(journal))
        .event_format(PriorityPrefix::new(journal))
        .fmt_fields(Marked(DefaultFields::new()))
        .with_writer(writer)
        .init();
}

/// Ends the process once what has been logged is written, or after
/// [`FLUSH_WITHIN`] if nobody reads it. The daemon never calls
/// [`std::process::exit`] itself.
pub(crate) fn exit(status: i32) -> ! {
    flush();
    std::process::exit(status)
}

/// [`exit`] with status 1, once `why` has followed the log's last line to
/// standard error.
pub(crate) fn refuse(why: impl fmt::Display) -> ! {
    flush();
    eprintln!("{why}");
    std::process::exit(1)
}

fn flush() {
    if let Some(queue) = QUEUE.get() {
        queue.flush(FLUSH_WITHIN);
    }
}

/// Publishes how full the log's queue is and what has been lost. Called by the
/// heartbeat: the first lines are logged before there is a metrics recorder.
pub(crate) fn publish_metrics() {
    if let Some(queue) = QUEUE.get() {
        crate::metrics::set_log_queue(queue.usage());
    }
}

/// Writes out the log when `main` unwinds from a panic.
#[must_use]
pub(crate) struct FlushOnDrop;

impl Drop for FlushOnDrop {
    fn drop(&mut self) {
        flush();
    }
}

/// Whether `stream` is the one `JOURNAL_STREAM` names.
pub(crate) fn is_the_journal(stream: impl std::os::fd::AsFd) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Some(value) = std::env::var_os("JOURNAL_STREAM") else {
        return false;
    };
    let Ok(stream) = stream.as_fd().try_clone_to_owned() else {
        return false;
    };
    let Ok(metadata) = std::fs::File::from(stream).metadata() else {
        return false;
    };
    names_stream(value.to_str(), metadata.dev(), metadata.ino())
}

/// Whether `JOURNAL_STREAM`'s value, `<device>:<inode>` in decimal, names
/// this stream. The variable is inherited by children whose output goes
/// elsewhere, so the stream itself is compared, as systemd.exec(5) asks.
fn names_stream(value: Option<&str>, dev: u64, ino: u64) -> bool {
    let Some((d, i)) = value.and_then(|v| v.split_once(':')) else {
        return false;
    };
    d.parse() == Ok(dev) && i.parse() == Ok(ino)
}

/// Whether to colour the log: only on a terminal, and not with `NO_COLOR`
/// set (<https://no-color.org>).
fn colour(journal: bool) -> bool {
    !journal
        && std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

/// The syslog severity of a level (RFC 5424 §6.2.1): 3 Error, 4 Warning,
/// 6 Informational, 7 Debug.
pub(crate) fn severity(level: Level) -> u8 {
    match level {
        Level::ERROR => 3,
        Level::WARN => 4,
        Level::INFO => 6,
        Level::DEBUG | Level::TRACE => 7,
    }
}

/// The default line format, preceded by `<severity>` when `prefix` is set.
pub(crate) struct PriorityPrefix {
    inner: Format,
    prefix: bool,
}

impl PriorityPrefix {
    pub(crate) fn new(prefix: bool) -> Self {
        Self {
            inner: Format::default(),
            prefix,
        }
    }
}

impl<S, N> FormatEvent<S, N> for PriorityPrefix
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        if self.prefix {
            write!(writer, "<{}>", severity(*event.metadata().level()))?;
        }
        self.inner.format_event(ctx, writer, event)
    }
}

thread_local! {
    /// This thread is formatting the values of a line or a span.
    static FORMATTING: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread is formatting what was logged. Asked by the panic hook:
/// a value whose `Debug` or `Display` panics does so inside `tracing`, which
/// may hold a lock (a span's, in `Span::record`) that logging another line
/// takes again.
pub(crate) fn formatting_here() -> bool {
    FORMATTING.get()
}

/// The default field format, marking the thread while it runs.
struct Marked(DefaultFields);

impl<'w> FormatFields<'w> for Marked {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'w>, fields: R) -> fmt::Result {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                FORMATTING.set(self.0);
            }
        }
        let _restore = Restore(FORMATTING.replace(true));
        self.0.format_fields(writer, fields)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
        type Writer = Buffer;
        fn make_writer(&'a self) -> Buffer {
            self.clone()
        }
    }

    /// What the daemon's formatter writes for one line at each level.
    fn written(prefix: bool) -> Vec<String> {
        crate::log_capture::guard_interest();
        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .with_ansi(false)
            .with_max_level(Level::TRACE)
            .event_format(PriorityPrefix::new(prefix))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!("e");
            tracing::warn!("w");
            tracing::info!("i");
            tracing::debug!("d");
            tracing::trace!("t");
        });
        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    /// RFC 5424 §6.2.1: Error 3, Warning 4, Informational 6, Debug 7; the
    /// prefix is the first thing on the line, where journald looks for it.
    #[test]
    fn to_the_journal_each_line_starts_with_its_syslog_severity() {
        let lines = written(true);
        let prefixes: Vec<&str> = lines.iter().map(|l| &l[..3]).collect();
        assert_eq!(prefixes, ["<3>", "<4>", "<6>", "<7>", "<7>"], "{lines:#?}");
        for (line, level) in lines
            .iter()
            .zip(["ERROR", "WARN", "INFO", "DEBUG", "TRACE"])
        {
            assert!(line.contains(level), "{line}");
        }
    }

    /// Anywhere else the line is as before: no prefix, no colour.
    #[test]
    fn elsewhere_no_line_has_a_prefix() {
        let lines = written(false);
        assert_eq!(lines.len(), 5);
        for line in &lines {
            assert!(!line.starts_with('<'), "{line}");
            assert!(!line.contains('\u{1b}'), "{line}");
        }
    }

    /// systemd.exec(5): `JOURNAL_STREAM` is `<device>:<inode>` in decimal,
    /// and names the stream only when both match.
    #[test]
    fn journal_stream_names_the_stream_only_when_both_numbers_match() {
        assert!(names_stream(Some("2049:123456"), 2049, 123_456));
        assert!(!names_stream(Some("2049:123456"), 2049, 123_457));
        assert!(!names_stream(Some("2048:123456"), 2049, 123_456));
        assert!(!names_stream(Some("2049"), 2049, 123_456));
        assert!(!names_stream(Some(""), 0, 0));
        assert!(!names_stream(None, 0, 0));
    }

    const PANIC_CHILD: &str = "IRONBGPD_TEST_LOG_PANIC_CHILD";
    const PANIC_TEST: &str = "log_output::tests::lines_logged_before_a_panic_unwinds_main_come_out";

    /// `main` unwinding from a panic writes out what was logged first. The
    /// child logs more than a pipe holds and panics; the test reads nothing
    /// until the panic has happened. Were the queue not flushed, the child's
    /// exit would take most of the lines with it.
    #[test]
    fn lines_logged_before_a_panic_unwinds_main_come_out() {
        use std::io::{BufRead as _, Read as _};
        const LINES: usize = 2000;
        if std::env::var_os(PANIC_CHILD).is_some() {
            let unwound = std::panic::catch_unwind(|| {
                let _flush = init_queued(EnvFilter::new("info"));
                for n in 0..LINES {
                    tracing::info!(n, "before the panic{}", ".".repeat(60));
                }
                panic!("injected");
            });
            assert!(unwound.is_err());
            // As the process ends once `main` has unwound.
            std::process::exit(101);
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([PANIC_TEST, "--exact", "--nocapture", "--test-threads=1"])
            .env(PANIC_CHILD, "1")
            .env_remove("JOURNAL_STREAM")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let panicked = std::io::BufReader::new(child.stderr.take().unwrap())
            .lines()
            .any(|line| line.unwrap().contains("panicked at"));
        assert!(panicked, "the child did not panic");
        let mut text = String::new();
        let mut stdout = child.stdout.take().unwrap();
        stdout.read_to_string(&mut text).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(101));
        assert_eq!(text.matches("before the panic").count(), LINES);
    }
    const DIRECT_CHILD: &str = "IRONBGPD_TEST_LOG_DIRECT_CHILD";
    const DIRECT_TEST: &str = "log_output::tests::the_commands_log_in_order_with_what_they_print";

    /// `check` and `sidecar` end through `process::exit` with no flush, so
    /// a line they log must be out when the call returns, ahead of what they
    /// print next.
    #[test]
    fn the_commands_log_in_order_with_what_they_print() {
        if std::env::var_os(DIRECT_CHILD).is_some() {
            init_direct(EnvFilter::new("info"));
            tracing::warn!("logged first");
            println!("printed second");
            tracing::warn!("logged third");
            std::process::exit(0);
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([DIRECT_TEST, "--exact", "--nocapture", "--test-threads=1"])
            .env(DIRECT_CHILD, "1")
            .env_remove("JOURNAL_STREAM")
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let at = |what| {
            text.find(what)
                .unwrap_or_else(|| panic!("no {what:?}: {text}"))
        };
        assert!(at("logged first") < at("printed second"), "{text}");
        assert!(at("printed second") < at("logged third"), "{text}");
    }
}
