//! Shutdown waits for retired sessions' connections to finish closing, all at
//! once, until a grace before the shutdown deadline (ADR-058, #344; ADR-075).
//!
//! A retired session has written its NOTIFICATION and ended its sending
//! direction; its connection is then read until the peer ends its own (RFC
//! 9293 §3.6.1: "a host is permitted to continue sending data in the open
//! direction on a half-closed connection", and closing with data "received
//! after CLOSE is called" SHOULD reset it, which loses what was not yet sent).
//! The NOTIFICATION is what the peer's Graceful Restart decision turns on:
//! RFC 4724 §4.2 retains our routes as stale on a bare TCP loss, RFC 8538
//! §3.2 removes them on a Hard Reset, and §4 retains them on any other
//! NOTIFICATION once "N" was exchanged. The NOTIFICATION each mode sends is
//! `shutdown::policy`'s; these tests check it arrives.
//!
//! The real-TCP tests drive real session tasks against a slow peer that keeps
//! sending until it has read to the end of our side, through the production
//! shutdown sequence (`coordinator::shut_down` over `DaemonSessions`). The
//! paused-clock tests use a mock connection, so the deadline arithmetic is
//! exact.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures::StreamExt;
use ironbgp_session::{
    framing::{BgpCodec, FramingError},
    message::{
        AsnWidth, BgpMessage, Capability, CeaseError, GracefulRestartFamily, NotificationError,
        NotificationMessage, OpenMessage, PathAttribute, UpdateMessage, decode_shutdown_message,
    },
    transport::{
        self, BgpReader, BgpTransport, BgpWriter, CloseDrains, MessagesWritten, SessionCommand,
        SessionConfig, SessionEvent, SessionHandle,
    },
};
use ironbgp_types::{AfiSafi, AsPath, Asn, Nlri, Origin};
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use tokio::{
    io::AsyncWriteExt,
    net::TcpSocket,
    sync::{RwLock, mpsc, oneshot},
    time::Instant,
};
use tokio_util::codec::FramedRead;

use super::{
    DaemonState, build_local_capabilities,
    event_loop::forward_events,
    gr_local::LocalRestartBits,
    shutdown::{DaemonSessions, KernelRoutes},
};
use crate::shutdown::{
    ShutdownDeadline, ShutdownMessage, ShutdownMode,
    coordinator::{Closed, GRACE, Management, Report, shut_down},
    policy::Ending,
};

const LOCAL_AS: u32 = 65001;
const PEER_AS: u32 = 65002;
const STEP: Duration = Duration::from_secs(20);
/// RFC 8538 §2: the "N" bit in the Restart Flags.
const N_BIT: u8 = 0x04;
const PEER_RECEIVE_BUFFER: u32 = 4 * 1024;
/// The slow peer's time per message read.
const READ_PACE: Duration = Duration::from_millis(10);
/// The session's close deadline (`CLOSE_FLUSH_TIMEOUT`).
const CLOSE_DEADLINE: Duration = Duration::from_secs(5);
const REASON: &str = "maintenance window 02:00";
const EXPIRED: &str = "ironbgp_session_close_drain_expired_total";

/// The part of `deadline` the drains are held to: all of it less the grace.
fn drains_share(deadline: ShutdownDeadline) -> Duration {
    deadline.total().checked_sub(GRACE).unwrap()
}

struct NoManagement;

impl Management for NoManagement {
    fn refuse_mutations(&self) {}
}

/// The whole stop, as `bootstrap` runs it, with no kernel routes.
async fn stop(
    sessions: &DaemonSessions,
    mode: ShutdownMode,
    message: Option<&ShutdownMessage>,
    deadline: ShutdownDeadline,
) -> Report {
    shut_down(
        deadline,
        Ending::Stop { mode, message },
        &NoManagement,
        sessions,
        &KernelRoutes(None),
    )
    .await
}

fn expired_count(snapshotter: &Snapshotter) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == EXPIRED)
        .map(|(.., value)| match value {
            DebugValue::Counter(n) => n,
            other => panic!("{EXPIRED} is not a counter: {other:?}"),
        })
        .sum()
}

