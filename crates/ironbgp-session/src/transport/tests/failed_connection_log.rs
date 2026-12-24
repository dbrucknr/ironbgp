//! Issue #636: a connection that fails before Established is logged, with its
//! cause and when the next attempt is due; repeats are bounded (ADR-095).
//!
//! What the delays are to be comes from RFC 4271 §8.2.2 and the configured
//! timers: in Connect and `OpenSent`, `TcpConnectionFails` (Event 18) restarts
//! the `ConnectRetryTimer`; in `OpenConfirm` it leads to Idle, where this
//! session waits for the `IdleHoldTime` (§8.1.1). The tests configure a
//! `ConnectRetryTime` that is not the default, so a constant would show.
//!
//! Each test waits for the line itself, or for the session's task to end, so
//! a line that is never written is found by the end of the task and not by a
//! sleep.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::Once;

use tracing::field::{Field, Visit};
use tracing::subscriber::Interest;
use tracing::{Event, Instrument as _, Level, Metadata, Subscriber, span};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

use super::*;
use crate::fsm::State;
use crate::transport::{SESSION_LOG_TARGET, TimerJitter, session_span, spawn_with_jitter};

const FAILED: &str = "connection to the peer failed";
const PEER_CLOSED: &str = "the peer closed the connection";

pub(super) type Dial = tokio::sync::oneshot::Sender<io::Result<TcpStream>>;

// ── Capture ──────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub(in crate::transport) struct Line {
    /// When it was written.
    pub(super) at: tokio::time::Instant,
    pub(in crate::transport) level: Level,
    target: &'static str,
    pub(in crate::transport) fields: BTreeMap<&'static str, String>,
}

impl Line {
    pub(in crate::transport) fn message(&self) -> &str {
        &self.fields["message"]
    }

    /// Asserts everything a failure line says, at `level`.
    fn assert_is(&self, level: Level, state: State, cause: &str, next: &str, failures: u64) {
        let field = |name: &str| self.fields.get(name).map_or("(absent)", String::as_str);
        assert_eq!(
            (
                self.level,
                self.target,
                field("fsm_state"),
                field("cause"),
                field("next_attempt"),
                field("failures"),
            ),
            (
                level,
                SESSION_LOG_TARGET,
                format!("{state:?}").as_str(),
                cause,
                next,
                failures.to_string().as_str(),
            ),
            "{self:?}"
        );
        assert!(self.fields.contains_key("peer"), "{self:?}");
    }
}

impl Visit for Line {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields.insert(field.name(), value.to_owned());
    }
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.fields.insert(field.name(), format!("{value:?}"));
    }
}

struct ToChannel(mpsc::UnboundedSender<Line>);

impl<S: Subscriber> Layer<S> for ToChannel {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut line = Line {
            at: tokio::time::Instant::now(),
            level: *event.metadata().level(),
            target: event.metadata().target(),
            fields: BTreeMap::new(),
        };
        event.record(&mut line);
        let _ = self.0.send(line);
    }
}

/// Every thread's fallback subscriber: it logs nothing, and keeps a thread
/// without a capture from having a callsite cached as never wanted
/// (`TESTING.md` lesson 20; the same as ironbgpd's `log_capture`).
struct InterestGuard;

impl Subscriber for InterestGuard {
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        false
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, _: &Event<'_>) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

pub(super) fn guard_interest() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::subscriber::set_global_default(InterestGuard).unwrap();
        tracing::callsite::rebuild_interest_cache();
    });
}

