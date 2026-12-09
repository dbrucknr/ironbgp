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
//! The client runs over in-memory streams on a paused clock (see
//! `deadlines.rs`); every instant asserted is derived from the scripted
//! intervals.

use std::num::NonZeroUsize;

use tokio::io::DuplexStream;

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
    let mut h = Harness::start(config(), &[]);
    let (_, mut s) = h.accept().await;
    assert_eq!(query(&h, &mut s).await.1, Pdu::ResetQuery);
    send(&mut s, &Pdu::CacheResponse { session_id: 1 }).await;
    // An endless answer: the client must stop reading it.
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