fn daemon_sessions(
    senders: Vec<(IpAddr, mpsc::Sender<SessionCommand>)>,
    events: mpsc::Receiver<(IpAddr, SessionEvent)>,
    close_drains: CloseDrains,
) -> DaemonSessions {
    let state = DaemonState::new(
        LOCAL_AS,
        Ipv4Addr::new(192, 0, 2, 254),
        None,
        None,
        None,
        &[],
        HashMap::new(),
        vec![],
    );
    let (commands, _) = mpsc::channel(1);
    DaemonSessions {
        state: Arc::new(RwLock::new(state)),
        sessions: Arc::new(Mutex::new(senders.into_iter().collect())),
        incoming: Arc::new(RwLock::new(HashMap::new())),
        commands,
        event_loop: Mutex::new(None),
        events: tokio::sync::Mutex::new(Some(events)),
        close_drains,
    }
}

fn session_config(peer_addr: std::net::SocketAddr, close_drains: CloseDrains) -> SessionConfig {
    SessionConfig {
        ttl: ironbgp_session::transport::ttl::SessionTtl::OsDefault,
        close_drains,
        local_as: LOCAL_AS,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        idle_hold: transport::IdleHoldPolicy::default(),
        connect_retry_time: Duration::from_secs(60),
        send_hold_time: ironbgp_session::fsm::SendHoldTime::RECOMMENDED,
        capabilities: build_local_capabilities(
            LOCAL_AS,
            120,
            LocalRestartBits::RE_ESTABLISHING,
            None,
        ),
        required_capabilities: vec![],
        peer_as: Some(PEER_AS),
        confederation_member: false,
        public_as: LOCAL_AS,
        peer_addr,
        tcp_md5: None,
    }
}

/// An UPDATE of about 3.6 KB: 900 /24s.
fn big_update(n: u32) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(LOCAL_AS)])),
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

/// What the slow peer read.
#[derive(Debug)]
struct Read {
    update_bytes: usize,
    notification: Option<NotificationMessage>,
    /// `None` for a clean end of the stream, else the error.
    end: Option<String>,
}

/// One Established session over real TCP, whose UPDATE queue is full and
/// whose peer is not reading yet, then closed by `DaemonSessions::close` in
/// `mode`. The peer keeps sending KEEPALIVEs every few milliseconds, as a peer
/// in the middle of its own table dump keeps sending, until it has read our
/// side to its end; meanwhile it reads slowly.
#[allow(clippy::too_many_lines)] // one scenario: establish, fill, shut down, read
async fn shut_down_behind_unread_updates(mode: ShutdownMode) -> (Read, Closed) {
    let drains = CloseDrains::new();
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(PEER_RECEIVE_BUFFER).unwrap();
    socket.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let listener = socket.listen(1).unwrap();
    let mut handle = transport::spawn(session_config(
        listener.local_addr().unwrap(),
        drains.clone(),
    ));
    handle.start().await;
    let (stream, _) = tokio::time::timeout(STEP, listener.accept())
        .await
        .expect("the session never dialled")
        .unwrap();
    let (r, mut w) = stream.into_split();
    let mut reader = FramedRead::new(r, BgpCodec::new());
    let open = reader.next().await.unwrap().unwrap();
    assert!(matches!(open, BgpMessage::Open(_)), "{open:?}");
    // The peer offers Graceful Restart with "N" (RFC 8538 §2), as ours does.
    let peer_open = BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: u16::try_from(PEER_AS).unwrap(),
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: vec![
            Capability::FourByteAsn(PEER_AS),
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::GracefulRestart {
                restart_flags: N_BIT,
                restart_time: 120,
                families: vec![GracefulRestartFamily {
                    afi_safi: AfiSafi::IPV4_UNICAST,
                    forwarding_preserved: true,
                }],
            },
        ],
    });
    w.write_all(&peer_open.encode()).await.unwrap();
    let ack = reader.next().await.unwrap().unwrap();
    assert!(matches!(ack, BgpMessage::Keepalive), "{ack:?}");
    w.write_all(&BgpMessage::Keepalive.encode()).await.unwrap();
    let updates = loop {
        if let SessionEvent::Established(info) = tokio::time::timeout(STEP, handle.next_event())
            .await
            .expect("no Established")
            .expect("the session ended")
        {
            break info.updates.expect("an UPDATE queue").sender;
        }
    };
    let mut n = 0;
    let mut idle_rounds = 0;
    while idle_rounds < 5 {
        let mut queued = false;
        while updates.0.try_send(big_update(n)).is_ok() {
            n += 1;
            queued = true;
        }
        idle_rounds = if queued { 0 } else { idle_rounds + 1 };
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // The peer speaks until it has read our side to its end, then ends its
    // own. Its KEEPALIVEs keep arriving after our half-close.
    let (done_reading, mut stop_speaking) = oneshot::channel::<()>();
    let speaking = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_speaking => break,
                () = tokio::time::sleep(Duration::from_millis(5)) => {
                    if w.write_all(&BgpMessage::Keepalive.encode()).await.is_err() {
                        break;
                    }
                }
            }
        }
        // Ends the peer's side.
        drop(w);
    });
    let reading = tokio::spawn(async move {
        let mut read = Read {
            update_bytes: 0,
            notification: None,
            end: None,
        };
        loop {
            tokio::time::sleep(READ_PACE).await;
            match tokio::time::timeout(STEP, reader.next())
                .await
                .expect("the connection neither delivered nor ended")
            {
                Some(Ok(BgpMessage::Update(u))) if read.notification.is_none() => {
                    read.update_bytes += 4 * u.announced.len();
                }
                Some(Ok(BgpMessage::Notification(n))) if read.notification.is_none() => {
                    read.notification = Some(n);
                }
                Some(Ok(other)) => panic!("unexpected {other:?} after {read:?}"),
                Some(Err(e)) => {
                    read.end = Some(e.to_string());
                    break;
                }
                None => break,
            }
        }
        let _ = done_reading.send(());
        read
    });

    let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
    let commands = handle.stop_sender();
    let (events_tx, events_rx) = mpsc::channel(64);
    tokio::spawn(forward_events(handle, peer, events_tx));
    let sessions = daemon_sessions(vec![(peer, commands)], events_rx, drains.clone());
    let message = ShutdownMessage::try_from(REASON.to_owned()).unwrap();
    let report = stop(&sessions, mode, Some(&message), ShutdownDeadline::default()).await;
    let closed = report.sessions.expect("the sessions step ran out of time");

    let read = reading.await.unwrap();
    speaking.await.unwrap();
    assert!(
        read.update_bytes > 4 * PEER_RECEIVE_BUFFER as usize,
        "precondition: the NOTIFICATION was not behind unread UPDATEs: {read:?}"
    );
    (read, closed)
}

