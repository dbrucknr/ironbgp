//! PDUs that are well formed but not allowed where they arrive, and the wrong
//! Lengths and types the decoder used to accept (issue #229).
//!
//! RFC 8210 §12 has no code for "known type, wrong moment". Code 5 is for a
//! type "not known by the receiver" and code 3 is what a cache says about a
//! router's request, which leaves code 0: "The receiver believes the received
//! PDU to be corrupt in a manner not specified by another error code". It is
//! fatal, and "Errors which are considered fatal MUST cause the session to be
//! dropped". RFC 6810 §10 has the same codes.

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

const SERIAL_QUERY: u8 = 1;
const RESET_QUERY: u8 = 2;
const ROUTER_KEY: u8 = 9;

/// A PDU of this type that §5 finds nothing wrong with, in session 1.
fn well_formed(session: RtrVersion, pdu_type: u8) -> Vec<u8> {
    let version = version_byte(session);
    let v4_record = [1, 24, 24, 0, 203, 0, 113, 0, 0, 0, 0xfd, 0xe9];
    let mut v6_record = vec![1, 32, 32, 0, 0x20, 0x01, 0x0d, 0xb8];
    v6_record.extend([0; 12]);
    v6_record.extend([0, 0, 0xfd, 0xe9]);
    let body: Vec<u8> = match (pdu_type, session) {
        (SERIAL_QUERY, _) | (END_OF_DATA, RtrVersion::V0) => vec![0, 0, 0, 1],
        (RESET_QUERY | CACHE_RESPONSE | CACHE_RESET, _) => vec![],
        (IPV4_PREFIX, _) => v4_record.to_vec(),
        (IPV6_PREFIX, _) => v6_record,
        // Serial 1, Refresh 3600, Retry 600, Expire 7200.
        (END_OF_DATA, RtrVersion::V1) => {
            vec![0, 0, 0, 1, 0, 0, 14, 16, 0, 0, 2, 88, 0, 0, 28, 32]
        }
        (ROUTER_KEY, _) => router_key_body(&[0x30, 0x00]),
        _ => panic!("no sample of type {pdu_type}"),
    };
    let len = 8 + u32::try_from(body.len()).unwrap();
    raw_pdu(version, pdu_type, len, &body)
}

/// §5.10: a 20-octet Subject Key Identifier, a 4-octet AS Number, then the
/// Subject Public Key Info.
fn router_key_body(spki: &[u8]) -> Vec<u8> {
    let mut body = vec![0xab; 20];
    body.extend([0, 0, 0xfd, 0xe9]);
    body.extend(spki);
    body
}

/// Every type a cache may not send at each point: §5.2 "Serial Notify is the
/// only message that the cache can send that is not in response to a message
/// from the router", §§5.3 and 5.4 the queries are the router's, and §8 the
/// order of an answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_known_pdu_in_the_wrong_place_is_answered_with_error_0() {
    let mut cases = Vec::new();
    for session in [RtrVersion::V0, RtrVersion::V1] {
        for (when, types) in [
            // In reply to a Serial Query: only Cache Response, Cache Reset
            // and Error Report (§§5.3, 8.3, 8.4).
            (
                When::Negotiating,
                &[
                    SERIAL_QUERY,
                    RESET_QUERY,
                    IPV4_PREFIX,
                    IPV6_PREFIX,
                    END_OF_DATA,
                    ROUTER_KEY,
                ][..],
            ),
            // After a Cache Response: payload PDUs and End of Data (§5.3).
            (
                When::MidTransfer,
                &[SERIAL_QUERY, RESET_QUERY, CACHE_RESPONSE, CACHE_RESET][..],
            ),
            (
                When::Idle,
                &[
                    SERIAL_QUERY,
                    RESET_QUERY,
                    CACHE_RESPONSE,
                    IPV4_PREFIX,
                    IPV6_PREFIX,
                    END_OF_DATA,
                    CACHE_RESET,
                    ROUTER_KEY,
                ][..],
            ),
        ] {
            for &pdu_type in types {
                if (session, pdu_type) == (RtrVersion::V0, ROUTER_KEY) {
                    continue; // not a type of version 0: the test below
                }
                let offence = well_formed(session, pdu_type);
                cases.push(Reported {
                    session,
                    when,
                    echo: offence.clone(),
                    offence,
                    code: CORRUPT_DATA,
                    resume: Resume::Forgotten,
                });
            }
        }
    }
    check_all(cases).await;
}

