//! What a station is told, and when its connection ends, over a pipe that
//! holds as little as a test wants. Messages are read back with
//! `ironbgp_bmp`'s decoder, which is tested against other implementations'
//! output; the encoder has octet-level tests of its own.

use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use ironbgp_bmp::message::{BmpMessage, PeerDownReason, TerminationReason as Farewell};
use ironbgp_session::{
    fsm::{ConnectionRecord, SessionInfo},
    message::{BgpMessage, CeaseError, NotificationError, NotificationMessage, OpenMessage},
    transport::TerminationReason,
};
use ironbgp_types::PeerType;
use tokio::{
    io::{AsyncReadExt, DuplexStream},
    net::{TcpListener, TcpStream},
    time::Instant,
};

use super::{station::*, *};
use crate::config::BmpStationConfig;
use std::net::SocketAddr;

const A: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
const B: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));

const TIMING: Timing = Timing {
    connect: Duration::from_secs(10),
    first_retry: Duration::from_secs(30),
    longest_retry: Duration::from_secs(720),
    stall: Duration::from_secs(300),
};

fn open(asn: u16, bgp_id: Ipv4Addr) -> OpenMessage {
    OpenMessage {
        version: 4,
        my_as: asn,
        hold_time: 90,
        bgp_id,
        capabilities: vec![],
    }
}

/// `peer`'s session, told apart from another by the peer's port.
pub(super) fn session(peer: IpAddr, remote_port: u16) -> SessionInfo {
    let id = Ipv4Addr::new(10, 0, 0, 2);
    SessionInfo {
        peer_as: 65002,
        peer_bgp_id: id,
        hold_time: 90,
        peer_capabilities: vec![],
        without_capabilities: false,
        peer_type: PeerType::External,
        local_addr: None,
        updates: None,
        connection: Some(ConnectionRecord {
            local: "192.0.2.254:179".parse().unwrap(),
            remote: SocketAddr::new(peer, remote_port),
            sent_open: BgpMessage::Open(open(65001, Ipv4Addr::new(10, 0, 0, 1)))
                .encode()
                .into(),
            received_open: BgpMessage::Open(open(65002, id)).encode().into(),
        }),
    }
}

fn cease(subcode: CeaseError) -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    }
}

/// What a message says, short enough to compare whole streams.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Said {
    Initiation,
    Up(IpAddr, u16),
    Down(IpAddr, u8),
    Termination,
}

fn read_back(message: &[u8]) -> Said {
    match BmpMessage::decode(message).expect("a readable message") {
        BmpMessage::Initiation(_) => Said::Initiation,
        BmpMessage::PeerUp(up) => Said::Up(up.peer.address().unwrap(), up.remote_port),
        // Common header, per-peer header, then the reason (RFC 7854 §4.9).
        BmpMessage::PeerDown { peer, .. } => Said::Down(peer.address().unwrap(), message[48]),
        BmpMessage::Termination(t) => {
            assert_eq!(t.reason(), Some(Farewell::AdministrativelyClosed));
            Said::Termination
        }
        other => panic!("unexpected {other:?}"),
    }
}

/// Everything queued for station `index`.
fn queued(stations: &Stations, index: usize) -> Vec<Said> {
    let mut said = vec![];
    while let Next::Send(message) = stations.next(index) {
        said.push(read_back(&message));
    }
    said
}

fn dump(stations: &Stations, index: usize) -> Vec<Said> {
    stations
        .subscribe(index)
        .iter()
        .map(|m| read_back(m))
        .collect()
}

// ── What is owed ─────────────────────────────────────────────────────────────

