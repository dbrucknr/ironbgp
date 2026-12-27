//! What [`UpdatesWritten`] says of a session's UPDATEs, against the octets its
//! connection took.
//!
//! The expectations come from ADR-121 decision 4 ("A route counts as
//! transmitted when the session's writer has written the whole UPDATE that
//! carries it to the connection") and RFC 8671 §5.1 ("what is actually
//! transmitted to the peer"), not from the session. The connection is a
//! [`Wire`]: it takes exactly as many octets as the test allows, then blocks or
//! fails, and keeps them. What was transmitted is read from those octets with
//! RFC 4271 §4.1's header alone ([`whole_messages`]).
//!
//! Between the session and the `Wire` is the production message sink, so the
//! accounting under test is the one a TCP connection gets.

use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};

use tokio::io::AsyncWrite;

use super::super::sink::MessageSink;
use super::super::{SessionUpdates, UpdatesWritten};
use super::*;
use crate::message::RouteRefreshMessage;
use ironbgp_types::AfiSafi;

/// Bounds a wait that only a defect makes long.
const LIMIT: Duration = Duration::from_secs(10);

const UPDATE: u8 = 2;
const NOTIFICATION: u8 = 3;
const KEEPALIVE: u8 = 4;
const ROUTE_REFRESH: u8 = 5;

// ── The controlled connection ────────────────────────────────────────────────

#[derive(Default)]
struct WireState {
    /// Every octet taken, in order.
    taken: Vec<u8>,
    /// How many octets each write took.
    writes: Vec<usize>,
    /// How many more octets it takes.
    room: usize,
    /// With no room left, fail rather than block.
    fails: bool,
    blocked: Option<Waker>,
}

/// The test's hold on a connection.
#[derive(Clone, Default)]
struct Wire(Arc<Mutex<WireState>>);

impl Wire {
    fn set(&self, change: impl FnOnce(&mut WireState)) {
        let blocked = {
            let mut state = self.0.lock().unwrap();
            change(&mut state);
            state.blocked.take()
        };
        if let Some(waker) = blocked {
            waker.wake();
        }
    }

    /// Take `octets` more.
    fn allow(&self, octets: usize) {
        self.set(|s| s.room += octets);
    }

    /// Take no more than has been taken.
    fn hold(&self) {
        self.set(|s| s.room = 0);
    }

    /// Fail the next write there is no room for.
    fn fail(&self) {
        self.set(|s| s.fails = true);
    }

    fn taken(&self) -> Vec<u8> {
        self.0.lock().unwrap().taken.clone()
    }

    fn writes(&self) -> Vec<usize> {
        self.0.lock().unwrap().writes.clone()
    }

    /// The type and body of each whole message taken.
    fn messages(&self) -> Vec<(u8, Vec<u8>)> {
        whole_messages(&self.taken())
    }

    /// The bodies of the whole UPDATEs taken.
    fn updates(&self) -> Vec<Vec<u8>> {
        self.messages()
            .into_iter()
            .filter(|(kind, _)| *kind == UPDATE)
            .map(|(_, body)| body)
            .collect()
    }
}

/// RFC 4271 §4.1: a 16-octet Marker, a 2-octet Length "including the header",
/// and a 1-octet Type.
fn whole_messages(mut octets: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut messages = Vec::new();
    while octets.len() >= 19 {
        assert_eq!(octets[..16], [0xFF; 16], "a Marker");
        let length = usize::from(u16::from_be_bytes([octets[16], octets[17]]));
        if octets.len() < length {
            break;
        }
        messages.push((octets[18], octets[19..length].to_vec()));
        octets = &octets[length..];
    }
    messages
}

impl AsyncWrite for Wire {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut state = self.0.lock().unwrap();
        let n = data.len().min(state.room);
        if n > 0 {
            state.room -= n;
            state.taken.extend_from_slice(&data[..n]);
            state.writes.push(n);
            return Poll::Ready(Ok(n));
        }
        if state.fails {
            return Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()));
        }
        state.blocked = Some(cx.waker().clone());
        Poll::Pending
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

struct WireTransport {
    reader: MockReader,
    wire: Wire,
}

struct WireWriter(MessageSink<Wire>);

impl BgpTransport for WireTransport {
    type Reader = MockReader;
    type Writer = WireWriter;

    fn into_split(self) -> (MockReader, WireWriter) {
        (self.reader, WireWriter(MessageSink::new(self.wire)))
    }
}

