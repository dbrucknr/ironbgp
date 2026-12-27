//! Failure paths of a running session that the rest of `tests` does not
//! reach: a collision candidate that misbehaves before its OPEN, a further
//! connection while one is staged, a teardown while a Graceful Restart
//! candidate is staged, and write failures on ROUTE-REFRESH and UPDATE.
//!
//! Expectations come from the RFC text (fetched from
//! <https://www.rfc-editor.org/rfc/rfc4271.txt>, `rfc6608.txt`, `rfc4724.txt`),
//! not from what the code did:
//!
//! - RFC 4271 §6.8: of two connections, "retain only the connection
//!   initiated by the BGP speaker with the higher-valued BGP Identifier". A
//!   second connection that fails never decides the collision, so the
//!   existing connection must carry on undisturbed.
//! - RFC 6608 §4: "If a BGP speaker receives an unexpected message (e.g.,
//!   KEEPALIVE/UPDATE/ROUTE-REFRESH message) on a session in `OpenSent` state,
//!   it MUST send to the neighbor a NOTIFICATION message with the Error Code
//!   Finite State Machine Error and the Error Subcode \"Receive Unexpected
//!   Message in `OpenSent` State\". The Data field is a 1-octet, unsigned
//!   integer that indicates the type of the unexpected message."
//! - RFC 4271 §6.1: "If the Marker field of the message header is not as
//!   expected, then a synchronization error has occurred and the Error
//!   Subcode MUST be set to Connection Not Synchronized."
//! - RFC 4271 §8.1.1: without `SendNOTIFICATIONwithoutOPEN`, "the BGP
//!   connection assumes that an OPEN message must be sent by a peer prior to
//!   the peer sending a NOTIFICATION message", so a connection we sent no
//!   OPEN on is closed without one.
//! - RFC 4271 §8.2.2 Established, `TcpConnectionFails` (Event 18): the local
//!   system "drops the TCP connection" and "changes its state to Idle". No
//!   NOTIFICATION was sent or received, which is the case RFC 4724 §4.2
//!   retention keys on ([`TerminationReason::Unclean`]).

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::io::AsyncWriteExt;

use super::*;
use crate::message::{GracefulRestartFamily, RouteRefreshMessage};
use ironbgp_types::AfiSafi;

const EXISTING_PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const STEP: Duration = Duration::from_secs(1);

/// The existing connection is still the session's: the peer's KEEPALIVE
/// completes the handshake on it.
async fn expect_existing_survives(
    handle: &mut SpawnedSessionHandle,
    existing_peer: &mut FramedBgpTransport,
) {
    existing_peer.send(BgpMessage::Keepalive).await.unwrap();
    let event = tokio::time::timeout(STEP, handle.next_event())
        .await
        .expect("timed out waiting for Established")
        .expect("session ended");
    assert!(
        matches!(event, SessionEvent::Established(_)),
        "RFC 4271 §6.8: a failed second connection must not disturb the existing one, got {event:?}"
    );
}

/// Waits for the remote end of a connection to see it closed.
async fn expect_closed(candidate_peer: &mut FramedBgpTransport) {
    let next = tokio::time::timeout(STEP, candidate_peer.recv())
        .await
        .expect("timed out waiting for the candidate to close");
    assert!(
        next.is_none(),
        "expected the candidate closed, got {next:?}"
    );
}

/// Stages an inbound candidate on a session in `OpenConfirm` and reads our
/// OPEN off it.
async fn staged_candidate() -> (SpawnedSessionHandle, FramedBgpTransport, FramedBgpTransport) {
    let (handle, existing_peer) = spawn_to_open_confirm(EXISTING_PEER_ID).await;
    let (incoming, mut candidate_peer) = candidate_pair().await;
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(incoming))
        .await
        .unwrap();
    expect_our_open_on_candidate(&mut candidate_peer).await;
    (handle, existing_peer, candidate_peer)
}

/// RFC 6608 §4: a KEEPALIVE where the candidate's OPEN belongs is an
/// unexpected message in `OpenSent`. The candidate gets FSM Error, subcode 1,
/// with the message type (4, KEEPALIVE) as data, and is closed.
#[tokio::test]
async fn candidate_whose_first_message_is_not_an_open_gets_fsm_error() {
    let (mut handle, mut existing_peer, mut candidate_peer) = staged_candidate().await;

    candidate_peer.send(BgpMessage::Keepalive).await.unwrap();

    let msg = tokio::time::timeout(STEP, candidate_peer.recv())
        .await
        .expect("timed out waiting for the NOTIFICATION")
        .expect("closed before the NOTIFICATION")
        .expect("decode error");
    assert_eq!(
        msg,
        BgpMessage::Notification(NotificationMessage {
            error: NotificationError::FsmErrorOpenSent,
            data: vec![4],
        }),
        "RFC 6608 §4: FSM Error / unexpected message in OpenSent, data = KEEPALIVE type"
    );
    expect_closed(&mut candidate_peer).await;
    expect_existing_survives(&mut handle, &mut existing_peer).await;
}

