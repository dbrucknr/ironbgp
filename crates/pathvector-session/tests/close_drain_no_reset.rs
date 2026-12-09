//! What the kernel does with a retired session's connection: no reset while
//! the drain reads it, a reset for data that arrives after a drain gave up
//! (ADR-058, ADR-075). Real loopback TCP; Linux only, where the peer's
//! unacknowledged byte count can be read (`pathvector_sys`).
//!
//! RFC 9293 §3.6.1 lets a peer keep sending on a half-closed connection, and a
//! host that "issues a CLOSE call while received data is still pending in the
//! TCP connection, or if new data is received after CLOSE is called, ... SHOULD
//! send a RST to show that data was lost (SHLD-3)". Linux does both: `tcp_close`
//! resets a socket closed with unread data (`TCPAbortOnClose`), and data
//! arriving at a socket the application has closed is answered with a reset
//! (`TCPAbortOnData`; for an orphan in FIN-WAIT-2, `tcp_timewait_state_process`).
//! A reset makes the peer's TCP flush its queues (RFC 9293 §3.10.7.4: "All
//! segment queues should be flushed"), so a Cease it had not yet read is lost,
//! and a Graceful Restart peer keeps our routes as stale (RFC 4724 §4.2).
//!
//! The oracle is the peer's own socket. It sends a KEEPALIVE and watches what
//! comes back: the KEEPALIVE acknowledged (its unacknowledged byte count falls
//! to 0) means the connection took it; a reset leaves the count where it was
//! (Linux does not acknowledge data it answers with a reset) and sets the
//! socket's error (`SO_ERROR`: `EPIPE` in CLOSE-WAIT, `ECONNRESET` otherwise,
//! `tcp_reset`). The second test is the oracle's control: the same peer, after
//! a drain that gave up, sees the reset.

#![cfg(target_os = "linux")]

use std::net::Ipv4Addr;
use std::os::fd::AsFd;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::time::Instant;
use tokio_util::codec::{FramedRead, FramedWrite};

use pathvector_session::framing::BgpCodec;
use pathvector_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
};
use pathvector_session::transport::{
    CloseDrains, DEFAULT_CONNECT_RETRY_TIME, NotificationDelivery, SessionCommand, SessionConfig,
    SessionEvent, SessionHandle, SpawnedSessionHandle, spawn,
};

/// How long any one step may take. Only a bound on a hang: nothing waits
/// for it to pass.
const STEP: Duration = Duration::from_secs(20);

fn local_config(peer_addr: std::net::SocketAddr, close_drains: CloseDrains) -> SessionConfig {
    SessionConfig {
        ttl: pathvector_session::transport::ttl::SessionTtl::OsDefault,
        close_drains,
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
        idle_hold: pathvector_session::transport::IdleHoldPolicy::default(),
        connect_retry_time: DEFAULT_CONNECT_RETRY_TIME,
        send_hold_time: pathvector_session::fsm::SendHoldTime::default(),
    }
}

type Reader = FramedRead<tokio::net::tcp::OwnedReadHalf, BgpCodec>;
type Writer = FramedWrite<OwnedWriteHalf, BgpCodec>;

/// An Established session over loopback, and the peer's two halves.
async fn established(drains: &CloseDrains) -> (SpawnedSessionHandle, Reader, Writer) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let mut handle = spawn(local_config(listener.local_addr().unwrap(), drains.clone()));
    handle.start().await;
    let (stream, _) = tokio::time::timeout(STEP, listener.accept())
        .await
        .expect("the session never dialled")
        .unwrap();
    let (r, w) = TcpStream::into_split(stream);
    let mut reader = FramedRead::new(r, BgpCodec::new());
    let mut writer = FramedWrite::new(w, BgpCodec::new());
    let open = reader.next().await.unwrap().unwrap();
    assert!(matches!(open, BgpMessage::Open(_)), "{open:?}");
    writer
        .send(BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: 65002,
            hold_time: 90,
            bgp_id: Ipv4Addr::new(10, 0, 0, 2),
            capabilities: vec![Capability::FourByteAsn(65002)],
        }))
        .await
        .unwrap();
    let ack = reader.next().await.unwrap().unwrap();
    assert!(matches!(ack, BgpMessage::Keepalive), "{ack:?}");
    writer.send(BgpMessage::Keepalive).await.unwrap();
    while !matches!(
        tokio::time::timeout(STEP, handle.next_event())
            .await
            .expect("no Established")
            .expect("the session ended"),
        SessionEvent::Established(_)
    ) {}
    (handle, reader, writer)
}