/// The lines logged on this thread, at every level.
pub(in crate::transport) struct Lines {
    /// How long to wait for a line before the test fails. On a paused clock
    /// it costs nothing, and has to outlast the timer the line waits for.
    patience: Duration,
    rx: mpsc::UnboundedReceiver<Line>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl Lines {
    fn capture() -> Self {
        Self::capture_for(Duration::from_secs(10))
    }

    /// For a test on a paused clock.
    pub(in crate::transport) fn capture_paused() -> Self {
        Self::capture_for(Duration::from_secs(600))
    }

    fn capture_for(patience: Duration) -> Self {
        guard_interest();
        let (tx, rx) = mpsc::unbounded_channel();
        let subscriber = tracing_subscriber::registry().with(ToChannel(tx));
        Self {
            patience,
            rx,
            _guard: tracing::subscriber::set_default(subscriber),
        }
    }

    /// Waits for the next line of any kind.
    async fn next(&mut self) -> Line {
        tokio::time::timeout(self.patience, self.rx.recv())
            .await
            .expect("the line was never written")
            .unwrap()
    }

    /// Waits for the next failure line.
    async fn next_failure(&mut self) -> Line {
        tokio::time::timeout(self.patience, async {
            loop {
                let line = self.rx.recv().await.unwrap();
                if line.message() == FAILED {
                    return line;
                }
            }
        })
        .await
        .expect("no failure line")
    }

    /// The lines written and not yet taken.
    pub(in crate::transport) fn taken(&mut self) -> Vec<Line> {
        std::iter::from_fn(|| self.rx.try_recv().ok()).collect()
    }

    /// The failure lines written and not yet taken.
    fn failures(&mut self) -> Vec<Line> {
        self.taken()
            .into_iter()
            .filter(|l| l.message() == FAILED)
            .collect()
    }
}

// ── Sessions ─────────────────────────────────────────────────────────────────

fn config() -> SessionConfig {
    let mut config = test_config();
    config.connect_retry_time = Duration::from_millis(7500);
    config
}

/// [`crate::transport::spawn`] without jitter: the tests here say when the
/// next attempt is due.
fn spawn(config: SessionConfig) -> SpawnedSessionHandle {
    let span = session_span(&config);
    let (mut session, handle) = Session::<FramedBgpTransport>::new(config);
    session.jitter = TimerJitter::none();
    session.connect_factory = Some(Box::new(FramedBgpTransport::from_stream));
    tokio::spawn(session.run().instrument(span));
    handle
}

/// [`crate::transport::spawn_with`] without jitter.
fn spawn_with<T: BgpTransport>(config: SessionConfig, transport: T) -> SpawnedSessionHandle {
    spawn_with_jitter(config, transport, TimerJitter::none())
}

/// A session whose dials the test completes.
fn spawn_held_dials(
    config: SessionConfig,
) -> (SpawnedSessionHandle, mpsc::UnboundedReceiver<Dial>) {
    spawn_held_dials_with(config, TimerJitter::none())
}

/// [`spawn_held_dials`], with the given jitter.
pub(super) fn spawn_held_dials_with(
    config: SessionConfig,
    jitter: TimerJitter,
) -> (SpawnedSessionHandle, mpsc::UnboundedReceiver<Dial>) {
    let span = session_span(&config);
    let (mut session, handle) = Session::<FramedBgpTransport>::new(config);
    session.connect_factory = Some(Box::new(FramedBgpTransport::from_stream));
    session.jitter = jitter;
    let (tx, dials) = mpsc::unbounded_channel();
    session.test_dials = Some(tx);
    tokio::spawn(session.run().instrument(span));
    (handle, dials)
}

fn os_error(kind: io::ErrorKind, text: &str) -> io::Error {
    io::Error::new(kind, text.to_owned())
}

fn refuse(dial: Dial) {
    dial.send(Err(os_error(io::ErrorKind::ConnectionRefused, "refused")))
        .unwrap();
}

/// Retires the session and waits for its task to end: everything it was going
/// to log, it has.
pub(super) async fn end(handle: SpawnedSessionHandle) {
    let SpawnedSessionHandle {
        cmd_tx,
        mut event_rx,
    } = handle;
    cmd_tx.send(SessionCommand::Retire).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while event_rx.recv().await.is_some() {}
    })
    .await
    .expect("the session did not end");
}

async fn next(peer: &mut MockPeer) -> BgpMessage {
    tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
        .await
        .expect("timed out")
        .expect("closed")
}

async fn expect_open(peer: &mut FramedBgpTransport) {
    let open = tokio::time::timeout(Duration::from_secs(5), peer.recv())
        .await
        .expect("timed out waiting for an OPEN");
    assert!(matches!(open, Some(Ok(BgpMessage::Open(_)))), "{open:?}");
}

// ── Each kind of failure ─────────────────────────────────────────────────────