impl BgpWriter for WireWriter {
    fn queue(&mut self, msg: BgpMessage) -> io::Result<usize> {
        self.0.queue(msg)
    }

    async fn flush(&mut self) -> io::Result<MessagesWritten> {
        self.0.flush().await
    }
}

/// The far end of a [`WireTransport`].
struct Peer {
    wire: Wire,
    inbound: mpsc::UnboundedSender<Result<BgpMessage, FramingError>>,
}

fn wire() -> (WireTransport, Peer) {
    let (inbound, reader) = mpsc::unbounded_channel();
    let wire = Wire::default();
    let transport = WireTransport {
        reader: MockReader(reader),
        wire: wire.clone(),
    };
    (transport, Peer { wire, inbound })
}

impl Peer {
    fn send(&self, msg: BgpMessage) {
        self.inbound.send(Ok(msg)).unwrap();
    }

    /// Opens the session. Both of its messages for that are taken in full, and
    /// not an octet after them.
    async fn establish(&self, handle: &mut SpawnedSessionHandle) -> SessionUpdates {
        self.wire.allow(usize::MAX);
        self.send(peer_open());
        self.send(BgpMessage::Keepalive);
        let SessionEvent::Established(info) = next(handle).await else {
            panic!("expected Established");
        };
        self.wire.hold();
        assert_eq!(self.wire.messages().len(), 2, "OPEN and KEEPALIVE");
        info.updates.expect("a spawned session has a queue")
    }

    /// Returns once the session has written, and accounted for, all that the
    /// connection has room for. The session reads only when it can't write
    /// (`wait_for_input` is biased), so by the time it has read this UPDATE it
    /// has done so.
    async fn written_what_fits(&self, handle: &mut SpawnedSessionHandle) {
        self.send(BgpMessage::Update(announcement()));
        assert!(matches!(next(handle).await, SessionEvent::RouteUpdate(_)));
    }
}

async fn next(handle: &mut SpawnedSessionHandle) -> SessionEvent {
    tokio::time::timeout(LIMIT, handle.next_event())
        .await
        .expect("timed out waiting for an event")
        .expect("the session ended")
}

async fn terminated(handle: &mut SpawnedSessionHandle) {
    let event = next(handle).await;
    assert!(matches!(event, SessionEvent::Terminated(_)), "{event:?}");
}

async fn changed(written: &UpdatesWritten) {
    tokio::time::timeout(LIMIT, written.changed())
        .await
        .expect("no word of an UPDATE that was written");
}

async fn established() -> (SpawnedSessionHandle, Peer, SessionUpdates) {
    let (transport, peer) = wire();
    let mut handle = spawn_with(test_config(), transport);
    handle.start().await;
    let updates = peer.establish(&mut handle).await;
    (handle, peer, updates)
}

/// Announces 198.51.100.`n`/32, which is what tells the UPDATEs apart. RFC
/// 4271 §4.3: the Network Layer Reachability Information ends the message, as
/// (length, prefix).
fn update(n: u8) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![],
        announced: vec![Nlri::new(Ipv4Addr::new(198, 51, 100, n), 32).unwrap()],
    }
}

/// The octets of [`update`] on the wire: the header, two empty length fields
/// and the NLRI (RFC 4271 §4.1, §4.3).
const UPDATE_LEN: usize = 19 + 2 + 2 + 5;

/// RFC 4724 §2: "An UPDATE message with no reachable NLRI and empty withdrawn
/// NLRI is specified as the End-of-RIB marker".
fn end_of_rib() -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![],
        announced: vec![],
    }
}

fn is_update(body: &[u8], n: u8) -> bool {
    body.ends_with(&[32, 198, 51, 100, n])
}

fn queue(updates: &SessionUpdates, update: UpdateMessage) {
    updates.sender.0.try_send(update).expect("room");
}

// ── What counts ──────────────────────────────────────────────────────────────

/// Accepted by the queue, or taken but for its last octet: not transmitted.
#[tokio::test]
async fn an_update_counts_with_its_last_octet_and_not_before() {
    let (mut handle, peer, updates) = established().await;
    assert_eq!(updates.written.read(), 0, "OPEN and KEEPALIVE don't count");

    queue(&updates, update(1));
    assert_eq!(updates.written.read(), 0);
    peer.written_what_fits(&mut handle).await;
    assert_eq!(updates.written.read(), 0);

    let before = peer.wire.taken().len();
    peer.wire.allow(UPDATE_LEN - 1);
    peer.written_what_fits(&mut handle).await;
    assert_eq!(peer.wire.taken().len() - before, UPDATE_LEN - 1);
    assert_eq!(updates.written.read(), 0);

    peer.wire.allow(1);
    changed(&updates.written).await;
    assert_eq!(updates.written.read(), 1);
    assert!(is_update(&peer.wire.updates()[0], 1));
}

