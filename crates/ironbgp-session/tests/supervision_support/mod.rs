//! Mock transport and helpers for the deadline-supervision tests.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use ironbgp_session::framing::FramingError;
use ironbgp_session::message::{BgpMessage, Capability, OpenMessage, PathAttribute, UpdateMessage};
use ironbgp_session::transport::{
    BgpReader, BgpTransport, BgpWriter, DEFAULT_CONNECT_RETRY_TIME, MessagesWritten, SessionConfig,
    SessionEvent, SessionHandle, SpawnedSessionHandle, TimerJitter, spawn_with_jitter,
};
use ironbgp_types::{Nlri, Origin};

/// One message the session wrote, with when it was written and how many
/// inbound messages the session had read by then.
#[derive(Debug, Clone)]
pub struct Sent {
    pub msg: BgpMessage,
    pub at: Instant,
    pub consumed: usize,
}

pub struct MockTransport {
    reader: MockReader,
    writer: MockWriter,
}

pub struct MockReader {
    inbound: mpsc::UnboundedReceiver<Result<BgpMessage, FramingError>>,
    consumed: Arc<AtomicUsize>,
    // Whether `discard_until_closed` reads until the peer closes, as a socket
    // does, rather than return at once (the trait's default).
    drains: bool,
    _alive: Arc<()>,
}

pub struct MockWriter {
    queued: VecDeque<BgpMessage>,
    sent: mpsc::UnboundedSender<Sent>,
    consumed: Arc<AtomicUsize>,
    writable: watch::Receiver<bool>,
    // Messages a peer that is not reading will still take, one at a time.
    credits: Arc<AtomicUsize>,
    broken: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
    shut: Arc<AtomicBool>,
    _alive: Arc<()>,
}

/// The remote end of a [`MockTransport`].
pub struct MockPeer {
    inbound: Option<mpsc::UnboundedSender<Result<BgpMessage, FramingError>>>,
    sent: mpsc::UnboundedReceiver<Sent>,
    consumed: Arc<AtomicUsize>,
    writable: watch::Sender<bool>,
    credits: Arc<AtomicUsize>,
    broken: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
    shut: Arc<AtomicBool>,
    alive: std::sync::Weak<()>,
    log: Mutex<Vec<Sent>>,
}

pub fn mock() -> (MockTransport, MockPeer) {
    mock_with(false)
}

/// A [`mock`] whose closing connection is read until the peer closes it
/// ([`MockPeer::close`]), as a socket's is.
pub fn mock_draining() -> (MockTransport, MockPeer) {
    mock_with(true)
}

fn mock_with(drains: bool) -> (MockTransport, MockPeer) {
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (sent_tx, sent_rx) = mpsc::unbounded_channel();
    let (writable_tx, writable_rx) = watch::channel(true);
    let consumed = Arc::new(AtomicUsize::new(0));
    let credits = Arc::new(AtomicUsize::new(0));
    let alive = Arc::new(());
    let broken = Arc::new(AtomicBool::new(false));
    let aborted = Arc::new(AtomicBool::new(false));
    let shut = Arc::new(AtomicBool::new(false));
    let weak = Arc::downgrade(&alive);
    (
        MockTransport {
            reader: MockReader {
                inbound: in_rx,
                consumed: Arc::clone(&consumed),
                drains,
                _alive: Arc::clone(&alive),
            },
            writer: MockWriter {
                queued: VecDeque::new(),
                sent: sent_tx,
                consumed: Arc::clone(&consumed),
                writable: writable_rx,
                credits: Arc::clone(&credits),
                broken: Arc::clone(&broken),
                aborted: Arc::clone(&aborted),
                shut: Arc::clone(&shut),
                _alive: alive,
            },
        },
        MockPeer {
            inbound: Some(in_tx),
            sent: sent_rx,
            consumed,
            writable: writable_tx,
            credits,
            broken,
            aborted,
            shut,
            alive: weak,
            log: Mutex::new(Vec::new()),
        },
    )
}