/// A real refused dial. Linux refuses a SYN to a port that is bound with no
/// listener, and the port stays reserved while it is bound.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_refused_dial_is_logged_with_the_os_error() {
    let mut lines = Lines::capture();
    let held = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    held.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let mut config = config();
    config.peer_addr = held.local_addr().unwrap().as_socket().unwrap();
    let handle = spawn(config);
    handle.start().await;

    lines.next_failure().await.assert_is(
        Level::INFO,
        State::Connect,
        "could not connect: Connection refused (os error 111)",
        "in 7.5s",
        1,
    );
}

/// The issue's second case: the peer accepts and then ends the connection
/// without a message. It reads our OPEN first, so that its close is a FIN and
/// not a reset.
#[tokio::test]
async fn a_connection_the_peer_closes_before_its_open_is_logged() {
    let mut lines = Lines::capture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = config();
    config.peer_addr = listener.local_addr().unwrap();
    let handle = spawn(config);
    handle.start().await;
    let mut peer = FramedBgpTransport::from_stream(listener.accept().await.unwrap().0);
    expect_open(&mut peer).await;
    drop(peer);

    lines
        .next_failure()
        .await
        .assert_is(Level::INFO, State::OpenSent, PEER_CLOSED, "in 7.5s", 1);
}

/// A peer that accepts and closes at once, its socket still holding our OPEN.
/// Whether this side first sees the end of the stream, a reset or a failed
/// write depends on timing, and each of them is one line.
#[tokio::test]
async fn a_connection_closed_at_once_is_one_line() {
    let mut lines = Lines::capture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = config();
    config.peer_addr = listener.local_addr().unwrap();
    let handle = spawn(config);
    handle.start().await;
    drop(listener.accept().await.unwrap());

    let line = lines.next_failure().await;
    let cause = &line.fields["cause"];
    assert!(
        cause == PEER_CLOSED
            || cause.starts_with("error reading from the peer: ")
            || cause.starts_with("error writing to the peer: "),
        "{line:?}"
    );
    line.assert_is(Level::INFO, State::OpenSent, cause, "in 7.5s", 1);
    end(handle).await;
    assert!(lines.failures().is_empty());
}

/// After both OPENs the failure leads to Idle, and the next attempt waits for
/// the `IdleHoldTimer`, which damping doubles: 1 s, then 2 s.
#[tokio::test]
async fn a_loss_in_open_confirm_gives_the_damped_idle_hold_time() {
    let mut lines = Lines::capture();
    let (handle, mut dials) = spawn_held_dials(config());
    handle.start().await;
    for (level, next, failures) in [(Level::INFO, "in 1s", 1), (Level::DEBUG, "in 2s", 2)] {
        let dial = dials.recv().await.unwrap();
        let (ours, mut peer) = candidate_pair().await;
        dial.send(Ok(ours)).unwrap();
        expect_open(&mut peer).await;
        peer.send(peer_open()).await.unwrap();
        let keepalive = peer.recv().await;
        assert!(matches!(keepalive, Some(Ok(BgpMessage::Keepalive))));
        drop(peer);
        lines.next_failure().await.assert_is(
            level,
            State::OpenConfirm,
            PEER_CLOSED,
            next,
            failures,
        );
    }
}

/// A peer that drops our SYN: the dial is still waiting when the
/// `ConnectRetryTimer` expires, and RFC 4271 §8.2.2 Connect, Event 9 replaces
/// it with a new one at once.
#[tokio::test(start_paused = true)]
async fn a_dial_with_no_answer_is_logged_when_it_is_given_up() {
    let mut lines = Lines::capture_paused();
    let (handle, mut dials) = spawn_held_dials(config());
    let started = tokio::time::Instant::now();
    handle.start().await;
    let _unanswered = dials.recv().await.unwrap();

    let line = lines.next_failure().await;
    assert_eq!(started.elapsed(), Duration::from_millis(7500));
    line.assert_is(
        Level::INFO,
        State::Connect,
        "no answer to the connection attempt before the ConnectRetryTimer expired",
        "under way",
        1,
    );
    assert!(dials.recv().await.is_some(), "the next attempt");
}