/// RFC 7854 §3.3: a Peer Up "for each of its monitored BGP peers that is in the
/// Established state", then "corresponding" messages for what changes.
#[test]
fn a_station_is_told_of_every_session_once_whenever_it_connects() {
    let stations = Stations::new(2);
    assert_eq!(dump(&stations, 0), []);
    stations.established(A, &session(A, 1));
    assert_eq!(dump(&stations, 1), [Said::Up(A, 1)]);
    stations.established(B, &session(B, 2));
    stations.terminated(A, &TerminationReason::Unclean);

    let later = [Said::Up(B, 2), Said::Down(A, 4)];
    assert_eq!(queued(&stations, 1), later);
    let all = [&[Said::Up(A, 1)][..], &later].concat();
    assert_eq!(queued(&stations, 0), all);
    // One that connects now is not told of a session that is over, nor twice of
    // one that was still waiting for the connection before.
    stations.terminated(B, &TerminationReason::Unclean);
    stations.established(B, &session(B, 2));
    assert_eq!(dump(&stations, 0), [Said::Up(B, 2)]);
    assert_eq!(queued(&stations, 0), []);
}

/// RFC 7854 §4.10: the Local Address is IPv4 or IPv6 "as determined by the V
/// flag" of the per-peer header, so both ends are written in one family. A peer
/// configured by its IPv4-mapped address is an IPv4 peer (RFC 4291 §2.5.5.2: such
/// an address is one "used to represent the addresses of IPv4 nodes").
#[test]
fn both_ends_of_a_connection_are_reported_in_one_family() {
    let stations = Stations::new(1);
    stations.subscribe(0);
    let mapped: IpAddr = "::ffff:192.0.2.1".parse().unwrap();
    let v6: IpAddr = "2001:db8::1".parse().unwrap();
    for (peer, ours, reported, local) in [
        (A, "192.0.2.254", A, "192.0.2.254"),
        // As a dual-stack socket names them.
        (A, "::ffff:192.0.2.254", A, "192.0.2.254"),
        (mapped, "::ffff:192.0.2.254", A, "192.0.2.254"),
        (mapped, "192.0.2.254", A, "192.0.2.254"),
        (v6, "2001:db8::254", v6, "2001:db8::254"),
    ] {
        let mut info = session(peer, 1);
        info.connection.as_mut().unwrap().local = SocketAddr::new(ours.parse().unwrap(), 179);
        stations.established(peer, &info);
        stations.terminated(peer, &TerminationReason::Unclean);
        let Next::Send(message) = stations.next(0) else {
            panic!("no Peer Up");
        };
        let Ok(BmpMessage::PeerUp(up)) = BmpMessage::decode(&message) else {
            panic!("not a Peer Up");
        };
        assert_eq!(up.peer.address(), Some(reported), "{peer} {ours}");
        assert_eq!(up.local_address, local.parse::<IpAddr>().unwrap());
        // The Peer Down is for the same peer.
        let Next::Send(message) = stations.next(0) else {
            panic!("no Peer Down");
        };
        assert_eq!(read_back(&message), Said::Down(reported, 4));
    }
}

/// A peer that was never reported up is not reported down: a connection that
/// failed before Established, or a session held down after a maximum-prefix
/// Cease, which the daemon does not take on.
#[test]
fn an_end_with_no_beginning_is_not_reported() {
    let stations = Stations::new(1);
    stations.subscribe(0);
    stations.terminated(A, &TerminationReason::Unclean);
    stations.lost(A);
    assert_eq!(queued(&stations, 0), []);
}

/// Two Peer Ups in a row for one peer would leave the station with the first
/// session's routes.
#[test]
fn a_session_that_replaces_another_is_reported_after_the_others_end() {
    let stations = Stations::new(1);
    stations.subscribe(0);
    stations.established(A, &session(A, 1));
    stations.established(A, &session(A, 2));
    assert_eq!(
        queued(&stations, 0),
        [Said::Up(A, 1), Said::Down(A, 2), Said::Up(A, 2)]
    );
}

/// Without a station the daemon keeps nothing.
#[test]
fn with_no_station_no_session_is_kept() {
    let stations = Stations::new(0);
    stations.established(A, &session(A, 1));
    assert!(stations.lock().up.is_empty());
}

