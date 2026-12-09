//! Issue #93: deadlines on a cache that stops answering, and the RFC 8210 §6
//! Retry Interval across reconnects.
//!
//! The client runs over in-memory streams on a paused clock, so nothing here
//! depends on real time or the kernel: virtual time moves only when both ends
//! are waiting, and every assertion is on the recorded instant of an event.
//!
//! RFC 8210 sets no response timeout. The 30 s to connect and 60 s without
//! progress expected below are this client's design (`DECISIONS.md` ADR-029).
//!
//! RFC 8210 §6, Retry Interval: "This parameter tells the router how long to
//! wait before retrying a failed Serial Query or Reset Query. The router
//! SHOULD NOT retry sooner than indicated by this parameter. ... Countdown for
//! this timer starts upon failure of the query and restarts after each
//! subsequent failure until a query succeeds."

use std::{
    collections::VecDeque,
    io,
    pin::Pin,
    sync::Mutex,
    task::{Context, Poll},
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf, duplex},
    time::Instant,
};

use super::*;
use crate::{
    cache::Shared,
    client::run,
    timers::{Limits, Timers},
};

/// What happens to one connection attempt.
#[derive(Debug, Clone, Copy)]
pub(super) enum Dial {
    /// The cache accepts.
    Accept,
    /// The attempt never completes, like a SYN into a black hole.
    Hang,
    /// The attempt fails at once.
    Refuse,
}

/// One connection attempt, with the cache's end of the stream if accepted.
struct Attempt {
    /// Since the client was started.
    at: u64,
    stream: Option<DuplexStream>,
}

pub(super) struct Harness {
    pub(super) handle: RtrHandle,
    attempts: mpsc::UnboundedReceiver<Attempt>,
    start: Instant,
    client: tokio::task::JoinHandle<()>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.client.abort();
    }
}

/// Whole seconds since `start`; every expected instant here is a whole number.
fn since(start: Instant) -> u64 {
    let elapsed = start.elapsed();
    assert!(
        elapsed.subsec_millis() < 10,
        "event off the second: {elapsed:?}"
    );
    elapsed.as_secs()
}

impl Harness {
    /// Starts a client whose n-th connection attempt behaves as `dials[n]`,
    /// and as [`Dial::Accept`] once they run out.
    pub(super) fn start(config: RtrConfig, dials: &[Dial]) -> Self {
        let shared = Arc::new(Shared::new(config.max_answer_records));
        let handle = RtrHandle::from_shared(Arc::clone(&shared));
        let start = Instant::now();
        let (tx, attempts) = mpsc::unbounded_channel();
        let dials = Mutex::new(dials.iter().copied().collect::<VecDeque<_>>());
        let connect = move || {
            let dial = dials.lock().unwrap().pop_front().unwrap_or(Dial::Accept);
            let (client, cache) = match dial {
                Dial::Accept => {
                    let (client, cache) = duplex(64 * 1024);
                    (Some(client), Some(cache))
                }
                Dial::Hang | Dial::Refuse => (None, None),
            };
            let _ = tx.send(Attempt {
                at: since(start),
                stream: cache,
            });
            async move {
                match (dial, client) {
                    (Dial::Hang, _) => std::future::pending().await,
                    (_, Some(client)) => Ok(client),
                    _ => Err(io::Error::from(io::ErrorKind::ConnectionRefused)),
                }
            }
        };
        let (limits, _) = Limits::new(
            Timers::new(
                config.refresh_interval,
                config.retry_interval,
                config.expire_interval,
            ),
            config.connect_timeout,
            config.response_timeout,
        );
        let limits = limits.with_max_answer_records(config.max_answer_records);
        let client = tokio::spawn(run(config, limits, shared, connect));
        Self {
            handle,
            attempts,
            start,
            client,
        }
    }

    /// The next connection attempt. Gives up after a (virtual) day, so a
    /// client that never tries again fails the test instead of hanging it.
    async fn attempt(&mut self) -> Attempt {
        tokio::time::timeout(Duration::from_secs(86_400), self.attempts.recv())
            .await
            .expect("no further connection attempt within a day")
            .expect("client task ended")
    }