/// Remove the session as `RemovePeer` does, and wait for `Retired`.
async fn retire(handle: &mut SpawnedSessionHandle) {
    let commands = handle.stop_sender();
    commands
        .send(SessionCommand::HardStop(NotificationMessage {
            error: NotificationError::Cease(CeaseError::PeerDeconfigured),
            data: vec![],
        }))
        .await
        .unwrap();
    commands.send(SessionCommand::Retire).await.unwrap();
    loop {
        match tokio::time::timeout(STEP, handle.next_event())
            .await
            .expect("no Retired")
        {
            Some(SessionEvent::Retired(delivery)) => {
                assert_eq!(delivery, NotificationDelivery::Written);
                return;
            }
            Some(_) => {}
            None => panic!("the session ended without Retired"),
        }
    }
}

/// The peer reads the Cease, then the end of our side.
async fn read_cease_and_end(reader: &mut Reader) {
    let cease = tokio::time::timeout(STEP, reader.next())
        .await
        .expect("no Cease")
        .expect("the connection ended before the Cease")
        .expect("decode error");
    assert!(
        matches!(
            cease,
            BgpMessage::Notification(NotificationMessage {
                error: NotificationError::Cease(CeaseError::PeerDeconfigured),
                ..
            })
        ),
        "{cease:?}"
    );
    let end = tokio::time::timeout(STEP, reader.next())
        .await
        .expect("our side did not end");
    assert!(end.is_none(), "expected the end of our side, got {end:?}");
}

/// What became of the KEEPALIVE the peer sends now.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    /// Acknowledged, and the socket has no error.
    Taken,
    /// The socket has this error, and the KEEPALIVE is still unacknowledged.
    Reset(std::io::ErrorKind),
}

/// Sends a KEEPALIVE and waits until it is acknowledged or the socket has an
/// error: the peer's view of whether the daemon's side reset the connection.
async fn speak(writer: &mut Writer) -> Answer {
    writer.send(BgpMessage::Keepalive).await.unwrap();
    let stream: &TcpStream = writer.get_ref().as_ref();
    let deadline = Instant::now() + STEP;
    loop {
        if let Some(error) = stream.take_error().unwrap() {
            return Answer::Reset(error.kind());
        }
        if pathvector_sys::unacknowledged_bytes(stream.as_fd()).unwrap() == 0 {
            return Answer::Taken;
        }
        assert!(
            Instant::now() < deadline,
            "the KEEPALIVE was neither acknowledged nor reset"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The path the daemon controls. After `Retired` the peer reads the Cease
/// and our end of the stream, then speaks twice while the drain is reading,
/// then ends its side. Every KEEPALIVE is taken without a reset; the drain
/// ends because the peer ended (not by expiry), with nothing unread, so the
/// close sends no reset either: the peer's socket ends with no error and a
/// clean end of stream.
#[tokio::test]
async fn a_keepalive_during_the_drain_is_read_and_the_close_sends_no_reset() {
    let drains = CloseDrains::new();
    let (mut handle, mut reader, mut writer) = established(&drains).await;
    retire(&mut handle).await;
    read_cease_and_end(&mut reader).await;

    for _ in 0..2 {
        assert_eq!(speak(&mut writer).await, Answer::Taken);
    }
    assert_eq!(drains.in_progress(), 1, "the drain is still reading");

    writer.close().await.unwrap();
    tokio::time::timeout(STEP, drains.wait())
        .await
        .expect("the drain did not end when the peer ended its side");
    assert_eq!(drains.expired(), 0, "the drain ended by expiry");
    let stream: &TcpStream = writer.get_ref().as_ref();
    assert_eq!(stream.take_error().unwrap().map(|e| e.kind()), None);
    assert!(reader.next().await.is_none());
}

/// The oracle's control, and the path the daemon does not control: a drain
/// held to a deadline that has passed gives up and closes. Nothing was
/// unread then, so the close itself is not a reset, but the KEEPALIVE the
/// peer sends afterwards is answered with one, as RFC 9293 SHLD-3 says.
#[tokio::test]
async fn data_after_a_drain_gave_up_is_answered_with_a_reset() {
    let drains = CloseDrains::new();
    let (mut handle, mut reader, mut writer) = established(&drains).await;
    retire(&mut handle).await;
    read_cease_and_end(&mut reader).await;
    assert_eq!(
        drains.in_progress(),
        1,
        "precondition: the drain is reading"
    );

    drains.hold_until(Instant::now());
    tokio::time::timeout(STEP, drains.wait())
        .await
        .expect("a drain held to a past deadline did not give up");
    assert_eq!(drains.expired(), 1);

    let answer = speak(&mut writer).await;
    assert!(
        matches!(
            answer,
            Answer::Reset(std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset)
        ),
        "{answer:?}"
    );
}