fn assert_intact(read: &Read, closed: Closed) {
    assert_eq!(
        read.end, None,
        "the connection did not end cleanly: {read:?}"
    );
    assert_eq!(
        closed,
        Closed {
            clean: 1,
            undelivered: 0,
            outstanding: 0,
            unconfirmed: 0,
        },
        "{read:?}"
    );
}

/// `withdraw` with "N" exchanged: a Hard Reset carrying the Cease (RFC 8538
/// §3.1), so that the peer removes our routes (§3.2). It must arrive whole
/// although the peer kept sending after our half-close; lost, the peer would
/// keep our routes as stale (RFC 4724 §4.2).
#[tokio::test]
async fn withdraw_shutdown_delivers_the_hard_reset_to_a_slow_peer_that_keeps_sending() {
    let (read, closed) = shut_down_behind_unread_updates(ShutdownMode::Withdraw).await;
    let hard_reset = read.notification.as_ref().expect("no NOTIFICATION arrived");
    assert_eq!(
        hard_reset.error,
        NotificationError::Cease(CeaseError::HardReset),
        "{read:?}"
    );
    // Cease (6), Administrative Shutdown (2), then its data.
    assert_eq!(hard_reset.data[..2], [6, 2], "{read:?}");
    assert_eq!(
        decode_shutdown_message(&hard_reset.data[2..]).as_deref(),
        Some(REASON)
    );
    assert_intact(&read, closed);
}

/// `retain` with "N" exchanged: the plain Cease, which has the peer retain
/// (RFC 8538 §4). It must arrive whole too: a reset in its place reads the
/// same to the peer here, but not to one without "N" (RFC 4724 §4), and the
/// operator's reason would be lost.
#[tokio::test]
async fn retain_shutdown_delivers_the_cease_to_a_slow_peer_that_keeps_sending() {
    let (read, closed) = shut_down_behind_unread_updates(ShutdownMode::Retain).await;
    let cease = read.notification.as_ref().expect("no NOTIFICATION arrived");
    assert_eq!(
        cease.error,
        NotificationError::Cease(CeaseError::AdministrativeShutdown),
        "{read:?}"
    );
    assert_eq!(
        decode_shutdown_message(&cease.data).as_deref(),
        Some(REASON)
    );
    assert_intact(&read, closed);
}

// ── Paused clock ─────────────────────────────────────────────────────────────

/// A connection that takes everything written at once and whose peer ends
/// its side only when told.
struct Held {
    inbound: mpsc::UnboundedReceiver<()>,
    alive: Arc<AtomicBool>,
}

