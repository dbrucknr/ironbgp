//! Issue #219: a NOTIFICATION that has arrived decides how the session ended,
//! also when a write fails before it is read.
//!
//! RFC 4724 §4: "the normal BGP procedures MUST be followed when the TCP
//! session terminates due to the sending or receiving of a BGP NOTIFICATION
//! message." A peer that sends one closes the connection behind it, so the
//! next write fails (RFC 4271 §8.2.2, Event 18) while it waits in the socket.
//! Taken for a lost connection, the session would have the peer's routes kept.
//!
//! The session reads before it writes UPDATEs, so to have it write first the
//! tests stop it reading, as it does while its consumer is behind.

use std::sync::Mutex;

use super::*;

/// More than the session's event channel holds.
const UPDATES: usize = 100;

/// Where a write fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fails {
    /// When an UPDATE of the daemon's is queued.
    Queuing,
    /// When it is written.
    Writing,
    /// The same, after the socket was full for a moment.
    Later,
    /// When a message of the FSM's own is written: a KEEPALIVE.
    Keepalive,
    /// When a ROUTE-REFRESH the daemon asked for is written.
    RouteRefresh,
}

const EVERY_FAILURE: [Fails; 5] = [
    Fails::Queuing,
    Fails::Writing,
    Fails::Later,
    Fails::Keepalive,
    Fails::RouteRefresh,
];

struct Failing(MockReader, Arc<Mutex<Option<Fails>>>);

struct FailingWriter {
    fails: Arc<Mutex<Option<Fails>>>,
    polled: bool,
}

impl BgpTransport for Failing {
    type Reader = MockReader;
    type Writer = FailingWriter;

    fn into_split(self) -> (MockReader, FailingWriter) {
        let writer = FailingWriter {
            fails: self.1,
            polled: false,
        };
        (self.0, writer)
    }
}

impl BgpWriter for FailingWriter {
    fn queue(&mut self, _: BgpMessage) -> io::Result<usize> {
        if *self.fails.lock().unwrap() == Some(Fails::Queuing) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(1)
    }

    async fn flush(&mut self) -> io::Result<MessagesWritten> {
        let fails = *self.fails.lock().unwrap();
        if fails.is_none() {
            return Ok(MessagesWritten(1));
        }
        if fails == Some(Fails::Later) && !std::mem::replace(&mut self.polled, true) {
            std::future::pending::<()>().await;
        }
        Err(io::ErrorKind::BrokenPipe.into())
    }
}

fn reset() -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(CeaseError::AdministrativeReset),
        data: vec![],
    }
}

/// How the session ends when `unread` has arrived and then a write fails.
async fn ends_with(
    fails: Fails,
    unread: Vec<Result<BgpMessage, FramingError>>,
) -> TerminationReason {
    let (tx, rx) = mpsc::unbounded_channel();
    let switch = Arc::new(Mutex::new(None));
    let mut handle = spawn_with(test_config(), Failing(MockReader(rx), Arc::clone(&switch)));
    handle.start().await;
    tx.send(Ok(peer_open())).unwrap();
    tx.send(Ok(BgpMessage::Keepalive)).unwrap();
    let Some(SessionEvent::Established(info)) = handle.next_event().await else {
        panic!("not Established");
    };
    for _ in 0..UPDATES {
        tx.send(Ok(BgpMessage::Update(announcement()))).unwrap();
    }
    tokio::time::sleep(Duration::from_secs(1)).await;

    for msg in unread {
        tx.send(msg).unwrap();
    }
    *switch.lock().unwrap() = Some(fails);
    let updates = info.updates.unwrap().sender.0;
    match fails {
        Fails::Queuing | Fails::Writing | Fails::Later => {
            updates.send(announcement()).await.unwrap();
        }
        Fails::RouteRefresh => {
            let family = ironbgp_types::AfiSafi::IPV4_UNICAST;
            let refresh = crate::message::RouteRefreshMessage::new(family);
            handle.send_route_refresh(refresh).await;
        }
        Fails::Keepalive => {}
    }
    // Past the KeepaliveTimer (30 s), short of the HoldTimer (90 s).
    tokio::time::sleep(Duration::from_secs(40)).await;
    loop {
        match handle.next_event().await {
            Some(SessionEvent::Terminated(reason)) => return reason,
            Some(SessionEvent::RouteUpdate(_)) => {}
            other => panic!("{other:?}"),
        }
    }
}