/// In Active there is no dial to give up: the timer starts the next one, and
/// that is no failure.
#[tokio::test(start_paused = true)]
async fn the_retry_timer_in_active_is_not_a_failure() {
    let mut lines = Lines::capture_paused();
    let (handle, mut dials) = spawn_held_dials(config());
    handle.start().await;
    refuse(dials.recv().await.unwrap());
    assert_eq!(lines.next_failure().await.level, Level::INFO);
    let _second = dials.recv().await.unwrap();
    end(handle).await;
    assert!(lines.failures().is_empty());
}

/// A read error before Established is the failure line alone; in Established
/// it is the WARN line it was, and the daemon logs `session down`.
#[tokio::test]
async fn a_read_error_is_one_line_in_every_state() {
    for established in [false, true] {
        let mut lines = Lines::capture();
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(config(), mock);
        handle.start().await;
        if established {
            complete_handshake(&mut handle, &mut peer, peer_open()).await;
        } else {
            assert!(matches!(next(&mut peer).await, BgpMessage::Open(_)));
        }
        let reset = os_error(io::ErrorKind::ConnectionReset, "reset");
        peer.recv_tx.send(Err(FramingError::Io(reset))).unwrap();
        if established {
            let _ = expect_terminated(&mut handle, Duration::from_secs(1)).await;
            end(handle).await;
            let seen: Vec<Line> = std::iter::from_fn(|| lines.rx.try_recv().ok()).collect();
            assert!(seen.iter().all(|l| l.message() != FAILED), "{seen:?}");
            let read: Vec<_> = seen
                .iter()
                .filter(|l| l.message() == "error reading from the peer")
                .collect();
            assert_eq!(read.len(), 1, "{seen:?}");
            assert_eq!(read[0].level, Level::WARN);
        } else {
            let line = loop {
                let line = lines.next().await;
                assert_ne!(line.message(), "error reading from the peer");
                if line.message() == FAILED {
                    break line;
                }
            };
            line.assert_is(
                Level::INFO,
                State::OpenSent,
                "error reading from the peer: reset",
                "in 7.5s",
                1,
            );
        }
    }
}

/// Our OPEN cannot be written.
#[tokio::test]
async fn a_failed_write_is_logged() {
    let mut lines = Lines::capture();
    let (mock, peer) = MockTransport::pair();
    peer.fail_send.store(true, Ordering::SeqCst);
    let handle = spawn_with(config(), mock);
    handle.start().await;
    lines.next_failure().await.assert_is(
        Level::INFO,
        State::OpenSent,
        "error writing to the peer: mock: send failed",
        "in 7.5s",
        1,
    );
}

/// The OPEN does not fit the socket at once, and the write fails later.
#[tokio::test]
async fn a_write_that_fails_later_is_logged() {
    struct Late(MockReader);
    struct LateWriter {
        polled: bool,
    }
    impl BgpTransport for Late {
        type Reader = MockReader;
        type Writer = LateWriter;
        fn into_split(self) -> (MockReader, LateWriter) {
            (self.0, LateWriter { polled: false })
        }
    }
    impl BgpWriter for LateWriter {
        fn queue(&mut self, _: BgpMessage) -> io::Result<usize> {
            Ok(1)
        }
        async fn flush(&mut self) -> io::Result<MessagesWritten> {
            if !std::mem::replace(&mut self.polled, true) {
                std::future::pending::<()>().await;
            }
            Err(os_error(io::ErrorKind::BrokenPipe, "broken pipe"))
        }
    }

    let mut lines = Lines::capture();
    let (_tx, rx) = mpsc::unbounded_channel();
    let handle = spawn_with(config(), Late(MockReader(rx)));
    handle.start().await;
    lines.next_failure().await.assert_is(
        Level::INFO,
        State::OpenSent,
        "error writing to the peer: broken pipe",
        "in 7.5s",
        1,
    );
}

/// What "in" says is the time left, to a tenth of a second.
#[test]
fn the_next_attempt_is_rounded_to_a_tenth_of_a_second() {
    let said = |ms| crate::transport::next_attempt_in(Duration::from_millis(ms));
    assert_eq!(said(119_999), "in 120s");
    assert_eq!(said(120_000), "in 120s");
    assert_eq!(said(1_449), "in 1.4s");
    assert_eq!(said(1_450), "in 1.5s");
    assert_eq!(said(0), "in 0s");
}