struct HeldWriter {
    queued: usize,
}

struct HeldTransport(Held);

/// The remote end of a [`Held`] connection.
struct HeldPeer {
    end: Option<mpsc::UnboundedSender<()>>,
    alive: Arc<AtomicBool>,
}

impl HeldPeer {
    fn end(&mut self) {
        self.end = None;
    }
}

fn held() -> (HeldTransport, HeldPeer) {
    let (tx, rx) = mpsc::unbounded_channel();
    let alive = Arc::new(AtomicBool::new(true));
    (
        HeldTransport(Held {
            inbound: rx,
            alive: Arc::clone(&alive),
        }),
        HeldPeer {
            end: Some(tx),
            alive,
        },
    )
}

impl Drop for Held {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
    }
}

impl BgpTransport for HeldTransport {
    type Reader = Held;
    type Writer = HeldWriter;
    fn into_split(self) -> (Held, HeldWriter) {
        (self.0, HeldWriter { queued: 0 })
    }
}

impl BgpReader for Held {
    async fn recv(&mut self) -> Option<Result<BgpMessage, FramingError>> {
        // The peer never answers our OPEN: the session stays in OpenSent.
        std::future::pending().await
    }

    async fn discard_until_closed(&mut self) {
        while self.inbound.recv().await.is_some() {}
    }
}

impl BgpWriter for HeldWriter {
    fn queue(&mut self, _msg: BgpMessage) -> io::Result<usize> {
        self.queued += 1;
        Ok(1)
    }

    async fn flush(&mut self) -> io::Result<MessagesWritten> {
        Ok(MessagesWritten(std::mem::take(&mut self.queued)))
    }

    fn set_asn_width(&mut self, _: AsnWidth) {}
}

/// `count` sessions over [`Held`] connections, each with our OPEN written, so
/// that closing one writes a NOTIFICATION. Their events go to the returned
/// channel, as the event loop would hand them to shutdown.
async fn held_sessions(
    count: u8,
    drains: &CloseDrains,
) -> (
    Vec<(IpAddr, mpsc::Sender<SessionCommand>)>,
    Vec<HeldPeer>,
    mpsc::Receiver<(IpAddr, SessionEvent)>,
) {
    let (events_tx, events_rx) = mpsc::channel(64);
    let (mut senders, mut peers) = (Vec::new(), Vec::new());
    for i in 0..count {
        let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10 + i));
        let (transport, remote) = held();
        let handle = transport::spawn_with(
            session_config((peer, 179).into(), drains.clone()),
            transport,
        );
        handle.start().await;
        senders.push((peer, handle.stop_sender()));
        peers.push(remote);
        tokio::spawn(forward_events(handle, peer, events_tx.clone()));
    }
    // Every session takes its start and writes its OPEN.
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    (senders, peers, events_rx)
}

/// Four peers that never end their side: shutdown waits for their drains
/// together, until a grace before the shutdown deadline, and not a moment
/// longer (ADR-075). That is past both the sessions' share (2.5 s) and each
/// drain's own close deadline (5 s from its close), which the held deadline
/// replaces; one after another they would take 4 x 4.75 s. Each expiry is
/// logged and counted (`ironbgp_session_close_drain_expired_total`), the
/// stop reports them as `unconfirmed`, and the stop is still complete (every
/// NOTIFICATION was written) but an unconfirmed withdrawal: exit status 3.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn shutdown_waits_for_held_drains_together_until_a_grace_before_the_deadline() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);

    let drains = CloseDrains::new();
    let (senders, peers, events) = held_sessions(4, &drains).await;
    let sessions = daemon_sessions(senders, events, drains.clone());
    let deadline = ShutdownDeadline::try_from(10).unwrap();
    let start = Instant::now();

    // Control: a moment before the held deadline every drain still holds its
    // connection, although the sessions' share and each drain's own close
    // deadline have passed.
    let watch = {
        let drains = drains.clone();
        let alive: Vec<_> = peers.iter().map(|p| Arc::clone(&p.alive)).collect();
        tokio::spawn(async move {
            tokio::time::sleep_until(start + drains_share(deadline) - Duration::from_millis(1))
                .await;
            (
                drains.in_progress(),
                alive.iter().all(|a| a.load(Ordering::SeqCst)),
            )
        })
    };
    let report = stop(&sessions, ShutdownMode::Withdraw, None, deadline).await;

    assert_eq!(
        report.elapsed,
        drains_share(deadline),
        "not bounded by the held deadline"
    );
    assert!(
        deadline.sessions_budget() < drains_share(deadline)
            && CLOSE_DEADLINE < drains_share(deadline),
        "precondition: the held deadline outlasts the sessions' share and the close deadline"
    );
    assert_eq!(watch.await.unwrap(), (4, true));
    assert_eq!(
        report.sessions,
        Some(Closed {
            clean: 4,
            undelivered: 0,
            outstanding: 0,
            unconfirmed: 4,
        })
    );
    assert!(report.complete(), "{report:?}");
    assert!(report.unconfirmed_withdrawal(), "{report:?}");
    assert_eq!(expired_count(&snapshotter), 4);
    assert_eq!(drains.in_progress(), 0);
    assert!(peers.iter().all(|p| !p.alive.load(Ordering::SeqCst)));
}