/// RFC 4271 §6.1: a header with a bad marker is a Message Header Error /
/// Connection Not Synchronized, sent on the candidate it arrived on.
#[tokio::test]
async fn candidate_with_a_bad_marker_gets_connection_not_synchronized() {
    let (mut handle, mut existing_peer) = spawn_to_open_confirm(EXISTING_PEER_ID).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (incoming, accepted) = tokio::join!(
        TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    let mut raw = accepted.unwrap().0;
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(incoming.unwrap()))
        .await
        .unwrap();

    // A KEEPALIVE-sized header whose marker is all zeros.
    let mut header = [0u8; 19];
    header[16..18].copy_from_slice(&19u16.to_be_bytes());
    header[18] = 4;
    raw.write_all(&header).await.unwrap();

    let mut candidate_peer = FramedBgpTransport::from_stream(raw);
    expect_our_open_on_candidate(&mut candidate_peer).await;
    expect_candidate_closed_with(
        &mut candidate_peer,
        NotificationError::MessageHeader(MsgHeaderError::ConnectionNotSynchronized),
    )
    .await;
    expect_existing_survives(&mut handle, &mut existing_peer).await;
}

/// A candidate that closes, or sends a NOTIFICATION, before its OPEN has
/// given up on itself. It is dropped and decides nothing (RFC 4271 §6.8);
/// whether a reply is attempted on a connection the peer has closed is not
/// asserted here.
#[tokio::test]
async fn candidate_that_gives_up_before_its_open_leaves_the_existing_connection() {
    for notify_first in [false, true] {
        let (mut handle, mut existing_peer, mut candidate_peer) = staged_candidate().await;

        if notify_first {
            candidate_peer
                .send(BgpMessage::Notification(NotificationMessage {
                    error: NotificationError::Cease(CeaseError::ConnectionRejected),
                    data: vec![],
                }))
                .await
                .unwrap();
        }
        candidate_peer.shutdown_write().await.unwrap();

        // The session drops its end: nothing more arrives on it.
        let rest = tokio::time::timeout(STEP, async {
            while let Some(Ok(msg)) = candidate_peer.recv().await {
                assert!(
                    matches!(msg, BgpMessage::Notification(_)),
                    "only a NOTIFICATION may follow our OPEN, got {msg:?}"
                );
            }
        })
        .await;
        assert!(rest.is_ok(), "the candidate was never closed");
        expect_existing_survives(&mut handle, &mut existing_peer).await;
    }
}

/// The two NOTIFICATIONs that RFC 4271 §8.1.5 tells apart, with the reply
/// §8.2.2 `OpenSent` requires to each: a version error is Event 24 ("sets the
/// `ConnectRetryTimer` to zero, releases all BGP resources, drops the TCP
/// connection, and changes its state to Idle"), which sends nothing; any
/// other is Event 25, one of "any other event (Events 9, 11-13, 20, 25-28)",
/// which "sends the NOTIFICATION with the Error Code Finite State Machine
/// Error", RFC 6608 §4 subcode 1 with Data 3 (NOTIFICATION).
fn notifications_and_open_sent_replies() -> [(NotificationMessage, Option<NotificationMessage>); 2]
{
    let fsm_error = NotificationMessage {
        error: NotificationError::FsmErrorOpenSent,
        data: vec![3],
    };
    [
        (
            NotificationMessage {
                error: NotificationError::Cease(CeaseError::ConnectionRejected),
                data: vec![],
            },
            Some(fsm_error),
        ),
        (
            NotificationMessage {
                error: NotificationError::OpenMessage(OpenMsgError::UnsupportedVersionNumber),
                data: vec![0, 3],
            },
            None,
        ),
    ]
}