/// RFC 6810 §5 stops at type 8 apart from Error Report (10): a version 0
/// receiver does not know type 9, which is its §10 code 5.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_version_0_router_key_is_an_unsupported_type() {
    let mut cases = Vec::new();
    for when in ALWAYS {
        let offence = well_formed(RtrVersion::V0, ROUTER_KEY);
        cases.push(Reported {
            session: RtrVersion::V0,
            when,
            echo: offence.clone(),
            offence,
            code: UNSUPPORTED_PDU_TYPE,
            resume: Resume::Forgotten,
        });
    }
    // In a version 1 session it is first of all another version's PDU (§7).
    for when in AFTER_AGREEMENT {
        let offence = well_formed(RtrVersion::V0, ROUTER_KEY);
        cases.push(Reported {
            session: RtrVersion::V1,
            when,
            echo: offence.clone(),
            offence,
            code: UNEXPECTED_PROTOCOL_VERSION,
            resume: Resume::Kept,
        });
    }
    check_all(cases).await;
}

/// §5.10's layout puts 24 octets between the header and the Subject Public Key
/// Info, and §5.1 makes that "the full ASN.1 DER encoding of the
/// subjectPublicKeyInfo, including the ASN.1 tag and length values", so at
/// least 2 more. Shorter is a wrong Length: code 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_router_key_shorter_than_its_layout_is_answered_with_error_0() {
    let mut cases = Vec::new();
    let whole = router_key_body(&[0x30, 0x00]);
    for body_len in [0, 19, 23, 24, 25] {
        let len = 8 + u32::try_from(body_len).unwrap();
        let offence = raw_pdu(1, ROUTER_KEY, len, &whole[..body_len]);
        cases.push(Reported {
            session: RtrVersion::V1,
            when: When::MidTransfer,
            echo: offence.clone(),
            offence,
            code: CORRUPT_DATA,
            resume: Resume::Forgotten,
        });
    }
    check_all(cases).await;
}

/// The other side of that bound, and a key of the size caches send (RFC 8208
/// P-256: 91 octets of SPKI): both are payload PDUs of a transfer that
/// completes.
#[tokio::test]
async fn a_router_key_of_legal_length_does_not_disturb_the_transfer() {
    let mut cache = MockCache::spawn(|_, mut s, tap| async move {
        tap.read(&mut s).await;
        send(&mut s, RtrVersion::V1, Pdu::CacheResponse { session_id: 1 }).await;
        for spki_len in [2, 91] {
            let body = router_key_body(&vec![0x30; spki_len]);
            let len = 8 + u32::try_from(body.len()).unwrap();
            s.write_all(&raw_pdu(1, ROUTER_KEY, len, &body))
                .await
                .unwrap();
        }
        send(&mut s, RtrVersion::V1, v4("192.0.2.0", 24, 65001)).await;
        send(&mut s, RtrVersion::V1, eod(1, 1)).await;
        while tap.read(&mut s).await.is_some() {}
    })
    .await;
    let (handle, _join) = RtrClient::spawn_unclamped(cache.config.clone());
    cache.next_seen("Reset Query").await;
    wait_for("the sync, or a failure", || {
        let status = handle.status();
        status.serial == Some(1) || status.last_error.is_some()
    })
    .await;
    let status = handle.status();
    assert_eq!((status.serial, status.last_error), (Some(1), None));
}

/// §5.11 ends an Error Report with its text, whose length it carries. Octets
/// after it make the report erroneous: "the session SHOULD be dropped", and
/// nothing is sent. That holds for code 2 too, which when well formed keeps
/// the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_error_report_with_octets_after_its_text_drops_the_session_silently() {
    let mut cases = Vec::new();
    for session in [RtrVersion::V0, RtrVersion::V1] {
        for when in ALWAYS {
            for code in [0u8, 2, 4] {
                for extra in [1usize, 8] {
                    let mut body = report_body(0, &[], 2, b"no");
                    body.resize(body.len() + extra, 0);
                    let len = 8 + u32::try_from(body.len()).unwrap();
                    let mut offence = raw_pdu(version_byte(session), ERROR_REPORT, len, &body);
                    offence[3] = code;
                    cases.push(tokio::spawn(async move {
                        let ctx = format!("{session:?} {when:?} code {code}, {extra} extra");
                        let reaction = offend(session, when, offence).await;
                        assert_eq!(reaction.reply, [0u8; 0], "{ctx}");
                        assert_resume(&reaction, Resume::Kept, &ctx);
                    }));
                }
            }
        }
    }
    for case in cases {
        case.await.unwrap();
    }
}

// ── The Error Report reaches the cache ───────────────────────────────────
//
// RFC 9293 §3.6.1: a connection closed with received data unread is reset. A
// reset discards what the closing side had not yet sent, and on some systems
// what the other side had not yet read: the Error Report in either case.