impl BgpTransport for MockTransport {
    type Reader = MockReader;
    type Writer = MockWriter;

    fn into_split(self) -> (MockReader, MockWriter) {
        (self.reader, self.writer)
    }
}

impl BgpReader for MockReader {
    async fn recv(&mut self) -> Option<Result<BgpMessage, FramingError>> {
        let msg = self.inbound.recv().await;
        if msg.is_some() {
            self.consumed.fetch_add(1, Ordering::SeqCst);
        }
        msg
    }

    async fn discard_until_closed(&mut self) {
        if self.drains {
            while self.inbound.recv().await.is_some() {}
        }
    }
}

impl BgpWriter for MockWriter {
    fn queue(&mut self, msg: BgpMessage) -> io::Result<usize> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        // The size a real encoder would produce, so batching is exercised.
        let len = msg.encode().len();
        self.queued.push_back(msg);
        Ok(len)
    }

    async fn flush(&mut self) -> io::Result<MessagesWritten> {
        loop {
            let reading = *self.writable.borrow_and_update();
            let mut written = 0;
            while if reading {
                self.write_one()
            } else {
                self.take_credit()
            } {
                written += 1;
            }
            if written > 0 || self.queued.is_empty() {
                return Ok(MessagesWritten(written));
            }
            if self.writable.changed().await.is_err() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
        }
    }

    fn abort(&mut self) {
        self.aborted.store(true, Ordering::SeqCst);
    }

    fn shut_down(&mut self) {
        self.shut.store(true, Ordering::SeqCst);
    }
}

impl MockWriter {
    fn write_one(&mut self) -> bool {
        let Some(msg) = self.queued.pop_front() else {
            return false;
        };
        let _ = self.sent.send(Sent {
            msg,
            at: Instant::now(),
            consumed: self.consumed.load(Ordering::SeqCst),
        });
        true
    }

    /// Write one message on a credit, if there is one of each.
    fn take_credit(&mut self) -> bool {
        if self.queued.is_empty() || self.credits.load(Ordering::SeqCst) == 0 {
            return false;
        }
        self.credits.fetch_sub(1, Ordering::SeqCst);
        self.write_one()
    }
}

impl MockPeer {
    /// While not reading, take `messages` more queued messages, one at a time.
    pub fn take(&self, messages: usize) {
        self.take_quietly(messages);
        self.writable.send_modify(|_| {});
    }

    /// [`Self::take`] without waking the writer, like a socket that has become
    /// writable before the task was told. The next poll of the writer finds it.
    pub fn take_quietly(&self, messages: usize) {
        self.credits.fetch_add(messages, Ordering::SeqCst);
    }

    pub fn push(&self, msg: BgpMessage) {
        if let Some(inbound) = &self.inbound {
            let _ = inbound.send(Ok(msg));
        }
    }

    /// Close the connection after everything already pushed.
    pub fn close(&mut self) {
        self.inbound = None;
    }

    /// Inbound messages the session has read so far.
    pub fn consumed(&self) -> usize {
        self.consumed.load(Ordering::SeqCst)
    }

    /// `false`: the peer stops reading, so the session's writes block.
    pub fn set_reading(&self, reading: bool) {
        let _ = self.writable.send(reading);
    }

    /// Every further write fails.
    pub fn break_writes(&self) {
        self.broken.store(true, Ordering::SeqCst);
    }

    /// Whether the session discarded unwritten data when it closed.
    pub fn aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    /// Whether the session ended its sending direction (a FIN).
    pub fn shut_down(&self) -> bool {
        self.shut.load(Ordering::SeqCst)
    }

    /// Whether the session still holds this connection.
    pub fn connection_open(&self) -> bool {
        self.alive.upgrade().is_some()
    }

    /// Forget what the session has written so far.
    pub fn clear_sent(&mut self) {
        self.sent();
        self.log.get_mut().unwrap().clear();
    }

