//! ADR-098's contract, judged on what a process wrote. The hook is the
//! process's, so each test runs itself again as a child process, which
//! installs the hook, panics and exits; the panics are the child's.

use std::fs::File;
use std::io::{Read as _, Seek as _};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};

use super::*;

/// What tells a test that it is the child, and what to do.
pub(crate) const CHILD: &str = "IRONBGPD_TEST_PANIC_CHILD";

/// Longer than any child takes; one that is still running then hangs.
const HANGS: Duration = Duration::from_secs(60);

pub(crate) struct Ended {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

pub(crate) fn child(test: &str, scenario: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, scenario)
        .env_remove("RUST_LOG")
        .env_remove("RUST_BACKTRACE")
        .env_remove("JOURNAL_STREAM");
    command
}

/// How `child` ended; `None` if it hung and was killed.
fn wait(child: &mut Child) -> Option<ExitStatus> {
    let deadline = Instant::now() + HANGS;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs `command` to its end, with its output in files, which are always read.
pub(crate) fn run(mut command: Command) -> Ended {
    let files = [(); 2].map(|()| tempfile::tempfile().unwrap());
    let [stdout, stderr] = files.each_ref().map(|f| f.try_clone().unwrap());
    let mut child = command.stdout(stdout).stderr(stderr).spawn().unwrap();
    let status = wait(&mut child);
    let [stdout, stderr] = files.map(|mut file| {
        file.rewind().unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        text
    });
    // With what it wrote, or a hang seen once leaves nothing to go by.
    let Some(status) = status else {
        panic!("the child hangs; it wrote:\n{stdout}\n{stderr}");
    };
    Ended {
        status,
        stdout,
        stderr,
    }
}

/// The child's side: the scenario, on a line of its own (the test harness has
/// begun one). `None` in the test itself.
pub(crate) fn scenario() -> Option<String> {
    let scenario = std::env::var(CHILD).ok()?;
    println!();
    Some(scenario)
}

/// Where `statement`, found once in `source`, is: what a panic there has for
/// its location.
pub(crate) fn location(file: &str, source: &str, statement: &str) -> String {
    let found: Vec<usize> = source.match_indices(statement).map(|(at, _)| at).collect();
    let [at] = found[..] else {
        panic!("{statement:?} found at {found:?}");
    };
    let before = &source[..at];
    let line = before.matches('\n').count() + 1;
    let column = at - before.rfind('\n').map_or(0, |n| n + 1) + 1;
    format!("{file}:{line}:{column}")
}

fn here(statement: &str) -> String {
    location(file!(), include_str!("panic_hook_tests.rs"), statement)
}

/// Each report in `text`, checked to be a whole line: the format's time and
/// level first, then every field in order, and nothing after the backtrace.
pub(crate) fn reports(text: &str) -> Vec<&str> {
    let lines: Vec<&str> = text
        .split_inclusive('\n')
        .filter(|line| line.contains(TEXT))
        .collect();
    for line in &lines {
        let entry = line.strip_prefix("<3>").unwrap_or(line);
        let time = entry.split(' ').next().unwrap();
        assert!(
            time.len() == 27 && time.starts_with("20") && time.ends_with('Z'),
            "{line}"
        );
        assert!(entry[27..].starts_with(" ERROR "), "{line}");
        let mut rest = *line;
        for field in [
            "ironbgpd::panic: ironbgpd panicked panic_message=\"",
            " thread=\"",
            " location=",
            " backtrace=Backtrace [",
        ] {
            let (_, after) = rest.split_once(field).unwrap_or_else(|| {
                panic!("no {field:?} in {line}");
            });
            rest = after;
        }
        assert!(
            rest.ends_with("]\n") || rest.ends_with("] (cut)\n"),
            "{line}"
        );
        assert!(line.len() <= 16 * 1024, "{} bytes", line.len());
    }
    lines
}

/// The only report in `text`, and that nothing else there speaks of a panic
/// the way the default hook does.
pub(crate) fn the_report<'a>(text: &'a str, location: &str) -> &'a str {
    let reports = reports(text);
    assert_eq!(reports.len(), 1, "{text}");
    assert!(!text.contains("panicked at"), "{text}");
    assert!(
        reports[0].contains(&format!(" location={location} ")),
        "expected {location}: {}",
        reports[0]
    );
    reports[0]
}

fn caught(panics: impl FnOnce()) {
    assert!(catch_unwind(AssertUnwindSafe(panics)).is_err());
}

use std::panic::{AssertUnwindSafe, catch_unwind};

