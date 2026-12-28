//! The RFC 9687 `SendHoldTimer` against a real TCP peer that stops reading
//! while the session is idle (issue #204, ADR-067).
//!
//! RFC 9687 §3: a peer "advertising a TCP Receive Window (RCV.WND) of size
//! zero ... prevents the local system from sending KEEPALIVE, UPDATE, or any
//! other critical BGP messages across the network socket". §4.1:
//! "`SendHoldTime` determines how long a BGP speaker will stay in the
//! Established state before the TCP connection is dropped because no BGP
//! messages can be transmitted to its peer."
//!
//! A message has been transmitted to the peer once the peer's TCP has
//! acknowledged it. A KEEPALIVE the local kernel accepted but cannot send
//! through a zero window has not been, and must not restart the timer. Before
//! this fix it did: on an idle session the timer kept being restarted by
//! KEEPALIVEs going into the local send buffer, about 3,400 of them (64 KiB of
//! unsent data, `NOTSENT_LOWAT`) at one per `KeepaliveTime`.
//!
//! The peers here behave as real peers do in every way but the one under test
//! (`TESTING.md` lesson 4): they send KEEPALIVEs throughout, so the
//! `HoldTimer` never expires, and the only thing wrong is that they read too
//! slowly or not at all.

// Only Linux reads what the peer has acknowledged (`SIOCOUTQ`); elsewhere a
// written message still counts as sent, and these tests would fail (ADR-067).
#![cfg(target_os = "linux")]

mod supervision_support;

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpSocket};

use ironbgp_session::message::{BgpMessage, PathAttribute, UpdateMessage};
use ironbgp_session::transport::{
    SendHoldTime, SessionEvent, SessionHandle, SpawnedSessionHandle, TerminationReason, spawn,
};
use ironbgp_types::{Nlri, Origin};
use supervision_support::*;

/// The negotiated `HoldTime`: KEEPALIVEs every second (RFC 4271 §4.4).
const HOLD: u16 = 3;
/// The smallest `SendHoldTime` RFC 9687 §4.4 allows with [`HOLD`].
const SEND_HOLD: Duration = Duration::from_secs(4);

/// About 4 KB on the wire.
fn large_update(base: u32) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::Origin(Origin::Igp)],
        announced: (0..800u32)
            .map(|n| Nlri::new(Ipv4Addr::from(0xc633_6400_u32.wrapping_add(base + n)), 32).unwrap())
            .collect(),
    }
}

/// A listening peer whose accepted connection has a receive buffer of about
/// `rcvbuf` bytes. Set before `listen`, so that the window scale is chosen for
/// it.
fn listener(rcvbuf: u32) -> TcpListener {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(rcvbuf).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    socket.listen(1).unwrap()
}

struct Established {
    handle: SpawnedSessionHandle,
    reader: OwnedReadHalf,
    keepalives: tokio::task::JoinHandle<OwnedWriteHalf>,
    updates: tokio::sync::mpsc::Sender<UpdateMessage>,
}

/// Bring a session up against `listener` and start the peer's KEEPALIVEs.
async fn establish(listener: TcpListener) -> Established {
    let mut cfg = config(HOLD);
    cfg.peer_addr = listener.local_addr().unwrap();
    cfg.send_hold_time =
        SendHoldTime::from_secs(u32::try_from(SEND_HOLD.as_secs()).unwrap(), HOLD).unwrap();
    let mut handle = spawn(cfg);
    handle.start().await;

    let (stream, _) = listener.accept().await.unwrap();
    let (mut reader, mut writer) = stream.into_split();
    // Read exactly the session's OPEN, so that what is left unread starts at
    // a message boundary (see `watch_received`).
    let mut header = [0u8; 19];
    reader.read_exact(&mut header).await.unwrap();
    assert_eq!(header[18], 1, "expected an OPEN");
    let mut body = vec![0u8; usize::from(u16::from_be_bytes([header[16], header[17]])) - 19];
    reader.read_exact(&mut body).await.unwrap();
    writer.write_all(&peer_open(HOLD).encode()).await.unwrap();
    writer
        .write_all(&BgpMessage::Keepalive.encode())
        .await
        .unwrap();
    let SessionEvent::Established(info) = next_event(&mut handle).await else {
        panic!("not Established");
    };
    // From here the peer reads nothing unless a test says so: the session's
    // KEEPALIVE from OpenConfirm is the first unread message.
    let keepalives = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if writer
                .write_all(&BgpMessage::Keepalive.encode())
                .await
                .is_err()
            {
                return writer;
            }
        }
    });
    Established {
        handle,
        reader,
        keepalives,
        updates: info
            .updates
            .expect("a spawned session has a queue")
            .sender
            .0,
    }
}

