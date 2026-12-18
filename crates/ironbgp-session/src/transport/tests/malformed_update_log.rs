//! Issue #596, ADR-097: every malformed path attribute is counted, and what a
//! peer that sends them can have logged is bounded, reconnecting or not.
//!
//! The UPDATEs are octets, decoded as from the wire. What each is to be
//! treated as comes from the RFC clause named beside it, and the numbers of
//! lines from ADR-097: five errors in full in any hour, and a summary ten
//! minutes after the first one that was not.
//!
//! On a paused clock, sleeping lets the session handle everything sent to it
//! before time moves on.

use std::collections::BTreeMap;

use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use tokio::time::Instant;
use tracing::{Instrument as _, Level};

use super::failed_connection_log::{Dial, Line, Lines, end, guard_interest};
use super::*;
use crate::transport::session_span;

const FULL: &str = "RFC 7606: malformed path attribute";
const WHOLE: &str = "RFC 7606: malformed UPDATE";
const SUMMARY: &str = "RFC 7606: more malformed path attributes";
const METRIC: &str = "ironbgp_session_malformed_attributes_total";

const SECOND: Duration = Duration::from_secs(1);
const HOUR: Duration = Duration::from_secs(60 * 60);

// ── UPDATEs ──────────────────────────────────────────────────────────────────

/// RFC 7606 §7.1: an ORIGIN whose length is not 1 is treat-as-withdraw.
const BAD_ORIGIN: &[u8] = &[0x40, 1, 2, 0, 0];
/// §7.6: an `ATOMIC_AGGREGATE` whose length is not 0 is attribute discard.
const BAD_ATOMIC_AGGREGATE: &[u8] = &[0x40, 6, 1, 0];
/// §3(g): the second of two attributes is discarded, "whether recognized or
/// unrecognized". IANA has not assigned type 200.
const UNKNOWN_TWICE: &[u8] = &[0xC0, 200, 0, 0xC0, 200, 0];
/// RFC 4271 §6.3: an unrecognized well-known attribute (Optional bit clear)
/// is answered with a NOTIFICATION. IANA has not assigned type 99.
const UNKNOWN_WELL_KNOWN: &[u8] = &[0x40, 99, 0];
/// 192.0.2.0/24 and 198.51.100.0/24.
const TWO_PREFIXES: &[u8] = &[24, 192, 0, 2, 24, 198, 51, 100];

fn wire(attributes: &[u8], nlri: &[u8]) -> Vec<u8> {
    let length = 23 + attributes.len() + nlri.len();
    let mut octets = vec![0xFF; 16];
    octets.extend(u16::try_from(length).unwrap().to_be_bytes());
    octets.extend([2, 0, 0]);
    octets.extend(u16::try_from(attributes.len()).unwrap().to_be_bytes());
    octets.extend(attributes);
    octets.extend(nlri);
    octets
}

fn update(attributes: &[u8]) -> BgpMessage {
    BgpMessage::decode(&wire(attributes, TWO_PREFIXES)).unwrap()
}

fn hex(octets: &[u8]) -> String {
    use std::fmt::Write as _;

    octets.iter().fold(String::new(), |mut text, b| {
        write!(text, "{b:02x}").unwrap();
        text
    })
}

// ── A session and its peer ───────────────────────────────────────────────────

/// A session whose connections are mocks, over as many reconnects as a test
/// has prepared.
struct Site {
    handle: SpawnedSessionHandle,
    dials: mpsc::UnboundedReceiver<Dial>,
    connections: Vec<(TcpStream, MockPeer)>,
}

impl Site {
    /// The sockets only stand for a finished dial. They are connected first:
    /// waiting for a socket would let a paused clock run on.
    async fn start(connections: usize) -> Self {
        let (mocks_tx, mocks) = std::sync::mpsc::channel();
        let mut prepared = vec![];
        for _ in 0..connections {
            let (mock, peer) = MockTransport::pair();
            mocks_tx.send(mock).unwrap();
            prepared.push((candidate_pair().await.0, peer));
        }
        let config = test_config();
        let span = session_span(&config);
        let (mut session, handle) = Session::<MockTransport>::new(config);
        session.connect_factory = Some(Box::new(move |_| mocks.recv().unwrap()));
        let (tx, dials) = mpsc::unbounded_channel();
        session.test_dials = Some(tx);
        tokio::spawn(session.run().instrument(span));
        handle.start().await;
        prepared.reverse();
        Self {
            handle,
            dials,
            connections: prepared,
        }
    }