/// The control: four peers that end their side after 1 s. Shutdown waits for
/// them, together, and returns then, with every close confirmed and nothing
/// counted.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn shutdown_returns_once_every_peer_has_ended_its_side() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);

    let drains = CloseDrains::new();
    let (senders, mut peers, events) = held_sessions(4, &drains).await;
    let sessions = daemon_sessions(senders, events, drains.clone());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        for peer in &mut peers {
            peer.end();
        }
    });

    let report = stop(
        &sessions,
        ShutdownMode::Withdraw,
        None,
        ShutdownDeadline::default(),
    )
    .await;

    assert_eq!(report.elapsed, Duration::from_secs(1));
    assert_eq!(
        report.sessions,
        Some(Closed {
            clean: 4,
            undelivered: 0,
            outstanding: 0,
            unconfirmed: 0,
        })
    );
    assert!(report.complete() && !report.unconfirmed_withdrawal());
    assert_eq!(drains.in_progress(), 0);
    assert_eq!(expired_count(&snapshotter), 0);
}

/// A peer that ends its side after the session's own close deadline (5 s
/// from its close) but before the held one: the hold, not the close
/// deadline, decides, so its close is confirmed. Control for the hold: the
/// same peer with no hold (a removal, not a stop) expires at 5 s.
#[tokio::test(start_paused = true)]
async fn the_held_deadline_outlasts_the_close_deadline() {
    let drains = CloseDrains::new();
    let (senders, mut peers, events) = held_sessions(1, &drains).await;
    let sessions = daemon_sessions(senders, events, drains.clone());
    let late = CLOSE_DEADLINE + Duration::from_secs(2);
    tokio::spawn(async move {
        tokio::time::sleep(late).await;
        peers[0].end();
    });
    let report = stop(
        &sessions,
        ShutdownMode::Withdraw,
        None,
        ShutdownDeadline::try_from(10).unwrap(),
    )
    .await;
    assert_eq!(report.elapsed, late);
    assert_eq!(report.sessions.map(|s| s.unconfirmed), Some(0));
    assert_eq!(drains.expired(), 0);

    // Control: no hold.
    let unheld = CloseDrains::new();
    let (mut removed, _peers, mut removed_events) = held_sessions(1, &unheld).await;
    let (_, commands) = removed.pop().unwrap();
    let closed_at = Instant::now();
    commands.send(SessionCommand::Stop).await.unwrap();
    commands.send(SessionCommand::Retire).await.unwrap();
    while let Some((_, event)) = removed_events.recv().await {
        if matches!(event, SessionEvent::Retired(_)) {
            break;
        }
    }
    unheld.wait().await;
    assert_eq!(Instant::now() - closed_at, CLOSE_DEADLINE);
    assert_eq!(unheld.expired(), 1);
}

/// A peer removed before the shutdown: its session has retired and left the
/// registry, but its connection is still draining. Shutdown holds and waits
/// for it too, and reports it when it does not end in time.
#[tokio::test(start_paused = true)]
async fn shutdown_waits_for_the_drain_of_a_peer_removed_before_it() {
    let drains = CloseDrains::new();
    let (mut removed, _removed_peers, mut removed_events) = held_sessions(1, &drains).await;
    let (_, commands) = removed.pop().unwrap();
    // `RemovePeer`'s two commands.
    commands
        .send(SessionCommand::HardStop(NotificationMessage {
            error: NotificationError::Cease(CeaseError::PeerDeconfigured),
            data: vec![],
        }))
        .await
        .unwrap();
    commands.send(SessionCommand::Retire).await.unwrap();
    while let Some((_, event)) = removed_events.recv().await {
        if matches!(event, SessionEvent::Retired(_)) {
            break;
        }
    }
    assert_eq!(drains.in_progress(), 1, "control: the removed peer's drain");

    let (_, events) = mpsc::channel(1);
    let sessions = daemon_sessions(vec![], events, drains.clone());
    let deadline = ShutdownDeadline::try_from(10).unwrap();
    let report = stop(&sessions, ShutdownMode::Withdraw, None, deadline).await;

    assert_eq!(report.elapsed, drains_share(deadline));
    assert_eq!(
        report.sessions,
        Some(Closed {
            clean: 0,
            undelivered: 0,
            outstanding: 0,
            unconfirmed: 1,
        })
    );
}

