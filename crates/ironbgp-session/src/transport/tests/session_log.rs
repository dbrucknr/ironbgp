//! Issue #258, ADR-079: what a session logs about its NOTIFICATIONs, and the
//! span its lines are written in.
//!
//! The expected names are RFC text, not the code's: RFC 4486 §3 lists Cease
//! subcode 2 as "Administrative Shutdown"; RFC 4271 §4.5 lists OPEN Message
//! Error subcode 2 as "Bad Peer AS" and code 4 as "Hold Timer Expired", with
//! "zero (Unspecific)" where no subcode applies. RFC 4271 §6.2: "If the Autonomous
//! System field of the OPEN message is unacceptable, then the Error Subcode
//! MUST be set to Bad Peer AS."
//!
//! Each test waits on what the peer observes (the connection closing, or the
//! NOTIFICATION arriving), never on a sleep. Both lines are written before
//! the NOTIFICATION is acted on or queued, so they are in the buffer by then.

use std::io::Write;
use std::sync::Mutex;

use super::*;
use crate::transport::{SESSION_LOG_TARGET, session_span};

/// Everything logged while the guard is held, as the daemon's `fmt` layer
/// writes it (without colour).
#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
    type Writer = Buffer;
    fn make_writer(&'a self) -> Buffer {
        self.clone()
    }
}

impl Buffer {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// The one line holding `message`.
    fn line(&self, message: &str) -> String {
        let text = self.text();
        let lines: Vec<&str> = text.lines().filter(|l| l.contains(message)).collect();
        assert_eq!(lines.len(), 1, "expected one {message:?} line:\n{text}");
        lines[0].to_owned()
    }
}

fn capture() -> (Buffer, tracing::subscriber::DefaultGuard) {
    super::failed_connection_log::guard_interest();
    let buffer = Buffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    (buffer.clone(), tracing::subscriber::set_default(subscriber))
}

/// A documentation address (RFC 5737) and AS (RFC 5398).
fn config() -> SessionConfig {
    let mut config = test_config();
    config.peer_addr = "192.0.2.1:179".parse().unwrap();
    config.peer_as = Some(64496);
    config
}

fn peer_open_from(my_as: u16) -> BgpMessage {
    BgpMessage::Open(OpenMessage {
        version: 4,
        my_as,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(192, 0, 2, 1),
        capabilities: vec![Capability::FourByteAsn(u32::from(my_as))],
    })
}

/// Asserts `line` is in the session's span, on the session target.
fn assert_attributed(line: &str) {
    assert!(
        line.contains("session{peer=192.0.2.1 peer_as=64496}"),
        "not in the session's span: {line}"
    );
    assert!(
        line.contains(SESSION_LOG_TARGET),
        "not on the session target: {line}"
    );
}

/// A peer's Cease: WARN, with the code, subcode and their names.
#[tokio::test(flavor = "current_thread")]
async fn a_received_notification_is_logged_at_warn_with_its_names() {
    let (buffer, _guard) = capture();
    let (mock, mut peer) = MockTransport::pair();
    let mut handle = spawn_with(config(), mock);
    handle.start().await;
    complete_handshake(&mut handle, &mut peer, peer_open_from(64496)).await;

    peer.recv_tx
        .send(Ok(BgpMessage::Notification(NotificationMessage {
            error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
            data: vec![],
        })))
        .unwrap();
    let _ = expect_terminated(&mut handle, Duration::from_secs(1)).await;

    let line = buffer.line("NOTIFICATION received");
    assert!(line.contains(" WARN "), "{line}");
    assert_attributed(&line);
    assert!(line.contains("error_code=6"), "{line}");
    assert!(line.contains("error_subcode=2"), "{line}");
    assert!(
        line.contains("notification=Cease/Administrative Shutdown"),
        "{line}"
    );
}