    /// Waits for the next dial and takes the session to Established over it.
    async fn establish(&mut self) -> MockPeer {
        let dial = self.dials.recv().await.unwrap();
        let (stream, mut peer) = self.connections.pop().unwrap();
        dial.send(Ok(stream)).unwrap();
        complete_handshake(&mut self.handle, &mut peer, peer_open()).await;
        peer
    }

    /// Takes the events there are, so that the session goes on reading.
    fn take_events(&mut self) -> Vec<SessionEvent> {
        std::iter::from_fn(|| self.handle.event_rx.try_recv().ok()).collect()
    }
}

// ── What was counted and logged ──────────────────────────────────────────────

struct Metrics {
    snapshotter: Snapshotter,
    _guard: metrics::LocalRecorderGuard<'static>,
}

impl Metrics {
    fn record() -> Self {
        let recorder: &'static DebuggingRecorder = Box::leak(Box::default());
        Self {
            snapshotter: recorder.snapshotter(),
            _guard: metrics::set_default_local_recorder(recorder),
        }
    }

    /// The counter's series, by (`type_code`, `action`).
    fn series(&self) -> BTreeMap<(String, String), u64> {
        self.snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == METRIC)
            .map(|(key, _, _, value)| {
                let labels: BTreeMap<_, _> =
                    key.key().labels().map(|l| (l.key(), l.value())).collect();
                assert_eq!(labels.len(), 3, "{labels:?}");
                assert_eq!(labels["peer"], "127.0.0.1");
                let DebugValue::Counter(n) = value else {
                    panic!("{METRIC} is no counter")
                };
                let series = (labels["type_code"].into(), labels["action"].into());
                (series, n)
            })
            .collect()
    }

    fn total(&self) -> u64 {
        self.series().values().sum()
    }
}

fn series<const N: usize>(expected: [(&str, &str, u64); N]) -> BTreeMap<(String, String), u64> {
    expected
        .into_iter()
        .map(|(t, a, n)| ((t.to_owned(), a.to_owned()), n))
        .collect()
}

/// The WARN lines about malformed attributes: in full, and summaries.
#[derive(Debug, Default)]
struct Warnings {
    full: Vec<Line>,
    summaries: Vec<Line>,
}

impl Warnings {
    /// Takes the lines written so far.
    fn take(&mut self, lines: &mut Lines) {
        for line in lines.taken() {
            if line.level != Level::WARN {
                continue;
            }
            if line.message() == FULL {
                self.full.push(line);
            } else if line.message().starts_with(SUMMARY) {
                self.summaries.push(line);
            }
        }
    }

    /// How many errors the lines account for.
    fn errors(&self) -> u64 {
        let summarised: u64 = self.summaries.iter().map(count).sum();
        summarised + self.full.len() as u64
    }
}

fn count(summary: &Line) -> u64 {
    summary.fields["count"].parse().unwrap()
}

/// The most of `lines` in any hour.
fn most_in_an_hour<'a>(lines: impl Iterator<Item = &'a Line>) -> usize {
    let mut times: Vec<Instant> = lines.map(|l| l.at).collect();
    times.sort();
    times
        .iter()
        .map(|from| {
            times
                .iter()
                .filter(|at| *at >= from && **at - *from < HOUR)
                .count()
        })
        .max()
        .unwrap_or(0)
}

