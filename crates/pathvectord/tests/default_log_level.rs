//! Issue #489: with `RUST_LOG` unset the daemon logs WARN and above, and
//! `RUST_LOG` still chooses when it is set (ADR-078). Issue #258: when its
//! standard output is the journal, each line starts with its syslog severity
//! (ADR-080).
//!
//! Each run is a real process that logs one line at each of three levels and
//! then exits by itself, so what it printed is complete when it is read:
//!
//! - WARN: the config file and the sidecar both name a peer, so the sidecar's
//!   entry has no effect (PERSISTENCE.md, "The config file wins"). Logged
//!   right after the configuration is accepted.
//! - INFO: "loaded saved state from sidecar", logged next.
//! - ERROR: "pathvectord exiting", because the test holds the management port.
//!
//! The ERROR line shows the run got past the other two, so a missing line is
//! one the filter dropped, not one the daemon never reached.

use std::{
    fs,
    net::TcpListener,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[path = "common/ports.rs"]
mod ports;

use ports::free_ports;

const WARNING: &str = "the sidecar's entry for this peer has no effect";
const INFO: &str = "loaded saved state from sidecar";
const ERROR: &str = "pathvectord exiting";

/// How `RUST_LOG` is given to the daemon.
#[derive(Debug, Clone, Copy)]
enum RustLog {
    /// Removed from the daemon's environment.
    Unset,
    Set(&'static str),
}

/// Runs the daemon until it exits and returns everything it printed. The
/// management port is held by the test for the whole run, so the start fails
/// after the configuration has been accepted and logged about.
fn run(rust_log: RustLog) -> String {
    run_with(rust_log, Journal::No)
}

/// Whether the daemon is told its standard output is the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Journal {
    No,
    /// `JOURNAL_STREAM` names the daemon's standard output, as systemd sets
    /// it (systemd.exec(5)).
    Yes,
    /// `JOURNAL_STREAM` names another stream: inherited from a parent whose
    /// output was the journal.
    Elsewhere,
}

fn run_with(rust_log: RustLog, journal: Journal) -> String {
    let dir = tempfile::tempdir().unwrap();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let grpc = taken.local_addr().unwrap().port();
    let [bgp, health] = free_ports();
    let config = format!(
        "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\ngrpc_port = {grpc}\n\
         bgp_port = {bgp}\nhealth_port = {health}\nfib_install = false\n\
         \n[[peers]]\naddress = \"192.0.2.1\"\nremote_as = 65002\n"
    );
    fs::write(dir.path().join("pathvectord.toml"), config).unwrap();
    fs::write(
        dir.path().join("dynamic_peers.toml"),
        "version = 1\n[[peers]]\naddress = \"192.0.2.1\"\nremote_as = 64999\n",
    )
    .unwrap();

    let said = start_and_wait(dir.path(), rust_log, journal);
    drop(taken);
    said
}

fn start_and_wait(dir: &Path, rust_log: RustLog, journal: Journal) -> String {
    use std::os::unix::fs::MetadataExt as _;
    let stdout = fs::File::create(dir.join("stdout")).unwrap();
    let stderr = fs::File::create(dir.join("stderr")).unwrap();
    let metadata = stdout.metadata().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_pathvectord"));
    command.env_remove("JOURNAL_STREAM");
    match journal {
        Journal::No => {}
        Journal::Yes => {
            command.env(
                "JOURNAL_STREAM",
                format!("{}:{}", metadata.dev(), metadata.ino()),
            );
        }
        Journal::Elsewhere => {
            command.env(
                "JOURNAL_STREAM",
                format!("{}:{}", metadata.dev(), metadata.ino() + 1),
            );
        }
    }
    command
        .arg(dir.join("pathvectord.toml"))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    match rust_log {
        RustLog::Unset => command.env_remove("RUST_LOG"),
        RustLog::Set(filter) => command.env("RUST_LOG", filter),
    };
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "the daemon did not exit with its management port taken ({rust_log:?}):\n{}",
                printed(dir)
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let said = printed(dir);
    assert_eq!(
        status.code(),
        Some(1),
        "the start should fail on the taken management port ({rust_log:?}):\n{said}"
    );
    said
}

fn printed(dir: &Path) -> String {
    format!(
        "{}{}",
        fs::read_to_string(dir.join("stdout")).unwrap(),
        fs::read_to_string(dir.join("stderr")).unwrap()
    )
}

/// The line that holds `text`, if any.
fn line<'a>(said: &'a str, text: &str) -> Option<&'a str> {
    said.lines().find(|l| l.contains(text))
}

/// Asserts the line holding `text` was printed, at `level`.
fn assert_logged(said: &str, text: &str, level: &str, rust_log: RustLog) {
    let Some(line) = line(said, text) else {
        panic!("no line with {text:?} ({rust_log:?}):\n{said}");
    };
    assert!(
        line.contains(level),
        "{text:?} was not logged at {level} ({rust_log:?}): {line}"
    );
}

fn assert_not_logged(said: &str, text: &str, rust_log: RustLog) {
    assert!(
        line(said, text).is_none(),
        "{text:?} was logged ({rust_log:?}):\n{said}"
    );
}

/// The fault in #489: with `RUST_LOG` unset only ERROR lines were printed, so
/// every warning an operator is meant to act on was lost. An empty `RUST_LOG`
/// names no directive and is the same as unset.
#[test]
fn without_rust_log_warnings_are_logged_and_info_is_not() {
    for rust_log in [RustLog::Unset, RustLog::Set("")] {
        let said = run(rust_log);
        assert_logged(&said, ERROR, "ERROR", rust_log);
        assert_logged(&said, WARNING, "WARN", rust_log);
        // ADR-078: the default is WARN, not INFO, because some INFO lines
        // are written per UPDATE or per single-route call.
        assert_not_logged(&said, INFO, rust_log);
    }
}

/// `RUST_LOG` still chooses, in both directions, when it names a directive.
#[test]
fn rust_log_overrides_the_default() {
    let rust_log = RustLog::Set("error");
    let said = run(rust_log);
    assert_logged(&said, ERROR, "ERROR", rust_log);
    assert_not_logged(&said, WARNING, rust_log);

    let rust_log = RustLog::Set("info");
    let said = run(rust_log);
    assert_logged(&said, ERROR, "ERROR", rust_log);
    assert_logged(&said, WARNING, "WARN", rust_log);
    assert_logged(&said, INFO, "INFO", rust_log);
}

/// Issue #258, ADR-080: when standard output is the journal, each line starts
/// with its syslog severity (RFC 5424 §6.2.1), which journald reads as the
/// line's priority (systemd.exec(5), `SyslogLevelPrefix=`): ERROR `<3>`,
/// WARN `<4>`. When `JOURNAL_STREAM` names another stream, no line has one.
#[test]
fn to_the_journal_each_line_starts_with_its_syslog_severity() {
    let rust_log = RustLog::Set("info");
    let said = run_with(rust_log, Journal::Yes);
    for (text, prefix) in [(ERROR, "<3>"), (WARNING, "<4>"), (INFO, "<6>")] {
        let line = line(&said, text).unwrap_or_else(|| panic!("no {text:?}:\n{said}"));
        assert!(
            line.starts_with(prefix),
            "{text:?} without {prefix}: {line}"
        );
    }

    let said = run_with(rust_log, Journal::Elsewhere);
    for text in [ERROR, WARNING, INFO] {
        let line = line(&said, text).unwrap_or_else(|| panic!("no {text:?}:\n{said}"));
        assert!(!line.starts_with('<'), "{text:?} has a prefix: {line}");
    }
}