// ── Repeats ──────────────────────────────────────────────────────────────────

/// A peer that refuses for 10 hours, dialled every 120 s: 300 attempts, the
/// first at INFO and then one an hour (every 30th), and each of the others at
/// DEBUG.
#[tokio::test(start_paused = true)]
async fn a_peer_that_is_down_for_hours_is_one_info_line_an_hour() {
    let mut lines = Lines::capture_paused();
    let mut config = config();
    config.connect_retry_time = Duration::from_secs(120);
    let (handle, mut dials) = spawn_held_dials(config);
    handle.start().await;
    for attempt in 0..300 {
        refuse(dials.recv().await.unwrap());
        let level = if attempt % 30 == 0 {
            Level::INFO
        } else {
            Level::DEBUG
        };
        lines.next_failure().await.assert_is(
            level,
            State::Connect,
            "could not connect: refused",
            "in 120s",
            attempt + 1,
        );
    }
}

/// Each change of cause is at INFO, and a repeat of the new one is not.
#[tokio::test(start_paused = true)]
async fn each_change_of_cause_is_logged_at_info() {
    let mut lines = Lines::capture_paused();
    let (handle, mut dials) = spawn_held_dials(config());
    handle.start().await;
    let steps = [
        ("refused", Level::INFO),
        ("refused", Level::DEBUG),
        ("no route to host", Level::INFO),
        ("no route to host", Level::DEBUG),
        ("refused", Level::INFO),
    ];
    for (n, (error, level)) in (1..).zip(steps) {
        let dial = dials.recv().await.unwrap();
        dial.send(Err(os_error(io::ErrorKind::Other, error)))
            .unwrap();
        let cause = format!("could not connect: {error}");
        lines
            .next_failure()
            .await
            .assert_is(level, State::Connect, &cause, "in 7.5s", n);
    }
}

/// A cause that alternates on every attempt, as often as the shortest
/// `ConnectRetryTime` allows, for two hours: every attempt is a change, and
/// still at most five are at INFO in each hour. None is lost: each of the
/// others is at DEBUG.
#[tokio::test(start_paused = true)]
async fn an_alternating_cause_is_bounded() {
    let mut lines = Lines::capture_paused();
    let mut config = config();
    config.connect_retry_time = MIN_CONNECT_RETRY_TIME;
    let (handle, mut dials) = spawn_held_dials(config);
    handle.start().await;
    let mut info = vec![];
    for second in 0..7200 {
        let dial = dials.recv().await.unwrap();
        let error = ["refused", "unreachable"][second % 2];
        dial.send(Err(os_error(io::ErrorKind::Other, error)))
            .unwrap();
        if lines.next_failure().await.level == Level::INFO {
            info.push(second);
        }
    }
    // An hour after the first five there is room again. Attempt 3600 has the
    // cause attempt 4 was reported with, so the next change is 3601.
    assert_eq!(info, [0, 1, 2, 3, 4, 3601, 3602, 3603, 3604, 3605]);
}

/// The first failure after an Established session is news, though its cause
/// was reported before the session came up. The end of the session itself is
/// the daemon's `session down`, not a failed connection.
#[tokio::test]
async fn reaching_established_starts_the_reporting_over() {
    let mut lines = Lines::capture();
    let mut config = config();
    config.connect_retry_time = MIN_CONNECT_RETRY_TIME;
    let (mut handle, mut dials) = spawn_held_dials(config);
    handle.start().await;
    refuse(dials.recv().await.unwrap());
    assert_eq!(lines.next_failure().await.level, Level::INFO);

    let dial = dials.recv().await.unwrap();
    let (ours, mut peer) = candidate_pair().await;
    dial.send(Ok(ours)).unwrap();
    expect_open(&mut peer).await;
    peer.send(peer_open()).await.unwrap();
    peer.send(BgpMessage::Keepalive).await.unwrap();
    let event = handle.next_event().await;
    assert!(matches!(event, Some(SessionEvent::Established(_))));
    drop(peer);
    let _ = expect_terminated(&mut handle, Duration::from_secs(1)).await;

    let dial = dials.recv().await.unwrap();
    assert!(lines.failures().is_empty(), "the session's own end");
    refuse(dial);
    lines.next_failure().await.assert_is(
        Level::INFO,
        State::Connect,
        "could not connect: refused",
        "in 1s",
        1,
    );
}