/// RFC 7854 §4.9. The octets of each NOTIFICATION are written out: marker,
/// length, type 3, code, subcode.
#[test]
fn each_end_of_a_session_has_its_reason_and_its_data() {
    let notification = |code: u8, subcode: u8| {
        let mut m = vec![0xff; 16];
        m.extend([0, 21, 3, code, subcode]);
        m
    };
    let shutdown = cease(CeaseError::AdministrativeShutdown);
    let reset = cease(CeaseError::AdministrativeReset);
    let cases = [
        (TerminationReason::Unclean, vec![4]),
        (
            TerminationReason::Notification(reset.clone()),
            [vec![3], notification(6, 4)].concat(),
        ),
        (
            TerminationReason::NotificationSent(reset),
            [vec![1], notification(6, 4)].concat(),
        ),
        (
            TerminationReason::OperatorStop(Some(shutdown)),
            [vec![1], notification(6, 2)].concat(),
        ),
        // "The local system closed the session. No notification message was
        // sent", on ManualStop, Event 2 of RFC 4271 §8.1.2.
        (TerminationReason::OperatorStop(None), vec![2, 0, 2]),
        // RFC 9687 §3: "Send Hold Timer Expired", code 8.
        (
            TerminationReason::SendHoldTimerExpired,
            [vec![1], notification(8, 0)].concat(),
        ),
    ];
    let stations = Stations::new(1);
    stations.subscribe(0);
    for (reason, expected) in cases {
        stations.established(A, &session(A, 1));
        assert!(matches!(stations.next(0), Next::Send(_)));
        stations.terminated(A, &reason);
        let Next::Send(message) = stations.next(0) else {
            panic!("no Peer Down for {reason:?}");
        };
        assert_eq!(message[48..], expected, "{reason:?}");
    }
}

/// A NOTIFICATION may carry more data than a standard BGP message has room for:
/// received whole, and cut when sent (RFC 8654 §5).
#[test]
fn a_long_notification_stays_a_readable_message() {
    let long = NotificationMessage {
        error: NotificationError::Cease(CeaseError::AdministrativeReset),
        data: vec![7; 70_000],
    };
    let stations = Stations::new(1);
    stations.subscribe(0);
    for (reason, length) in [
        (TerminationReason::NotificationSent(long.clone()), 4096),
        (TerminationReason::Notification(long), 65_535),
    ] {
        stations.established(A, &session(A, 1));
        stations.next(0);
        stations.terminated(A, &reason);
        let Next::Send(message) = stations.next(0) else {
            panic!("no Peer Down");
        };
        let Ok(BmpMessage::PeerDown { reason, .. }) = BmpMessage::decode(&message) else {
            panic!("not a readable Peer Down");
        };
        let (PeerDownReason::LocalNotification(carried)
        | PeerDownReason::RemoteNotification(carried)) = reason
        else {
            panic!("{reason:?}");
        };
        assert_eq!(carried.raw.len(), length);
        assert!(carried.decoded.is_some());
    }
}

// ── The bound ────────────────────────────────────────────────────────────────

/// ADR-121, decision 8, over sessions that come and go for a station that takes
/// nothing: what waits never passes the bound, passing it is final for that
/// connection, another station is not touched, and the next connection gets
/// the state as it is.
#[test]
fn a_station_that_reads_nothing_costs_no_more_than_the_bound() {
    const BOUND: usize = 4096;
    let stations = Stations::with_bound(2, BOUND);
    stations.subscribe(0);
    stations.subscribe(1);
    let mut expected = vec![];
    let mut behind = false;
    for port in 1..=100 {
        stations.established(A, &session(A, port));
        assert!(stations.waiting(0) <= BOUND);
        stations.terminated(A, &TerminationReason::Unclean);
        assert!(stations.waiting(0) <= BOUND);
        assert!(stations.is_behind(0) || !behind, "it can't catch up again");
        behind = stations.is_behind(0);
        expected.extend([Said::Up(A, port), Said::Down(A, 4)]);
        let read = queued(&stations, 1);
        assert_eq!(read, expected[expected.len() - 2..]);
    }
    assert!(behind);
    assert_eq!(stations.next(0), Next::Behind);
    assert_eq!(stations.waiting(0), 0, "what was queued is freed");

    stations.established(B, &session(B, 7));
    stations.unsubscribe(0);
    assert_eq!(dump(&stations, 0), [Said::Up(B, 7)]);
    assert_eq!(queued(&stations, 0), []);
}

