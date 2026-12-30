//! Issue #623, ADR-094: nobody reading the daemon's standard output must not
//! stop the daemon, and what is logged is neither lost nor torn while somebody
//! does.
//!
//! Each test runs the real binary with its standard output on a pipe that the
//! test reads, or leaves unread. Under systemd the same thing happens when
//! journald stops reading the stream.
#![cfg(target_os = "linux")]

mod common;

use std::{
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use common::*;
use futures::{SinkExt as _, StreamExt as _};
use ironbgp_client::{DaemonClient as _, IronbgpClient};
use ironbgp_session::message::BgpMessage;

const REPORT: &str = "log lines were lost";

/// The reading end of the daemon's standard output: it keeps what it reads,
/// and stops reading while it is paused.
#[derive(Clone)]
struct LogReader(Arc<(Mutex<Reading>, Condvar)>);

#[derive(Default)]
struct Reading {
    paused: bool,
    /// Close the pipe instead of reading it again.
    closed: bool,
    /// Waited after each read, for a slow reader.
    pause_after_read: Duration,
    ended: bool,
    text: Vec<u8>,
    /// The longest time between one read's return and the next read: how long
    /// this reader itself, not the daemon, kept the pipe from being read.
    longest_gap: Duration,
}

impl LogReader {
    fn new(mut pipe: impl std::io::Read + Send + 'static, reading: Reading) -> Self {
        let shared = Arc::new((Mutex::new(reading), Condvar::new()));
        let reader = Self(Arc::clone(&shared));
        std::thread::spawn(move || {
            let (state, changed) = &*shared;
            let mut chunk = [0; 16 * 1024];
            let mut returned: Option<Instant> = None;
            loop {
                let s = changed
                    .wait_while(state.lock().unwrap(), |s| s.paused)
                    .unwrap();
                if s.closed {
                    return;
                }
                let delay = s.pause_after_read;
                drop(s);
                let reading = Instant::now();
                let n = pipe.read(&mut chunk).unwrap();
                let read = Instant::now();
                let mut s = state.lock().unwrap();
                if let Some(at) = returned {
                    s.longest_gap = s.longest_gap.max(reading - at);
                }
                s.text.extend_from_slice(&chunk[..n]);
                s.ended = n == 0;
                changed.notify_all();
                if n == 0 {
                    return;
                }
                drop(s);
                returned = Some(read);
                std::thread::sleep(delay);
            }
        });
        reader
    }

    fn longest_gap(&self) -> Duration {
        self.0.0.lock().unwrap().longest_gap
    }

    fn set_paused(&self, paused: bool) {
        self.0.0.lock().unwrap().paused = paused;
        self.0.1.notify_all();
    }

    fn slow_down(&self, pause_after_read: Duration) {
        self.0.0.lock().unwrap().pause_after_read = pause_after_read;
    }

    fn close(&self) {
        self.0.0.lock().unwrap().closed = true;
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.0.lock().unwrap().text.clone()).unwrap()
    }

    /// Everything, once the daemon has ended and all it wrote has been read.
    fn to_the_end(&self) -> String {
        let (state, changed) = &*self.0;
        let (s, waited) = changed
            .wait_timeout_while(state.lock().unwrap(), TIMEOUT, |s| !s.ended)
            .unwrap();
        assert!(!waited.timed_out(), "the pipe was never closed");
        String::from_utf8(s.text.clone()).unwrap()
    }
}

struct Piped {
    child: Child,
    client: IronbgpClient,
    metrics_port: u16,
    log: LogReader,
}