    /// The next attempt, which must be accepted; returns the cache's end.
    pub(super) async fn accept(&mut self) -> (u64, DuplexStream) {
        let attempt = self.attempt().await;
        (attempt.at, attempt.stream.expect("an accepted attempt"))
    }

    fn now(&self) -> u64 {
        since(self.start)
    }
}

/// Reads the client's next PDU, with the instant it arrived.
pub(super) async fn query(h: &Harness, s: &mut DuplexStream) -> (u64, Pdu) {
    let (_, pdu) = tokio::time::timeout(Duration::from_secs(86_400), read_pdu(s))
        .await
        .expect("no PDU within a day")
        .expect("the client closed the connection");
    (h.now(), pdu)
}

/// Waits for the client to close the connection, which it must do without
/// sending anything: a timeout is no PDU's fault. Returns when.
async fn closed(h: &Harness, s: &mut DuplexStream) -> u64 {
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(86_400), s.read_to_end(&mut rest))
        .await
        .expect("the connection was still open after a day")
        .unwrap();
    assert_eq!(rest, Vec::<u8>::new(), "unexpected bytes from the client");
    h.now()
}

/// Answers a query with the single VRP A and an End of Data.
async fn answer(s: &mut DuplexStream, serial: u32, end_of_data: Option<(u32, u32, u32)>) {
    write_pdu(s, RtrVersion::V1, &Pdu::CacheResponse { session_id: 1 })
        .await
        .unwrap();
    if serial == 1 {
        write_pdu(s, RtrVersion::V1, &v4("192.0.2.0", 24, 65001))
            .await
            .unwrap();
    }
    let (refresh, retry, expire) = end_of_data.unwrap_or((3600, 600, 7200));
    write_pdu(
        s,
        RtrVersion::V1,
        &eod_with(1, serial, refresh, retry, expire),
    )
    .await
    .unwrap();
}

pub(super) fn sleep_secs(secs: u64) -> tokio::time::Sleep {
    tokio::time::sleep(Duration::from_secs(secs))
}

pub(super) const SERIAL_1: Pdu = Pdu::SerialQuery {
    session_id: 1,
    serial: 1,
};

// ── Deadlines ────────────────────────────────────────────────────────────

/// A connection attempt that never completes is abandoned after 30 s and
/// retried a Retry Interval (default 600 s) later.
#[tokio::test(start_paused = true)]
async fn a_connect_that_never_completes_is_abandoned() {
    let mut h = Harness::start(RtrConfig::default(), &[Dial::Hang, Dial::Hang]);
    assert_eq!(h.attempt().await.at, 0);
    assert_eq!(h.attempt().await.at, 630);
    assert!(h.handle.status().last_error.is_some());
    assert_eq!(h.attempt().await.at, 1260);
}

/// The cache accepts, reads the query and says nothing.
#[tokio::test(start_paused = true)]
async fn a_query_never_answered_ends_the_session() {
    let mut h = Harness::start(RtrConfig::default(), &[]);
    let (_, mut s) = h.accept().await;
    assert_eq!(query(&h, &mut s).await, (0, Pdu::ResetQuery));
    assert_eq!(closed(&h, &mut s).await, 60);
    assert!(!h.handle.status().connected);
    let error = h.handle.status().last_error.expect("a reason");
    assert!(error.contains("did not answer the query"), "{error}");
    let (at, mut s) = h.accept().await;
    assert_eq!(at, 660);
    assert_eq!(query(&h, &mut s).await.1, Pdu::ResetQuery);
}

/// Serial Notify says nothing about the query in progress (§5.2), so a cache
/// that sends one every 25 s is still not answering — before the Cache
/// Response, or in the middle of a transfer.
#[tokio::test(start_paused = true)]
async fn serial_notifies_do_not_hold_the_deadline_open() {
    for transfer_begun in [false, true] {
        let mut h = Harness::start(RtrConfig::default(), &[]);
        let (_, mut s) = h.accept().await;
        query(&h, &mut s).await;
        if transfer_begun {
            write_pdu(
                &mut s,
                RtrVersion::V1,
                &Pdu::CacheResponse { session_id: 1 },
            )
            .await
            .unwrap();
        }
        let mut sent = 0;
        while sent < 10 {
            sleep_secs(25).await;
            let notify = Pdu::SerialNotify {
                session_id: 1,
                serial: 9,
            };
            if write_pdu(&mut s, RtrVersion::V1, &notify).await.is_err() {
                break;
            }
            sent += 1;
        }
        assert_eq!(sent, 2, "transfer begun: {transfer_begun}");
        let status = h.handle.status();
        assert!(!status.connected);
        let error = status.last_error.expect("a reason");
        let expected = if transfer_begun {
            "stopped part way through its answer"
        } else {
            "did not answer the query"
        };
        assert!(error.contains(expected), "{error}");
    }
}