/// The bound is what may wait, so exactly that much may; and what was read no
/// longer waits, to the octet, or a long-lived connection would drift to the
/// bound or past it.
#[test]
fn what_waits_is_counted_exactly() {
    let up = Stations::new(1);
    up.established(A, &session(A, 1));
    let up = up.subscribe(0)[0].len() + PER_MESSAGE;
    // Common and per-peer header, and the reason.
    let down = 6 + 42 + 1 + PER_MESSAGE;

    for (bound, fits) in [(up + down, true), (up + down - 1, false)] {
        let stations = Stations::with_bound(1, bound);
        stations.subscribe(0);
        stations.established(A, &session(A, 1));
        assert_eq!(stations.waiting(0), up);
        stations.terminated(A, &TerminationReason::Unclean);
        assert_eq!(stations.is_behind(0), !fits);
        if fits {
            assert_eq!(stations.waiting(0), up + down);
            stations.next(0);
            assert_eq!(stations.waiting(0), down);
            stations.next(0);
            assert_eq!(stations.waiting(0), 0);
        }
    }
}

/// A station that is not connected is owed nothing but the state.
#[test]
fn nothing_is_queued_for_a_station_that_is_away() {
    let stations = Stations::new(1);
    stations.established(A, &session(A, 1));
    assert_eq!(stations.waiting(0), 0);
    stations.subscribe(0);
    stations.unsubscribe(0);
    stations.terminated(A, &TerminationReason::Unclean);
    assert_eq!(stations.waiting(0), 0);
    assert_eq!(stations.next(0), Next::Wait);
}

// ── The connection ───────────────────────────────────────────────────────────

fn config(address: SocketAddr) -> BmpStationConfig {
    BmpStationConfig {
        address: address.ip(),
        port: address.port(),
        system_name: Some("r1".to_owned()),
        views: vec![],
    }
}

/// For a station that is sent no routes.
fn nobody() -> loc_rib::Speaker {
    loc_rib::Speaker {
        state: std::sync::Weak::new(),
        local_as: 65001,
        router_id: Ipv4Addr::new(10, 0, 0, 1),
    }
}

/// The station's end of a pipe that holds `capacity` octets, and the end of the
/// connection.
fn connect(
    stations: &Arc<Stations>,
    capacity: usize,
) -> (DuplexStream, tokio::task::JoinHandle<Option<Ended>>) {
    let (ours, theirs) = tokio::io::duplex(capacity);
    let station = Station::new(
        &config("192.0.2.9:1790".parse().unwrap()),
        0,
        stations,
        &nobody(),
        TIMING,
    );
    let running = stations.enter();
    let task = tokio::spawn(async move {
        let _running = running;
        station.serve(ours).await
    });
    (theirs, task)
}

/// How the connection ends, well after every limit that could end it.
async fn ends(task: tokio::task::JoinHandle<Option<Ended>>) -> Ended {
    tokio::time::timeout(TIMING.stall * 3, task)
        .await
        .expect("the connection ends")
        .unwrap()
        .expect("not because the daemon stopped")
}

