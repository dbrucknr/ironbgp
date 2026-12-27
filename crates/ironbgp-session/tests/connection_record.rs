//! What an Established session says of its connection and of its end, for a BMP
//! station (RFC 7854 §4.9, §4.10).
//!
//! The peer here is a plain socket: its OPEN is written by hand and ours is
//! read as octets, so what is expected never passes through the codec.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use ironbgp_session::fsm::ConnectionRecord;
use ironbgp_session::message::{Capability, CeaseError, NotificationError, NotificationMessage};
use ironbgp_session::transport::{
    SessionCommand, SessionConfig, SessionEvent, SessionHandle, SpawnedSessionHandle,
    TerminationReason, spawn,
};

const TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE: [u8; 19] = {
    let mut m = [0xff; 19];
    m[16] = 0;
    m[17] = 19;
    m[18] = 4;
    m
};

/// AS 65002's OPEN with `hold_time`, its capabilities laid out as this
/// implementation never would: one Optional Parameter each (RFC 5492 §4 allows
/// it), an unassigned capability first, and the AS number last. Encoding what
/// is decoded from it does not give these octets back.
fn peer_open(hold_time: u8) -> Vec<u8> {
    let parameters = [
        &[2, 5, 0xfa, 3, 1, 2, 3][..],    // capability 250, three octets
        &[2, 6, 1, 4, 0, 1, 0, 1],        // Multiprotocol, IPv4 unicast
        &[2, 6, 65, 4, 0, 0, 0xfd, 0xea], // Four-octet AS 65002
    ]
    .concat();
    let length = 29 + parameters.len();
    let mut open = vec![0xff; 16];
    open.extend([
        0,
        u8::try_from(length).unwrap(),
        1,
        4,
        0xfd,
        0xea,
        0,
        hold_time,
    ]);
    open.extend([10, 0, 0, 2, u8::try_from(parameters.len()).unwrap()]);
    open.extend(parameters);
    open
}

fn config(peer_addr: SocketAddr) -> SessionConfig {
    SessionConfig {
        ttl: ironbgp_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: ironbgp_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: vec![Capability::FourByteAsn(65001)],
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        peer_addr,
        tcp_md5: None,
        idle_hold: ironbgp_session::transport::IdleHoldPolicy::default(),
        connect_retry_time: Duration::from_secs(120),
        send_hold_time: ironbgp_session::fsm::SendHoldTime::default(),
    }
}

/// The next whole message on `stream`, as octets.
async fn message(stream: &mut TcpStream) -> Vec<u8> {
    let read = async {
        let mut message = vec![0; 19];
        stream.read_exact(&mut message).await.unwrap();
        let length = usize::from(u16::from_be_bytes([message[16], message[17]]));
        message.resize(length, 0);
        stream.read_exact(&mut message[19..]).await.unwrap();
        message
    };
    tokio::time::timeout(TIMEOUT, read)
        .await
        .expect("a message")
}

/// Brings the session up over `stream`, on which our OPEN is still unread.
/// Returns that OPEN and the record.
async fn establish(
    handle: &mut SpawnedSessionHandle,
    stream: &mut TcpStream,
    open: &[u8],
) -> (Vec<u8>, ConnectionRecord) {
    let ours = message(stream).await;
    stream.write_all(open).await.unwrap();
    assert_eq!(message(stream).await, KEEPALIVE);
    stream.write_all(&KEEPALIVE).await.unwrap();
    let event = tokio::time::timeout(TIMEOUT, handle.next_event()).await;
    let Ok(Some(SessionEvent::Established(info))) = event else {
        panic!("expected Established, got {event:?}");
    };
    (ours, info.connection.expect("a TCP session has a record"))
}

fn expected(stream: &TcpStream, ours: Vec<u8>, theirs: Vec<u8>) -> ConnectionRecord {
    ConnectionRecord {
        local: stream.peer_addr().unwrap(),
        remote: stream.local_addr().unwrap(),
        sent_open: ours.into(),
        received_open: theirs.into(),
    }
}

/// A connection the session dialled.
#[tokio::test]
async fn a_dialled_session_reports_its_connection_and_both_opens_as_sent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut handle = spawn(config(listener.local_addr().unwrap()));
    handle.start().await;
    let (mut stream, _) = listener.accept().await.unwrap();
    let (ours, record) = establish(&mut handle, &mut stream, &peer_open(90)).await;
    assert_eq!(record, expected(&stream, ours, peer_open(90)));
}

/// The peer's OPEN comes on a second connection, which it opened, while the
/// first is silent (RFC 4271 §6.8): the record is the second's in every field.
/// The silent one then sends another OPEN, too late to change it.
#[tokio::test]
async fn after_a_collision_the_record_is_that_of_the_connection_kept() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut handle = spawn(config(listener.local_addr().unwrap()));
    handle.start().await;
    let (mut first, _) = listener.accept().await.unwrap();
    message(&mut first).await;

    let inbound = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (second, accepted) = tokio::join!(
        TcpStream::connect(inbound.local_addr().unwrap()),
        inbound.accept()
    );
    let mut second = second.unwrap();
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(accepted.unwrap().0))
        .await
        .unwrap();
    let (ours, record) = establish(&mut handle, &mut second, &peer_open(77)).await;
    assert_ne!(first.peer_addr().unwrap(), second.peer_addr().unwrap());
    assert_eq!(record, expected(&second, ours, peer_open(77)));
}

/// RFC 7854 §4.9, reason 1: the NOTIFICATION "that would have been sent to the
/// peer". For a stop the daemon orders, that is the one it gave.
#[tokio::test]
async fn an_ordered_stop_reports_the_notification_the_peer_read() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut handle = spawn(config(listener.local_addr().unwrap()));
    handle.start().await;
    let (mut stream, _) = listener.accept().await.unwrap();
    establish(&mut handle, &mut stream, &peer_open(90)).await;
    let cease = NotificationMessage {
        error: NotificationError::Cease(CeaseError::PeerDeconfigured),
        data: b"\x04gone".to_vec(),
    };
    handle
        .stop_sender()
        .send(SessionCommand::Notification(cease.clone()))
        .await
        .unwrap();
    assert_eq!(message(&mut stream).await[18..], *b"\x03\x06\x03\x04gone");
    let event = tokio::time::timeout(TIMEOUT, handle.next_event()).await;
    let Ok(Some(SessionEvent::Terminated(reason))) = event else {
        panic!("expected Terminated, got {event:?}");
    };
    assert_eq!(reason, TerminationReason::OperatorStop(Some(cease)));
}