/// A drain that expired before the stop (a peer removed long ago) is not
/// counted against this one.
#[tokio::test(start_paused = true)]
async fn a_drain_that_expired_before_the_stop_is_not_counted() {
    let drains = CloseDrains::new();
    let (mut removed, _removed_peers, mut removed_events) = held_sessions(1, &drains).await;
    let (_, commands) = removed.pop().unwrap();
    commands.send(SessionCommand::Stop).await.unwrap();
    commands.send(SessionCommand::Retire).await.unwrap();
    while let Some((_, event)) = removed_events.recv().await {
        if matches!(event, SessionEvent::Retired(_)) {
            break;
        }
    }
    drains.wait().await;
    assert_eq!(drains.expired(), 1, "control: it expired");

    let (_, events) = mpsc::channel(1);
    let sessions = daemon_sessions(vec![], events, drains.clone());
    let report = stop(
        &sessions,
        ShutdownMode::Withdraw,
        None,
        ShutdownDeadline::default(),
    )
    .await;
    assert_eq!(report.sessions.map(|s| s.unconfirmed), Some(0));
    assert!(!report.unconfirmed_withdrawal());
}

/// `SpawnConfig::close_drains` reaches every session the daemon spawns
/// (`peer_session`, used for static peers, `AddPeer` and replacements), so a
/// removed peer's drain is the one shutdown waits on. Control: a session
/// given its own `CloseDrains` is not seen.
#[tokio::test(start_paused = true)]
async fn the_daemon_hands_its_drains_to_every_session_it_spawns() {
    use super::{capabilities::SpawnConfig, peer_session};
    use crate::daemon::gr_local::{ForwardingState, SessionHistory};

    let daemon_drains = CloseDrains::new();
    let spawn = SpawnConfig {
        close_drains: daemon_drains.clone(),
        local_as: LOCAL_AS,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        graceful_restart_time: 120,
        first_open_restart: crate::daemon::gr_local::RestartState::NotRestarted,
        first_open_forwarding: ForwardingState::Preserved.into(),
        confederation_id: None,
        md5_enforcement: Default::default(),
    };
    let peer = crate::config::PeerConfig {
        ebgp_multihop: None,
        ttl_security_hops: None,
        address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
        port: 179,
        remote_as: PEER_AS,
        import_default: None,
        export_default: None,
        import_default_v6: None,
        md5_password: None,
        is_rr_client: false,
        next_hop_self: false,
        originated_next_hop_v4: Default::default(),
        originated_next_hop_v6: Default::default(),
        hold_time: None,
        shutdown_message: None,
        connect_retry_time: None,
        advertisement_interval: None,
        max_prefixes_v4: None,
        max_prefixes_v6: None,
        max_prefixes_restart: None,
        idle_hold_time: None,
        max_idle_hold_time: None,
        send_rate_limit: None,
        automatic_retry_limit: None,
        role: None,
        confederation_member: false,
        stale_route_time: Default::default(),
        blackhole_authorized_prefixes: None,
    };
    let (config, _) = peer_session(
        &peer,
        &spawn,
        SessionHistory::NeverEstablished,
        crate::daemon::gr_local::Replay::NotCompletedBeforeSessions,
    );

    let own_drains = CloseDrains::new();
    let mut own_config = config.clone();
    own_config.close_drains = own_drains.clone();

    let mut held_open = Vec::new();
    for config in [config, own_config] {
        let (transport, peer) = held();
        held_open.push(peer);
        let mut handle = transport::spawn_with(config, transport);
        handle.start().await;
        let commands = handle.stop_sender();
        commands.send(SessionCommand::Stop).await.unwrap();
        commands.send(SessionCommand::Retire).await.unwrap();
        while handle.next_event().await.is_some() {}
    }
    assert_eq!(daemon_drains.in_progress(), 1);
    assert_eq!(own_drains.in_progress(), 1, "control");
}
