//! What a session does after it is stopped or reset, over real loopback TCP.
//!
//! RFC 4271 §8.2.2: after `ManualStop` (Event 2) the session is in Idle and
//! only a start event leaves it. After `AutomaticStop` (Event 8) it is in Idle
//! too, until the local system's own logic starts it again (§8.1.1), here the
//! `ConnectRetry` interval. In Idle, "BGP FSM refuses all incoming BGP
//! connections for this peer."

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::codec::{FramedRead, FramedWrite};

use ironbgp_session::framing::BgpCodec;
use ironbgp_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
};
use ironbgp_session::transport::{
    NotificationDelivery, SessionCommand, SessionConfig, SessionEvent, SessionHandle,
    SpawnedSessionHandle, TerminationReason, UpdateSender, spawn,
};

const CONNECT_RETRY: Duration = Duration::from_millis(100);
/// Well past the session's one-second floor on the `ConnectRetry` interval:
/// long enough that "no redial" means none is due.
const QUIET: Duration = Duration::from_millis(2500);
const TIMEOUT: Duration = Duration::from_secs(5);

type Reader = FramedRead<OwnedReadHalf, BgpCodec>;
type Writer = FramedWrite<OwnedWriteHalf, BgpCodec>;

async fn recv(reader: &mut Reader) -> Option<BgpMessage> {
    tokio::time::timeout(TIMEOUT, reader.next())
        .await
        .expect("timed out waiting for the session")
        .map(|m| m.expect("decode error"))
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
        connect_retry_time: CONNECT_RETRY,
        send_hold_time: ironbgp_session::fsm::SendHoldTime::default(),
    }
}

/// A session that has dialled `listener` and reached Established.
async fn established() -> (SpawnedSessionHandle, TcpListener, Reader, Writer) {
    let (handle, listener, reader, writer, _) = established_with_queue().await;
    (handle, listener, reader, writer)
}

/// [`established`], with the UPDATE queue that names the session.
async fn established_with_queue() -> (
    SpawnedSessionHandle,
    TcpListener,
    Reader,
    Writer,
    UpdateSender,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut handle = spawn(config(listener.local_addr().unwrap()));
    handle.start().await;
    let (reader, writer, queue) = establish(&mut handle, &listener).await;
    (handle, listener, reader, writer, queue)
}

/// Accepts the session's next dial and brings it to Established.
async fn establish(
    handle: &mut SpawnedSessionHandle,
    listener: &TcpListener,
) -> (Reader, Writer, UpdateSender) {
    let (stream, _) = tokio::time::timeout(TIMEOUT, listener.accept())
        .await
        .expect("the session did not dial")
        .unwrap();
    let (r, w) = stream.into_split();
    let mut reader = FramedRead::new(r, BgpCodec::new());
    let mut writer = FramedWrite::new(w, BgpCodec::new());
    assert!(matches!(recv(&mut reader).await, Some(BgpMessage::Open(_))));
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
    assert!(matches!(
        recv(&mut reader).await,
        Some(BgpMessage::Keepalive)
    ));
    writer.send(BgpMessage::Keepalive).await.unwrap();
    let Some(SessionEvent::Established(info)) = handle.next_event().await else {
        panic!("expected Established");
    };
    (
        reader,
        writer,
        info.updates.expect("the session's queue").sender,
    )
}

async fn assert_terminated(handle: &mut SpawnedSessionHandle) {
    let event = tokio::time::timeout(TIMEOUT, handle.next_event())
        .await
        .expect("timed out waiting for Terminated");
    assert!(
        matches!(event, Some(SessionEvent::Terminated(_))),
        "expected Terminated, got {event:?}"
    );
}

async fn assert_no_redial(listener: &TcpListener) {
    assert!(
        tokio::time::timeout(QUIET, listener.accept())
            .await
            .is_err(),
        "a stopped session dialled the peer again"
    );
}

/// Hands the session an inbound connection and returns the peer's end of it.
async fn deliver_inbound(handle: &SpawnedSessionHandle) -> Reader {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (peer, accepted) = tokio::join!(
        TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(accepted.unwrap().0))
        .await
        .unwrap();
    let (r, w) = peer.unwrap().into_split();
    // Keep our write half open, so that only the session can end the stream.
    std::mem::forget(w);
    FramedRead::new(r, BgpCodec::new())
}

#[tokio::test]
async fn stopped_session_stays_down() {
    let (mut handle, listener, mut reader, _writer) = established().await;
    handle.stop().await;
    assert!(matches!(
        recv(&mut reader).await,
        Some(BgpMessage::Notification(_))
    ));
    assert_terminated(&mut handle).await;
    assert_no_redial(&listener).await;
}