/// The cache is part way through a large answer when the router refuses a
/// record of it. It finishes writing, reads the Error Report, and then sees
/// the router's end of stream, not a reset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_report_is_not_lost_to_a_reset_when_the_cache_is_still_sending() {
    // Well past what one read of the client takes, so the rest is unread.
    const AFTER: usize = 20_000;
    let (outcome_tx, mut outcome_rx) = mpsc::unbounded_channel();
    let cache = MockCache::spawn(move |conn, mut s, tap| {
        let outcome_tx = outcome_tx.clone();
        async move {
            if conn > 0 {
                hold_open().await;
            }
            tap.read(&mut s).await;
            let mut answer = well_formed(RtrVersion::V1, CACHE_RESPONSE);
            answer.extend(well_formed(RtrVersion::V1, RESET_QUERY)); // the offence
            answer.extend(well_formed(RtrVersion::V1, IPV4_PREFIX).repeat(AFTER));
            let written = s.write_all(&answer).await.map_err(|e| e.kind());
            let mut reply = Vec::new();
            let read = s.read_to_end(&mut reply).await.map_err(|e| e.kind());
            let _ = outcome_tx.send((written, read.map(|_| ()), reply));
        }
    })
    .await;
    let (_handle, _join) = RtrClient::spawn_unclamped(cache.config.clone());
    let (written, read, reply) = tokio::time::timeout(Duration::from_secs(10), outcome_rx.recv())
        .await
        .expect("the session was not dropped")
        .unwrap();
    assert_eq!(
        (written, read),
        (Ok(()), Ok(())),
        "the connection was reset"
    );
    let (_, code, echo, _) = parse_report(&reply, "after a large answer");
    assert_eq!(code, CORRUPT_DATA);
    assert_eq!(echo, well_formed(RtrVersion::V1, RESET_QUERY));
}

/// A cache that never stops sending and never closes cannot hold the client:
/// it gives up on delivering the report and retries.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cache_that_never_stops_sending_does_not_hold_the_refused_session_open() {
    let mut cache = MockCache::spawn(|conn, mut s, tap| async move {
        tap.read(&mut s).await;
        if conn > 0 {
            hold_open().await;
        }
        let mut chunk = well_formed(RtrVersion::V1, RESET_QUERY);
        while s.write_all(&chunk).await.is_ok() {
            chunk = well_formed(RtrVersion::V1, IPV4_PREFIX).repeat(1_000);
        }
    })
    .await;
    let (handle, _join) = RtrClient::spawn_unclamped(cache.config.clone());
    assert_eq!(cache.next_seen("the first query").await.conn, 0);
    let retry = cache.next_seen("the query after the refused session").await;
    assert_eq!((retry.conn, retry.pdu), (1, Pdu::ResetQuery));
    let error = handle.status().last_error.unwrap();
    assert!(error.contains("ResetQuery"), "{error}");
}

/// A cache that sends the wrong PDU every time is retried at the Retry
/// Interval, no sooner (§6), and what the last completed sync installed stays
/// until its Expire Interval, no less.
#[tokio::test]
async fn a_cache_that_always_misbehaves_is_retried_at_the_retry_interval_and_costs_no_data() {
    let synced = Gate::new();
    let synced_s = synced.clone();
    let mut cache = MockCache::spawn(move |conn, mut s, tap| {
        let synced = synced_s.clone();
        async move {
            if conn == 0 {
                // Refresh 3600, Retry 600, Expire 7200.
                dual_family_sync_with(
                    &mut s,
                    &tap,
                    RtrVersion::V1,
                    eod_with(1, 1, 3600, 600, 7200),
                )
                .await;
                synced.wait().await;
            } else {
                tap.read(&mut s).await;
            }
            s.write_all(&well_formed(RtrVersion::V1, RESET_QUERY))
                .await
                .unwrap();
            let mut rest = Vec::new();
            let _ = s.read_to_end(&mut rest).await;
        }
    })
    .await;
    let (handle, _changed) = spawn_synced_and_paused(&mut cache).await;
    let start = tokio::time::Instant::now();
    synced.open();
    wait_for("the first refusal", || !handle.status().connected).await;
    for conn in 1..=11 {
        advance_secs(590).await;
        assert_eq!(cache.accepted(), conn, "retried before the Retry Interval");
        assert!(both_families_valid(&handle), "before retry {conn}");
        advance_secs(20).await;
        assert_eq!(cache.next_seen("the retry").await.conn, conn);
        settle_io().await;
        assert_eq!(cache.accepted(), conn + 1, "one attempt per interval");
    }
    advance_secs(7_190 - start.elapsed().as_secs()).await;
    assert!(both_families_valid(&handle), "10 s before Expire");
    advance_secs(20).await;
    assert!(both_families_not_found(&handle), "10 s after Expire");
}