async fn message(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Vec<u8> {
    let mut message = vec![0; 6];
    stream.read_exact(&mut message).await.expect("a message");
    let length = u32::from_be_bytes(message[1..5].try_into().unwrap());
    message.resize(usize::try_from(length).unwrap(), 0);
    stream.read_exact(&mut message[6..]).await.unwrap();
    message
}

async fn said(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Said {
    read_back(&message(stream).await)
}

#[tokio::test(start_paused = true)]
async fn the_stream_starts_with_the_initiation_and_the_sessions_then_follows() {
    let stations = Arc::new(Stations::new(1));
    stations.established(B, &session(B, 2));
    stations.established(A, &session(A, 1));
    let (mut stream, _task) = connect(&stations, 64 * 1024);

    let first = BmpMessage::decode(&message(&mut stream).await).unwrap();
    let BmpMessage::Initiation(initiation) = first else {
        panic!("RFC 7854 section 4.3: Initiation first, got {first:?}");
    };
    assert_eq!(initiation.sys_name().as_deref(), Some("r1"));
    let description = initiation.sys_descr().unwrap();
    assert!(description.starts_with("ironbgpd "), "{description}");

    assert_eq!(said(&mut stream).await, Said::Up(A, 1));
    assert_eq!(said(&mut stream).await, Said::Up(B, 2));
    stations.terminated(A, &TerminationReason::Unclean);
    assert_eq!(said(&mut stream).await, Said::Down(A, 4));
    stations.established(A, &session(A, 3));
    assert_eq!(said(&mut stream).await, Said::Up(A, 3));
}

/// Slow is not stalled: one octet a minute keeps the connection.
#[tokio::test(start_paused = true)]
async fn a_station_is_given_up_when_it_takes_nothing_and_not_for_being_slow() {
    let stations = Arc::new(Stations::new(1));
    stations.established(A, &session(A, 1));
    let (mut stream, task) = connect(&stations, 1);
    let start = Instant::now();
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_secs(60)).await;
        stream.read_u8().await.unwrap();
    }
    assert!(!task.is_finished());
    let last_read = Instant::now();
    assert!(last_read - start > TIMING.stall * 2);
    let ended = ends(task).await;
    assert!(matches!(ended, Ended::Stalled), "{ended:?}");
    assert_eq!(last_read.elapsed(), TIMING.stall);
}

/// The writer is waiting for a station that reads nothing, so it can't be the
/// one to notice. Nor is it left to the stall limit, 5 minutes later.
#[tokio::test(start_paused = true)]
async fn a_station_that_falls_behind_is_dropped_at_once_though_a_write_is_blocked() {
    let stations = Arc::new(Stations::with_bound(1, 1024));
    let (_stream, task) = connect(&stations, 1);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let start = Instant::now();
    for port in 1..=100 {
        stations.established(A, &session(A, port));
    }
    let ended = ends(task).await;
    assert!(matches!(ended, Ended::Behind), "{ended:?}");
    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// The wake-up left over from a connection that fell behind must not end the
/// next one.
#[tokio::test(start_paused = true)]
async fn the_next_connection_starts_afresh() {
    let stations = Arc::new(Stations::with_bound(1, 1024));
    stations.subscribe(0);
    for port in 1..=100 {
        stations.established(A, &session(A, port));
    }
    assert!(stations.is_behind(0));
    stations.unsubscribe(0);

    let (mut stream, task) = connect(&stations, 64 * 1024);
    assert_eq!(said(&mut stream).await, Said::Initiation);
    assert_eq!(said(&mut stream).await, Said::Up(A, 100));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!task.is_finished());
}

#[tokio::test(start_paused = true)]
async fn a_station_that_closes_the_connection_is_noticed_while_nothing_is_sent() {
    let stations = Arc::new(Stations::new(1));
    let (mut stream, task) = connect(&stations, 64 * 1024);
    assert_eq!(said(&mut stream).await, Said::Initiation);
    // RFC 7854 §3.2: what it sends is discarded.
    tokio::io::AsyncWriteExt::write_all(&mut stream, &[0; 5000])
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!task.is_finished());
    drop(stream);
    let ended = ends(task).await;
    assert!(matches!(ended, Ended::ClosedByStation), "{ended:?}");
}

