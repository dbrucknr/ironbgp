//! A NOTIFICATION the session sends as it closes reaches the peer, even when
//! the peer sent data the session no longer reads (#253).
//!
//! RFC 4271 §8.2.2, Established state, Event 2 (ManualStop): "the local
//! system: - sends the NOTIFICATION message with a Cease, ... - drops the TCP
//! connection". §6.5, for the Hold Timer, and §6 for every other error
//! close: "a NOTIFICATION message, with the indicated Error Code, Error
//! Subcode, and Data fields, is sent, and the BGP connection is closed".
//! RFC 9687 §4.3 excuses the NOTIFICATION only for `SendHoldTimer_Expires`.
//!
//! The NOTIFICATION waits in TCP behind UPDATEs the peer has not read yet.
//! RFC 1122 §4.2.2.13: a host that closes "while received data is still
//! pending in TCP, or if new data is received after CLOSE is called, ...
//! SHOULD send a RST to show that data was lost", and Linux does, discarding
//! everything it had not yet sent: the NOTIFICATION. So the session must not
//! close a connection with the peer's data unread while its own is still
//! going out.
//!
//! The oracle is the peer: it reads everything the connection delivers and
//! must find the Cease, then the end of the stream, not a reset.

use std::net::Ipv4Addr;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::net::TcpSocket;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::codec::{FramedRead, FramedWrite};

use pathvector_session::framing::BgpCodec;
use pathvector_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, OpenMessage, PathAttribute,
    UpdateMessage,
};
use pathvector_session::transport::{
    DEFAULT_CONNECT_RETRY_TIME, SessionConfig, SessionEvent, SessionHandle, spawn,
};
use pathvector_types::{AsPath, Asn, Nlri, Origin};

/// How long any one step may take. Only a bound on a hang: nothing waits
/// for it to pass.
const STEP: Duration = Duration::from_secs(20);

/// The peer's receive buffer: small, so that a few UPDATEs fill its window
/// and the rest of what the session writes stays unsent on its side.
const PEER_RECEIVE_BUFFER: u32 = 4 * 1024;

fn local_config(peer_addr: std::net::SocketAddr) -> SessionConfig {
    SessionConfig {
        ttl: pathvector_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: pathvector_session::transport::CloseDrains::default(),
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

/// An UPDATE of about 3.6 KB: 900 /24s.
fn big_update(n: u32) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65001)])),
            PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
        ],
        announced: (0..900)
            .map(|i| {
                let k = (n * 900 + i) % 65_536;
                let [_, _, a, b] = k.to_be_bytes();
                Nlri::new(Ipv4Addr::new(10, a, b, 0), 24).unwrap()
            })
            .collect(),
    }
}

/// What the peer read after the session closed.
#[derive(Debug)]
struct Read {
    /// Bytes of UPDATEs before the first NOTIFICATION, or before the end.
    update_bytes: usize,
    notification: Option<NotificationError>,
    /// How the stream ended: `None` for a clean end, else the error.
    end: Option<String>,
}

/// Runs the scenario. With `peer_speaks_after_close`, the peer sends a
/// KEEPALIVE once the session has closed, which the session never reads.
async fn close_behind_unread_updates(peer_speaks_after_close: bool) -> Read {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(PEER_RECEIVE_BUFFER).unwrap();
    socket.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let listener = socket.listen(1).unwrap();
    let mut handle = spawn(local_config(listener.local_addr().unwrap()));
    handle.start().await;

    let (stream, _) = tokio::time::timeout(STEP, listener.accept())
        .await
        .expect("the session never dialled")
        .unwrap();
    let (r, w) = stream.into_split();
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
    let updates = loop {
        if let SessionEvent::Established(info) = tokio::time::timeout(STEP, handle.next_event())
            .await
            .expect("no Established")
            .expect("the session ended")
        {
            break info.updates.expect("an UPDATE queue");
        }
    };

    // The peer reads nothing while the session queues UPDATEs, until the
    // session takes no more: its writer is waiting on a full connection.
    // Each round gives the session a turn to take what is queued.
    let mut n = 0;
    let mut idle_rounds = 0;
    while idle_rounds < 5 {
        let mut queued = false;
        loop {
            match updates.0.try_send(big_update(n)) {
                Ok(()) => {
                    n += 1;
                    queued = true;
                }
                Err(TrySendError::Full(_)) => break,
                Err(TrySendError::Closed(_)) => panic!("the session ended"),
            }
        }
        idle_rounds = if queued { 0 } else { idle_rounds + 1 };
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // RFC 4271 §8.2.2 Event 2: a Cease, then the connection is dropped.
    handle.stop().await;
    while !matches!(
        tokio::time::timeout(STEP, handle.next_event())
            .await
            .expect("no Terminated")
            .expect("the session ended"),
        SessionEvent::Terminated(_)
    ) {}
    // The session no longer reads this connection.
    if peer_speaks_after_close {
        writer.send(BgpMessage::Keepalive).await.unwrap();
    }

    let mut read = Read {
        update_bytes: 0,
        notification: None,
        end: None,
    };
    loop {
        match tokio::time::timeout(STEP, reader.next())
            .await
            .expect("the connection neither delivered nor ended")
        {
            Some(Ok(BgpMessage::Update(u))) if read.notification.is_none() => {
                read.update_bytes += 4 * u.announced.len();
            }
            Some(Ok(BgpMessage::Notification(n))) if read.notification.is_none() => {
                read.notification = Some(n.error);
            }
            Some(Ok(other)) => panic!("unexpected {other:?} after {read:?}"),
            Some(Err(e)) => {
                read.end = Some(e.to_string());
                break;
            }
            None => break,
        }
    }
    read
}

fn assert_cease_delivered(read: &Read) {
    // Precondition: the Cease went out behind more than the peer's window
    // holds, so it was still unsent when the session closed.
    assert!(
        read.update_bytes > 4 * PEER_RECEIVE_BUFFER as usize,
        "precondition: the session wrote only {} bytes of UPDATEs",
        read.update_bytes
    );
    assert_eq!(
        read.notification,
        Some(NotificationError::Cease(CeaseError::AdministrativeShutdown)),
        "no Cease reached the peer: {read:?}"
    );
    assert_eq!(read.end, None, "the connection did not end cleanly");
}

/// RFC 4271 §8.2.2 Event 2 and RFC 1122 §4.2.2.13: the peer's KEEPALIVE,
/// sent after the close and never read, must not cost it the Cease.
#[tokio::test]
async fn a_cease_queued_behind_updates_survives_data_the_peer_sends_after_the_close() {
    let read = close_behind_unread_updates(true).await;
    assert_cease_delivered(&read);
}

/// The control: the same close, with nothing from the peer left unread.
#[tokio::test]
async fn a_cease_queued_behind_updates_reaches_a_peer_that_says_nothing_more() {
    let read = close_behind_unread_updates(false).await;
    assert_cease_delivered(&read);
}