/// `SessionCommand::Notification` is the administrative form: it is how a peer
/// is removed with an RFC 9003 shutdown message.
#[tokio::test]
async fn administrative_notification_stays_down() {
    let (mut handle, listener, mut reader, _writer) = established().await;
    handle
        .stop_sender()
        .send(SessionCommand::Notification(NotificationMessage {
            error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
            data: vec![],
        }))
        .await
        .unwrap();
    assert!(matches!(
        recv(&mut reader).await,
        Some(BgpMessage::Notification(_))
    ));
    assert_terminated(&mut handle).await;
    assert_no_redial(&listener).await;
}

/// `SessionCommand::HardStop` without the RFC 8538 "N" bit on both OPENs: the
/// NOTIFICATION goes as given (RFC 8538 §4: no Hard Reset to a peer that did not
/// send the bit), and the session stays down like any other stop.
#[tokio::test]
async fn hard_stop_without_the_n_bit_sends_the_notification_as_given_and_stays_down() {
    let (mut handle, listener, mut reader, _writer) = established().await;
    let cease = NotificationMessage {
        error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
        data: vec![],
    };
    handle
        .stop_sender()
        .send(SessionCommand::HardStop(cease.clone()))
        .await
        .unwrap();
    assert_eq!(
        recv(&mut reader).await,
        Some(BgpMessage::Notification(cease))
    );
    assert_terminated(&mut handle).await;
    assert_no_redial(&listener).await;
}

/// A second reset sent while the first one's restart is pending is ignored.
#[tokio::test]
async fn automatic_stop_reconnects() {
    let (mut handle, listener, mut reader, _writer, session) = established_with_queue().await;
    let reset = NotificationMessage {
        error: NotificationError::Cease(CeaseError::OutOfResources),
        data: vec![],
    };
    for _ in 0..2 {
        handle
            .stop_sender()
            .send(SessionCommand::AutomaticStop {
                session: session.clone(),
                notification: reset.clone(),
            })
            .await
            .unwrap();
    }
    assert_eq!(
        recv(&mut reader).await,
        Some(BgpMessage::Notification(reset))
    );
    assert_terminated(&mut handle).await;
    tokio::time::timeout(TIMEOUT, listener.accept())
        .await
        .expect("a reset session never dialled again")
        .unwrap();
}

/// A reset is for the session it names (issue #173). Two are queued for a
/// session that is Established for the second time: one that names the session
/// before it, and one that names it. RFC 4271 §8.2.1, "Each FSM corresponds to
/// exactly one TCP connection": the first is no event of this connection, so
/// the NOTIFICATION the peer gets is the second's.
#[tokio::test]
async fn a_reset_applies_only_to_the_session_it_names() {
    let (mut handle, listener, reader, writer, ended) = established_with_queue().await;
    drop((reader, writer));
    assert_terminated(&mut handle).await;
    let (mut reader, _writer, current) = establish(&mut handle, &listener).await;

    let cease = |subcode| NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    };
    for (session, subcode) in [
        (ended, CeaseError::AdministrativeReset),
        (current, CeaseError::OutOfResources),
    ] {
        handle
            .stop_sender()
            .send(SessionCommand::AutomaticStop {
                session,
                notification: cease(subcode),
            })
            .await
            .unwrap();
    }
    assert_eq!(
        recv(&mut reader).await,
        Some(BgpMessage::Notification(cease(CeaseError::OutOfResources)))
    );
    assert_terminated(&mut handle).await;
}

/// An operator or latching NOTIFICATION arriving while a reset's restart is
/// pending cancels it.
#[tokio::test]
async fn notification_after_automatic_stop_cancels_the_restart() {
    let (mut handle, listener, _reader, _writer, session) = established_with_queue().await;
    let cease = |subcode| NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    };
    for command in [
        SessionCommand::AutomaticStop {
            session,
            notification: cease(CeaseError::OutOfResources),
        },
        SessionCommand::Notification(cease(CeaseError::MaximumNumberOfPrefixesReached)),
    ] {
        handle.stop_sender().send(command).await.unwrap();
    }
    assert_terminated(&mut handle).await;
    assert_no_redial(&listener).await;
}