/// When the peer's TCP took its last whole message, as the peer saw it.
#[derive(Debug, Clone, Copy)]
struct LastReceived {
    /// Whole messages in the peer's receive buffer.
    messages: usize,
    /// The first look that found them all.
    seen: Instant,
    /// The look before it, which did not: the message arrived after this.
    not_yet: Instant,
}

/// Watch, without reading, what the peer's TCP has received: every
/// millisecond, peek at the receive buffer and count the whole BGP messages
/// in it. This is the test's own record of when a message was transmitted to
/// the peer (RFC 9687 §4.1), independent of the session's accounting. Stops
/// when `stop` is set or the connection fails, and hands back the reader.
fn watch_received(
    mut reader: OwnedReadHalf,
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<(OwnedReadHalf, Option<LastReceived>)> {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 1 << 20];
        let mut last: Option<LastReceived> = None;
        // When the previous look began: what it missed arrived after this.
        let mut previous_look = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let look = Instant::now();
            let peeked =
                tokio::time::timeout(Duration::from_millis(1), reader.peek(&mut buf)).await;
            match peeked {
                Ok(Ok(0) | Err(_)) => break,
                Ok(Ok(n)) => {
                    let messages = whole_messages(&buf[..n]);
                    if last.is_none_or(|l| messages > l.messages) {
                        last = Some(LastReceived {
                            messages,
                            seen: Instant::now(),
                            not_yet: previous_look,
                        });
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                // Nothing received yet: a look that found no message.
                Err(_) => {}
            }
            previous_look = look;
        }
        (reader, last)
    })
}

/// How many whole BGP messages `stream` starts with.
fn whole_messages(stream: &[u8]) -> usize {
    let mut at = 0;
    let mut count = 0;
    while let Some(header) = stream.get(at..at + 19) {
        let len = usize::from(u16::from_be_bytes([header[16], header[17]]));
        if at + len > stream.len() {
            break;
        }
        at += len;
        count += 1;
    }
    count
}

/// Wait up to `limit` for the session to end, and return how it ended and
/// when (the instant `next_event` returned, not when the test looked).
async fn ended_within(
    handle: &mut SpawnedSessionHandle,
    limit: Duration,
) -> Option<(Option<SessionEvent>, Instant)> {
    tokio::time::timeout(limit, handle.next_event())
        .await
        .ok()
        .map(|event| (event, Instant::now()))
}

fn assert_send_hold_expiry(event: Option<&SessionEvent>) {
    assert!(
        matches!(
            event,
            Some(SessionEvent::Terminated(
                TerminationReason::SendHoldTimerExpired
            ))
        ),
        "{event:?}"
    );
}

/// The connection was reset or closed: reading ends instead of waiting.
async fn assert_connection_ends(reader: &mut OwnedReadHalf) {
    let mut buf = [0u8; 4096];
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "the connection was left open");
}