/// Every kind of message a session writes in Established, taken one octet at a
/// time: after each octet, the count is the number of whole UPDATEs taken, and
/// they are the first that the queue accepted.
#[tokio::test(start_paused = true)]
async fn at_every_octet_the_count_is_the_whole_updates_taken() {
    let (mut handle, peer, updates) = established().await;
    let commands = handle.stop_sender();
    let refresh = |family| SessionCommand::RouteRefresh(RouteRefreshMessage::new(family));

    // The first UPDATE is stuck in the writer; behind it go two
    // ROUTE-REFRESHes, a third that repeats one, and a KEEPALIVE. The other
    // UPDATEs wait in the queue meanwhile.
    queue(&updates, update(1));
    peer.written_what_fits(&mut handle).await;
    for family in [
        AfiSafi::IPV4_UNICAST,
        AfiSafi::IPV6_UNICAST,
        AfiSafi::IPV4_UNICAST,
    ] {
        commands.send(refresh(family)).await.unwrap();
    }
    peer.written_what_fits(&mut handle).await;
    // A third of the 90 s HoldTime (RFC 4271 §10): the KeepaliveTimer is due.
    tokio::time::advance(Duration::from_secs(30)).await;
    peer.written_what_fits(&mut handle).await;
    queue(&updates, update(2));
    queue(&updates, end_of_rib());
    queue(&updates, update(4));

    let last = |bodies: &[Vec<u8>]| bodies.last().is_some_and(|body| is_update(body, 4));
    let mut seen = 0;
    while !last(&peer.wire.updates()) {
        peer.wire.allow(1);
        peer.written_what_fits(&mut handle).await;
        let whole = peer.wire.updates().len();
        assert_eq!(updates.written.read(), whole as u64);
        seen += 1;
        assert!(seen < 1000, "the session has stopped writing");
    }

    let kinds: Vec<u8> = peer.wire.messages()[2..].iter().map(|m| m.0).collect();
    assert_eq!(
        kinds,
        [
            UPDATE,
            ROUTE_REFRESH,
            ROUTE_REFRESH,
            KEEPALIVE,
            UPDATE,
            UPDATE,
            UPDATE
        ],
        "the mix this test is about"
    );
    let bodies = peer.wire.updates();
    assert!(is_update(&bodies[0], 1));
    assert!(is_update(&bodies[1], 2));
    assert_eq!(bodies[2], [0; 4], "End-of-RIB");
}

/// One write takes a whole batch; the next takes one message and a half.
#[tokio::test]
async fn one_write_can_finish_several_updates() {
    let (mut handle, peer, updates) = established().await;
    peer.wire.allow(5 * UPDATE_LEN);
    for n in 1..=5 {
        queue(&updates, update(n));
    }
    peer.written_what_fits(&mut handle).await;
    assert_eq!(peer.wire.writes().last(), Some(&(5 * UPDATE_LEN)));
    changed(&updates.written).await;
    assert_eq!(updates.written.read(), 5);

    for n in 6..=8 {
        queue(&updates, update(n));
    }
    peer.wire.allow(UPDATE_LEN + UPDATE_LEN / 2);
    peer.written_what_fits(&mut handle).await;
    assert_eq!(updates.written.read(), 6);
    assert_eq!(peer.wire.updates().len(), 6);
    peer.wire.allow(2 * UPDATE_LEN);
    peer.written_what_fits(&mut handle).await;
    assert_eq!(updates.written.read(), 8);
    for (body, n) in peer.wire.updates().iter().zip(1..=8) {
        assert!(is_update(body, n));
    }
}

/// The session goes on writing for a reader that never looks, and one look
/// then tells it everything.
#[tokio::test]
async fn a_reader_that_is_slow_to_look_holds_nothing_up() {
    let (mut handle, peer, updates) = established().await;
    peer.wire.allow(usize::MAX);
    // More than the queue and a batch hold together, so the session must have
    // written many while nobody looked.
    let sent = 1000;
    for _ in 0..sent {
        tokio::time::timeout(LIMIT, updates.sender.0.send(update(1)))
            .await
            .expect("the session has stopped writing")
            .unwrap();
    }
    peer.written_what_fits(&mut handle).await;
    assert_eq!(peer.wire.updates().len(), sent);
    changed(&updates.written).await;
    assert!(
        futures::FutureExt::now_or_never(updates.written.changed()).is_none(),
        "one wake-up until it is read"
    );
    assert_eq!(updates.written.read(), sent as u64);
}