/// The session may have reconnected on its own by the time the command to hold
/// it down arrives, so it must stop from `OpenSent` too.
#[tokio::test]
async fn notification_before_established_stops_the_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let handle = spawn(SessionConfig {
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
        peer_addr: listener.local_addr().unwrap(),
        tcp_md5: None,
        idle_hold: ironbgp_session::transport::IdleHoldPolicy::default(),
        connect_retry_time: CONNECT_RETRY,
        send_hold_time: ironbgp_session::fsm::SendHoldTime::default(),
    });
    handle.start().await;
    let (stream, _) = listener.accept().await.unwrap();
    let (r, _w) = stream.into_split();
    let mut reader = FramedRead::new(r, BgpCodec::new());
    assert!(matches!(recv(&mut reader).await, Some(BgpMessage::Open(_))));

    let cease = NotificationMessage {
        error: NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached),
        data: vec![],
    };
    handle
        .stop_sender()
        .send(SessionCommand::Notification(cease.clone()))
        .await
        .unwrap();
    assert_eq!(
        recv(&mut reader).await,
        Some(BgpMessage::Notification(cease))
    );
    assert_no_redial(&listener).await;
}

/// The session is already in Idle with a retry pending when the stop arrives.
#[tokio::test]
async fn stop_while_a_retry_is_pending_cancels_it() {
    let (mut handle, listener, reader, writer) = established().await;
    drop((reader, writer));
    assert_terminated(&mut handle).await;
    handle.stop().await;
    assert_no_redial(&listener).await;
}

#[tokio::test]
async fn inbound_connection_in_idle_is_closed() {
    let (mut handle, _listener, mut reader, _writer) = established().await;
    handle.stop().await;
    assert!(matches!(
        recv(&mut reader).await,
        Some(BgpMessage::Notification(_))
    ));
    assert_terminated(&mut handle).await;

    let mut inbound = deliver_inbound(&handle).await;
    assert_eq!(recv(&mut inbound).await, None);
}

/// Reads the session's event stream to its end.
async fn remaining_events(handle: &mut SpawnedSessionHandle) -> Vec<SessionEvent> {
    tokio::time::timeout(TIMEOUT, async {
        let mut events = Vec::new();
        while let Some(event) = handle.next_event().await {
            events.push(event);
        }
        events
    })
    .await
    .expect("the session task never ended")
}

/// `Retire` ends the task although the handle and a cloned sender are alive,
/// after the Cease RFC 4271 §8.2.2 requires of `ManualStop`.
#[tokio::test]
async fn retired_session_reports_its_termination_and_ends() {
    let (mut handle, listener, mut reader, _writer) = established().await;
    let commands = handle.stop_sender();
    commands.send(SessionCommand::Retire).await.unwrap();

    let Some(BgpMessage::Notification(n)) = recv(&mut reader).await else {
        panic!("no NOTIFICATION");
    };
    assert_eq!(
        n.error,
        NotificationError::Cease(CeaseError::AdministrativeShutdown)
    );
    assert_eq!(recv(&mut reader).await, None);
    let events = remaining_events(&mut handle).await;
    assert!(
        matches!(
            events[..],
            [
                SessionEvent::Terminated(TerminationReason::OperatorStop(_)),
                SessionEvent::Retired(NotificationDelivery::NotOwed)
            ]
        ),
        "{events:?}"
    );
    assert!(commands.is_closed());
    assert_no_redial(&listener).await;
}

/// The order `RemovePeer` uses with an RFC 9003 shutdown message: the stop
/// carries the caller's NOTIFICATION and the retirement adds none.
#[tokio::test]
async fn retiring_after_a_notification_sends_only_that_notification() {
    let (mut handle, _listener, mut reader, _writer) = established().await;
    let sent = NotificationMessage {
        error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
        data: vec![2, b'h', b'i'],
    };
    let commands = handle.stop_sender();
    commands
        .send(SessionCommand::Notification(sent.clone()))
        .await
        .unwrap();
    commands.send(SessionCommand::Retire).await.unwrap();

    assert_eq!(
        recv(&mut reader).await,
        Some(BgpMessage::Notification(sent))
    );
    assert_eq!(recv(&mut reader).await, None);
    let events = remaining_events(&mut handle).await;
    assert!(
        matches!(
            events[..],
            [
                SessionEvent::Terminated(_),
                SessionEvent::Retired(NotificationDelivery::Written)
            ]
        ),
        "{events:?}"
    );
}

/// A session with nothing to terminate still says it has ended.
#[tokio::test]
async fn retiring_an_idle_session_reports_only_retired() {
    let mut handle = spawn(config("127.0.0.1:179".parse().unwrap()));
    handle
        .stop_sender()
        .send(SessionCommand::Retire)
        .await
        .unwrap();
    let events = remaining_events(&mut handle).await;
    assert!(
        matches!(
            events[..],
            [SessionEvent::Retired(NotificationDelivery::NotOwed)]
        ),
        "{events:?}"
    );
}
