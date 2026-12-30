//! Issue #413: a cache's answer may stage at most `max_answer_records`
//! records (`DECISIONS.md` ADR-077).
//!
//! RFC 8210 sets no limit on an answer. What this client does at its own
//! limit follows RFC 8210 §12: "1: Internal Error (fatal): The party reporting
//! the error experienced some kind of internal error unrelated to protocol
//! operation (ran out of memory, a coding assertion failed, et cetera)", and
//! "Errors which are considered fatal MUST cause the session to be dropped."
//! §5.11: "If the error is generic (e.g., "Internal Error") and not associated
//! with the PDU to which it is responding, the Erroneous PDU field MUST be
//! empty". And §6, Expire Interval: "Countdown for this timer starts upon
//! receipt of the containing End Of Data PDU", so a refused answer, which
//! has none, must not move it.
//!
//! The early warning at three quarters of the bound is this project's own
//! (ADR-077); its threshold in each test is worked out by hand from the limit.
//!
//! The client runs over in-memory streams on a paused clock (see
//! `deadlines.rs`); every instant asserted is derived from the scripted
//! intervals.

use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex, Once},
};

use tokio::io::DuplexStream;
use tracing::{
    Event, Metadata, Subscriber, span,
    subscriber::{DefaultGuard, Interest},
};
use tracing_subscriber::fmt::MakeWriter;

use super::deadlines::{Harness, query, sleep_secs};
use super::*;

const INTERNAL_ERROR: u16 = 1;
const LIMIT: usize = 3;

fn config() -> RtrConfig {
    RtrConfig {
        max_answer_records: NonZeroUsize::new(LIMIT).unwrap(),
        ..RtrConfig::default()
    }
}

/// A distinct record for each `n` below 65 536, in the documentation prefix.
fn record(n: usize) -> Pdu {
    Pdu::announce_v6(format!("2001:db8:{n:x}::").parse().unwrap(), 48, 48, 64496)
}

/// The log lines written while it is installed. The tests run on one thread,
/// the client task included, so a thread-local subscriber sees them all.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Log {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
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

fn guard_interest() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::subscriber::set_global_default(InterestGuard).unwrap();
        tracing::callsite::rebuild_interest_cache();
    });
}

impl Log {
    fn capture() -> (Self, DefaultGuard) {
        guard_interest();
        let log = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .finish();
        (log, tracing::subscriber::set_default(subscriber))
    }

    /// The early warnings logged so far.
    fn warnings(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains("three quarters of max_answer_records"))
            .map(str::to_string)
            .collect()
    }
}

async fn send(s: &mut DuplexStream, pdu: &Pdu) {
    write_pdu(s, RtrVersion::V1, pdu).await.unwrap();
}

/// Expects the client's Error Report for an answer that is too large: code 1,
/// no PDU copied, and then the end of the connection.
async fn refused(h: &Harness, s: &mut DuplexStream) {
    let (_, pdu) = query(h, s).await;
    let Pdu::ErrorReport {
        error_code,
        pdu_copy,
        text,
    } = pdu
    else {
        panic!("expected an Error Report, got {pdu:?}");
    };
    assert_eq!(error_code, INTERNAL_ERROR, "{text}");
    assert_eq!(pdu_copy, Vec::<u8>::new(), "generic error: no PDU copied");
    let mut rest = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(s, &mut rest)
        .await
        .unwrap();
    assert_eq!(rest, Vec::<u8>::new(), "nothing after the Error Report");
}

