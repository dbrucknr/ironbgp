//! Issue #92: duplicate announcements and withdrawals of unknown records.
//!
//! RFC 8210 §5.6 (RFC 6810 §5.6 says the same for version 0): "The cache
//! server MUST ensure that it has told the router client to have one and only
//! one `IPvX` PDU for a unique `{Prefix, Len, Max-Len, ASN}` at any one point
//! in time. Should the router client receive an `IPvX` PDU with a `{Prefix,
//! Len, Max-Len, ASN}` identical to one it already has active, it SHOULD raise a
//! Duplicate Announcement Received error."
//!
//! RFC 8210 §12: "6: Withdrawal of Unknown Record (fatal): The received PDU
//! has Flag=0, but a matching record ... does not exist in the receiver's
//! database." / "7: Duplicate Announcement Received (fatal): The received PDU
//! has Flag=1, but a matching record ... is already active in the router."
//! And: "Errors which are considered fatal MUST cause the session to be
//! dropped."

use super::*;

const WITHDRAWAL_OF_UNKNOWN_RECORD: u16 = 6;
const DUPLICATE_ANNOUNCEMENT: u16 = 7;
const CORRUPT_DATA: u16 = 0;

fn wire(version: RtrVersion, pdu: &Pdu) -> Vec<u8> {
    crate::pdu::encode(version, pdu)
}

/// `192.0.2.0/24`, AS65001, max length 24: what [`offend`] has installed.
fn installed() -> Pdu {
    v4("192.0.2.0", 24, 65001)
}

/// `198.51.100.0/24`, AS65020: what [`offend`] has staged when the offence
/// arrives mid-transfer.
fn staged() -> Pdu {
    v4("198.51.100.0", 24, 65020)
}

fn v4_max(prefix: &str, len: u8, max_len: u8, asn: u32) -> Pdu {
    Pdu::announce_v4(prefix.parse().unwrap(), len, max_len, asn)
}

