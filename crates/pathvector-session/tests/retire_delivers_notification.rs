//! A NOTIFICATION a retiring session sends reaches the peer, even when the
//! peer sends more after the session has reported `Retired` (ADR-058, #344).
//!
//! The retirement analogue of `close_delivers_notification.rs`. Retiring a
//! session (peer removal, daemon shutdown) writes the NOTIFICATION, ends the
//! sending direction, and reports `SessionEvent::Retired` without waiting for
//! the peer to end its own. The connection is not closed then.
//!
//! RFC 9293 §3.6.1: "a host is permitted to continue sending data in the open
//! direction on a half-closed connection", and a host that "issues a CLOSE
//! call while received data is still pending in the TCP connection, or if new
//! data is received after CLOSE is called, its TCP implementation SHOULD send
//! a RST to show that data was lost (SHLD-3)" (as RFC 1122 §4.2.2.13 had it).
//! Linux does, and discards what it had not yet sent: the NOTIFICATION, here
//! queued behind UPDATEs a slow peer has not read yet. That matters for
//! routes: a Graceful Restart helper that "detects termination of the TCP
//! session ... MUST retain the routes" as stale (RFC 4724 §4.2), where the
//! Cease or Hard Reset was meant to have them removed (RFC 4724 §4, RFC 8538
//! §3.2 and §4).
//!
//! The oracle is the peer: it reads everything the connection delivers and
//! must find the Cease, then the end of the stream, not a reset.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::net::TcpSocket;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::codec::{FramedRead, FramedWrite};

use pathvector_session::framing::BgpCodec;
use pathvector_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
    PathAttribute, UpdateMessage,
};
use pathvector_session::transport::{
    CloseDrains, DEFAULT_CONNECT_RETRY_TIME, NotificationDelivery, SessionCommand, SessionConfig,
    SessionEvent, SessionHandle, spawn,
};
use pathvector_types::{AsPath, Asn, Nlri, Origin};

/// How long any one step may take. Only a bound on a hang: nothing waits
/// for it to pass.
const STEP: Duration = Duration::from_secs(20);

/// The peer's receive buffer: small, so that a few UPDATEs fill its window
/// and the rest of what the session writes stays unsent on its side.
const PEER_RECEIVE_BUFFER: u32 = 4 * 1024;

/// How long the slow peer takes over each message it reads. At about 3.6 KB
/// an UPDATE, the 64 KiB the kernel may still hold when the session reports
/// `Retired` (`NOTSENT_LOWAT`) take it some 350 ms to read: the peer's
/// KEEPALIVE arrives while the NOTIFICATION is still unsent.
const READ_PACE: Duration = Duration::from_millis(20);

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

/// What the peer read after the session retired.
#[derive(Debug)]
struct Read {
    /// Bytes of UPDATEs before the first NOTIFICATION, or before the end.
    update_bytes: usize,
    notification: Option<NotificationError>,
    /// How the stream ended: `None` for a clean end, else the error.
    end: Option<String>,
    /// Whether the peer had read the NOTIFICATION when it spoke after
    /// `Retired` (`None`: it did not speak).
    notification_read_before_speaking: Option<bool>,
    delivery: NotificationDelivery,
}