/// RFC 8538 §3.1: a Hard Reset's data is the code, subcode and data of the
/// NOTIFICATION it carries, the reason. The line names both, keeps the codes
/// on the wire in its fields, and gives the limit RFC 4486 §4 lets a
/// maximum-prefix Cease state. One that carries nothing is still a Hard Reset.
#[tokio::test(flavor = "current_thread")]
async fn a_received_hard_reset_is_logged_with_the_reason_it_carries() {
    for (data, named, limit) in [
        (
            vec![6, 1, 0, 1, 1, 0, 0, 0, 100],
            "notification=Cease/Hard Reset (Cease/Maximum Number of Prefixes Reached)",
            Some("prefix_limit=IPv4 unicast 100"),
        ),
        (
            vec![6],
            "notification=Cease/Hard Reset (no reason given)",
            None,
        ),
    ] {
        let (buffer, _guard) = capture();
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(config(), mock);
        handle.start().await;
        complete_handshake(&mut handle, &mut peer, peer_open_from(64496)).await;

        peer.recv_tx
            .send(Ok(BgpMessage::Notification(NotificationMessage {
                error: NotificationError::Cease(CeaseError::HardReset),
                data,
            })))
            .unwrap();
        let _ = expect_terminated(&mut handle, Duration::from_secs(1)).await;

        let line = buffer.line("NOTIFICATION received");
        assert!(line.contains(" WARN "), "{line}");
        assert!(line.contains("error_code=6 error_subcode=9"), "{line}");
        assert!(line.contains(named), "{line}");
        match limit {
            Some(limit) => assert!(line.contains(limit), "{line}"),
            None => assert!(!line.contains("prefix_limit"), "{line}"),
        }
    }
}

/// An OPEN from the wrong AS: this side sends OPEN Message Error / Bad Peer
/// AS, an error, so WARN. Before Established, so no session-down line could
/// report it.
#[tokio::test(flavor = "current_thread")]
async fn a_sent_error_notification_is_logged_at_warn_with_its_names() {
    let (buffer, _guard) = capture();
    let (mock, mut peer) = MockTransport::pair();
    let handle = spawn_with(config(), mock);
    handle.start().await;
    let open = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(open, BgpMessage::Open(_)), "{open:?}");

    peer.recv_tx.send(Ok(peer_open_from(64511))).unwrap();
    let sent = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            &sent,
            BgpMessage::Notification(n)
                if n.error == NotificationError::OpenMessage(OpenMsgError::BadPeerAs)
        ),
        "{sent:?}"
    );

    let line = buffer.line("NOTIFICATION sent");
    assert!(line.contains(" WARN "), "{line}");
    assert_attributed(&line);
    assert!(line.contains("error_code=2"), "{line}");
    assert!(line.contains("error_subcode=2"), "{line}");
    assert!(
        line.contains("notification=OPEN Message Error/Bad Peer AS"),
        "{line}"
    );
}

/// A stop this side was asked for sends Cease / Administrative Shutdown:
/// planned, so INFO.
#[tokio::test(flavor = "current_thread")]
async fn a_sent_administrative_cease_is_logged_at_info() {
    let (buffer, _guard) = capture();
    let (mock, mut peer) = MockTransport::pair();
    let mut handle = spawn_with(config(), mock);
    handle.start().await;
    complete_handshake(&mut handle, &mut peer, peer_open_from(64496)).await;

    handle
        .stop_sender()
        .send(SessionCommand::Stop)
        .await
        .unwrap();
    let sent = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(sent, BgpMessage::Notification(_)), "{sent:?}");

    let line = buffer.line("NOTIFICATION sent");
    assert!(line.contains(" INFO "), "{line}");
    assert_attributed(&line);
    assert!(
        line.contains("notification=Cease/Administrative Shutdown"),
        "{line}"
    );
}