/// RFC 7854 §4.5, with the stop coming in the middle of a message: that one is
/// finished, so that the Termination can be read, and nothing follows it.
#[tokio::test(start_paused = true)]
async fn a_stop_ends_the_stream_with_a_termination_between_messages() {
    let stations = Arc::new(Stations::new(1));
    stations.established(A, &session(A, 1));
    let (mut stream, task) = connect(&stations, 10);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let stop = tokio::spawn({
        let stations = Arc::clone(&stations);
        async move { stations.stop(Duration::from_secs(5)).await }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(said(&mut stream).await, Said::Initiation);
    assert_eq!(said(&mut stream).await, Said::Termination);
    let mut rest = vec![];
    stream.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "{rest:?}");
    assert!(task.await.unwrap().is_none());
    stop.await.unwrap();
}

/// A station that takes nothing costs a stop the time allowed, and no more.
#[tokio::test(start_paused = true)]
async fn a_stop_does_not_wait_for_a_station_that_reads_nothing() {
    let stations = Arc::new(Stations::new(1));
    let (_stream, task) = connect(&stations, 1);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let start = Instant::now();
    stations.stop(Duration::from_secs(1)).await;
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    assert!(!task.is_finished());
}

#[tokio::test(start_paused = true)]
async fn a_stop_with_no_station_takes_no_time() {
    let start = Instant::now();
    Stations::new(0).stop(Duration::from_secs(1)).await;
    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// RFC 7854 §3.2: 30 s at first, 720 s at most. A connection that came up and
/// was dropped at once is a failure like any other; one that lasted is not.
#[test]
fn the_wait_doubles_to_its_limit_and_starts_over_after_a_connection_that_lasted() {
    let mut backoff = Backoff::new(TIMING);
    let waits: Vec<u64> = [0, 0, 1, 0, 0, 0, 719]
        .map(|up| backoff.after(Duration::from_secs(up)).as_secs())
        .to_vec();
    assert_eq!(waits, [30, 60, 120, 240, 480, 720, 720]);
    assert_eq!(backoff.after(Duration::from_secs(720)).as_secs(), 30);
    assert_eq!(backoff.after(Duration::ZERO).as_secs(), 60);
}

async fn accept(listener: &TcpListener) -> TcpStream {
    tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .expect("the daemon dials")
        .unwrap()
        .0
}

/// The whole task, over TCP: each connection starts from the Initiation and the
/// state as it then is.
#[tokio::test]
async fn a_station_that_comes_back_is_told_everything_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stations = Arc::new(Stations::new(1));
    let timing = Timing {
        first_retry: Duration::from_millis(20),
        ..TIMING
    };
    let task = tokio::spawn(run_with(
        &config(listener.local_addr().unwrap()),
        0,
        &stations,
        &nobody(),
        timing,
    ));
    stations.established(A, &session(A, 1));
    let mut stream = accept(&listener).await;
    assert_eq!(said(&mut stream).await, Said::Initiation);
    assert_eq!(said(&mut stream).await, Said::Up(A, 1));
    drop(stream);

    let mut stream = accept(&listener).await;
    assert_eq!(said(&mut stream).await, Said::Initiation);
    assert_eq!(said(&mut stream).await, Said::Up(A, 1));

    stations.stop(Duration::from_secs(10)).await;
    assert_eq!(said(&mut stream).await, Said::Termination);
    task.await.unwrap();
}

/// Between connections nothing is queued, however long the wait.
#[tokio::test]
async fn nothing_is_kept_for_a_station_while_it_is_away() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stations = Arc::new(Stations::new(1));
    let config = config(listener.local_addr().unwrap());
    let _task = tokio::spawn(run_with(&config, 0, &stations, &nobody(), TIMING));
    let mut stream = accept(&listener).await;
    assert_eq!(said(&mut stream).await, Said::Initiation);
    drop(stream);
    let gone = async {
        while stations.lock().queues[0].is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), gone)
        .await
        .expect("its queue is given up");
}

// ── Connections that fail ────────────────────────────────────────────────────

/// A transport injected by a test keeps no record of its connection, so there
/// is nothing to put in a Peer Up, and then no Peer Down either.
#[test]
fn a_session_with_no_record_of_its_connection_is_not_reported() {
    let stations = Stations::new(1);
    stations.subscribe(0);
    let mut info = session(A, 1);
    info.connection = None;
    stations.established(A, &info);
    stations.terminated(A, &TerminationReason::Unclean);
    assert_eq!(queued(&stations, 0), []);
}