/// An operator who stops and starts the session sees how the start went.
#[tokio::test(start_paused = true)]
async fn starting_the_session_starts_the_reporting_over() {
    let mut lines = Lines::capture_paused();
    let (handle, mut dials) = spawn_held_dials(config());
    for _ in 0..2 {
        handle.start().await;
        refuse(dials.recv().await.unwrap());
        lines.next_failure().await.assert_is(
            Level::INFO,
            State::Connect,
            "could not connect: refused",
            "in 7.5s",
            1,
        );
        handle.stop().await;
    }
}

// ── What is no failed connection ─────────────────────────────────────────────

/// Stopping a session that is dialling, or that waits for the peer's OPEN, and
/// ending its task, as at shutdown.
#[tokio::test]
async fn a_stop_is_not_a_failure() {
    let mut lines = Lines::capture();
    let (handle, mut dials) = spawn_held_dials(config());
    handle.start().await;
    let in_flight = dials.recv().await.unwrap();
    handle.stop().await;
    handle.start().await;
    let dial = dials.recv().await.unwrap();
    let (ours, mut peer) = candidate_pair().await;
    dial.send(Ok(ours)).unwrap();
    expect_open(&mut peer).await;
    drop(in_flight);
    end(handle).await;
    assert!(lines.failures().is_empty());
}

/// The peer ends the attempt with a NOTIFICATION and closes: its own line
/// says so. One test for each state before Established.
#[tokio::test]
async fn a_close_after_a_notification_is_not_a_failure() {
    for confirm in [false, true] {
        let mut lines = Lines::capture();
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(config(), mock);
        handle.start().await;
        assert!(matches!(next(&mut peer).await, BgpMessage::Open(_)));
        if confirm {
            peer.recv_tx.send(Ok(peer_open())).unwrap();
            assert!(matches!(next(&mut peer).await, BgpMessage::Keepalive));
        }
        peer.recv_tx
            .send(Ok(BgpMessage::Notification(NotificationMessage {
                error: NotificationError::Cease(CeaseError::ConnectionRejected),
                data: vec![],
            })))
            .unwrap();
        // The end of the stream.
        drop(peer.recv_tx);
        let received = loop {
            let line = lines.next().await;
            assert_ne!(line.message(), FAILED);
            if line.message() == "NOTIFICATION received" {
                break line;
            }
        };
        assert_eq!(received.level, Level::WARN);
        handle.cmd_tx.send(SessionCommand::Retire).await.unwrap();
        while handle.next_event().await.is_some() {}
        assert!(lines.failures().is_empty(), "confirm={confirm}");
    }
}

/// This side refuses the peer's OPEN and the NOTIFICATION cannot be written:
/// `NOTIFICATION sent` has said why the connection is closed.
#[tokio::test]
async fn a_notification_that_cannot_be_written_is_not_a_failure() {
    let mut lines = Lines::capture();
    let (mock, mut peer) = MockTransport::pair();
    let handle = spawn_with(config(), mock);
    handle.start().await;
    assert!(matches!(next(&mut peer).await, BgpMessage::Open(_)));
    peer.fail_send.store(true, Ordering::SeqCst);
    let BgpMessage::Open(mut open) = peer_open() else {
        unreachable!()
    };
    open.version = 3;
    peer.recv_tx.send(Ok(BgpMessage::Open(open))).unwrap();
    loop {
        let line = lines.next().await;
        assert_ne!(line.message(), FAILED);
        if line.message() == "NOTIFICATION sent" {
            break;
        }
    }
    end(handle).await;
    assert!(lines.failures().is_empty());
}