/// Every line from the session's task is in its span, whatever its level: a
/// line this test did not choose (the session's own DEBUG lines) carries the
/// peer too.
#[tokio::test(flavor = "current_thread")]
async fn every_line_from_the_session_task_is_in_its_span() {
    let (buffer, _guard) = capture();
    let (mock, mut peer) = MockTransport::pair();
    let mut handle = spawn_with(config(), mock);
    handle.start().await;
    complete_handshake(&mut handle, &mut peer, peer_open_from(64496)).await;
    handle
        .stop_sender()
        .send(SessionCommand::Stop)
        .await
        .unwrap();
    let _ = expect_terminated(&mut handle, Duration::from_secs(1)).await;

    let text = buffer.text();
    let lines: Vec<&str> = text.lines().collect();
    assert!(!lines.is_empty(), "nothing was logged");
    for line in lines {
        assert!(
            line.contains("session{peer=192.0.2.1 peer_as=64496}"),
            "a line outside the session's span: {line}\n{text}"
        );
    }
}

/// The span is at ERROR, so that a filter that lets any line through enables
/// it: the daemon's default filter is WARN, and a span at INFO would be off
/// there, leaving its WARN lines without the peer (ADR-079).
#[test]
fn the_session_span_is_at_error_level() {
    let (_buffer, _guard) = capture();
    let span = session_span(&config());
    let metadata = span.metadata().expect("the span is enabled");
    assert_eq!(*metadata.level(), tracing::Level::ERROR);
    assert_eq!(metadata.name(), "session");
}

/// RFC 8538 §3.1: a Hard Reset's data is the code, subcode and data of the
/// NOTIFICATION it replaces. It is as administrative as that one: a stop
/// asked for is INFO, a limit (Maximum Number of Prefixes Reached, RFC 4486
/// §4) or an error is WARN, and one that carries nothing is WARN.
#[test]
fn a_hard_reset_is_judged_by_the_notification_it_carries() {
    let carrying = |error: NotificationError| {
        NotificationMessage {
            error,
            data: vec![],
        }
        .into_hard_reset()
    };
    assert!(crate::transport::administrative(&carrying(
        NotificationError::Cease(CeaseError::AdministrativeShutdown)
    )));
    assert!(crate::transport::administrative(&carrying(
        NotificationError::Cease(CeaseError::PeerDeconfigured)
    )));
    assert!(!crate::transport::administrative(&carrying(
        NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached)
    )));
    assert!(!crate::transport::administrative(&carrying(
        NotificationError::HoldTimerExpired
    )));
    assert!(!crate::transport::administrative(&NotificationMessage {
        error: NotificationError::Cease(CeaseError::HardReset),
        data: vec![],
    }));
}