/// A full load that never ends is refused at the record past the limit.
/// Nothing of it is published, and the retry is a Reset Query again.
#[tokio::test(start_paused = true)]
async fn a_full_load_past_the_limit_is_refused() {
    let (log, _guard) = Log::capture();
    let mut h = Harness::start(config(), &[]);
    let (_, mut s) = h.accept().await;
    assert_eq!(query(&h, &mut s).await.1, Pdu::ResetQuery);
    send(&mut s, &Pdu::CacheResponse { session_id: 1 }).await;
    // An endless answer. The client may read on after refusing it, to let its
    // Error Report through, but not keep any of it.
    let cache = async {
        for n in 0..65_536 {
            if write_pdu(&mut s, RtrVersion::V1, &record(n)).await.is_err() {
                break;
            }
        }
        s
    };
    let mut s = cache.await;
    refused(&h, &mut s).await;

    let status = h.handle.status();
    assert_eq!((status.roa_count, status.serial), (0, None));
    let error = status.last_error.expect("the refusal is reported");
    assert!(error.contains(&LIMIT.to_string()), "{error}");
    // The refusal shows how far the answer got: one record past the limit.
    // On the way it crossed three quarters of 3 (rounded up, 3), once.
    assert_eq!(status.largest_answer_records, LIMIT + 1);
    assert_eq!(status.max_answer_records.get(), LIMIT);
    assert_eq!(log.warnings().len(), 1, "{:?}", log.warnings());
    let (_, mut s) = h.accept().await;
    assert_eq!(query(&h, &mut s).await.1, Pdu::ResetQuery);
}

/// An answer of exactly the limit is not refused.
#[tokio::test(start_paused = true)]
async fn an_answer_of_exactly_the_limit_commits() {
    let mut h = Harness::start(config(), &[]);
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    send(&mut s, &Pdu::CacheResponse { session_id: 1 }).await;
    for n in 0..LIMIT {
        send(&mut s, &record(n)).await;
    }
    send(&mut s, &eod(1, 1)).await;
    sleep_secs(1).await;
    let status = h.handle.status();
    assert_eq!((status.roa_count, status.serial), (LIMIT, Some(1)));
}

/// An incremental update past the limit is refused. The completed data stays,
/// with its serial, and still expires when its own End of Data said (§6):
/// refusing the update does not extend it.
#[tokio::test(start_paused = true)]
async fn an_update_past_the_limit_is_refused_and_does_not_extend_the_data() {
    let mut h = Harness::start(config(), &[]);
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    // Refresh 300 s, Retry 600 s, Expire 1000 s from now (t = 0).
    send(&mut s, &Pdu::CacheResponse { session_id: 1 }).await;
    send(&mut s, &record(0)).await;
    send(&mut s, &eod_with(1, 1, 300, 600, 1000)).await;

    let (at, serial_query) = query(&h, &mut s).await;
    assert_eq!((at, serial_query), (300, super::deadlines::SERIAL_1));
    send(&mut s, &Pdu::CacheResponse { session_id: 1 }).await;
    for n in 1..=LIMIT + 1 {
        send(&mut s, &record(n)).await;
    }
    refused(&h, &mut s).await;
    let status = h.handle.status();
    assert_eq!((status.roa_count, status.serial), (1, Some(1)));

    // The retry, a Retry Interval later, resumes from the same serial.
    let (at, mut s) = h.accept().await;
    assert_eq!(at, 900);
    assert_eq!(query(&h, &mut s).await.1, super::deadlines::SERIAL_1);
    // Leave it unanswered: the data expires at t = 1000 all the same.
    sleep_secs(99).await;
    assert_eq!(h.handle.status().roa_count, 1, "t = 999");
    sleep_secs(2).await;
    let status = h.handle.status();
    assert!(status.expired, "t = 1001");
    assert_eq!(status.roa_count, 0, "t = 1001");
}

/// The limit counts records, not PDUs: an update that withdraws and
/// re-announces one record many times stages it once.
#[tokio::test(start_paused = true)]
async fn a_record_repeated_in_an_update_counts_once() {
    let mut h = Harness::start(config(), &[]);
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    send(&mut s, &Pdu::CacheResponse { session_id: 1 }).await;
    send(&mut s, &record(0)).await;
    send(&mut s, &eod(1, 1)).await;

    query(&h, &mut s).await;
    send(&mut s, &Pdu::CacheResponse { session_id: 1 }).await;
    for _ in 0..10 * LIMIT {
        send(&mut s, &record(0).withdrawn()).await;
        send(&mut s, &record(0)).await;
    }
    send(&mut s, &eod(1, 2)).await;
    sleep_secs(1).await;
    let status = h.handle.status();
    assert_eq!((status.roa_count, status.serial), (1, Some(2)));
    assert_eq!(status.last_error, None);
}