/// Issue #204. A peer stops reading. For two seconds the session is idle and
/// the peer's TCP still takes its KEEPALIVEs into its receive buffer. Then two
/// UPDATEs, about 8 KB, are all the session has to send: they fit in its own
/// socket (64 KiB of unsent data) but close the peer's window. From then on
/// the session is idle again: only KEEPALIVEs, one a second, which the local
/// socket keeps accepting for about an hour. The session must close within
/// `SendHoldTime` of the last message the peer acknowledged, plus one
/// acknowledgement check (ADR-067), and not before.
#[tokio::test]
async fn idle_session_behind_a_closed_window_is_closed_after_send_hold_time() {
    let Established {
        mut handle,
        reader,
        keepalives,
        updates,
    } = establish(listener(1)).await;
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = watch_received(reader, stop.clone());

    // The peer reads nothing from here on. The pause is part of the
    // scenario, not a wait for an event: KEEPALIVEs the peer's TCP takes now
    // restart the timer, so a session that counted nothing as sent would
    // expire early and fail the lower bound below.
    tokio::time::sleep(Duration::from_secs(2)).await;
    for n in 0..2 {
        updates.send(large_update(n * 1_000)).await.unwrap();
    }

    let Some((event, ended)) = ended_within(&mut handle, Duration::from_secs(30)).await else {
        panic!("the idle session never gave up on a closed window");
    };
    stop.store(true, Ordering::Relaxed);
    let (mut reader, last) = watcher.await.unwrap();
    let last = last.expect("the peer received no whole message");
    assert_send_hold_expiry(event.as_ref());
    eprintln!(
        "closed {:?} after the peer's TCP took its last whole message ({last:?})",
        ended - last.seen
    );
    // Lower bound: the peer's last whole message arrived after `not_yet`,
    // and the session may not expire until `SendHoldTime` after it.
    assert!(
        ended - last.not_yet >= SEND_HOLD,
        "closed {:?} after the last message the peer took",
        ended - last.not_yet
    );
    // Upper bound: `SendHoldTime` plus one acknowledgement check
    // (`SendHoldTime` / 8) after it. The rest is slack for a loaded host;
    // without the fix this takes about an hour.
    assert!(
        ended - last.seen < SEND_HOLD + SEND_HOLD / 8 + Duration::from_secs(5),
        "closed {:?} after the last message the peer took",
        ended - last.seen
    );

    assert_connection_ends(&mut reader).await;
    keepalives.abort();
}

/// Issue #204 with nothing but KEEPALIVEs: the session's own KEEPALIVEs close
/// the window. With the smallest receive buffer Linux allows (2,304 bytes)
/// the peer's TCP takes about 60 of them, one a second, before its window is
/// zero; then `SendHoldTime` runs. A measurement more than a check: it takes
/// over a minute, and the fast test above covers the same path. Set
/// `IRONBGP_IDLE_ZERO_WINDOW_LIMIT_SECS` to wait longer (to measure an
/// unfixed build).
#[tokio::test]
#[ignore = "a measurement: takes over a minute"]
async fn keepalive_only_session_behind_a_closed_window_is_closed() {
    let limit = std::env::var("IRONBGP_IDLE_ZERO_WINDOW_LIMIT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);
    let Established {
        mut handle,
        reader,
        keepalives,
        updates: _updates,
    } = establish(listener(1)).await;
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = watch_received(reader, stop.clone());
    let idle = Instant::now();
    let Some((event, ended)) = ended_within(&mut handle, Duration::from_secs(limit)).await else {
        panic!("not closed within {limit} s");
    };
    stop.store(true, Ordering::Relaxed);
    let (mut reader, last) = watcher.await.unwrap();
    let last = last.expect("the peer received no whole message");
    eprintln!(
        "closed {:?} after going idle, {:?} after the peer's TCP took its last whole \
         message, the {} th since it stopped reading: {event:?}",
        ended - idle,
        ended - last.seen,
        last.messages
    );
    assert_send_hold_expiry(event.as_ref());
    assert!(ended - last.not_yet >= SEND_HOLD);
    assert!(ended - last.seen < SEND_HOLD + SEND_HOLD / 8 + Duration::from_secs(5));
    assert_connection_ends(&mut reader).await;
    keepalives.abort();
}

// ── A slow peer that is still reading ────────────────────────────────────────

/// Read about `bytes_per_sec` from `reader`, one read every 50 ms, and count
/// what was read.
fn read_slowly(
    mut reader: OwnedReadHalf,
    bytes_per_sec: usize,
) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let total = Arc::new(AtomicUsize::new(0));
    let counted = total.clone();
    let task = tokio::spawn(async move {
        let mut buf = vec![0u8; (bytes_per_sec / 20).max(1)];
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        loop {
            tick.tick().await;
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    counted.fetch_add(n, Ordering::Relaxed);
                }
            }
        }
    });
    (total, task)
}