/// The peer closes the session's connection and keeps the other one, as in a
/// collision (RFC 4271 §6.8): the session carries on, whichever the session
/// sees first, so nothing has failed.
#[tokio::test]
async fn a_connection_given_up_for_a_candidate_is_not_a_failure() {
    for order in [
        PrimaryFails::AfterCandidateOpen,
        PrimaryFails::BeforeCandidateOpen,
    ] {
        let mut lines = Lines::capture();
        let (handle, mut candidate, _validated) = stage_candidate_and_fail_primary(order).await;
        let adopted = candidate.recv().await;
        assert!(
            matches!(adopted, Some(Ok(BgpMessage::Keepalive))),
            "{adopted:?}"
        );
        end(handle).await;
        assert!(lines.failures().is_empty());
    }
}

/// A session whose connection the peer has closed while a candidate is staged,
/// with the candidate's OPEN still to come.
async fn primary_lost_with_a_silent_candidate(
    retry: Duration,
) -> (SpawnedSessionHandle, FramedBgpTransport, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = config();
    config.connect_retry_time = retry;
    config.peer_addr = listener.local_addr().unwrap();
    let (handle, _, mut states) = spawn_observing_candidates_and_states(config);
    handle.start().await;
    let mut primary = FramedBgpTransport::from_stream(listener.accept().await.unwrap().0);
    expect_open(&mut primary).await;
    let (incoming, mut candidate) = candidate_pair().await;
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(incoming))
        .await
        .unwrap();
    expect_open(&mut candidate).await;
    drop(primary);
    wait_for_fsm_state(&mut states, State::Active).await;
    (handle, candidate, listener)
}

/// The candidate fails too: the session has no connection left, and the first
/// failure is logged then.
#[tokio::test]
async fn a_failure_is_logged_once_the_candidate_is_gone() {
    let mut lines = Lines::capture();
    let (_handle, candidate, _listener) =
        primary_lost_with_a_silent_candidate(Duration::from_secs(600)).await;
    assert!(lines.failures().is_empty(), "the candidate may carry on");
    drop(candidate);
    lines
        .next_failure()
        .await
        .assert_is(Level::INFO, State::OpenSent, PEER_CLOSED, "in 600s", 1);
}

/// The candidate says nothing, and the `ConnectRetryTimer` starts the next
/// attempt: the failure is not held back any longer.
#[tokio::test]
async fn a_failure_is_logged_when_the_next_attempt_starts() {
    let mut lines = Lines::capture();
    let (_handle, _candidate, _listener) =
        primary_lost_with_a_silent_candidate(MIN_CONNECT_RETRY_TIME).await;
    lines
        .next_failure()
        .await
        .assert_is(Level::INFO, State::OpenSent, PEER_CLOSED, "under way", 1);
}

/// Stopped while the failure waits for the candidate: the session is down
/// because it was stopped.
#[tokio::test]
async fn a_stop_drops_a_failure_that_waits_for_a_candidate() {
    let mut lines = Lines::capture();
    let (handle, _candidate, _listener) =
        primary_lost_with_a_silent_candidate(Duration::from_secs(600)).await;
    handle.stop().await;
    end(handle).await;
    assert!(lines.failures().is_empty());
}

/// The session goes over to a candidate that has died meanwhile, and our
/// KEEPALIVE cannot be written. The attempt has failed as a whole, and is one
/// line: §8.2.2 `OpenConfirm`, Event 18 leads to Idle, and the next attempt
/// waits for the `IdleHoldTimer` (#643).
#[tokio::test]
async fn a_candidate_that_dies_before_our_keepalive_is_one_line() {
    let mut lines = Lines::capture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = config();
    config.peer_addr = listener.local_addr().unwrap();
    let (handle, mut validated, _states) = spawn_observing_candidates_and_states(config);
    handle.start().await;
    let mut primary = FramedBgpTransport::from_stream(listener.accept().await.unwrap().0);
    expect_open(&mut primary).await;

    let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (ours, theirs) = tokio::join!(
        TcpStream::connect(second.local_addr().unwrap()),
        second.accept()
    );
    let theirs = theirs.unwrap().0;
    // Dropping it resets the connection.
    socket2::SockRef::from(&theirs)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    let mut candidate = FramedBgpTransport::from_stream(theirs);
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(ours.unwrap()))
        .await
        .unwrap();
    expect_open(&mut candidate).await;
    candidate.send(peer_open()).await.unwrap();
    assert_eq!(validated.recv().await, Some(State::OpenSent));
    drop(candidate);
    drop(primary);

    let line = lines.next_failure().await;
    let cause = &line.fields["cause"];
    assert!(cause.starts_with("error writing to the peer: "), "{line:?}");
    line.assert_is(Level::INFO, State::OpenConfirm, cause, "in 1s", 1);
    end(handle).await;
    assert!(lines.failures().is_empty());
}