/// The early warning's limit: three quarters of it is 6.
const WARNED_LIMIT: usize = 8;

fn warned_config() -> RtrConfig {
    RtrConfig {
        max_answer_records: NonZeroUsize::new(WARNED_LIMIT).unwrap(),
        ..RtrConfig::default()
    }
}

/// An answer that reaches three quarters of the bound (6 of 8) warns once,
/// as the sixth record is staged, naming the room left then (2); the seventh
/// does not warn again. The status records the answer's size. The next
/// answer to reach 6 warns again: once per answer.
#[tokio::test(start_paused = true)]
async fn reaching_three_quarters_of_the_bound_warns_once_per_answer() {
    let (log, _guard) = Log::capture();
    let mut h = Harness::start(warned_config(), &[]);
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    send(&mut s, &Pdu::CacheResponse { session_id: 1 }).await;
    for n in 0..7 {
        send(&mut s, &record(n)).await;
    }
    send(&mut s, &eod(1, 1)).await;
    sleep_secs(1).await;
    let status = h.handle.status();
    assert_eq!((status.roa_count, status.serial), (7, Some(1)));
    assert_eq!(status.largest_answer_records, 7);
    assert_eq!(status.max_answer_records.get(), 8);
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("WARN"), "{}", warnings[0]);
    assert!(warnings[0].contains("records=6"), "{}", warnings[0]);
    assert!(warnings[0].contains("limit=8"), "{}", warnings[0]);
    assert!(warnings[0].contains("room=2"), "{}", warnings[0]);

    // An update withdrawing six of the seven reaches 6 again.
    query(&h, &mut s).await;
    send(&mut s, &Pdu::CacheResponse { session_id: 1 }).await;
    for n in 0..6 {
        send(&mut s, &record(n).withdrawn()).await;
    }
    send(&mut s, &eod(1, 2)).await;
    sleep_secs(1).await;
    let status = h.handle.status();
    assert_eq!((status.roa_count, status.serial), (1, Some(2)));
    assert_eq!(
        status.largest_answer_records, 7,
        "the largest answer so far"
    );
    assert_eq!(log.warnings().len(), 2, "{:?}", log.warnings());
}

/// An answer one record short of three quarters of the bound (5 of 8) does
/// not warn; its size is still recorded once it completes.
#[tokio::test(start_paused = true)]
async fn an_answer_below_three_quarters_of_the_bound_does_not_warn() {
    let (log, _guard) = Log::capture();
    let mut h = Harness::start(warned_config(), &[]);
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    send(&mut s, &Pdu::CacheResponse { session_id: 1 }).await;
    for n in 0..5 {
        send(&mut s, &record(n)).await;
    }
    send(&mut s, &eod(1, 1)).await;
    sleep_secs(1).await;
    let status = h.handle.status();
    assert_eq!((status.roa_count, status.serial), (5, Some(1)));
    assert_eq!(status.largest_answer_records, 5);
    assert_eq!(log.warnings(), Vec::<String>::new());
}

/// Drives one answer that reaches three quarters of the bound.
async fn answer_that_warns() {
    let mut h = Harness::start(warned_config(), &[]);
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    send(&mut s, &Pdu::CacheResponse { session_id: 1 }).await;
    for n in 0..6 {
        send(&mut s, &record(n)).await;
    }
    send(&mut s, &eod(1, 1)).await;
    sleep_secs(1).await;
    assert_eq!(h.handle.status().largest_answer_records, 6);
}

/// The capture sees the warning though a thread without one reached it first,
/// as another test in the same process can (`TESTING.md` lesson 20). Without
/// [`guard_interest`] this fails when it is run alone, as nextest does.
#[tokio::test(start_paused = true)]
async fn a_warning_another_thread_reached_first_is_captured() {
    let (log, _guard) = Log::capture();
    std::thread::spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(answer_that_warns());
    })
    .join()
    .unwrap();
    assert_eq!(log.warnings(), Vec::<String>::new(), "not this thread's");
    answer_that_warns().await;
    assert_eq!(log.warnings().len(), 1, "{:?}", log.warnings());
}