/// Keep `updates` full of large UPDATEs, so that the session always has more
/// to send than the peer reads.
fn keep_busy(updates: tokio::sync::mpsc::Sender<UpdateMessage>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut n = 0u32;
        while updates
            .send(large_update(n.wrapping_mul(1_000)))
            .await
            .is_ok()
        {
            n += 1;
        }
    })
}

/// The negative control for the fix: counting a message as sent only when
/// the peer has acknowledged it must not close a peer that is slow but still
/// taking messages. Here the peer, with the smallest receive buffer, reads
/// up to 16 KB/s against a backlog it never catches up with, so its window
/// is closed most of the time. The boundary below which a reading peer is
/// closed is about one 4 KB UPDATE per 4 s `SendHoldTime`, 1 KB/s
/// (`slow_reader_boundary`); the peer must read at least twice that, and
/// stay up for four `SendHoldTime`s.
#[tokio::test]
async fn slow_peer_that_keeps_reading_is_not_disconnected() {
    let Established {
        mut handle,
        reader,
        keepalives,
        updates,
    } = establish(listener(1)).await;
    let started = Instant::now();
    let (read, reading) = read_slowly(reader, 16 * 1024);
    let feeder = keep_busy(updates);

    let watched = 4 * SEND_HOLD;
    if let Some((event, at)) = ended_within(&mut handle, watched).await {
        panic!(
            "a reading peer was closed after {:?}, having read {} bytes: {event:?}",
            at - started,
            read.load(Ordering::Relaxed)
        );
    }
    // The peer really was reading, at least twice the boundary rate, and
    // really was the bottleneck: the session still had UPDATEs waiting.
    let read = read.load(Ordering::Relaxed);
    let floor = 2 * 1024 * usize::try_from(watched.as_secs()).unwrap();
    assert!(
        read >= floor,
        "the peer read only {read} bytes, not {floor}"
    );
    assert!(!feeder.is_finished(), "the session took every UPDATE");
    reading.abort();
    feeder.abort();
    keepalives.abort();
}

/// Where the slow-reader boundary is (ADR-067). The session closes a peer
/// that has not acknowledged a whole message for `SendHoldTime`. A peer that
/// reads `r` bytes a second completes a message of `L` bytes about every
/// `L / r` seconds, so with 4 KB UPDATEs and a 4 s `SendHoldTime` the
/// predicted boundary is about 1 KB/s. Prints, for each read rate in
/// `IRONBGP_SLOW_READ_RATES` (bytes per second, comma separated), whether
/// and when the session closed within ten `SendHoldTime`s.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement: prints the slow-reader boundary"]
async fn slow_reader_boundary() {
    let rates: Vec<usize> = std::env::var("IRONBGP_SLOW_READ_RATES")
        .unwrap_or_else(|_| "8192,4096,2048,1536,1024,768,512,256".into())
        .split(',')
        .map(|r| r.trim().parse().unwrap())
        .collect();
    let runs = rates.iter().map(|&rate| async move {
        let Established {
            mut handle,
            reader,
            keepalives,
            updates,
        } = establish(listener(1)).await;
        let started = Instant::now();
        let (read, reading) = read_slowly(reader, rate);
        let feeder = keep_busy(updates);
        let outcome = ended_within(&mut handle, 10 * SEND_HOLD).await;
        let read = read.load(Ordering::Relaxed);
        reading.abort();
        feeder.abort();
        keepalives.abort();
        let seconds = started.elapsed().as_secs_f64();
        #[allow(clippy::cast_precision_loss)]
        let measured = read as f64 / seconds;
        match outcome {
            Some((event, at)) => format!(
                "{rate:>6} B/s: closed after {:.1} s ({event:?}), read {read} B ({measured:.0} B/s)",
                (at - started).as_secs_f64(),
            ),
            None => format!("{rate:>6} B/s: up for {seconds:.1} s, read {read} B ({measured:.0} B/s)"),
        }
    });
    for line in futures::future::join_all(runs).await {
        eprintln!("{line}");
    }
}