impl Drop for Piped {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Piped {
    /// Starts the daemon with two async workers, so that two blocked ones are
    /// all of them, and waits until it answers. Tries other ports if it ends
    /// instead: another process took one.
    async fn start(site: &mut Site) -> Self {
        let lines = std::mem::take(&mut site.daemon_lines);
        for _ in 0..8 {
            let [grpc, metrics] = free_ports();
            site.daemon_lines = format!("{lines}metrics_port = {metrics}\n");
            site.write_config(grpc);
            let mut child = site
                .command()
                .env("TOKIO_WORKER_THREADS", "2")
                .env_remove("JOURNAL_STREAM")
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let log = LogReader::new(child.stdout.take().unwrap(), Reading::default());
            let client = IronbgpClient::connect(format!("http://127.0.0.1:{grpc}")).unwrap();
            let mut daemon = Self {
                child,
                client,
                metrics_port: metrics,
                log,
            };
            let deadline = Instant::now() + TIMEOUT;
            while daemon.child.try_wait().unwrap().is_none() {
                if daemon.client.list_peers().await.is_ok()
                    && daemon.log.text().contains("gRPC management API listening")
                    && serves_metrics(LOOPBACK, metrics).await
                {
                    return daemon;
                }
                assert!(Instant::now() < deadline, "{}", daemon.log.text());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        panic!("the daemon did not start on any of the ports");
    }

    /// Lines counted as lost for `reason` (`queue_full` or `write_failed`).
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    async fn lost(&self, reason: &str) -> u64 {
        let series = format!("ironbgpd_log_lines_dropped_total{{reason=\"{reason}\"}}");
        metric_value(LOOPBACK, self.metrics_port, &series)
            .await
            .unwrap_or(0.0) as u64
    }

    /// Originates [`batch`]`(number, n)`; fails if the call does not return.
    async fn originate(&mut self, number: u32, n: u32) {
        let routes = self.client.originate_routes(batch(number, n));
        tokio::time::timeout(TIMEOUT, routes)
            .await
            .expect("the call never returned")
            .unwrap();
    }

    fn stop(&self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    async fn exit_code(&mut self, within: Duration) -> Option<i32> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(
                Instant::now() < deadline,
                "still running after {within:?}:\n{}",
                self.log.text()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// `n` routes of one batch, distinct between batches.
fn batch(number: u32, n: u32) -> Vec<ironbgp_client::types::OriginateRouteParams> {
    (0..n)
        .map(|i| {
            let [_, b, c, d] = i.to_be_bytes();
            route(&format!("{}.{b}.{c}.{d}/32", 100 + number))
        })
        .collect()
}

/// A peer's side of a session: sends a KEEPALIVE each second and records when
/// each of the daemon's came. Ends when the daemon closes the connection.
fn keep_alive(mut session: Session) -> Arc<Mutex<Vec<Instant>>> {
    let came = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&came);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if session.writer.send(BgpMessage::Keepalive).await.is_err() {
                        return;
                    }
                }
                message = session.reader.next() => match message {
                    Some(Ok(BgpMessage::Keepalive)) => record.lock().unwrap().push(Instant::now()),
                    Some(Ok(BgpMessage::Notification(_)) | Err(_)) | None => return,
                    Some(Ok(_)) => {}
                },
            }
        }
    });
    came
}

/// The number in `field=<number>` on `line`.
fn number(line: &str, field: &str) -> u64 {
    let (_, rest) = line.split_once(&format!("{field}=")).unwrap();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap()
}

/// Every line is whole: it starts with the time, as the format writes it, and
/// holds no second one.
fn assert_whole_lines(text: &str) {
    assert!(text.ends_with('\n'), "the last line is cut short");
    for line in text.lines() {
        let time = line.split(' ').next().unwrap();
        assert!(
            time.len() == 27 && time.starts_with("20") && time.ends_with('Z'),
            "{line:?}"
        );
        assert_eq!(
            line.matches(" ironbgpd::route: ").count().max(1),
            1,
            "{line:?}"
        );
    }
}

/// The finding. The log reader stops; the daemon logs far more than the pipe
/// and its own queue hold. KEEPALIVEs still reach the peer (RFC 4271 §4.4: one
/// per third of the hold time, here each second), and a change, which needs
/// the state lock, is still answered. Once the reader is back, the lines that
/// were lost are reported, and the count is the metric's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_log_nobody_reads_stops_neither_keepalives_nor_changes() {
    let peer = FakePeer::bind().await;
    let mut site = Site::new(peer.table("hold_time = 3"));
    site.log_filter = "info,ironbgpd=debug";
    let mut daemon = Piped::start(&mut site).await;
    let keepalives = keep_alive(peer.accept().await);

    daemon.log.set_paused(true);
    for number in 0..4 {
        // With a writer that blocks, a call never returns.
        let mut client = daemon.client.clone();
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::spawn(async move { client.originate_routes(batch(number, 10_000)).await }),
        )
        .await;
    }

    let stalled = Instant::now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let since = keepalives
        .lock()
        .unwrap()
        .iter()
        .filter(|at| **at > stalled)
        .count();
    assert!(since >= 3, "{since} KEEPALIVEs in 5 s with the log stalled");
    tokio::time::timeout(
        Duration::from_secs(5),
        daemon.client.originate_route(route("198.51.100.0/24")),
    )
    .await
    .expect("a change waited for the log")
    .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while daemon.lost("queue_full").await == 0 {
        assert!(Instant::now() < deadline, "no line was counted as dropped");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The count of panics is there from the start (ADR-098).
    let panics = metric_value(LOOPBACK, daemon.metrics_port, "ironbgpd_panics_total").await;
    assert_eq!(panics, Some(0.0));

    let before = daemon.log.text().len();
    daemon.log.set_paused(false);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let reported: u64 = daemon
            .log
            .text()
            .lines()
            .filter(|l| l.contains(REPORT))
            .map(|l| number(l, "queue_full"))
            .sum();
        if reported > 0 && reported == daemon.lost("queue_full").await {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "reported {reported}, counted {}",
            daemon.lost("queue_full").await
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    daemon.stop();
    assert_eq!(daemon.exit_code(TIMEOUT).await, Some(0));
    let text = daemon.log.to_the_end();
    assert_whole_lines(&text);
    assert!(text.contains("ironbgpd stopped"), "{text}");
    // ADR-094: what is not above INFO may fill half of 4 MiB.
    let kept = text.len() - before;
    assert!(kept > 2 * 1024 * 1024, "only {kept} bytes were kept");
}

/// Records how late a thread that sleeps 10 ms at a time wakes: how long the
/// whole machine stopped running this process (a loaded CI runner, a paused
/// VM), whatever the daemon does.
struct Watchdog {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<Duration>,
}

impl Watchdog {
    const TICK: Duration = Duration::from_millis(10);

    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut latest = Duration::ZERO;
            while !stopped.load(Ordering::Relaxed) {
                let asleep = Instant::now();
                std::thread::sleep(Self::TICK);
                latest = latest.max(asleep.elapsed().saturating_sub(Self::TICK));
            }
            latest
        });
        Self { stop, thread }
    }

    /// The latest it woke.
    fn finish(self) -> Duration {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.join().unwrap()
    }
}