/// Reads what follows a NOTIFICATION sent in `OpenSent` and checks it is
/// `expected` and then the close, or the close alone.
async fn expect_open_sent_reply(
    peer: &mut FramedBgpTransport,
    sent: &NotificationMessage,
    expected: Option<NotificationMessage>,
) {
    let reply = tokio::time::timeout(STEP, peer.recv())
        .await
        .expect("timed out waiting for an answer or the close");
    match expected {
        Some(expected) => {
            assert_eq!(
                reply.map(Result::unwrap),
                Some(BgpMessage::Notification(expected)),
                "{sent:?}: RFC 4271 §8.2.2 OpenSent, Event 25"
            );
            expect_closed(peer).await;
        }
        None => assert!(
            reply.is_none(),
            "{sent:?}: RFC 4271 §8.2.2 OpenSent, Event 24 sends nothing, got {reply:?}"
        ),
    }
}

/// Issue #391: a candidate that has our OPEN is in `OpenSent`, and a
/// NOTIFICATION in place of its OPEN gets the reply listed above. The
/// existing connection is not disturbed (RFC 4271 §6.8).
#[tokio::test]
async fn candidate_that_sends_a_notification_in_place_of_its_open() {
    for (sent, expected) in notifications_and_open_sent_replies() {
        let (mut handle, mut existing_peer, mut candidate_peer) = staged_candidate().await;

        candidate_peer
            .send(BgpMessage::Notification(sent.clone()))
            .await
            .unwrap();

        expect_open_sent_reply(&mut candidate_peer, &sent, expected).await;
        expect_existing_survives(&mut handle, &mut existing_peer).await;
    }
}

/// Issue #391, on the session's own connection: the peer answers our OPEN
/// with a NOTIFICATION, and gets the reply listed above.
#[tokio::test]
async fn open_sent_answers_a_notification_by_its_rfc_4271_event() {
    for (sent, expected) in notifications_and_open_sent_replies() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.peer_addr = listener.local_addr().unwrap();
        let handle = spawn_with_collision_timeout(config, COLLISION_CANDIDATE_OPEN_TIMEOUT);
        handle.start().await;
        let (stream, _) = listener.accept().await.unwrap();
        let mut peer = FramedBgpTransport::from_stream(stream);
        let open = tokio::time::timeout(STEP, peer.recv())
            .await
            .expect("timed out waiting for our OPEN")
            .expect("closed before our OPEN")
            .expect("decode error");
        assert!(matches!(open, BgpMessage::Open(_)), "{open:?}");

        peer.send(BgpMessage::Notification(sent.clone()))
            .await
            .unwrap();

        expect_open_sent_reply(&mut peer, &sent, expected).await;
        drop(handle);
    }
}

/// One candidate is staged at a time. A further incoming connection while
/// one is is closed with no BGP message at all (no OPEN was sent on it, so
/// no NOTIFICATION either, RFC 4271 §8.1.1), and neither the staged
/// candidate nor the existing connection is affected.
#[tokio::test]
async fn further_connection_while_a_candidate_is_staged_is_closed_silently() {
    let (mut handle, mut existing_peer, mut first) = staged_candidate().await;

    let (incoming, mut second) = candidate_pair().await;
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(incoming))
        .await
        .unwrap();
    expect_closed(&mut second).await;

    // The first candidate is still staged: it is answered on, here with the
    // RFC 6608 §4 FSM error for a KEEPALIVE in place of its OPEN.
    first.send(BgpMessage::Keepalive).await.unwrap();
    expect_candidate_closed_with(&mut first, NotificationError::FsmErrorOpenSent).await;
    expect_existing_survives(&mut handle, &mut existing_peer).await;
}

/// A real-TCP session that advertises Graceful Restart for IPv4 unicast with a
/// non-zero Restart Time, established with a peer that advertises it too, and
/// an RFC 4724 §4.2 candidate (the peer reconnecting) staged on it.
async fn established_gr_with_candidate()
-> (SpawnedSessionHandle, FramedBgpTransport, FramedBgpTransport) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = test_config();
    config.peer_addr = listener.local_addr().unwrap();
    config.capabilities.push(Capability::GracefulRestart {
        restart_flags: 0,
        restart_time: 120,
        families: vec![GracefulRestartFamily {
            afi_safi: AfiSafi::IPV4_UNICAST,
            forwarding_preserved: false,
        }],
    });
    let mut handle = spawn_with_collision_timeout(config, COLLISION_CANDIDATE_OPEN_TIMEOUT);
    handle.start().await;
    let (stream, _) = listener.accept().await.unwrap();
    let mut existing_peer = FramedBgpTransport::from_stream(stream);
    establish_with_gr(EXISTING_PEER_ID, &mut existing_peer, &mut handle).await;

    let (incoming, candidate_peer) = candidate_pair().await;
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(incoming))
        .await
        .unwrap();
    (handle, existing_peer, candidate_peer)
}