/// A station whose host resets the connection, over TCP: a failure, told apart
/// from a station that closes it.
#[tokio::test]
async fn a_reset_connection_ends_as_failed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stations = Arc::new(Stations::new(1));
    let station = Station::new(&config(address), 0, &stations, &nobody(), TIMING);
    let ours = TcpStream::connect(address).await.unwrap();
    let task = tokio::spawn(async move { station.serve(ours).await });
    let mut theirs = accept(&listener).await;
    assert_eq!(said(&mut theirs).await, Said::Initiation);
    socket2::SockRef::from(&theirs)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(theirs);
    let ended = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the reset is noticed")
        .unwrap();
    let Some(Ended::Failed(error)) = ended else {
        panic!("{ended:?}");
    };
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
}

/// Every write has this result.
struct Writes(Result<usize, std::io::ErrorKind>);

impl tokio::io::AsyncWrite for Writes {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Ready(self.0.map_err(Into::into))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// Neither kind of failed write is taken for progress, which would leave the
/// task writing the same octets for ever.
#[tokio::test(start_paused = true)]
async fn a_write_that_fails_or_takes_nothing_ends_the_connection() {
    use std::io::ErrorKind::{BrokenPipe, WriteZero};
    for (result, expected) in [(Err(BrokenPipe), BrokenPipe), (Ok(0), WriteZero)] {
        let stations = Arc::new(Stations::new(1));
        let address = "192.0.2.9:1790".parse().unwrap();
        let station = Station::new(&config(address), 0, &stations, &nobody(), TIMING);
        let ended = tokio::time::timeout(TIMING.stall, station.send(Writes(result)))
            .await
            .expect("the connection ends");
        let Some(Ended::Failed(error)) = ended else {
            panic!("{ended:?}");
        };
        assert_eq!(error.kind(), expected);
    }
}

/// The queue can overflow after the watch for it was polled and before the
/// writer asks for the next message: the writer then stops by itself.
#[tokio::test(start_paused = true)]
async fn the_writer_stops_when_it_finds_the_queue_given_up() {
    let stations = Arc::new(Stations::with_bound(1, 1024));
    let (ours, mut theirs) = tokio::io::duplex(1);
    let address = "192.0.2.9:1790".parse().unwrap();
    let station = Station::new(&config(address), 0, &stations, &nobody(), TIMING);
    // The writer alone, without the watch.
    let task = tokio::spawn(async move { station.send(ours).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    for port in 1..=100 {
        stations.established(A, &session(A, port));
    }
    assert_eq!(said(&mut theirs).await, Said::Initiation);
    let ended = ends(task).await;
    assert!(matches!(ended, Ended::Behind), "{ended:?}");
}

/// A station that takes nothing while the daemon says goodbye: the stop does
/// not wait for it, and it is not reported as told.
#[tokio::test(start_paused = true)]
async fn a_termination_that_can_not_be_written_is_not_a_clean_end() {
    let stations = Arc::new(Stations::new(1));
    let (mut stream, task) = connect(&stations, 1);
    assert_eq!(said(&mut stream).await, Said::Initiation);
    stations.stop(Duration::from_secs(1)).await;
    let ended = ends(task).await;
    assert!(matches!(ended, Ended::Stalled), "{ended:?}");
}

/// The labels are the metric's, as documented in the README, and a dashboard's
/// queries depend on them. The text is what the operator reads in the log.
#[test]
fn each_end_has_its_label_and_says_what_happened() {
    let refused = || std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
    let ends = [
        (Ended::ConnectFailed(refused()), "connect_failed", "refused"),
        (Ended::ClosedByStation, "closed_by_station", "closed"),
        (Ended::Failed(refused()), "failed", "refused"),
        (Ended::Stalled, "stalled", "stopped reading"),
        (Ended::Behind, "behind", "too slowly"),
    ];
    assert_eq!(ends.each_ref().map(|(end, ..)| end.label()), Ended::LABELS);
    for (end, label, says) in ends {
        assert_eq!(end.label(), label);
        assert!(end.to_string().contains(says), "{end}");
    }
}
