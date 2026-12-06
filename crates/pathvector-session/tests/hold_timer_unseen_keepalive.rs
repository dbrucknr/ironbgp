//! A KEEPALIVE that has arrived, but that the runtime has not yet noticed,
//! still restarts the `HoldTimer` (#253).
//!
//! RFC 4271 §4.4: "KEEPALIVE messages are exchanged between peers often
//! enough not to cause the Hold Timer to expire." §8.2.2, Established state:
//! "If the local system receives a KEEPALIVE message (Event 26), the local
//! system: - restarts its `HoldTimer`, if the negotiated `HoldTime` value is
//! non-zero". §6.5: the NOTIFICATION is sent when the system "does not
//! receive successive KEEPALIVE, UPDATE, and/or NOTIFICATION messages within
//! the period specified in the Hold Time field".
//!
//! The session reads a peer's message only when the async runtime reports
//! the socket readable, and the runtime learns that only when it polls the
//! operating system (its reactor turns). A process starved of CPU (a host
//! under load) can find its `HoldTimer` overdue before that has happened, with
//! the peer's KEEPALIVE already in the socket. The session's grace read of
//! already-received messages must see it, so the session must let the
//! reactor turn before it decides the timer has expired.
//!
//! The starvation is injected by blocking the runtime's only thread for
//! longer than the Hold Time. Paused time cannot stand in for it: advancing
//! a paused clock turns the reactor, which is exactly what must not happen
//! first. The oracle is the peer: the first NOTIFICATION it receives, which
//! for a session the test stops after the stall is its Cease, unless the
//! `HoldTimer` expired first.

use std::net::Ipv4Addr;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::net::TcpListener;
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

/// RFC 4271 §4.2: the smallest non-zero Hold Time.
const HOLD: u16 = 3;
/// How long any one step may take. Only a bound on a hang.
const STEP: Duration = Duration::from_secs(20);

fn local_config(peer_addr: std::net::SocketAddr) -> SessionConfig {
    SessionConfig {
        ttl: pathvector_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: pathvector_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: HOLD,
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

fn update() -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65001)])),
            PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
        ],
        announced: vec![Nlri::new(Ipv4Addr::new(10, 0, 0, 0), 24).unwrap()],
    }
}

/// Starves the session past its Hold Time, with the peer's KEEPALIVE sent
/// just before if `peer_keepalive`, and returns the first NOTIFICATION the
/// peer receives. Must run on a runtime of one thread, so that blocking it
/// stops the reactor as well as every task.
async fn first_notification_after_a_stall(peer_keepalive: bool) -> NotificationError {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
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
            hold_time: HOLD,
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

    // The peer's KEEPALIVE reaches the session's socket: writing it to a
    // loopback connection that has room completes at once.
    if peer_keepalive {
        writer.send(BgpMessage::Keepalive).await.unwrap();
    }
    // Then the process is starved past the Hold Time, with no chance for the
    // reactor to see the KEEPALIVE first.
    std::thread::sleep(Duration::from_secs(u64::from(HOLD)) + Duration::from_millis(200));
    // Something other than the reactor wakes the session: an UPDATE to send.
    updates.0.try_send(update()).expect("the queue has room");

    // A Cease from a stop that comes after all this: if the HoldTimer had
    // expired, its NOTIFICATION would come first.
    loop {
        match tokio::time::timeout(STEP, reader.next())
            .await
            .expect("nothing from the session")
        {
            Some(Ok(BgpMessage::Update(_) | BgpMessage::Keepalive)) => {
                // The UPDATE is out: the session has run since the stall.
                handle.stop().await;
            }
            Some(Ok(BgpMessage::Notification(n))) => return n.error,
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_keepalive_in_the_socket_when_the_hold_timer_falls_due_restarts_it() {
    assert_eq!(
        first_notification_after_a_stall(true).await,
        NotificationError::Cease(CeaseError::AdministrativeShutdown),
        "the HoldTimer expired with the peer's KEEPALIVE already received"
    );
}

/// The control: the same stall with nothing from the peer does expire the
/// `HoldTimer` (RFC 4271 §6.5), so the check above can fail.
#[tokio::test(flavor = "current_thread")]
async fn the_same_stall_without_a_keepalive_expires_the_hold_timer() {
    assert_eq!(
        first_notification_after_a_stall(false).await,
        NotificationError::HoldTimerExpired
    );
}