/// A teardown while an RFC 4724 §4.2 candidate is staged closes it too. In
/// Established no OPEN is sent on such a candidate, so it is closed without
/// a NOTIFICATION (RFC 4271 §8.1.1), whether the stop sends one on the
/// session's connection (`Stop`) or not (`StopForRestart` with GR and no
/// "N" bit, RFC 4724 §4.2: the peer is to see a TCP failure).
#[tokio::test]
async fn teardown_closes_a_staged_graceful_restart_candidate_without_a_notification() {
    let restart = NotificationMessage {
        error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
        data: vec![],
    };
    for (command, existing_gets_notification) in [
        (SessionCommand::Stop, true),
        (SessionCommand::StopForRestart(restart), false),
    ] {
        let (mut handle, mut existing_peer, mut candidate_peer) =
            established_gr_with_candidate().await;

        handle.stop_sender().send(command).await.unwrap();

        let on_candidate = tokio::time::timeout(STEP, candidate_peer.recv())
            .await
            .expect("timed out waiting for the candidate to close");
        assert!(
            on_candidate.is_none(),
            "RFC 4271 §8.1.1: no OPEN went out on the candidate, so nothing may \
             precede its close, got {on_candidate:?}"
        );

        let on_existing = tokio::time::timeout(STEP, existing_peer.recv())
            .await
            .expect("timed out waiting for the existing connection to close");
        assert_eq!(
            matches!(on_existing, Some(Ok(BgpMessage::Notification(_)))),
            existing_gets_notification,
            "existing connection got {on_existing:?}"
        );
        assert_eq!(
            expect_terminated(&mut handle, STEP).await,
            // RFC 7854 §4.9 has a monitoring station told of this very message.
            TerminationReason::OperatorStop(match on_existing {
                Some(Ok(BgpMessage::Notification(n))) => Some(n),
                _ => None,
            })
        );
    }
}

/// RFC 2918 ROUTE-REFRESH that cannot be written: the connection has failed
/// (RFC 4271 §8.2.2 Established, Event 18), so the session ends, with no
/// NOTIFICATION sent or received.
#[tokio::test]
async fn route_refresh_write_failure_ends_the_session_uncleanly() {
    let (mock, mut peer) = MockTransport::pair();
    let mut handle = spawn_with(test_config(), mock);
    drive_to_established(&mut handle, &mut peer).await;

    peer.fail_send.store(true, Ordering::SeqCst);
    handle
        .send_route_refresh(RouteRefreshMessage::new(AfiSafi::IPV4_UNICAST))
        .await;

    assert_eq!(
        expect_terminated(&mut handle, STEP).await,
        TerminationReason::Unclean
    );
}

/// The same for a message the FSM itself sends: the KEEPALIVE of RFC 4271
/// §8.2.2 Established, Event 11 ("sends a KEEPALIVE message"). Its write
/// fails, so the connection has failed (Event 18: "changes its state to
/// Idle"), and the session ends there, uncleanly, at the `KeepaliveTimer`.
/// Not later by its `HoldTimer`, which would report a Hold Timer Expired
/// NOTIFICATION that never went out. Virtual time: the `KeepaliveTimer` (30 s)
/// is due well before the `HoldTimer` (90 s), and nothing else runs.
#[tokio::test(start_paused = true)]
async fn keepalive_write_failure_ends_the_session_uncleanly() {
    let (mock, mut peer) = MockTransport::pair();
    let mut handle = spawn_with(test_config(), mock);
    drive_to_established(&mut handle, &mut peer).await;

    peer.fail_send.store(true, Ordering::SeqCst);
    let start = tokio::time::Instant::now();
    assert_eq!(
        expect_terminated(&mut handle, Duration::from_secs(300)).await,
        TerminationReason::Unclean
    );
    assert!(
        start.elapsed() <= Duration::from_secs(30),
        "ended at {:?}, after the KeepaliveTimer",
        start.elapsed()
    );
}

/// A [`MockTransport`] whose writes fail once `fail_flush` is set, after the
/// message was accepted into the buffer: the socket write itself fails.
struct FlushFails(MockTransport, Arc<AtomicBool>);

struct FlushFailsWriter(MockWriter, Arc<AtomicBool>);

impl BgpTransport for FlushFails {
    type Reader = MockReader;
    type Writer = FlushFailsWriter;

    fn into_split(self) -> (MockReader, FlushFailsWriter) {
        let (reader, writer) = self.0.into_split();
        (reader, FlushFailsWriter(writer, self.1))
    }
}

impl BgpWriter for FlushFailsWriter {
    fn queue(&mut self, msg: BgpMessage) -> io::Result<usize> {
        self.0.queue(msg)
    }