/// A cache whose every read is immediately another Serial Notify: the client
/// never has to wait. It closes after `until`, so that a client which never
/// gives up fails the test instead of hanging it. Writes are swallowed.
struct NotifyFlood {
    notify: Vec<u8>,
    sent: usize,
    until: std::time::Instant,
}

impl AsyncRead for NotifyFlood {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if std::time::Instant::now() >= self.until {
            return Poll::Ready(Ok(())); // end of stream
        }
        while buf.remaining() > 0 {
            let from = self.sent % self.notify.len();
            let n = buf.remaining().min(self.notify.len() - from);
            buf.put_slice(&self.notify[from..from + n]);
            self.sent += n;
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for NotifyFlood {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The deadline holds even against a cache that sends non-progress without a
/// pause. Real time: the clock must move while the client is busy. The client
/// runs outside tokio's cooperative budget, which would otherwise let a timer
/// fire now and then, so only its own accounting can stop the flood.
#[tokio::test]
async fn a_flood_of_serial_notifies_does_not_outrun_the_deadline() {
    let shared = Arc::new(Shared::new(crate::DEFAULT_MAX_ANSWER_RECORDS));
    let handle = RtrHandle::from_shared(Arc::clone(&shared));
    let allowance = Duration::from_millis(200);
    let timers = Timers::new(allowance, Duration::from_secs(600), allowance);
    let limits = Limits::unclamped(timers, allowance, allowance);
    let connect = || async {
        Ok(NotifyFlood {
            notify: crate::pdu::encode(
                RtrVersion::V1,
                &Pdu::SerialNotify {
                    session_id: 1,
                    serial: 9,
                },
            ),
            sent: 0,
            until: std::time::Instant::now() + Duration::from_secs(3),
        })
    };
    let client = run(RtrConfig::default(), limits, shared, connect);
    let client = tokio::spawn(tokio::task::unconstrained(client));
    wait_for("the flood to be abandoned", || {
        handle.status().last_error.is_some()
    })
    .await;
    let error = handle.status().last_error.expect("a reason");
    assert!(error.contains("did not answer the query"), "{error}");
    client.abort();
}

/// A PDU that is never finished: part of a header, part of a body, a Length
/// longer than anything that follows, and bytes that trickle in too slowly to
/// ever matter. The 60 s run from the last *complete* PDU of the answer.
#[tokio::test(start_paused = true)]
async fn a_partial_pdu_does_not_hold_the_session_open() {
    let record = crate::pdu::encode(RtrVersion::V1, &v4("192.0.2.0", 24, 65001));
    let response = crate::pdu::encode(RtrVersion::V1, &Pdu::CacheResponse { session_id: 1 });
    // A Cache Response whose Length promises 64 KiB (#229).
    let overlong = vec![1, 3, 0, 1, 0, 1, 0, 0, 0, 0];
    for (whole, partial, ctx) in [
        (None, response[..3].to_vec(), "part of a header"),
        (None, overlong, "a Length never fulfilled"),
        (Some(&response), record[..3].to_vec(), "mid-transfer header"),
        (Some(&response), record[..12].to_vec(), "mid-transfer body"),
    ] {
        let mut h = Harness::start(RtrConfig::default(), &[]);
        let (_, mut s) = h.accept().await;
        query(&h, &mut s).await;
        sleep_secs(10).await;
        if let Some(whole) = whole {
            s.write_all(whole).await.unwrap();
        }
        sleep_secs(5).await;
        s.write_all(&partial).await.unwrap();
        let from = if whole.is_some() { 10 } else { 0 };
        assert_eq!(closed(&h, &mut s).await, from + 60, "{ctx}");
        assert_eq!(h.handle.status().roa_count, 0, "{ctx}");
    }

    let mut h = Harness::start(RtrConfig::default(), &[]);
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    s.write_all(&response).await.unwrap();
    for byte in &record {
        sleep_secs(25).await;
        if s.write_all(&[*byte]).await.is_err() {
            break;
        }
    }
    assert_eq!(h.now(), 75, "the third byte finds the connection closed");
}

/// The deadline is on progress, not on the transfer: one record every 59 s
/// for twenty minutes completes, on the one connection.
#[tokio::test(start_paused = true)]
async fn a_long_transfer_that_keeps_moving_is_not_cut_off() {
    let mut h = Harness::start(RtrConfig::default(), &[]);
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    sleep_secs(59).await;
    write_pdu(
        &mut s,
        RtrVersion::V1,
        &Pdu::CacheResponse { session_id: 1 },
    )
    .await
    .unwrap();
    for net in 0..20 {
        sleep_secs(59).await;
        let record = v4(&format!("10.0.{net}.0"), 24, 65001);
        write_pdu(&mut s, RtrVersion::V1, &record).await.unwrap();
    }
    sleep_secs(59).await;
    write_pdu(&mut s, RtrVersion::V1, &eod(1, 1)).await.unwrap();
    sleep_secs(1).await;
    let status = h.handle.status();
    assert_eq!(
        (status.connected, status.roa_count, status.serial),
        (true, 20, Some(1))
    );
    assert!(h.attempts.try_recv().is_err(), "no reconnect");
}

/// Between exchanges there is nothing to time out: the session idles for the
/// whole Refresh Interval. A stalled refresh is then cut off after 60 s, the
/// data stays, and the retried query is the same Serial Query (§8.1).
#[tokio::test(start_paused = true)]
async fn an_idle_session_is_left_alone_and_a_stalled_refresh_is_not() {
    let mut h = Harness::start(RtrConfig::default(), &[]);
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    answer(&mut s, 1, None).await;
    assert_eq!(query(&h, &mut s).await, (3600, SERIAL_1));
    assert_eq!(closed(&h, &mut s).await, 3660);
    assert_eq!(h.handle.status().roa_count, 1);
    let (at, mut s) = h.accept().await;
    assert_eq!(at, 4260);
    assert_eq!(query(&h, &mut s).await.1, SERIAL_1);
}

/// Expiry (§6) does not wait for a connection attempt that is going nowhere.
#[tokio::test(start_paused = true)]
async fn data_expires_while_a_connect_hangs() {
    let mut h = Harness::start(
        RtrConfig::default(),
        &[Dial::Accept, Dial::Hang, Dial::Hang],
    );
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    answer(&mut s, 1, Some((300, 600, 615))).await;
    sleep_secs(1).await;
    drop(s);
    // Reconnects from t=601; that attempt is still hanging at t=615.
    sleep_secs(613).await;
    assert_eq!(h.handle.status().roa_count, 1, "t = 614");
    sleep_secs(2).await;
    assert_eq!(h.handle.status().roa_count, 0, "t = 616");
    assert!(h.handle.status().expired);
}

// ── §6 Retry Interval across reconnects ──────────────────────────────────

/// The cache's Retry Interval (here longer, then shorter, than the configured
/// 600 s) governs every retry after it was learned: after a failed query, a
/// refused connection, and a query that fails on a new connection before any
/// End of Data of its own.
#[tokio::test(start_paused = true)]
async fn the_advertised_retry_interval_survives_reconnects() {
    for advertised in [1800, 120] {
        let retry = u64::from(advertised);
        let mut h = Harness::start(RtrConfig::default(), &[Dial::Accept, Dial::Refuse]);
        let (_, mut s) = h.accept().await;
        query(&h, &mut s).await;
        answer(&mut s, 1, Some((3600, advertised, 7200))).await;
        sleep_secs(1).await;
        drop(s); // t = 1

        assert_eq!(h.attempt().await.at, 1 + retry, "after the drop");
        let (at, mut s) = h.accept().await;
        assert_eq!(at, 1 + 2 * retry, "after the refused connection");
        assert_eq!(query(&h, &mut s).await.1, SERIAL_1);
        drop(s); // the query fails
        let (at, _s) = h.accept().await;
        assert_eq!(at, 1 + 3 * retry, "after a failure on the new connection");
    }
}

/// §8.4 No Data Available is retried on the same connection, after the Retry
/// Interval the cache advertised on an earlier one.
#[tokio::test(start_paused = true)]
async fn no_data_available_after_a_reconnect_waits_the_advertised_retry() {
    let mut h = Harness::start(RtrConfig::default(), &[]);
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    answer(&mut s, 1, Some((3600, 1800, 7200))).await;
    sleep_secs(1).await;
    drop(s);
    let (at, mut s) = h.accept().await;
    assert_eq!(at, 1801);
    query(&h, &mut s).await;
    let no_data = Pdu::ErrorReport {
        error_code: 2,
        pdu_copy: vec![],
        text: "still loading".into(),
    };
    write_pdu(&mut s, RtrVersion::V1, &no_data).await.unwrap();
    assert_eq!(query(&h, &mut s).await, (3601, Pdu::ResetQuery));
}

/// §6: "If the router has never issued a successful query against a
/// particular cache, it SHOULD retry periodically using the default Retry
/// Interval" — here the configured one.
#[tokio::test(start_paused = true)]
async fn before_any_successful_query_the_configured_retry_applies() {
    let config = RtrConfig {
        retry_interval: Duration::from_secs(90),
        ..RtrConfig::default()
    };
    let mut h = Harness::start(config, &[Dial::Refuse, Dial::Refuse]);
    for expected in [0, 90, 180] {
        assert_eq!(h.attempt().await.at, expected);
    }
}

/// §6: "a protocol version mismatch overrides this interval": a cache that now
/// answers at version 0 is reconnected to at once. Version 0 carries no
/// intervals (RFC 6810), so after its End of Data the configured ones apply
/// again, not those learned at version 1.
#[tokio::test(start_paused = true)]
async fn a_version_mismatch_overrides_retry_and_v0_restores_the_configured_one() {
    let mut h = Harness::start(RtrConfig::default(), &[]);
    let (_, mut s) = h.accept().await;
    query(&h, &mut s).await;
    answer(&mut s, 1, Some((3600, 1800, 7200))).await;
    sleep_secs(1).await;
    drop(s); // t = 1
    let (at, mut s) = h.accept().await;
    assert_eq!(at, 1801);
    assert_eq!(query(&h, &mut s).await.1, SERIAL_1);
    let response = Pdu::CacheResponse { session_id: 1 };
    write_pdu(&mut s, RtrVersion::V0, &response).await.unwrap();

    let (at, mut s) = h.accept().await;
    assert_eq!(at, 1801, "no Retry Interval before the new session");
    assert_eq!(query(&h, &mut s).await.1, Pdu::ResetQuery);
    write_pdu(&mut s, RtrVersion::V0, &response).await.unwrap();
    write_pdu(&mut s, RtrVersion::V0, &end_of_data(RtrVersion::V0, 1))
        .await
        .unwrap();
    sleep_secs(1).await;
    drop(s); // t = 1802
    assert_eq!(h.attempt().await.at, 1802 + 600);
}

// ── Configured values that would spin ────────────────────────────────────

/// A configured Retry or Refresh Interval of zero is held to the §6 minimum
/// of 1 s: neither reconnects nor polls become a busy loop.
#[tokio::test(start_paused = true)]
async fn zero_intervals_do_not_spin() {
    let config = RtrConfig {
        refresh_interval: Duration::ZERO,
        retry_interval: Duration::ZERO,
        initial_version: RtrVersion::V0,
        ..RtrConfig::default()
    };
    let mut h = Harness::start(config, &[Dial::Refuse, Dial::Refuse]);
    for expected in [0, 1] {
        assert_eq!(h.attempt().await.at, expected);
    }
    let (at, mut s) = h.accept().await;
    assert_eq!(at, 2);
    query(&h, &mut s).await;
    for serial in 1..=2 {
        let response = Pdu::CacheResponse { session_id: 1 };
        write_pdu(&mut s, RtrVersion::V0, &response).await.unwrap();
        write_pdu(&mut s, RtrVersion::V0, &end_of_data(RtrVersion::V0, serial))
            .await
            .unwrap();
        let (at, _) = query(&h, &mut s).await;
        assert_eq!(at, 2 + u64::from(serial), "poll after sync {serial}");
    }
}