/// Runs the scenario: the session is removed (`HardStop` with Cease / Peer
/// De-configured, then `Retire`, as `RemovePeer` does) while UPDATEs the slow
/// peer has not read fill the connection. With `peer_speaks_after_retired`,
/// the peer sends a KEEPALIVE once it has seen `Retired`.
#[allow(clippy::too_many_lines)] // one scenario: establish, fill, retire, read
async fn retire_behind_unread_updates(peer_speaks_after_retired: bool) -> Read {
    let drains = CloseDrains::new();
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(PEER_RECEIVE_BUFFER).unwrap();
    socket.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let listener = socket.listen(1).unwrap();
    let mut handle = spawn(local_config(listener.local_addr().unwrap(), drains.clone()));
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

    // Removal: the Cease, then retirement.
    let commands = handle.stop_sender();
    commands
        .send(SessionCommand::HardStop(NotificationMessage {
            error: NotificationError::Cease(CeaseError::PeerDeconfigured),
            data: vec![],
        }))
        .await
        .unwrap();
    commands.send(SessionCommand::Retire).await.unwrap();

    // The peer now reads, slowly, so that the session can write everything
    // but the kernel still holds some of it when the session retires.
    let notification_read = Arc::new(AtomicBool::new(false));
    let reading = {
        let notification_read = Arc::clone(&notification_read);
        tokio::spawn(async move {
            let mut read = (0_usize, None, None);
            loop {
                tokio::time::sleep(READ_PACE).await;
                match tokio::time::timeout(STEP, reader.next())
                    .await
                    .expect("the connection neither delivered nor ended")
                {
                    Some(Ok(BgpMessage::Update(u))) if read.1.is_none() => {
                        read.0 += 4 * u.announced.len();
                    }
                    Some(Ok(BgpMessage::Notification(n))) if read.1.is_none() => {
                        read.1 = Some(n.error);
                        notification_read.store(true, Ordering::SeqCst);
                    }
                    Some(Ok(other)) => panic!("unexpected {other:?} after {read:?}"),
                    Some(Err(e)) => {
                        read.2 = Some(e.to_string());
                        break;
                    }
                    None => break,
                }
            }
            read
        })
    };

    let delivery = loop {
        match tokio::time::timeout(STEP, handle.next_event())
            .await
            .expect("no Retired")
        {
            Some(SessionEvent::Retired(delivery)) => break delivery,
            Some(_) => {}
            None => panic!("the session ended without Retired"),
        }
    };
    // The session no longer reads this connection itself.
    let notification_read_before_speaking = if peer_speaks_after_retired {
        let read_already = notification_read.load(Ordering::SeqCst);
        writer.send(BgpMessage::Keepalive).await.unwrap();
        Some(read_already)
    } else {
        None
    };

    let (update_bytes, notification, end) = reading.await.unwrap();
    // The peer ends its side once it has read ours to the end, and the drain
    // then ends too: no drain is left behind.
    drop(writer);
    tokio::time::timeout(STEP, drains.wait())
        .await
        .expect("a close drain was left running after the peer ended the connection");
    assert_eq!(drains.in_progress(), 0);

    Read {
        update_bytes,
        notification,
        end,
        notification_read_before_speaking,
        delivery,
    }
}

fn assert_cease_delivered(read: &Read) {
    // Precondition: the Cease went out behind more than the peer's window
    // holds, so it was still unsent when the session wrote it.
    assert!(
        read.update_bytes > 4 * PEER_RECEIVE_BUFFER as usize,
        "precondition: the session wrote only {} bytes of UPDATEs",
        read.update_bytes
    );
    assert_eq!(read.delivery, NotificationDelivery::Written, "{read:?}");
    assert_eq!(
        read.notification,
        Some(NotificationError::Cease(CeaseError::PeerDeconfigured)),
        "no Cease reached the peer: {read:?}"
    );
    assert_eq!(
        read.end, None,
        "the connection did not end cleanly: {read:?}"
    );
}

/// RFC 9293 §3.6.1 and RFC 1122 §4.2.2.13: the peer's KEEPALIVE, sent after
/// `Retired` while the Cease is still on its way, must not cost it the Cease.
#[tokio::test]
async fn a_retired_sessions_cease_survives_data_the_peer_sends_after_retired() {
    let read = retire_behind_unread_updates(true).await;
    // Precondition: the peer spoke before the Cease had reached it, so the
    // connection was still delivering it.
    assert_eq!(
        read.notification_read_before_speaking,
        Some(false),
        "precondition: the peer had already read the Cease: {read:?}"
    );
    assert_cease_delivered(&read);
}

/// The control: the same retirement, with nothing more from the peer.
#[tokio::test]
async fn a_retired_sessions_cease_reaches_a_peer_that_says_nothing_more() {
    let read = retire_behind_unread_updates(false).await;
    assert_cease_delivered(&read);
}