    async fn flush(&mut self) -> io::Result<MessagesWritten> {
        if self.1.load(Ordering::SeqCst) {
            return Err(io::Error::from(io::ErrorKind::ConnectionReset));
        }
        self.0.flush().await
    }
}

/// An UPDATE the socket refuses to write: Event 18, as above. The UPDATE
/// queue closes with the session, so the daemon cannot go on feeding a dead
/// connection.
#[tokio::test]
async fn update_write_failure_ends_the_session_uncleanly() {
    let (mock, mut peer) = MockTransport::pair();
    let fail = Arc::new(AtomicBool::new(false));
    let mut handle = spawn_with(test_config(), FlushFails(mock, Arc::clone(&fail)));
    let updates = drive_to_established(&mut handle, &mut peer).await;

    fail.store(true, Ordering::SeqCst);
    updates.send(announcement()).await.unwrap();

    assert_eq!(
        expect_terminated(&mut handle, STEP).await,
        TerminationReason::Unclean
    );
    assert!(
        tokio::time::timeout(STEP, updates.closed()).await.is_ok(),
        "the ended session's UPDATE queue must close"
    );
}

/// RFC 7606 §3(g): "If the `MP_REACH_NLRI` attribute or the `MP_UNREACH_NLRI`
/// \[RFC4760\] attribute appears more than once in the UPDATE message, then a
/// NOTIFICATION message MUST be sent with the Error Subcode \"Malformed
/// Attribute List\"." Driven through the real receive path: the bytes go
/// over TCP to an Established session, so the decoder, not the test, decides
/// what the UPDATE is. The session sends the NOTIFICATION (Error Code UPDATE
/// Message Error, RFC 4271 §4.5) and ends with it.
#[tokio::test]
async fn duplicate_mp_unreach_on_the_wire_resets_the_session() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = test_config();
    config.peer_addr = listener.local_addr().unwrap();
    let mut handle = spawn(config);
    handle.start().await;
    let (stream, _) = listener.accept().await.unwrap();
    let stream = stream.into_std().unwrap();
    let mut raw = TcpStream::from_std(stream.try_clone().unwrap()).unwrap();
    let mut peer = FramedBgpTransport::from_stream(TcpStream::from_std(stream).unwrap());

    let open = tokio::time::timeout(STEP, peer.recv()).await.unwrap();
    assert!(matches!(open, Some(Ok(BgpMessage::Open(_)))), "{open:?}");
    peer.send(peer_open()).await.unwrap();
    let keepalive = tokio::time::timeout(STEP, peer.recv()).await.unwrap();
    assert!(
        matches!(keepalive, Some(Ok(BgpMessage::Keepalive))),
        "{keepalive:?}"
    );
    peer.send(BgpMessage::Keepalive).await.unwrap();
    let event = tokio::time::timeout(STEP, handle.next_event())
        .await
        .unwrap();
    assert!(
        matches!(event, Some(SessionEvent::Established(_))),
        "{event:?}"
    );

    // One UPDATE (RFC 4271 §4.3): no withdrawn routes, two MP_UNREACH_NLRI
    // attributes (optional, type 15, AFI 1 / SAFI 1, nothing withdrawn),
    // no NLRI.
    let mp_unreach = [0x80, 15, 3, 0, 1, 1];
    let attributes = [mp_unreach, mp_unreach].concat();
    let mut body = vec![0, 0];
    body.extend_from_slice(&u16::try_from(attributes.len()).unwrap().to_be_bytes());
    body.extend_from_slice(&attributes);
    let mut update = vec![0xFF; 16];
    update.extend_from_slice(&u16::try_from(19 + body.len()).unwrap().to_be_bytes());
    update.push(2);
    update.extend_from_slice(&body);
    raw.write_all(&update).await.unwrap();

    let reply = loop {
        match tokio::time::timeout(STEP, peer.recv()).await.unwrap() {
            Some(Ok(BgpMessage::Keepalive)) => {}
            other => break other,
        }
    };
    let Some(Ok(BgpMessage::Notification(notification))) = reply else {
        panic!("expected a NOTIFICATION, got {reply:?}")
    };
    assert_eq!(
        notification.error,
        NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList)
    );
    let event = tokio::time::timeout(STEP, handle.next_event())
        .await
        .unwrap();
    assert!(
        matches!(
            &event,
            Some(SessionEvent::Terminated(TerminationReason::NotificationSent(n)))
                if n.error == NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList)
        ),
        "{event:?}"
    );
}