fn assert_fields(line: &Line, expected: &[(&str, &str)]) {
    for (name, value) in expected {
        assert_eq!(
            line.fields.get(name).map(String::as_str),
            Some(*value),
            "{name} in {line:?}"
        );
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

/// The issue's flood: ten malformed UPDATEs a second for two and a half hours.
/// Each is counted and treated as a withdrawal, the lines stay within the
/// bound, and between them they account for every error.
#[tokio::test(start_paused = true)]
async fn a_flood_is_counted_exactly_and_its_lines_are_bounded() {
    const SECONDS: u64 = 9000;
    let metrics = Metrics::record();
    let mut lines = Lines::capture_paused();
    let mut site = Site::start(1).await;
    let peer = site.establish().await;

    let start = Instant::now();
    let mut warnings = Warnings::default();
    let mut withdrawals = 0;
    for _ in 0..SECONDS {
        for _ in 0..10 {
            peer.recv_tx.send(Ok(update(BAD_ORIGIN))).unwrap();
        }
        tokio::time::sleep(SECOND).await;
        warnings.take(&mut lines);
        for event in site.take_events() {
            let SessionEvent::RouteUpdate(u) = event else {
                panic!("{event:?}")
            };
            assert_eq!((u.withdrawn.len(), u.announced.len()), (2, 0));
            withdrawals += 1;
        }
    }
    end(site.handle).await;
    warnings.take(&mut lines);

    let sent = SECONDS * 10;
    assert_eq!(withdrawals, sent);
    assert_eq!(
        metrics.series(),
        series([("1", "treat_as_withdraw", sent)]),
        "every error is counted"
    );
    assert_eq!(warnings.errors(), sent, "and is in exactly one line");

    // Five in each hour begun: at 0 h, 1 h and 2 h.
    assert_eq!(warnings.full.len(), 15);
    assert!(warnings.full[0].at - start < SECOND, "the first at once");
    // One for each ten minutes, the last when the session ended.
    assert_eq!(warnings.summaries.len(), 15);
    assert_eq!(most_in_an_hour(warnings.full.iter()), 5);
    let all = warnings.full.iter().chain(&warnings.summaries);
    assert!(most_in_an_hour(all) <= 11);
}

/// RFC 7606 §6: "logging an error listing the NLRI involved and containing the
/// entire malformed UPDATE message".
#[tokio::test(start_paused = true)]
async fn the_first_error_is_logged_in_full() {
    let mut lines = Lines::capture_paused();
    let mut site = Site::start(1).await;
    let peer = site.establish().await;
    peer.recv_tx.send(Ok(update(BAD_ORIGIN))).unwrap();
    tokio::time::sleep(SECOND).await;

    let message = hex(&wire(BAD_ORIGIN, TWO_PREFIXES));
    let taken = lines.taken();
    let line = |text| taken.iter().find(|l| l.message() == text).unwrap();
    assert_eq!(line(FULL).level, Level::WARN);
    assert_fields(
        line(FULL),
        &[
            ("peer", "127.0.0.1"),
            ("type_code", "1"),
            ("action", "treat_as_withdraw"),
            ("detail", "ORIGIN must be exactly 1 byte"),
            ("nlri", "192.0.2.0/24,198.51.100.0/24"),
            ("nlri_count", "2"),
            ("update_octets", "36"),
            ("update", &message),
        ],
    );
    assert_eq!(line(WHOLE).level, Level::DEBUG);
    assert_fields(
        line(WHOLE),
        &[
            ("peer", "127.0.0.1"),
            ("errors", "1"),
            ("nlri", "192.0.2.0/24,198.51.100.0/24"),
            ("update", &message),
        ],
    );
}

/// What is left out is summarised ten minutes after the first error that was,
/// though nothing more arrives, and only once. Each error is at DEBUG at once.
#[tokio::test(start_paused = true)]
async fn the_rest_is_summarised_once_though_the_flood_has_stopped() {
    let mut lines = Lines::capture_paused();
    let mut site = Site::start(1).await;
    let mut peer = site.establish().await;
    for attributes in [
        [BAD_ORIGIN; 5].as_slice(),
        &[BAD_ORIGIN, BAD_ORIGIN, BAD_ATOMIC_AGGREGATE],
    ] {
        for a in attributes {
            peer.recv_tx.send(Ok(update(a))).unwrap();
        }
        tokio::time::sleep(SECOND).await;
    }
    let left_out: Vec<Line> = lines
        .taken()
        .into_iter()
        .filter(|l| l.message() == FULL && l.level == Level::DEBUG)
        .collect();
    assert_eq!(left_out.len(), 3);
    assert_fields(
        &left_out[2],
        &[
            ("peer", "127.0.0.1"),
            ("type_code", "6"),
            ("action", "attribute_discard"),
            ("detail", "ATOMIC_AGGREGATE must be exactly 0 bytes"),
        ],
    );

    // A second has passed since they were received.
    let mut warnings = Warnings::default();
    let keepalives = async {
        loop {
            peer.recv_tx.send(Ok(BgpMessage::Keepalive)).unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
            while peer.send_rx.try_recv().is_ok() {}
        }
    };
    let wait = async {
        tokio::time::sleep(Duration::from_secs(598)).await;
        warnings.take(&mut lines);
        assert!(warnings.summaries.is_empty(), "not yet due: {warnings:?}");
        tokio::time::sleep(2 * SECOND).await;
        warnings.take(&mut lines);
        assert_eq!(warnings.summaries.len(), 1);
        tokio::time::sleep(2 * HOUR).await;
        warnings.take(&mut lines);
    };
    tokio::select! {
        () = wait => {}
        () = keepalives => {}
    }
    assert!(warnings.full.is_empty());
    let [summary] = warnings.summaries.as_slice() else {
        panic!("{:?}", warnings.summaries)
    };
    assert_fields(
        summary,
        &[
            ("peer", "127.0.0.1"),
            ("count", "3"),
            ("seconds", "600"),
            ("last_type_code", "6"),
            ("last_action", "attribute_discard"),
            ("last_detail", "ATOMIC_AGGREGATE must be exactly 0 bytes"),
        ],
    );
    assert!(summary.message().contains(METRIC), "{summary:?}");
}

/// A peer whose every UPDATE resets the session gets no new lines with each
/// new connection, and the errors of all of them are counted.
#[tokio::test(start_paused = true)]
async fn reconnecting_gives_no_new_lines() {
    const RECONNECTS: u32 = 20;
    let metrics = Metrics::record();
    let mut lines = Lines::capture_paused();
    let mut site = Site::start(RECONNECTS as usize).await;
    let start = Instant::now();
    let mut warnings = Warnings::default();
    for _ in 0..RECONNECTS {
        let peer = site.establish().await;
        peer.recv_tx.send(Ok(update(UNKNOWN_WELL_KNOWN))).unwrap();
        let reason = expect_terminated(&mut site.handle, SECOND).await;
        assert!(
            matches!(
                &reason,
                TerminationReason::NotificationSent(n) if n.error
                    == NotificationError::UpdateMessage(UpdateMsgError::UnrecognizedWellKnownAttribute)
            ),
            "{reason:?}"
        );
        warnings.take(&mut lines);
    }
    end(site.handle).await;
    warnings.take(&mut lines);
    assert!(start.elapsed() < HOUR, "all in one hour");

    assert_eq!(
        metrics.series(),
        series([("other", "session_reset", u64::from(RECONNECTS))])
    );
    assert_eq!(warnings.full.len(), 5);
    assert_eq!(warnings.errors(), u64::from(RECONNECTS));
    assert!(most_in_an_hour(warnings.summaries.iter()) <= 6);
}

/// One UPDATE with several errors, and others of several kinds: each error is
/// counted once, by its own type and by what its clause says.
#[tokio::test(start_paused = true)]
async fn a_mix_of_errors_is_counted_by_type_and_action() {
    let metrics = Metrics::record();
    let mut lines = Lines::capture_paused();
    let mut site = Site::start(1).await;
    let peer = site.establish().await;
    let all = [BAD_ORIGIN, BAD_ATOMIC_AGGREGATE, UNKNOWN_TWICE].concat();
    for attributes in [&all, &all, BAD_ATOMIC_AGGREGATE, UNKNOWN_TWICE] {
        peer.recv_tx.send(Ok(update(attributes))).unwrap();
    }
    peer.recv_tx.send(Ok(update(UNKNOWN_WELL_KNOWN))).unwrap();
    tokio::time::sleep(SECOND / 2).await;

    assert_eq!(
        metrics.series(),
        series([
            ("1", "treat_as_withdraw", 2),
            ("6", "attribute_discard", 3),
            ("other", "attribute_discard", 3),
            ("other", "session_reset", 1),
        ])
    );
    // The line has the type itself, where the metric has `other`.
    let mut warnings = Warnings::default();
    warnings.take(&mut lines);
    let types: Vec<&str> = warnings
        .full
        .iter()
        .map(|l| l.fields["type_code"].as_str())
        .collect();
    assert_eq!(types, ["1", "6", "200", "1", "6"]);
}

/// A well-formed UPDATE is neither counted nor logged, at any level.
#[tokio::test(start_paused = true)]
async fn a_well_formed_update_is_not_reported() {
    let metrics = Metrics::record();
    let mut lines = Lines::capture_paused();
    let mut site = Site::start(1).await;
    let peer = site.establish().await;
    lines.taken();
    // ORIGIN IGP, an empty AS_PATH, NEXT_HOP 192.0.2.1.
    let good = update(&[0x40, 1, 1, 0, 0x40, 2, 0, 0x40, 3, 4, 192, 0, 2, 1]);
    assert!(matches!(good, BgpMessage::Update(_)));
    peer.recv_tx.send(Ok(good)).unwrap();
    tokio::time::sleep(SECOND).await;
    assert_eq!(site.take_events().len(), 1);
    assert_eq!(metrics.total(), 0);
    let taken = lines.taken();
    assert!(
        taken.iter().all(|l| !l.message().starts_with("RFC 7606")),
        "{taken:?}"
    );
}

/// Where a peer makes the line as long as it can, it stays within the 2,048
/// octets a syslog receiver "SHOULD be able to accept" (RFC 5424 §6.1), and
/// DEBUG has the whole message.
#[test]
fn a_line_is_bounded_and_debug_has_the_whole_message() {
    use std::io::Write;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);
    impl Write for Buffer {
        fn write(&mut self, octets: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(octets);
            Ok(octets.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // An MP_REACH_NLRI of 1,000 IPv6 /128s whose text is as long as it gets,
    // beside an AS4_PATH, whose `detail` is among the longest.
    let mut reach = vec![0, 2, 1, 16];
    reach.extend([0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    reach.push(0);
    for i in 0..1000u16 {
        reach.push(128);
        reach.extend([0x20, 0x01, 0x0d, 0xb8]);
        reach.extend([0x11; 10]);
        reach.extend((0x1000 + i).to_be_bytes());
    }
    let mut attributes = vec![0x90, 14];
    attributes.extend(u16::try_from(reach.len()).unwrap().to_be_bytes());
    attributes.extend(&reach);
    attributes.extend([0xC0, 17, 6, 2, 1, 0, 0, 0xFB, 0xF0]);
    let octets = wire(&attributes, &[]);
    let Ok(BgpMessage::MalformedUpdate(m)) = BgpMessage::decode(&octets) else {
        panic!("not malformed")
    };

    guard_interest();
    let buffer = Buffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(Level::DEBUG)
        .finish();
    let mut config = test_config();
    config.peer_addr = "[2001:db8:1111:1111:1111:1111:1111:1111]:179"
        .parse()
        .unwrap();
    config.peer_as = Some(u32::MAX);
    tracing::subscriber::with_default(subscriber, || {
        session_span(&config).in_scope(|| {
            crate::transport::malformed_log::MalformedLog::default().report(
                config.peer_addr.ip(),
                &m,
                Instant::now(),
            );
        });
    });

    let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    let line = |level| text.lines().find(|l| l.contains(level)).unwrap();
    let warn = line(" WARN ");
    assert!(warn.len() <= 2048, "{} octets: {warn}", warn.len());
    let prefix = |i| format!("2001:db8:1111:1111:1111:1111:1111:{:x}/128", 0x1000 + i);
    let first: Vec<String> = (0..8).map(prefix).collect();
    assert!(
        warn.contains(&format!("nlri={} nlri_count=1000 ", first.join(","))),
        "{warn}"
    );
    assert!(
        warn.contains(&format!(
            "update_octets={} update={}",
            octets.len(),
            hex(&octets[..512])
        )) && !warn.contains(&hex(&octets[..513])),
        "{warn}"
    );
    let debug = line("DEBUG ");
    assert!(debug.contains(&hex(&octets)));
    assert!(debug.contains(&prefix(999)));
}