/// Codex review of #492: a collision candidate (RFC 4271 §6.8) that answers
/// our OPEN with a NOTIFICATION is logged as the session's own connection
/// would be, at WARN, marked as the candidate's. Of RFC 4271 §8.2.2
/// `OpenSent`'s replies, a version error (Event 24) sends nothing, and any
/// other NOTIFICATION (Event 25) gets FSM Error, RFC 6608 §4 subcode 1
/// ("Receive Unexpected Message in `OpenSent` State"), itself an error, so
/// WARN. WARN is shown by the daemon's default filter, which enables
/// `ironbgpd::session` at INFO (ADR-079); the capture here is at WARN.
#[tokio::test]
async fn a_collision_candidates_notifications_are_logged_at_warn() {
    let cases = [
        (
            NotificationMessage {
                error: NotificationError::OpenMessage(OpenMsgError::UnsupportedVersionNumber),
                data: vec![0, 3],
            },
            "notification=OPEN Message Error/Unsupported Version Number",
            None,
        ),
        (
            NotificationMessage {
                error: NotificationError::Cease(CeaseError::ConnectionRejected),
                data: vec![],
            },
            "notification=Cease/Connection Rejected",
            Some(
                "notification=Finite State Machine Error/Receive Unexpected Message in OpenSent State",
            ),
        ),
    ];
    for (received, received_name, reply_name) in cases {
        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        super::failed_connection_log::guard_interest();
        let _guard = tracing::subscriber::set_default(subscriber);

        let (handle, _existing_peer) = spawn_to_open_confirm(Ipv4Addr::new(10, 0, 0, 2)).await;
        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();
        expect_our_open_on_candidate(&mut candidate_peer).await;
        candidate_peer
            .send(BgpMessage::Notification(received))
            .await
            .unwrap();
        // The candidate is closed once both lines are written.
        let rest = tokio::time::timeout(Duration::from_secs(1), async {
            while candidate_peer.recv().await.is_some() {}
        })
        .await;
        assert!(rest.is_ok(), "the candidate was never closed");

        let line = buffer.line("NOTIFICATION received");
        assert!(line.contains(" WARN "), "{line}");
        assert!(line.contains(SESSION_LOG_TARGET), "{line}");
        assert!(line.contains("session{peer=127.0.0.1"), "{line}");
        assert!(
            line.contains("connection=\"collision_candidate\""),
            "{line}"
        );
        assert!(line.contains(received_name), "{line}");
        assert!(
            !line.contains("fsm_state"),
            "the session's state is not the candidate's: {line}"
        );
        match reply_name {
            Some(reply_name) => {
                let line = buffer.line("NOTIFICATION sent");
                assert!(line.contains(" WARN "), "{line}");
                assert!(
                    line.contains("connection=\"collision_candidate\""),
                    "{line}"
                );
                assert!(line.contains(reply_name), "{line}");
            }
            None => assert!(
                !buffer.text().contains("NOTIFICATION sent"),
                "RFC 4271 §8.2.2 Event 24 sends nothing:\n{}",
                buffer.text()
            ),
        }
        drop(handle);
    }
}

/// The session's own lines have no `connection` field: it marks a candidate's.
#[tokio::test(flavor = "current_thread")]
async fn the_sessions_own_notification_lines_have_no_connection_field() {
    let (buffer, _guard) = capture();
    let (mock, mut peer) = MockTransport::pair();
    let mut handle = spawn_with(config(), mock);
    handle.start().await;
    complete_handshake(&mut handle, &mut peer, peer_open_from(64496)).await;
    peer.recv_tx
        .send(Ok(BgpMessage::Notification(NotificationMessage {
            error: NotificationError::HoldTimerExpired,
            data: vec![],
        })))
        .unwrap();
    let _ = expect_terminated(&mut handle, Duration::from_secs(1)).await;
    let line = buffer.line("NOTIFICATION received");
    assert!(!line.contains("connection="), "{line}");
    assert!(line.contains("fsm_state=Established"), "{line}");
}

/// A candidate whose OPEN fails validation is answered on that connection
/// (RFC 4271 §6.2: "If the Autonomous System field of the OPEN message is
/// unacceptable, then the Error Subcode MUST be set to Bad Peer AS"), and
/// that NOTIFICATION is logged as the candidate's, at WARN. The test
/// configuration expects AS 65002; the candidate says 64511.
#[tokio::test]
async fn a_rejected_candidates_open_error_is_logged_at_warn() {
    let buffer = Buffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    super::failed_connection_log::guard_interest();
    let _guard = tracing::subscriber::set_default(subscriber);

    let (handle, _existing_peer) = spawn_to_open_confirm(Ipv4Addr::new(10, 0, 0, 2)).await;
    let (incoming, mut candidate_peer) = candidate_pair().await;
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(incoming))
        .await
        .unwrap();
    expect_our_open_on_candidate(&mut candidate_peer).await;
    candidate_peer.send(peer_open_from(64511)).await.unwrap();
    expect_candidate_closed_with(
        &mut candidate_peer,
        NotificationError::OpenMessage(OpenMsgError::BadPeerAs),
    )
    .await;

    let line = buffer.line("NOTIFICATION sent");
    assert!(line.contains(" WARN "), "{line}");
    assert!(
        line.contains("connection=\"collision_candidate\""),
        "{line}"
    );
    assert!(
        line.contains("notification=OPEN Message Error/Bad Peer AS"),
        "{line}"
    );
    drop(handle);
}