/// A gap this long in reading, or in running at all, means the run did not
/// have "a reader that reads": the daemon stops waiting for one that takes
/// nothing for a second (`log_queue::STALLED`, ADR-094), and is right to.
const STALL_EVIDENCE: Duration = Duration::from_millis(500);

/// A reader that is slow, but reads, gets every line: those of a batch far
/// larger than the queue (the call waits for it, ADR-094), and then, though
/// the daemon is told to stop at once, the last line of a normal stop.
///
/// That a reader reads is observed, not assumed (TESTING.md lesson 13): a run
/// in which this reader, or the machine, stopped for [`STALL_EVIDENCE`] proves
/// nothing about lost lines and is run again, up to three times. Lines lost in
/// a run without such a stop fail the test, and so does a torn line or a
/// failed stop in any run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_reader_gets_every_line_up_to_the_last_of_a_stop() {
    const ROUTES: u32 = 40_000;
    let mut stalls = Vec::new();
    for _ in 0..3 {
        let watchdog = Watchdog::start();
        let mut site = Site::new("");
        site.log_filter = "info,ironbgpd::route=debug";
        let mut daemon = Piped::start(&mut site).await;
        daemon.log.slow_down(Duration::from_millis(2));
        daemon.originate(0, ROUTES).await;
        daemon.stop();
        assert_eq!(daemon.exit_code(TIMEOUT).await, Some(0));

        let text = daemon.log.to_the_end();
        let (gap, late) = (daemon.log.longest_gap(), watchdog.finish());
        assert_whole_lines(&text);
        if text.contains(REPORT) {
            assert!(
                gap >= STALL_EVIDENCE || late >= STALL_EVIDENCE,
                "lines were dropped, though the reader never stopped for {STALL_EVIDENCE:?} \
                 (longest gap between reads {gap:?}, the machine at most {late:?} late)"
            );
            let stall = format!("reader gap {gap:?}, machine {late:?} late");
            eprintln!("lines were lost to a stall ({stall}); running again");
            stalls.push(stall);
            continue;
        }
        assert!(
            text.len() > 4 * 1024 * 1024,
            "the queue could have held it all: {} bytes",
            text.len()
        );
        let originated: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("route originated"))
            .collect();
        assert_eq!(originated.len(), ROUTES as usize);
        for (line, sent) in originated.iter().zip(batch(0, ROUTES)) {
            assert!(line.contains(&format!("prefix={} ", sent.prefix)), "{line}");
        }
        assert!(
            text.lines().last().unwrap().contains("ironbgpd stopped"),
            "the last lines (longest gap between reads {gap:?}, the machine at most {late:?} late):\n{}",
            last_lines(&text, 20)
        );
        return;
    }
    panic!("every run lost lines to a stalled reader or machine: {stalls:?}");
}

/// Nobody reads the log, and the daemon is told to stop: it stops. The wait
/// for the reader has a deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_log_nobody_reads_does_not_hang_a_stop() {
    let mut site = Site::new("");
    site.log_filter = "info,ironbgpd::route=debug";
    let mut daemon = Piped::start(&mut site).await;
    daemon.log.set_paused(true);
    daemon.originate(0, 10_000).await;
    daemon.stop();
    assert_eq!(daemon.exit_code(TIMEOUT).await, Some(0));
}