/// A bad record in an incremental update: the Error Report carries the
/// offending PDU (§5.11), the session is dropped, the completed generation
/// stays, and — because the same serial would draw the same change set — the
/// next query is a Reset Query.
fn bad_delta_record(version: RtrVersion, pdu: &Pdu, code: u16) -> Reported {
    let offence = wire(version, pdu);
    Reported {
        session: version,
        when: When::MidTransfer,
        echo: offence.clone(),
        offence,
        code,
        resume: Resume::Forgotten,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicate_announcement_in_an_update_is_error_7() {
    let mut cases = Vec::new();
    for version in [RtrVersion::V0, RtrVersion::V1] {
        for pdu in [
            // Identical to an active record.
            installed(),
            // Identical to one announced earlier in the same response.
            staged(),
            // RFC 6811 §2: bits past the Prefix Length are not part of the
            // prefix, so this is the active record again.
            v4_max("192.0.2.99", 24, 24, 65001),
        ] {
            cases.push(bad_delta_record(version, &pdu, DUPLICATE_ANNOUNCEMENT));
        }
    }
    check_all(cases).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn withdrawal_of_an_unknown_record_in_an_update_is_error_6() {
    let mut cases = Vec::new();
    for version in [RtrVersion::V0, RtrVersion::V1] {
        for pdu in [
            v4("203.0.113.0", 24, 65001),
            v6("2001:db8::", 32, 65001),
            // Each element of {Prefix, Len, Max-Len, ASN} identifies the record.
            v4("192.0.2.0", 24, 65002),
            v4_max("192.0.2.0", 24, 25, 65001),
            v4_max("192.0.2.0", 23, 24, 65001),
        ] {
            cases.push(bad_delta_record(
                version,
                &withdraw(pdu),
                WITHDRAWAL_OF_UNKNOWN_RECORD,
            ));
        }
    }
    check_all(cases).await;
}

/// What the cache saw after the offending bytes of a *full* load.
struct FullLoad {
    reply: Vec<u8>,
    next_query: Pdu,
    handle: RtrHandle,
    notified: bool,
}

/// The cache answers the first Reset Query with a Cache Response, `records`
/// and then `offence`.
async fn bad_full_load(version: RtrVersion, records: Vec<Pdu>, offence: Pdu) -> FullLoad {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel();
    let mut cache = MockCache::spawn(move |conn, mut s, tap| {
        let records = records.clone();
        let offence = offence.clone();
        let reply_tx = reply_tx.clone();
        async move {
            tap.read(&mut s).await;
            if conn > 0 {
                hold_open().await;
            }
            send(&mut s, version, Pdu::CacheResponse { session_id: 1 }).await;
            for record in records {
                send(&mut s, version, record).await;
            }
            // The offence and the End of Data together: a client that does
            // not object to the first publishes at the second.
            let mut rest = wire(version, &offence);
            rest.extend(wire(version, &end_of_data(version, 1)));
            s.write_all(&rest).await.unwrap();
            let mut reply = Vec::new();
            let _ = s.read_to_end(&mut reply).await;
            let _ = reply_tx.send(reply);
        }
    })
    .await;
    cache.config.initial_version = version;

    let (handle, _join) = RtrClient::spawn_unclamped(cache.config.clone());
    let changed = handle.subscribe();
    let reply = tokio::time::timeout(Duration::from_secs(5), reply_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("{version:?}: the session was not dropped"))
        .unwrap();
    let next_query = loop {
        let seen = cache.next_seen("first PDU after reconnect").await;
        if seen.conn > 0 {
            break seen.pdu;
        }
    };
    FullLoad {
        reply,
        next_query,
        notified: changed.has_changed().unwrap(),
        handle,
    }
}

async fn assert_full_load_refused(version: RtrVersion, records: Vec<Pdu>, offence: Pdu, code: u16) {
    let ctx = format!("{version:?}: {records:?} then {offence:?}");
    let load = bad_full_load(version, records, offence.clone()).await;
    let (_, reported, echo, text) = parse_report(&load.reply, &ctx);
    assert_eq!(reported, code, "{ctx}: error code ({text})");
    assert_eq!(echo, wire(version, &offence), "{ctx}: Erroneous PDU");
    assert_eq!(load.next_query, Pdu::ResetQuery, "{ctx}");
    let status = load.handle.status();
    assert_eq!((status.roa_count, status.serial), (0, None), "{ctx}");
    assert!(!load.notified, "{ctx}: nothing completed");
}

/// The issue's reproduction: the same Prefix PDU twice, then End of Data.
#[tokio::test]
async fn duplicate_announcement_in_a_full_load_is_error_7() {
    for version in [RtrVersion::V0, RtrVersion::V1] {
        for record in [installed(), v6("2001:db8::", 32, 65001)] {
            assert_full_load_refused(
                version,
                vec![record.clone()],
                record,
                DUPLICATE_ANNOUNCEMENT,
            )
            .await;
        }
    }
}

/// A Reset Query response carries only announcements (§5.5: "the
/// withdraw/announce field in the payload PDUs MUST have the value 1"). A
/// withdrawal of something not in the load is code 6; one of a record the
/// same response announced has no code of its own, so it is code 0.
#[tokio::test]
async fn withdrawal_in_a_full_load_is_refused() {
    for version in [RtrVersion::V0, RtrVersion::V1] {
        assert_full_load_refused(
            version,
            vec![installed()],
            withdraw(staged()),
            WITHDRAWAL_OF_UNKNOWN_RECORD,
        )
        .await;
        assert_full_load_refused(
            version,
            vec![installed()],
            withdraw(installed()),
            CORRUPT_DATA,
        )
        .await;
    }
}

/// Serves `generations[n]` as the answer to the n-th query of one session,
/// sending a Serial Notify before each answer after the first. Reports every
/// PDU, so an Error Report would be seen by the test.
async fn serve_generations(generations: Vec<Vec<Pdu>>) -> MockCache {
    MockCache::spawn(move |_conn, mut s, tap| {
        let generations = generations.clone();
        async move {
            for (n, records) in generations.into_iter().enumerate() {
                let serial = u32::try_from(n).unwrap() + 1;
                if n > 0 {
                    notify(&mut s, RtrVersion::V1, 1, serial).await;
                }
                tap.read(&mut s).await;
                send(&mut s, RtrVersion::V1, Pdu::CacheResponse { session_id: 1 }).await;
                for record in records {
                    send(&mut s, RtrVersion::V1, record).await;
                }
                send(&mut s, RtrVersion::V1, eod(1, serial)).await;
            }
            while tap.read(&mut s).await.is_some() {}
            hold_open().await;
        }
    })
    .await
}

/// Legal sequences must not be mistaken for conflicts: records that differ in
/// any element of the tuple share a prefix; §5.3 allows "at most one
/// withdrawal followed by at most one announcement" for one record; and a
/// record withdrawn in an earlier update may be announced again.
#[tokio::test]
async fn legal_record_sequences_are_accepted() {
    let mut cache = serve_generations(vec![
        vec![
            installed(),
            v4("192.0.2.0", 24, 65002),
            v4_max("192.0.2.0", 24, 28, 65001),
        ],
        vec![
            withdraw(installed()),
            installed(),
            withdraw(v4("192.0.2.0", 24, 65002)),
        ],
        vec![v4("192.0.2.0", 24, 65002)],
    ])
    .await;
    let (handle, _join) = RtrClient::spawn_unclamped(cache.config.clone());
    wait_for("the third generation, or a failure", || {
        let status = handle.status();
        status.serial == Some(3) || status.last_error.is_some()
    })
    .await;
    let status = handle.status();
    assert_eq!(
        (status.serial, status.roa_count, status.last_error),
        (Some(3), 3, None)
    );
    assert_eq!(validate(&handle, a(), 65001), RoaValidity::Valid);
    assert_eq!(validate(&handle, a(), 65002), RoaValidity::Valid);
    for _ in 0..3 {
        let seen = cache.next_seen("a query").await;
        assert!(
            matches!(seen.pdu, Pdu::ResetQuery | Pdu::SerialQuery { .. }),
            "{seen:?}"
        );
    }
    assert_eq!(cache.accepted(), 1);
}

/// The resume policy. A transfer that is cut off is discarded whole, so the
/// next Serial Query names the last *completed* serial and the cache's replay
/// of the same changes — including records the router had already received —
/// is neither a duplicate nor an unknown withdrawal.
#[tokio::test]
async fn replay_after_an_interrupted_update_is_not_a_conflict() {
    let go = Gate::new();
    let go_s = go.clone();
    let mut cache = MockCache::spawn(move |conn, mut s, tap| {
        let go = go_s.clone();
        async move {
            if conn == 0 {
                initial_dual_family_sync(&mut s, &tap).await;
                go.wait().await;
                notify(&mut s, RtrVersion::V1, 1, 2).await;
                tap.read(&mut s).await;
                send(&mut s, RtrVersion::V1, Pdu::CacheResponse { session_id: 1 }).await;
                send_partial_changes(&mut s).await;
                drop(s); // before End of Data
            } else {
                tap.read(&mut s).await;
                send(&mut s, RtrVersion::V1, Pdu::CacheResponse { session_id: 1 }).await;
                send_partial_changes(&mut s).await;
                send(&mut s, RtrVersion::V1, eod(1, 2)).await;
                while tap.read(&mut s).await.is_some() {}
                hold_open().await;
            }
        }
    })
    .await;
    let (handle, _join) = RtrClient::spawn_unclamped(cache.config.clone());
    cache.next_seen("Reset Query").await;
    wait_for("first sync", || handle.status().serial == Some(1)).await;
    go.open();
    wait_for("the replayed update", || handle.status().serial == Some(2)).await;
    let status = handle.status();
    assert_eq!((status.roa_count, status.last_error), (2, None));
    assert_eq!(validate(&handle, b(), 65020), RoaValidity::Valid);
    assert_eq!(validate(&handle, a(), 65001), RoaValidity::NotFound);
    for conn in [0, 1] {
        let query = cache.next_seen("Serial Query").await;
        assert_eq!(
            (query.conn, query.pdu),
            (
                conn,
                Pdu::SerialQuery {
                    session_id: 1,
                    serial: 1
                }
            )
        );
    }
}

/// When the data expires under an update in flight, the table the update was
/// relative to is gone: its withdrawals match nothing, and that is not the
/// cache's fault. No Error Report; the client asks for everything.
#[tokio::test]
async fn withdrawal_after_expiry_mid_transfer_is_not_reported_as_unknown() {
    let go = Gate::new();
    let go_s = go.clone();
    let mut cache = MockCache::spawn(move |_conn, mut s, tap| {
        let go = go_s.clone();
        async move {
            dual_family_sync_with(&mut s, &tap, RtrVersion::V1, eod_with(1, 1, 3600, 600, 600))
                .await;
            notify(&mut s, RtrVersion::V1, 1, 2).await;
            tap.read(&mut s).await; // Serial Query
            send(&mut s, RtrVersion::V1, Pdu::CacheResponse { session_id: 1 }).await;
            go.wait().await; // the data expires here
            send_partial_changes(&mut s).await;
            send(&mut s, RtrVersion::V1, eod(1, 2)).await;
            // Whatever the client says next is reported to the test.
            while tap.read(&mut s).await.is_some() {}
            hold_open().await;
        }
    })
    .await;
    // The scenario is data expiring while a query is still outstanding, so
    // keep this client's response deadline out of the way.
    cache.config.response_timeout = Duration::from_secs(10_000);
    let (handle, _changed) = spawn_synced_and_paused(&mut cache).await;
    assert!(matches!(
        cache.next_seen("Serial Query").await.pdu,
        Pdu::SerialQuery { .. }
    ));
    advance_secs(601).await;
    assert!(both_families_not_found(&handle), "expired");
    go.open();
    let next = cache.next_seen("what follows the stale update").await;
    assert_eq!((next.conn, next.pdu), (0, Pdu::ResetQuery));
}
