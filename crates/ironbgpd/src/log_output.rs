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

use std::fmt;
use std::io::IsTerminal as _;

use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::{Format, Writer};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

/// Whether standard output is the stream `JOURNAL_STREAM` names.
pub(crate) fn stdout_is_the_journal() -> bool {
    use std::os::fd::AsFd as _;
    use std::os::unix::fs::MetadataExt as _;
    let Some(value) = std::env::var_os("JOURNAL_STREAM") else {
        return false;
    };
    let Ok(stdout) = std::io::stdout().as_fd().try_clone_to_owned() else {
        return false;
    };
    let Ok(metadata) = std::fs::File::from(stdout).metadata() else {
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
pub(crate) fn colour(journal: bool) -> bool {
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
}