    /// Everything the session has written since the last `clear_sent`.
    pub fn sent(&mut self) -> Vec<Sent> {
        let log = self.log.get_mut().unwrap();
        while let Ok(s) = self.sent.try_recv() {
            log.push(s);
        }
        log.clone()
    }

    pub fn keepalive_times(&mut self) -> Vec<Instant> {
        self.sent()
            .into_iter()
            .filter(|s| matches!(s.msg, BgpMessage::Keepalive))
            .map(|s| s.at)
            .collect()
    }

    pub async fn next_sent(&mut self) -> Sent {
        let s = tokio::time::timeout(Duration::from_secs(5), self.sent.recv())
            .await
            .expect("timed out waiting for the session to write")
            .expect("session dropped the connection");
        self.log.get_mut().unwrap().push(s.clone());
        s
    }
}

pub fn config(hold_time: u16) -> SessionConfig {
    SessionConfig {
        ttl: ironbgp_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: ironbgp_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time,
        capabilities: vec![Capability::FourByteAsn(65001), Capability::RouteRefresh],
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        peer_addr: "127.0.0.1:0".parse().unwrap(),
        tcp_md5: None,
        idle_hold: ironbgp_session::transport::IdleHoldPolicy::default(),
        connect_retry_time: DEFAULT_CONNECT_RETRY_TIME,
        send_hold_time: ironbgp_session::fsm::SendHoldTime::default(),
    }
}

pub fn peer_open(hold_time: u16) -> BgpMessage {
    BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: vec![Capability::FourByteAsn(65002), Capability::RouteRefresh],
    })
}

/// An UPDATE announcing one distinct /32, so order and loss are observable.
pub fn update(n: u32) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::Origin(Origin::Igp)],
        announced: vec![Nlri::new(Ipv4Addr::from(0x0b00_0000 + n), 32).expect("valid /32")],
    }
}

pub fn update_msg(n: u32) -> BgpMessage {
    BgpMessage::Update(update(n))
}

/// Spawn a session with a mock transport and drive it to Established.
pub async fn established(config: SessionConfig) -> (SpawnedSessionHandle, MockPeer) {
    let (handle, peer, _) = established_with_updates(config).await;
    (handle, peer)
}

/// [`established`], with the Established session's UPDATE queue.
pub async fn established_with_updates(
    config: SessionConfig,
) -> (SpawnedSessionHandle, MockPeer, mpsc::Sender<UpdateMessage>) {
    established_on(config, mock()).await
}

/// [`established_with_updates`] on the given mock connection. The session's
/// timers get no jitter (RFC 4271 §10), so that a test can say when each one
/// expires.
pub async fn established_on(
    config: SessionConfig,
    (transport, mut peer): (MockTransport, MockPeer),
) -> (SpawnedSessionHandle, MockPeer, mpsc::Sender<UpdateMessage>) {
    let hold = config.hold_time;
    let mut handle = spawn_with_jitter(config, transport, TimerJitter::none());
    handle.start().await;
    assert!(matches!(peer.next_sent().await.msg, BgpMessage::Open(_)));
    peer.push(peer_open(hold));
    assert!(matches!(peer.next_sent().await.msg, BgpMessage::Keepalive));
    peer.push(BgpMessage::Keepalive);
    let event = next_event(&mut handle).await;
    let SessionEvent::Established(info) = event else {
        panic!("expected Established, got {event:?}");
    };
    (
        handle,
        peer,
        info.updates
            .expect("a spawned session has a queue")
            .sender
            .0,
    )
}

pub async fn next_event(handle: &mut SpawnedSessionHandle) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(5), handle.next_event())
        .await
        .expect("timed out waiting for a session event")
        .expect("session exited")
}

/// Let every ready task run without moving the paused clock.
pub async fn settle() {
    for _ in 0..2_000 {
        tokio::task::yield_now().await;
    }
}