/// Whatever the write was, and also behind messages that arrived before it.
#[tokio::test(start_paused = true)]
async fn a_received_notification_decides_the_reason_when_a_write_fails_first() {
    let mut wrong = vec![];
    for fails in EVERY_FAILURE {
        let unread = vec![
            Ok(BgpMessage::Keepalive),
            Ok(BgpMessage::Update(announcement())),
            Ok(BgpMessage::Notification(reset())),
        ];
        let reason = ends_with(fails, unread).await;
        if reason != TerminationReason::Notification(reset()) {
            wrong.push((fails, reason));
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// The control: with none received the connection failed, and that is all.
#[tokio::test(start_paused = true)]
async fn other_unread_messages_do_not_change_the_reason() {
    for fails in EVERY_FAILURE {
        let unread = vec![
            Ok(BgpMessage::Keepalive),
            Ok(BgpMessage::Update(announcement())),
        ];
        assert_eq!(
            ends_with(fails, unread).await,
            TerminationReason::Unclean,
            "{fails:?}"
        );
    }
}

/// RFC 4724 §4 again: one was received, however little of it can be read.
#[tokio::test(start_paused = true)]
async fn an_unread_malformed_notification_decides_the_reason_too() {
    let mut frame = bytes::BytesMut::from(&[0xff; 16][..]);
    // Length 20, type NOTIFICATION, and an Error Code without a Subcode.
    frame.extend_from_slice(&[0, 20, 3, 6]);
    let decode = || {
        let mut frame = frame.clone();
        tokio_util::codec::Decoder::decode(&mut crate::framing::BgpCodec::new(), &mut frame)
            .expect_err("it is malformed")
    };
    for fails in EVERY_FAILURE {
        let reason = ends_with(fails, vec![Err(decode())]).await;
        assert!(
            matches!(
                &reason,
                TerminationReason::Notification(n)
                    if n.error == NotificationError::Cease(CeaseError::Unknown(0))
            ),
            "{fails:?}: {reason:?}"
        );
    }
}

/// A peer that can still send, and never pauses, does not hold the session.
#[test]
fn a_peer_that_never_stops_sending_is_given_up_on() {
    struct Endless(usize);
    impl BgpReader for Endless {
        async fn recv(&mut self) -> Option<Result<BgpMessage, FramingError>> {
            self.0 += 1;
            Some(Ok(BgpMessage::Keepalive))
        }
    }
    let mut reader = Endless(0);
    assert!(crate::transport::unread_notification(&mut reader).is_none());
    assert_eq!(reader.0, crate::transport::MAX_UNREAD_MESSAGES);
}

/// Over TCP: the peer sends its NOTIFICATION and resets the connection. The
/// kernel keeps what had arrived, and fails the next write.
#[tokio::test]
async fn a_notification_followed_by_a_tcp_reset_is_not_lost() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (ours, theirs) = tokio::join!(TcpStream::connect(addr), listener.accept());
    let theirs = theirs.unwrap().0;
    let socket = socket2::SockRef::from(&theirs).try_clone().unwrap();
    let mut peer = FramedBgpTransport::from_stream(theirs);
    let mut handle = spawn_with(
        test_config(),
        FramedBgpTransport::from_stream(ours.unwrap()),
    );
    handle.start().await;
    peer.send(peer_open()).await.unwrap();
    peer.send(BgpMessage::Keepalive).await.unwrap();
    let Some(SessionEvent::Established(info)) = handle.next_event().await else {
        panic!("not Established");
    };
    for _ in 0..UPDATES {
        peer.send(BgpMessage::Update(announcement())).await.unwrap();
    }
    // With its event channel full, the session reads one more UPDATE at most
    // before it stops: the NOTIFICATION, behind the rest, stays unread until
    // the write fails.
    let events = &handle.event_rx;
    assert!(events.max_capacity() + 1 < UPDATES);
    tokio::time::timeout(Duration::from_secs(10), async {
        while events.len() < events.max_capacity() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the session kept reading");
    peer.send(BgpMessage::Notification(reset())).await.unwrap();
    socket.set_linger(Some(Duration::ZERO)).unwrap();
    drop(socket);
    drop(peer);

    let updates = info.updates.unwrap().sender.0;
    updates.send(announcement()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), updates.closed())
        .await
        .expect("the write did not fail");
    loop {
        match handle.next_event().await {
            Some(SessionEvent::Terminated(reason)) => {
                assert_eq!(reason, TerminationReason::Notification(reset()));
                return;
            }
            Some(SessionEvent::RouteUpdate(_)) => {}
            other => panic!("{other:?}"),
        }
    }
}