/// With no timer armed for another attempt, the line does not guess. No path
/// is known to lead here, so the state is set up by hand.
#[tokio::test]
async fn with_no_retry_timer_armed_the_line_says_so() {
    let mut lines = Lines::capture();
    let (mut session, _handle) = Session::<MockTransport>::new(config());
    session.connection_failed(PEER_CLOSED.to_owned());
    session.report_failure();
    lines
        .next_failure()
        .await
        .assert_is(Level::INFO, State::Idle, PEER_CLOSED, "not scheduled", 1);
}

/// A write that fails in Established: a WARN with the cause, which the
/// daemon's `session down` does not have, and no failed connection. Each of
/// the places that write is driven: a message of the session's own, a batch of
/// UPDATEs, and the rest of a write that did not fit at once.
#[tokio::test]
async fn a_write_error_in_established_is_a_warning_with_its_cause() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Fails {
        Message,
        Updates,
        Later,
    }
    /// Takes writes until told how to fail. `Later`, the flush first waits.
    struct Failing(MockReader, Arc<std::sync::Mutex<Option<Fails>>>);
    struct FailingWriter {
        fails: Arc<std::sync::Mutex<Option<Fails>>>,
        polled: bool,
    }
    impl BgpTransport for Failing {
        type Reader = MockReader;
        type Writer = FailingWriter;
        fn into_split(self) -> (MockReader, FailingWriter) {
            let writer = FailingWriter {
                fails: self.1,
                polled: false,
            };
            (self.0, writer)
        }
    }
    impl BgpWriter for FailingWriter {
        fn queue(&mut self, _: BgpMessage) -> io::Result<usize> {
            Ok(1)
        }
        async fn flush(&mut self) -> io::Result<MessagesWritten> {
            let fails = *self.fails.lock().unwrap();
            let Some(fails) = fails else {
                return Ok(MessagesWritten(1));
            };
            if fails == Fails::Later && !std::mem::replace(&mut self.polled, true) {
                std::future::pending::<()>().await;
            }
            Err(os_error(io::ErrorKind::BrokenPipe, "broken pipe"))
        }
    }

    for fails in [Fails::Message, Fails::Updates, Fails::Later] {
        let mut lines = Lines::capture();
        let (tx, rx) = mpsc::unbounded_channel();
        let switch = Arc::new(std::sync::Mutex::new(None));
        let mut handle = spawn_with(config(), Failing(MockReader(rx), Arc::clone(&switch)));
        handle.start().await;
        tx.send(Ok(peer_open())).unwrap();
        tx.send(Ok(BgpMessage::Keepalive)).unwrap();
        let Some(SessionEvent::Established(info)) = handle.next_event().await else {
            panic!("not Established");
        };
        *switch.lock().unwrap() = Some(fails);
        if fails == Fails::Message {
            let refresh =
                crate::message::RouteRefreshMessage::new(ironbgp_types::AfiSafi::IPV4_UNICAST);
            handle
                .cmd_tx
                .send(SessionCommand::RouteRefresh(refresh))
                .await
                .unwrap();
        } else {
            info.updates.unwrap().0.send(announcement()).await.unwrap();
        }
        let _ = expect_terminated(&mut handle, Duration::from_secs(1)).await;
        end(handle).await;
        let seen: Vec<Line> = std::iter::from_fn(|| lines.rx.try_recv().ok()).collect();
        let warned: Vec<_> = seen
            .iter()
            .filter(|l| l.message() == "error writing to the peer")
            .map(|l| (l.level, l.fields["error"].as_str()))
            .collect();
        assert_eq!(warned, [(Level::WARN, "broken pipe")], "{fails:?}");
        assert!(seen.iter().all(|l| l.message() != FAILED), "{seen:?}");
    }
}