// ── Failures ─────────────────────────────────────────────────────────────────

/// RFC 8671 §5.1: only what is transmitted. The connection fails one octet
/// short of the second UPDATE.
#[tokio::test]
async fn an_update_cut_off_before_its_last_octet_never_counts() {
    let (mut handle, peer, updates) = established().await;
    for n in 1..=3 {
        queue(&updates, update(n));
    }
    peer.wire.allow(2 * UPDATE_LEN - 1);
    peer.wire.fail();
    terminated(&mut handle).await;
    assert_eq!(peer.wire.updates().len(), 1);
    assert_eq!(updates.written.read(), 1);
}

/// ADR-121: "An UPDATE that can't be encoded ends the session, as today", and
/// is not counted. Nor are those of its batch, which were never written.
#[tokio::test]
async fn an_update_that_cannot_be_encoded_never_counts() {
    let (mut handle, peer, updates) = established().await;
    peer.wire.allow(usize::MAX);
    queue(&updates, update(1));
    changed(&updates.written).await;
    assert_eq!(updates.written.read(), 1);

    // RFC 4271 §4.1: "The maximum message size is 4096 octets", and this
    // needs 5 for each of 1,000 prefixes.
    let mut too_long = update(0);
    too_long.announced = vec![too_long.announced[0]; 1000];
    queue(&updates, update(2));
    queue(&updates, too_long);
    queue(&updates, update(4));
    terminated(&mut handle).await;
    let count = updates.written.read();
    assert_eq!(count, peer.wire.updates().len() as u64);
    assert_eq!(count, 1);
    assert!(updates.sender.0.is_closed());
}

// ── One session's count is not another's ─────────────────────────────────────

/// The first session is reset while an UPDATE is stuck, and its connection
/// takes that UPDATE only once the next session is up. The next one starts
/// from 0 and never hears of it.
#[tokio::test]
async fn a_new_session_counts_from_zero_and_an_old_one_cannot_add_to_it() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = test_config();
    config.peer_addr = listener.local_addr().unwrap();
    let (peers_tx, mut peers) = mpsc::unbounded_channel();
    let (mut session, mut handle) = Session::<WireTransport>::new(config);
    session.connect_factory = Some(Box::new(move |_stream| {
        let (transport, peer) = wire();
        let _ = peers_tx.send(peer);
        transport
    }));
    tokio::spawn(session.run());
    handle.start().await;

    let old_peer = peers.recv().await.unwrap();
    let old = old_peer.establish(&mut handle).await;
    old_peer.wire.allow(2 * UPDATE_LEN + 1);
    for n in 1..=3 {
        queue(&old, update(n));
    }
    old_peer.written_what_fits(&mut handle).await;
    assert_eq!(old.written.read(), 2);
    handle
        .stop_sender()
        .send(SessionCommand::AutomaticStop {
            session: old.sender.clone(),
            notification: NotificationMessage {
                error: NotificationError::Cease(CeaseError::AdministrativeReset),
                data: vec![],
            },
        })
        .await
        .unwrap();
    terminated(&mut handle).await;

    let new_peer = tokio::time::timeout(LIMIT, peers.recv())
        .await
        .expect("the session did not dial again")
        .unwrap();
    let new = new_peer.establish(&mut handle).await;
    assert_ne!(new.written, old.written);
    assert_eq!(new.written.read(), 0);

    // The old connection, still closing, takes the rest.
    old_peer.wire.allow(usize::MAX);
    changed(&old.written).await;
    assert_eq!(old.written.read(), 3);
    assert_eq!(old_peer.wire.updates().len(), 3);
    assert_eq!(new.written.read(), 0);

    queue(&new, update(4));
    new_peer.wire.allow(UPDATE_LEN);
    changed(&new.written).await;
    assert_eq!(new.written.read(), 1);
    assert!(is_update(&new_peer.wire.updates()[0], 4));
    assert_eq!(old.written.read(), 3);
    let last = old_peer.wire.messages().pop().map(|m| m.0);
    assert_eq!(last, Some(NOTIFICATION), "the old session's Cease");
}