/// The reader goes away for good (EPIPE): the daemon goes on, counts what it
/// cannot write, and stops as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_log_pipe_does_not_end_the_daemon() {
    let mut site = Site::new("");
    site.log_filter = "info,ironbgpd=debug";
    let mut daemon = Piped::start(&mut site).await;
    daemon.log.close();
    let deadline = Instant::now() + TIMEOUT;
    // The reader closes the pipe once its read returns, after some line.
    while daemon.lost("write_failed").await == 0 {
        assert!(Instant::now() < deadline, "no failed write was counted");
        daemon
            .client
            .originate_route(route("198.51.100.0/24"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    daemon.stop();
    assert_eq!(daemon.exit_code(TIMEOUT).await, Some(0));
}

/// Enough peers, in both the configuration and the sidecar, for a WARN line
/// each to overfill a pipe.
const WARNED_PEERS: usize = 1000;

/// A start that logs a warning per peer and then fails, because the test holds
/// its management port. Returns the process and the port's holder.
fn failing_start(dir: &std::path::Path) -> (Child, std::net::TcpListener) {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let grpc = taken.local_addr().unwrap().port();
    let peers = (0..WARNED_PEERS)
        .map(|n| {
            format!(
                "[[peers]]\naddress = \"10.1.{}.{}\"\nremote_as = 64496\n",
                n / 250,
                n % 250 + 1
            )
        })
        .collect::<Vec<_>>()
        .concat();
    let config = dir.join("ironbgpd.toml");
    std::fs::write(
        &config,
        format!(
            "[daemon]\nlocal_as = 64511\nbgp_id = \"192.0.2.1\"\ngrpc_port = {grpc}\n\
             bgp_port = 0\nfib_install = false\n{peers}"
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("dynamic_peers.toml"),
        format!("version = 1\n{peers}"),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
        .arg(config)
        .env_remove("RUST_LOG")
        .env_remove("JOURNAL_STREAM")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    (child, taken)
}

fn wait(child: &mut Child) -> Option<i32> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the daemon did not exit");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A failed start, and the loss of something required, end the process with
/// the reason on the last line: it comes out, behind more lines than the pipe
/// holds, to a reader slower than the daemon.
#[test]
fn a_failed_start_gets_every_line_out_before_it_exits() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, _taken) = failing_start(dir.path());
    let log = LogReader::new(
        child.stdout.take().unwrap(),
        Reading {
            // About 0.5 s for what the pipe does not hold: longer than the
            // start takes to fail, well inside the wait for the reader.
            pause_after_read: Duration::from_millis(60),
            ..Reading::default()
        },
    );
    assert_eq!(wait(&mut child), Some(1));
    let text = log.to_the_end();
    assert_whole_lines(&text);
    let warned = text.lines().filter(|l| l.contains(" WARN ")).count();
    assert!(warned >= WARNED_PEERS, "{warned} warnings");
    assert!(text.len() > 64 * 1024, "the pipe could have held it all");
    let last = text.lines().last().unwrap();
    assert!(last.contains("ERROR") && last.contains("ironbgpd exiting"));
}

/// The same failed start with nobody reading at all still ends.
#[test]
fn a_failed_start_with_nobody_reading_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, _taken) = failing_start(dir.path());
    assert_eq!(wait(&mut child), Some(1));
}

/// A refused configuration says why on standard error, whatever has become of
/// standard output.
#[test]
fn a_refused_configuration_says_why_with_standard_output_unusable() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("ironbgpd.toml");
    std::fs::write(&config, "[daemon]\nlocal_as = 0\nbgp_id = \"192.0.2.1\"\n").unwrap();
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
        .arg(&config)
        .stdout(full)
        .output()
        .unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(said.contains("local_as"), "{said}");
    assert!(!said.contains("panicked"), "{said}");
}

/// `ironbgpd check` whose answer cannot be printed says so and fails, rather
/// than panic or claim success.
#[test]
fn a_check_whose_answer_cannot_be_printed_fails() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("ironbgpd.toml");
    std::fs::write(
        &config,
        "[daemon]\nlocal_as = 64511\nbgp_id = \"192.0.2.1\"\n",
    )
    .unwrap();
    for (stdout, code) in [("/dev/full", 1), ("/dev/null", 0)] {
        let stdout = std::fs::OpenOptions::new()
            .write(true)
            .open(stdout)
            .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
            .arg("check")
            .arg(&config)
            .stdout(stdout)
            .output()
            .unwrap();
        let said = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(code), "{said}");
        assert_eq!(
            said.contains("cannot write to standard output"),
            code == 1,
            "{said}"
        );
        assert!(!said.contains("panicked"), "{said}");
    }
}