/// A message of two lines, on a thread with a name.
fn two_lines_on_a_named_thread() {
    let thread = std::thread::Builder::new().name("doomed".to_owned());
    let panics = || panic!("first\nsecond {}", 1 + 1);
    assert!(thread.spawn(panics).unwrap().join().is_err());
}

const TWO_LINES: &str = "panic!(\"first";

/// One whole line in the log, with the message escaped, the thread, the
/// location and a backtrace that names the function, though `RUST_BACKTRACE`
/// is not set; whatever `RUST_LOG` lets through. Nothing on standard error.
#[test]
fn a_panic_is_one_line_in_the_log_whatever_the_filter() {
    const TEST: &str = "panic_hook::tests::a_panic_is_one_line_in_the_log_whatever_the_filter";
    if scenario().is_some() {
        let _flush = crate::start_log();
        two_lines_on_a_named_thread();
        log_output::exit(0);
    }
    for filter in [None, Some("off"), Some("other=info"), Some("trace")] {
        let mut command = child(TEST, "panic");
        if let Some(filter) = filter {
            command.env("RUST_LOG", filter);
        }
        let ended = run(command);
        assert_eq!(ended.status.code(), Some(0), "{}", ended.stderr);
        let report = the_report(&ended.stdout, &here(TWO_LINES));
        assert!(
            report.contains(r#" panic_message="first\nsecond 2" thread="doomed" "#),
            "{filter:?}: {report}"
        );
        assert!(report.contains("two_lines_on_a_named_thread"), "{report}");
        assert!(!report.contains("not_logged"), "{report}");
        assert_eq!(ended.stderr, "", "{filter:?}");
    }
}

/// In the journal the line has ERROR's priority, whichever stream it is on
/// and whichever way it was formatted (ADR-080).
#[test]
fn in_the_journal_the_line_is_an_error() {
    const TEST: &str = "panic_hook::tests::in_the_journal_the_line_is_an_error";
    if let Some(scenario) = scenario() {
        if scenario == "stderr" {
            install();
        } else {
            std::mem::forget(crate::start_log());
        }
        two_lines_on_a_named_thread();
        log_output::exit(0);
    }
    for (scenario, filter, journal) in [
        ("stdout", "warn", true),
        ("stdout", "off", true),
        ("stderr", "warn", true),
        ("stdout", "off", false),
        ("stderr", "warn", false),
    ] {
        let mut output = tempfile::tempfile().unwrap();
        let of = output.metadata().unwrap();
        let mut command = child(TEST, scenario);
        command.env("RUST_LOG", filter);
        if journal {
            command.env("JOURNAL_STREAM", format!("{}:{}", of.dev(), of.ino()));
        }
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let stream = output.try_clone().unwrap();
        if scenario == "stderr" {
            command.stderr(stream);
        } else {
            command.stdout(stream);
        }
        assert!(
            wait(&mut command.spawn().unwrap())
                .expect("the child hangs")
                .success()
        );
        output.rewind().unwrap();
        let mut text = String::new();
        output.read_to_string(&mut text).unwrap();
        let report = the_report(&text, &here(TWO_LINES));
        assert_eq!(report.starts_with("<3>"), journal, "{scenario}: {report}");
    }
}

fn panic_in_the_writer() -> ! {
    panic!("injected in the log writer")
}

/// An output that panics on a line that asks for it.
struct PanicsOn(&'static str, File);

impl std::io::Write for PanicsOn {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if String::from_utf8_lossy(bytes).contains(self.0) {
            panic_in_the_writer();
        }
        self.1.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Where the queue cannot be used, standard error has the report: on the
/// thread that empties it, with its lock held, before there is one, and when
/// standard output cannot be written. The log goes on afterwards.
#[test]
fn where_the_log_cannot_take_it_the_line_is_on_standard_error() {
    const TEST: &str =
        "panic_hook::tests::where_the_log_cannot_take_it_the_line_is_on_standard_error";
    if let Some(scenario) = scenario() {
        install();
        if scenario == "no log" {
            two_lines_on_a_named_thread();
            std::process::exit(0);
        }
        let out = if scenario == "broken" {
            "/dev/full"
        } else {
            "/dev/stdout"
        };
        let out = File::options().append(true).open(out).unwrap();
        let out = PanicsOn("poison", out);
        let _flush = log_output::init_queued_to(out, crate::log_filter_for(None));
        let queue = log_output::queue().unwrap();
        match scenario.as_str() {
            "writer" => {
                tracing::warn!("poison");
                assert!(queue.flush(HANGS));
            }
            "locked" => caught(|| queue.panic_with_the_lock_held()),
            "broken" => {
                tracing::warn!("to a full disk");
                assert!(queue.flush(HANGS));
                two_lines_on_a_named_thread();
            }
            _ => unreachable!("{scenario}"),
        }
        tracing::warn!("the log goes on");
        log_output::exit(0);
    }
    for (scenario, statement) in [
        ("no log", TWO_LINES),
        ("writer", "panic!(\"injected in the log writer"),
        ("broken", TWO_LINES),
    ] {
        let ended = run(child(TEST, scenario));
        assert_eq!(ended.status.code(), Some(0), "{scenario}: {}", ended.stderr);
        the_report(&ended.stderr, &here(statement));
        assert_eq!(reports(&ended.stdout), [""; 0], "{scenario}");
        if scenario == "writer" {
            assert!(ended.stdout.contains("write_failed=1"), "{}", ended.stdout);
            assert!(ended.stdout.contains("the log goes on"), "{}", ended.stdout);
        }
    }
    let ended = run(child(TEST, "locked"));
    assert_eq!(ended.status.code(), Some(0), "{}", ended.stderr);
    let locked = "panic!(\"injected with the queue locked";
    let source = include_str!("log_queue.rs");
    let file = file!().replace("panic_hook_tests", "log_queue");
    the_report(&ended.stderr, &location(&file, source, locked));
    assert!(ended.stdout.contains("the log goes on"), "{}", ended.stdout);
}

/// Panics when it is formatted.
struct Unprintable;

impl fmt::Debug for Unprintable {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        panic!("injected while formatting");
    }
}

/// A value that panics while `tracing` formats it, for a line and for a span:
/// `Span::record` holds the span's lock, which a line logged in that span
/// takes again.
#[test]
fn a_panic_while_a_line_is_formatted_is_reported() {
    const TEST: &str = "panic_hook::tests::a_panic_while_a_line_is_formatted_is_reported";
    if let Some(scenario) = scenario() {
        let _flush = crate::start_log();
        let span = tracing::error_span!("outer", value = tracing::field::Empty);
        let _in_span = span.enter();
        if scenario == "line" {
            caught(|| tracing::error!(value = ?Unprintable, "a line"));
        } else {
            caught(|| {
                span.record("value", tracing::field::debug(Unprintable));
            });
        }
        log_output::exit(0);
    }
    for scenario in ["line", "span"] {
        let ended = run(child(TEST, scenario));
        assert_eq!(ended.status.code(), Some(0), "{}", ended.stderr);
        the_report(&ended.stdout, &here("panic!(\"injected while formatting"));
        assert_eq!(ended.stderr, "", "{scenario}");
    }
}

fn panic_at_the_bottom() -> ! {
    panic!("injected at the bottom")
}

#[inline(never)]
fn deep(frames: u32) -> u32 {
    if frames == 0 {
        panic_at_the_bottom();
    }
    std::hint::black_box(deep(frames - 1)) + 1
}

/// The line stays within what a container runtime takes whole. The backtrace
/// is cut, at the end of a frame, and says so; of a message too long for the
/// line the start is kept, and that is marked too; the location is whole.
#[test]
fn a_long_line_is_cut_at_the_backtrace_and_says_so() {
    const TEST: &str = "panic_hook::tests::a_long_line_is_cut_at_the_backtrace_and_says_so";
    if let Some(scenario) = scenario() {
        let _flush = crate::start_log();
        match scenario.as_str() {
            "deep" => caught(|| {
                deep(1000);
            }),
            "message" => {
                let long = format!("start{}", "\n\u{20ac}".repeat(1 << 20));
                caught(|| panic!("{long}"));
            }
            "span" => {
                let name = "s".repeat(MAX_LINE);
                tracing::error_span!("long", name).in_scope(two_lines_on_this_thread);
            }
            _ => unreachable!("{scenario}"),
        }
        log_output::exit(0);
    }
    let report = |scenario, statement| {
        let ended = run(child(TEST, scenario));
        assert_eq!(ended.status.code(), Some(0), "{}", ended.stderr);
        the_report(&ended.stdout, &here(statement)).to_owned()
    };
    let deep = report("deep", "panic!(\"injected at the bottom");
    assert!(deep.contains(r#"="injected at the bottom" "#), "{deep}");
    assert!(deep.ends_with(" }, ...] (cut)\n"), "{deep}");
    // The line uses the room there is, but for one frame and the reserve.
    assert!(deep.len() > 14 * 1024, "{} bytes", deep.len());
    let message = report("message", "panic!(\"{long}");
    assert!(message.contains(r#"="start\n"#), "{message}");
    assert!(message.contains(r#"..." (cut) thread="#), "{message}");
    let (cut, _) = message.split_once(" (cut) thread=").unwrap();
    assert!(cut.len() > 4 * 1024, "{} bytes", cut.len());
    report("span", "panic!(\"on this thread");
}

fn two_lines_on_this_thread() {
    caught(|| panic!("on this thread\nsecond"));
}

/// A panic whose payload is no string.
#[test]
fn a_payload_that_is_no_string_says_so() {
    const TEST: &str = "panic_hook::tests::a_payload_that_is_no_string_says_so";
    if scenario().is_some() {
        let _flush = crate::start_log();
        caught(|| std::panic::panic_any(7));
        log_output::exit(0);
    }
    let ended = run(child(TEST, "payload"));
    let report = the_report(&ended.stdout, &here(concat!("std::panic::", "panic_any(7")));
    assert!(
        report.contains(r#" panic_message="(not a string)" "#),
        "{report}"
    );
}

struct PanicsOnDrop;

impl Drop for PanicsOnDrop {
    fn drop(&mut self) {
        panic!("injected while unwinding");
    }
}

/// A panic while unwinding aborts the process, with no flush of the log: both
/// panics have been written by then.
#[test]
fn the_reports_before_an_abort_come_out() {
    const TEST: &str = "panic_hook::tests::the_reports_before_an_abort_come_out";
    if scenario().is_some() {
        // Its writer is slower than the abort, unless the abort waits for it.
        struct Slow(std::io::Stdout);
        impl std::io::Write for Slow {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_millis(5));
                self.0.write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.0.flush()
            }
        }
        install();
        let out = Slow(std::io::stdout());
        let _flush = log_output::init_queued_to(out, crate::log_filter_for(None));
        let _unwinds = PanicsOnDrop;
        panic!("injected first");
    }
    let ended = run(child(TEST, "abort"));
    assert_eq!(
        ended.status.signal(),
        Some(libc::SIGABRT),
        "{}",
        ended.stdout
    );
    let reports = reports(&ended.stdout);
    for statement in [
        "panic!(\"injected first",
        "panic!(\"injected while unwinding",
    ] {
        let location = format!(" location={} ", here(statement));
        let found = reports.iter().filter(|r| r.contains(&location)).count();
        assert_eq!(found, 1, "{statement}: {}", ended.stdout);
    }
}

/// One place that panics over and over is reported ten times a minute, and
/// counted each time; another place is still reported.
#[test]
fn a_panic_that_repeats_is_bounded_and_hides_no_other() {
    const TEST: &str = "panic_hook::tests::a_panic_that_repeats_is_bounded_and_hides_no_other";
    if scenario().is_some() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let _flush = crate::start_log();
        for _ in 0..25 {
            two_lines_on_this_thread();
        }
        two_lines_on_a_named_thread();
        let recorder = DebuggingRecorder::new();
        metrics::with_local_recorder(&recorder, publish_metrics);
        let published = recorder.snapshotter().snapshot().into_vec();
        let [(key, _, _, value)] = &published[..] else {
            panic!("{published:?}");
        };
        assert_eq!(key.key().name(), "ironbgpd_panics_total");
        assert_eq!(*value, DebugValue::Counter(26));
        log_output::exit(0);
    }
    let ended = run(child(TEST, "repeats"));
    assert_eq!(ended.status.code(), Some(0), "{}", ended.stdout);
    let reports = reports(&ended.stdout);
    let of = |statement| {
        let location = format!(" location={} ", here(statement));
        reports.iter().filter(|r| r.contains(&location)).count()
    };
    assert_eq!(of("panic!(\"on this thread"), 10);
    assert_eq!(of(TWO_LINES), 1);
}

/// Ten in a minute; then the next says how many were left out, once.
#[test]
fn the_first_report_of_a_new_minute_counts_what_was_left_out() {
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let mut repeats = Repeats::new(start);
    for _ in 0..10 {
        assert_eq!(repeats.next(at(1)), Some(0));
    }
    for _ in 0..3 {
        assert_eq!(repeats.next(at(59)), None);
    }
    assert_eq!(repeats.next(at(60)), Some(3));
    for _ in 0..9 {
        assert_eq!(repeats.next(at(61)), Some(0));
    }
    assert_eq!(repeats.next(at(119)), None);
    assert_eq!(repeats.next(at(121)), Some(1));
}

/// The field for it, in both forms of the line.
#[test]
fn a_report_says_how_many_were_left_out() {
    const TEST: &str = "panic_hook::tests::a_report_says_how_many_were_left_out";
    if scenario().is_some() {
        let _flush = crate::start_log();
        let place = here("panic!(\"on this thread");
        let mut earlier = Repeats::new(Instant::now());
        earlier.not_logged = 7;
        REPEATS.lock().unwrap().insert(place, earlier);
        two_lines_on_this_thread();
        log_output::exit(0);
    }
    for filter in ["warn", "off"] {
        let mut command = child(TEST, "left out");
        command.env("RUST_LOG", filter);
        let ended = run(command);
        let place = here("panic!(\"on this thread");
        let report = the_report(&ended.stdout, &place);
        let expected = format!(" location={place} not_logged=7 backtrace=");
        assert!(report.contains(&expected), "{report}");
    }
}

/// Nobody reads the log. The thread that panicked goes on, and the report is
/// there once somebody reads: in the log if the queue has room, otherwise on
/// standard error; and with nobody reading that either, the thread still goes
/// on.
#[test]
fn a_panic_with_nobody_reading_holds_nothing_up() {
    const TEST: &str = "panic_hook::tests::a_panic_with_nobody_reading_holds_nothing_up";
    if let Some(scenario) = scenario() {
        let (lines, marker) = scenario.split_once(' ').unwrap();
        let _flush = crate::start_log();
        for n in 0..lines.parse().unwrap() {
            tracing::error!(n, "{}", ".".repeat(1000));
        }
        two_lines_on_a_named_thread();
        if marker.ends_with("false") {
            two_lines_on_this_thread();
            two_lines_on_this_thread();
        }
        // However many panics wait for standard error, one thread does. By
        // name: the kernel may list a thread for a while after it is joined.
        let waiting = std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|task| std::fs::read_to_string(task.unwrap().path().join("comm")).ok())
            .filter(|name| name.trim() == "panic-report")
            .count();
        assert!(waiting <= 1, "{waiting} threads wait");
        File::create(marker).unwrap();
        // The test reads from here on.
        log_output::exit(0);
    }
    let dir = tempfile::tempdir().unwrap();
    // More than a pipe holds (64 KiB); more than it and the queue do.
    for (lines, stderr_is_read) in [(200, true), (10_000, true), (10_000, false)] {
        let marker = dir.path().join(format!("{lines} {stderr_is_read}"));
        let mut command = child(TEST, &format!("{lines} {}", marker.display()));
        let (mut log, log_in) = std::io::pipe().unwrap();
        let mut stderr = tempfile::tempfile().unwrap();
        if stderr_is_read {
            command.stderr(stderr.try_clone().unwrap());
        } else {
            command.stderr(log_in.try_clone().unwrap());
        }
        let mut running = command.stdout(log_in).spawn().unwrap();
        drop(command);
        let deadline = Instant::now() + HANGS;
        while !marker.exists() {
            assert!(Instant::now() < deadline, "{lines}: the thread hangs");
            let ended = running.try_wait().unwrap();
            assert!(ended.is_none() || marker.exists(), "{lines}: {ended:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut text = String::new();
        log.read_to_string(&mut text).unwrap();
        wait(&mut running);
        if !stderr_is_read {
            continue;
        }
        stderr.rewind().unwrap();
        let mut said = String::new();
        stderr.read_to_string(&mut said).unwrap();
        let (has_it, has_not) = if lines == 200 {
            (text, said)
        } else {
            (said, text)
        };
        the_report(&has_it, &here(TWO_LINES));
        assert_eq!(reports(&has_not), [""; 0]);
    }
}

/// A standard error that takes nothing: past the lines that may wait, a report
/// is given up, not queued.
#[test]
fn reports_waiting_for_standard_error_are_bounded() {
    let (stderr, waiting) = mpsc::sync_channel(1);
    to_stderr(&stderr, b"first".to_vec());
    to_stderr(&stderr, b"second".to_vec());
    drop(stderr);
    let lines: Vec<Vec<u8>> = waiting.into_iter().map(|(line, _)| line).collect();
    assert_eq!(lines, [b"first"]);
}

/// A cut falls between characters, at or before the limit; text that just fits
/// is not cut.
#[test]
fn text_is_cut_between_characters() {
    let cut = |max| bounded(format_args!("a\u{20ac}\u{20ac}"), max, "!");
    assert_eq!(cut(0), "!");
    assert_eq!(cut(3), "a!");
    assert_eq!(cut(4), "a\u{20ac}!");
    assert_eq!(cut(6), "a\u{20ac}!");
    assert_eq!(cut(7), "a\u{20ac}\u{20ac}");
}
