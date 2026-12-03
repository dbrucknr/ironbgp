// daemon/outbound_pacing_tests.rs — what peers receive when the daemon has
// more to send than a session's outbound queue holds (#281).
//
// The requirements, read from the RFC texts:
//
// - RFC 4271 §3: "The initial data flow is the portion of the BGP routing table
//   that is allowed by the export policy, called the Adj-Ribs-Out". §9.1.3
//   processes "All routes in the Loc-RIB ... into Adj-RIBs-Out according to
//   configured policy" when a connection is established, and §9.2: "All newly
//   installed routes and all newly unfeasible routes for which there is no
//   replacement route SHALL be advertised to its peers by means of an UPDATE
//   message."
// - RFC 4271 §3.1: a withdrawn route is "no longer available for use", and
//   "Changing the attribute(s) of a route is accomplished by advertising a
//   replacement route". So the peer's table is what the UPDATEs, applied in
//   order, leave it holding.
// - RFC 4724 §2: End-of-RIB marks "the completion of the initial routing
//   update after the session is established"; §4 has it sent "after it
//   completes the initial update". So exactly one per family per session,
//   after the initial table.
// - RFC 2918 §4: on a ROUTE-REFRESH, "the BGP speaker shall re-advertise to
//   that peer the Adj-RIB-Out of the <AFI, SAFI> carried in the message".
// - RFC 9687 §4: a peer that does not read is closed by the SendHoldTimer
//   ("Send Hold Timer Expired"). Nothing in RFC 4271 makes a full local queue
//   a reason to close a session; RFC 4486 §4's "Out of Resources" is for a
//   speaker that has run out of them, which a peer that is reading, or
//   reading slowly, does not cause.
//
// Every test runs the real daemon (`build_daemon`, `run_event_loop`, real
// session tasks) against hand-driven peers over loopback TCP. The oracle is
// the peer: the table it builds from the UPDATEs it receives, compared with
// the routes the test originated. Every route carries a MULTI_EXIT_DISC that
// the test chose, distinct per route and per version of a route, so a table
// maps each prefix to the version the peer holds, and an older version is
// told apart from the latest one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use pathvector_rib::RouteBuilder;
use pathvector_session::framing::BgpCodec;
use pathvector_session::fsm::SendHoldTime;
use pathvector_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
    PathAttribute, RouteRefreshMessage, UpdateMessage,
};
use pathvector_session::transport::{self, SessionConfig, SessionEvent, SpawnedSessionHandle};
use pathvector_types::AfiSafi;
use pathvector_types::{AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{RwLock, RwLockWriteGuard, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::codec::{FramedRead, FramedWrite};

use super::{DaemonState, build_daemon};
use crate::config;

const LOCAL_AS: u32 = 65001;
/// iBGP: over loopback an eBGP peer would be sent nothing (the rewritten
/// NEXT_HOP would be its own address), and iBGP has no MinRouteAdvertisement
/// hold-back to wait out.
const PEER_AS: u32 = LOCAL_AS;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const FIRST_PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
/// A second peer needs another address: the daemon knows peers by address.
const SECOND_PEER: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);
const NEXT_HOP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
/// How long any one step may take.
const TIMEOUT: Duration = Duration::from_secs(20);

// ── Routes and tables ────────────────────────────────────────────────────

/// What a peer holds: each prefix and the MULTI_EXIT_DISC of the version.
type Table = BTreeMap<Nlri<Ipv4Addr>, u32>;

/// The `i`th test prefix, a /24 in 10.0.0.0/8: `i` below 65,536.
fn prefix(i: u32) -> Nlri<Ipv4Addr> {
    let [_, _, a, b] = i.to_be_bytes();
    Nlri::new(Ipv4Addr::new(10, a, b, 0), 24).unwrap()
}

/// A route the daemon originates: `prefix` with `med` as its version tag.
fn route(prefix: Nlri<Ipv4Addr>, med: u32) -> pathvector_rib::Route<Ipv4Addr> {
    RouteBuilder::new(prefix, Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(NEXT_HOP))
        .med(med.into())
        .peer_type(PeerType::Local)
        .build()
}

/// [`route`], made about 3.6 KB on the wire by 900 communities, so that a
/// few thousand of them are more than the connection's buffers hold.
fn large_route(prefix: Nlri<Ipv4Addr>, med: u32) -> pathvector_rib::Route<Ipv4Addr> {
    let mut builder = RouteBuilder::new(prefix, Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(NEXT_HOP))
        .med(med.into())
        .peer_type(PeerType::Local);
    for k in 0..900 {
        builder = builder.community(pathvector_types::Community::new((LOCAL_AS << 16) | k));
    }
    builder.build()
}

fn is_end_of_rib(update: &UpdateMessage) -> bool {
    update.withdrawn.is_empty() && update.attributes.is_empty() && update.announced.is_empty()
}

fn med(update: &UpdateMessage) -> u32 {
    update
        .attributes
        .iter()
        .find_map(|a| match a {
            PathAttribute::Med(m) => Some(*m),
            _ => None,
        })
        .expect("every route this test originates has a MULTI_EXIT_DISC")
}

// ── The peer ─────────────────────────────────────────────────────────────

/// One message as the peer received it.
#[derive(Debug)]
enum Received {
    Update(UpdateMessage),
    Keepalive,
    Notification(NotificationMessage),
    /// The connection ended.
    Closed,
}

/// A hand-driven iBGP peer on one session.
struct Peer {
    reader: FramedRead<OwnedReadHalf, BgpCodec>,
    /// `None` once handed to [`Peer::keep_alive`].
    writer: Option<FramedWrite<OwnedWriteHalf, BgpCodec>>,
    table: Table,
    /// End-of-RIB markers received on this session.
    end_of_ribs: usize,
    /// Every prefix announced on this session, in order.
    announced: Vec<Nlri<Ipv4Addr>>,
    /// When each message arrived, for gap checks.
    arrivals: Vec<Instant>,
}

impl Peer {
    /// Completes the OPEN/KEEPALIVE exchange on a connection the session
    /// dialled, with `hold_time` and `capabilities` in our OPEN.
    async fn handshake(stream: TcpStream, hold_time: u16, capabilities: Vec<Capability>) -> Self {
        let (r, w) = stream.into_split();
        let mut reader = FramedRead::new(r, BgpCodec::new());
        let mut writer = FramedWrite::new(w, BgpCodec::new());
        let first = tokio::time::timeout(TIMEOUT, reader.next())
            .await
            .expect("no OPEN")
            .expect("closed before OPEN")
            .expect("decode error");
        assert!(matches!(first, BgpMessage::Open(_)), "{first:?}");
        writer
            .send(BgpMessage::Open(OpenMessage {
                version: 4,
                my_as: u16::try_from(PEER_AS).unwrap(),
                hold_time,
                bgp_id: Ipv4Addr::new(10, 0, 0, 2),
                capabilities,
            }))
            .await
            .unwrap();
        let ack = tokio::time::timeout(TIMEOUT, reader.next())
            .await
            .expect("no KEEPALIVE")
            .expect("closed before KEEPALIVE")
            .expect("decode error");
        assert!(matches!(ack, BgpMessage::Keepalive), "{ack:?}");
        writer.send(BgpMessage::Keepalive).await.unwrap();
        Self {
            reader,
            writer: Some(writer),
            table: Table::new(),
            end_of_ribs: 0,
            announced: Vec::new(),
            arrivals: Vec::new(),
        }
    }

    /// The next message, or `None` if nothing arrives within `wait`.
    async fn next_within(&mut self, wait: Duration) -> Option<Received> {
        let next = tokio::time::timeout(wait, self.reader.next()).await.ok()?;
        self.arrivals.push(Instant::now());
        Some(match next {
            Some(Ok(BgpMessage::Update(u))) => Received::Update(u),
            Some(Ok(BgpMessage::Keepalive)) => Received::Keepalive,
            Some(Ok(BgpMessage::Notification(n))) => Received::Notification(n),
            Some(Ok(other)) => panic!("unexpected {other:?}"),
            Some(Err(_)) | None => Received::Closed,
        })
    }

    async fn send(&mut self, message: BgpMessage) {
        let writer = self.writer.as_mut().expect("the writer was handed over");
        writer.send(message).await.unwrap();
    }

    /// Sends a KEEPALIVE every second from now on, as a peer with a short hold
    /// time must (RFC 4271 §4.4), whether or not this end reads.
    fn keep_alive(&mut self) -> JoinHandle<()> {
        let mut writer = self.writer.take().expect("the writer was handed over");
        tokio::spawn(async move {
            while writer.send(BgpMessage::Keepalive).await.is_ok() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
    }

    /// Reads until nothing arrives for `quiet`, applying UPDATEs.
    async fn read_until_quiet(&mut self, quiet: Duration) {
        loop {
            match self.next_within(quiet).await {
                Some(Received::Update(update)) => self.apply(&update),
                Some(Received::Keepalive) => {}
                Some(other) => panic!(
                    "the session ended: {other:?}, with {} prefixes received",
                    self.table.len()
                ),
                None => return,
            }
        }
    }

    /// Applies `update` as RFC 4271 §3.1 says.
    fn apply(&mut self, update: &UpdateMessage) {
        if is_end_of_rib(update) {
            self.end_of_ribs += 1;
            return;
        }
        for prefix in &update.withdrawn {
            self.table.remove(prefix);
        }
        if !update.announced.is_empty() {
            let med = med(update);
            for &prefix in &update.announced {
                self.table.insert(prefix, med);
                self.announced.push(prefix);
            }
        }
    }

    /// The next UPDATE, applied. Panics on a NOTIFICATION or a lost
    /// connection: none of these tests expects the session to end.
    async fn next_update(&mut self) -> UpdateMessage {
        loop {
            match self.next_within(TIMEOUT).await {
                Some(Received::Update(update)) => {
                    self.apply(&update);
                    return update;
                }
                Some(Received::Keepalive) => {}
                Some(other) => panic!(
                    "the session ended: {other:?}, with {} prefixes received",
                    self.table.len()
                ),
                None => panic!("nothing received for {TIMEOUT:?}"),
            }
        }
    }

    /// Reads up to and including the first End-of-RIB.
    async fn read_initial_update(&mut self) {
        while self.end_of_ribs == 0 {
            self.next_update().await;
        }
    }

    /// Reads until the table is `expected`.
    async fn read_until(&mut self, expected: &Table) {
        while self.table != *expected {
            self.next_update().await;
        }
    }
}

// ── The daemon ───────────────────────────────────────────────────────────

struct Daemon {
    state: Arc<RwLock<DaemonState>>,
    /// Where the sessions dial each peer, in the order given to `start`.
    listeners: Vec<TcpListener>,
    /// Kept so that the event loop does not see its channel close.
    _event_tx: mpsc::Sender<(IpAddr, SessionEvent)>,
    /// Asks the event loop to stop, as a shutdown does.
    quiesce: Option<oneshot::Sender<oneshot::Sender<super::event_loop::Events>>>,
}

impl Daemon {
    /// The daemon with one iBGP peer at each of `peers`, exporting everything.
    /// `tweak` adjusts each session's configuration.
    async fn start(peers: &[IpAddr], tweak: fn(&mut SessionConfig)) -> Self {
        let mut listeners = Vec::new();
        let mut text =
            format!("[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\nbgp_port = 0\n");
        for &address in peers {
            // A small receive window, so that a peer that stops reading fills
            // the connection after a few kilobytes, and the rest of a dump
            // stays owed in the daemon.
            let socket = match address {
                IpAddr::V4(_) => TcpSocket::new_v4(),
                IpAddr::V6(_) => TcpSocket::new_v6(),
            }
            .unwrap();
            socket.set_recv_buffer_size(4 * 1024).unwrap();
            socket.bind((address, 0).into()).unwrap();
            let listener = socket.listen(4).unwrap();
            let port = listener.local_addr().unwrap().port();
            write!(
                text,
                "[[peers]]\naddress = \"{address}\"\nport = {port}\nremote_as = {PEER_AS}\n\
                 import_default = \"accept\"\nexport_default = \"accept\"\n"
            )
            .unwrap();
            listeners.push(listener);
        }
        let cfg: config::Config = toml::from_str(&text).unwrap();
        let spawn = move |mut session: SessionConfig| -> SpawnedSessionHandle {
            session.connect_retry_time = transport::MIN_CONNECT_RETRY_TIME;
            tweak(&mut session);
            transport::spawn(session)
        };
        let (state, event_rx, event_tx, stop_senders, _incoming, _md5) =
            build_daemon(&cfg, spawn).await;
        let (quiesce, quiesce_rx) = oneshot::channel();
        tokio::spawn(super::event_loop::run_event_loop_quiescable(
            event_rx,
            Arc::clone(&state),
            Arc::clone(&stop_senders),
            None,
            crate::supervision::health::Heartbeat::default(),
            Some(quiesce_rx),
        ));
        Self {
            state,
            listeners,
            _event_tx: event_tx,
            quiesce: Some(quiesce),
        }
    }

    /// Accepts the session's next dial to peer `index` and completes the
    /// handshake.
    async fn accept_with(&self, index: usize, hold_time: u16, caps: Vec<Capability>) -> Peer {
        let (stream, _) = tokio::time::timeout(TIMEOUT, self.listeners[index].accept())
            .await
            .expect("the session never dialled the peer")
            .unwrap();
        Peer::handshake(stream, hold_time, caps).await
    }

    async fn accept(&self, index: usize) -> Peer {
        self.accept_with(index, 90, vec![Capability::FourByteAsn(PEER_AS)])
            .await
    }

    /// Originates `routes` as one gRPC request does: under the write lock, with
    /// the resulting UPDATEs handed over before it is released.
    async fn originate(&self, routes: &Table) {
        let routes = routes.iter().map(|(&p, &m)| route(p, m)).collect();
        self.state.write().await.originate_routes(routes);
    }

    /// [`Self::originate`] with [`large_route`]s.
    async fn originate_large(&self, routes: &Table) {
        let routes = routes.iter().map(|(&p, &m)| large_route(p, m)).collect();
        self.state.write().await.originate_routes(routes);
    }

    async fn withdraw(&self, prefixes: &[Nlri<Ipv4Addr>]) {
        self.state
            .write()
            .await
            .withdraw_originated_routes(prefixes);
    }

    /// The state, once `peer`'s session owes it `prefix` (its UPDATE not yet
    /// handed to the session): the dump is under way. Panics if the session
    /// never does, or stops owing it, within [`TIMEOUT`].
    async fn while_owed(
        &self,
        peer: IpAddr,
        prefix: Nlri<Ipv4Addr>,
    ) -> RwLockWriteGuard<'_, DaemonState> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let state = self.state.write().await;
            if let Some(queue) = state.outbound.get(&peer) {
                if queue.v4.dirty.contains(&prefix) {
                    return state;
                }
                assert!(
                    !matches!(queue.v4.end_of_rib, super::outbound_queue::EndOfRib::Sent),
                    "the dump ended before {prefix} was seen owed"
                );
            }
            drop(state);
            assert!(Instant::now() < deadline, "{prefix} never owed to {peer}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// `n` routes, each with its own attribute set (its MULTI_EXIT_DISC).
fn distinct_routes(n: u32) -> Table {
    (0..n).map(|i| (prefix(i), 1000 + i)).collect()
}

// ── (a) More attribute sets than the queue holds ─────────────────────────

/// RFC 4271 §3, §9.1.3; RFC 4724 §2. 300 routes with 300 attribute sets need
/// 300 UPDATEs, more than a session's outbound queue holds (256). A peer that
/// reads normally gets every one of them and one End-of-RIB, and its session
/// stays up: no NOTIFICATION (on `main` before #281 it got Cease / Out of
/// Resources after the first UPDATEs, and again on every reconnect).
#[tokio::test]
async fn a_table_with_more_attribute_sets_than_the_queue_holds_reaches_a_reading_peer() {
    let daemon = Daemon::start(&[FIRST_PEER], |_| {}).await;
    let expected = distinct_routes(300);
    daemon.originate(&expected).await;

    let mut peer = daemon.accept(0).await;
    peer.read_initial_update().await;
    assert_eq!(peer.table, expected, "table at End-of-RIB");
    assert_eq!(peer.end_of_ribs, 1);

    // Still up, and still sent changes.
    let marker = BTreeMap::from([(prefix(5000), 1)]);
    daemon.originate(&marker).await;
    let mut latest = expected;
    latest.extend(marker);
    peer.read_until(&latest).await;
    assert_eq!(peer.end_of_ribs, 1, "End-of-RIB is sent once per session");
}

/// How many of `peer`'s announcements, this session, were of `prefix`.
fn times_announced(peer: &Peer, prefix: Nlri<Ipv4Addr>) -> usize {
    peer.announced.iter().filter(|&&p| p == prefix).count()
}

/// Enough routes that the dump outlasts the queue and the connection's
/// buffers when the peer stops reading, if they are [`large_route`]s.
const LONG_DUMP: u32 = 3_000;

// ── (b) A slow reader ────────────────────────────────────────────────────

/// RFC 4271 §3, §9.1.3; RFC 4724 §2. A peer that reads slowly, in bursts,
/// with a long pause first, still gets the whole table and one End-of-RIB: a
/// slow reader holds the dump back but does not lose it or its session.
#[tokio::test]
async fn a_slow_reader_gets_the_whole_table() {
    let daemon = Daemon::start(&[FIRST_PEER], |_| {}).await;
    let expected = distinct_routes(LONG_DUMP);
    daemon.originate_large(&expected).await;

    let mut peer = daemon.accept(0).await;
    // Not reading at all: the windows close and the dump waits.
    drop(daemon.while_owed(FIRST_PEER, prefix(LONG_DUMP - 1)).await);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut read = 0;
    while peer.end_of_ribs == 0 {
        peer.next_update().await;
        read += 1;
        if read % 200 == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    assert_eq!(peer.table, expected, "table at End-of-RIB");
    peer.read_until_quiet(Duration::from_millis(500)).await;
    assert_eq!(peer.end_of_ribs, 1);
}

// ── (c) Churn during the dump ────────────────────────────────────────────

/// RFC 4271 §3.1, §9.2; RFC 4724 §2. Changes made while the dump is under
/// way reach the peer as the latest version of each route, never an older
/// one: a route withdrawn before it was sent is never announced, and one
/// replaced before it was sent is announced once, as the replacement. One
/// End-of-RIB, with the whole initial table (less what was withdrawn) at the
/// peer when it comes.
#[tokio::test]
async fn churn_during_the_dump_reaches_the_peer_as_the_latest_version() {
    let daemon = Daemon::start(&[FIRST_PEER], |_| {}).await;
    let initial = distinct_routes(LONG_DUMP);
    daemon.originate_large(&initial).await;
    let mut peer = daemon.accept(0).await;

    let unsent_withdrawn = prefix(LONG_DUMP - 1);
    let unsent_replaced = prefix(LONG_DUMP - 2);
    let sent_replaced = prefix(0);
    let added = prefix(LONG_DUMP);
    let mut expected = initial.clone();
    {
        let mut state = daemon.while_owed(FIRST_PEER, unsent_withdrawn).await;
        assert!(
            state.outbound[&FIRST_PEER]
                .v4
                .dirty
                .contains(&unsent_replaced),
            "precondition: not yet sent"
        );
        state.withdraw_originated_routes(&[unsent_withdrawn]);
        let changes = BTreeMap::from([(unsent_replaced, 7), (sent_replaced, 8), (added, 9)]);
        state.originate_routes(changes.iter().map(|(&p, &m)| route(p, m)).collect());
        expected.remove(&unsent_withdrawn);
        expected.extend(changes);
    }

    peer.read_initial_update().await;
    for (prefix, med) in &initial {
        if *prefix != unsent_withdrawn {
            assert!(
                peer.table.contains_key(prefix),
                "{prefix} missing at End-of-RIB (med {med})"
            );
        }
    }
    peer.read_until(&expected).await;
    peer.read_until_quiet(Duration::from_millis(500)).await;
    assert_eq!(peer.table, expected);
    assert_eq!(peer.end_of_ribs, 1);
    assert_eq!(
        times_announced(&peer, unsent_withdrawn),
        0,
        "a withdrawn route went out"
    );
    assert_eq!(
        times_announced(&peer, unsent_replaced),
        1,
        "the replaced version went out too"
    );
}

// ── (c2) A change during the dump is not held back by it ─────────────────

/// What a blocking controller needs after a restart or reset: a route
/// originated while a long dump is under way, with the session's queue full
/// of it, reaches the peer long before the dump ends, not after its
/// End-of-RIB. It waits for what is already queued and buffered, and a few
/// more of the dump's UPDATEs (see `outbound_queue`'s state contract).
#[tokio::test]
async fn a_change_during_the_dump_reaches_the_peer_before_the_dump_ends() {
    // Twice the usual dump, so that what the connection's buffers hold
    // (up to a few megabytes, depending on the host) is well under half.
    const DUMP: u32 = 2 * LONG_DUMP;
    let daemon = Daemon::start(&[FIRST_PEER], |_| {}).await;
    let initial = distinct_routes(DUMP);
    daemon.originate_large(&initial).await;
    let mut peer = daemon.accept(0).await;

    // The queue fills while the peer does not read.
    drop(daemon.while_owed(FIRST_PEER, prefix(DUMP - 1)).await);
    for _ in 0..50 {
        peer.next_update().await;
    }
    let block = prefix(DUMP);
    daemon.originate(&BTreeMap::from([(block, 7)])).await;
    let mut read = 0_u32;
    while !peer.table.contains_key(&block) {
        peer.next_update().await;
        read += 1;
    }
    assert_eq!(peer.end_of_ribs, 0, "the change waited for the whole dump");
    assert!(
        read < DUMP / 2,
        "the change was message {read} after it was made, of a {DUMP}-route dump"
    );

    let mut expected = initial;
    expected.insert(block, 7);
    peer.read_initial_update().await;
    peer.read_until(&expected).await;
    peer.read_until_quiet(Duration::from_millis(500)).await;
    assert_eq!(peer.table, expected);
    assert_eq!(peer.end_of_ribs, 1);
    assert_eq!(times_announced(&peer, block), 1);
}

// ── (d) ROUTE-REFRESH during the dump ────────────────────────────────────

/// RFC 2918 §4: on a ROUTE-REFRESH "the BGP speaker shall re-advertise to
/// that peer the Adj-RIB-Out". Asked during the dump, every route the peer
/// had already been sent is sent again; the table ends complete, with one
/// End-of-RIB (RFC 4724 §2: it marks the initial update, not the refresh).
#[tokio::test]
async fn route_refresh_during_the_dump_re_advertises_what_was_already_sent() {
    let daemon = Daemon::start(&[FIRST_PEER], |_| {}).await;
    let expected = distinct_routes(LONG_DUMP);
    daemon.originate_large(&expected).await;
    let mut peer = daemon
        .accept_with(
            0,
            90,
            vec![Capability::FourByteAsn(PEER_AS), Capability::RouteRefresh],
        )
        .await;

    drop(daemon.while_owed(FIRST_PEER, prefix(LONG_DUMP - 1)).await);
    for _ in 0..50 {
        peer.next_update().await;
    }
    let before: BTreeSet<_> = peer.announced.iter().copied().collect();
    let sent_before = peer.announced.len();
    assert!(
        !before.is_empty() && peer.end_of_ribs == 0,
        "precondition: mid-dump"
    );
    peer.send(BgpMessage::RouteRefresh(RouteRefreshMessage::new(
        AfiSafi::IPV4_UNICAST,
    )))
    .await;

    peer.read_initial_update().await;
    peer.read_until_quiet(Duration::from_secs(1)).await;
    assert_eq!(peer.table, expected);
    assert_eq!(peer.end_of_ribs, 1);
    let again: BTreeSet<_> = peer.announced[sent_before..].iter().copied().collect();
    let missing: Vec<_> = before.difference(&again).collect();
    assert!(missing.is_empty(), "not re-advertised: {missing:?}");
}

// ── (e) A stuck peer, and a healthy one ──────────────────────────────────

/// RFC 9687 §4: the SendHoldTimer closes a session whose peer reads nothing,
/// and a full queue alone does not (RFC 4271 has no such rule; RFC 4486's Out
/// of Resources is not for it). The stuck peer's session is closed no sooner
/// than its SendHoldTime, never with Out of Resources; the healthy peer, on
/// the same daemon and table, gets all of it and stays up.
#[tokio::test]
async fn a_stuck_peer_is_closed_by_the_send_hold_timer_and_a_healthy_one_is_unaffected() {
    const HOLD: u16 = 3;
    const SEND_HOLD: u32 = 4;
    let daemon = Daemon::start(&[FIRST_PEER, SECOND_PEER], |session| {
        session.hold_time = HOLD;
        session.send_hold_time = SendHoldTime::from_secs(SEND_HOLD, HOLD).unwrap();
    })
    .await;
    // Over 10 MB: more than the stuck peer's connection can buffer.
    let expected = distinct_routes(LONG_DUMP);
    let routes = expected.iter().map(|(&p, &m)| large_route(p, m)).collect();
    daemon.state.write().await.originate_routes(routes);

    let caps = || vec![Capability::FourByteAsn(PEER_AS)];
    let mut stuck = daemon.accept_with(0, HOLD, caps()).await;
    let established = Instant::now();
    let _stuck_alive = stuck.keep_alive();
    let mut healthy = daemon.accept_with(1, HOLD, caps()).await;
    let _healthy_alive = healthy.keep_alive();

    healthy.read_initial_update().await;
    assert_eq!(healthy.table, expected);

    // Wait out the SendHoldTime, then read what the stuck peer was sent.
    tokio::time::sleep(Duration::from_secs(u64::from(SEND_HOLD) + 2)).await;
    let give_up = Instant::now() + TIMEOUT;
    let ended = loop {
        assert!(
            Instant::now() < give_up,
            "the stuck peer's session was never closed"
        );
        match stuck.next_within(TIMEOUT).await {
            Some(Received::Update(update)) => stuck.apply(&update),
            Some(Received::Keepalive) => {}
            Some(Received::Notification(n)) => break Some(n),
            Some(Received::Closed) => break None,
            None => panic!("the stuck peer's session was never closed"),
        }
    };
    if let Some(notification) = &ended {
        assert_ne!(
            notification.error,
            NotificationError::Cease(CeaseError::OutOfResources),
            "closed for a full queue"
        );
        assert_eq!(notification.error, NotificationError::SendHoldTimerExpired);
    }
    assert!(
        stuck.table.len() < expected.len(),
        "precondition: the stuck peer did not get the whole table"
    );
    let state = daemon.state.read().await;
    assert!(
        !state.rib.peer_types.contains_key(&FIRST_PEER),
        "the stuck peer's session is still up"
    );
    drop(state);
    assert!(
        established.elapsed() >= Duration::from_secs(u64::from(SEND_HOLD)),
        "closed before its SendHoldTime"
    );

    // The healthy peer: still up, still sent changes, one End-of-RIB.
    let marker = BTreeMap::from([(prefix(LONG_DUMP), 1)]);
    daemon.originate(&marker).await;
    let mut latest = expected;
    latest.extend(marker);
    healthy.read_until(&latest).await;
    assert_eq!(healthy.end_of_ribs, 1);
}

// ── (f) KEEPALIVEs during a long dump ────────────────────────────────────

/// RFC 4271 §4.4, §6.5: the peer's hold timer runs on messages received. With
/// a 3 s hold time and a dump that lasts longer, held back by a slow reader,
/// no gap between messages reaches the hold time, so the peer would never
/// have cause to close the session.
#[tokio::test]
async fn no_gap_reaches_the_hold_time_during_a_long_dump() {
    const HOLD: u16 = 3;
    let daemon = Daemon::start(&[FIRST_PEER], |session| session.hold_time = HOLD).await;
    let expected = distinct_routes(LONG_DUMP);
    daemon.originate(&expected).await;
    let mut peer = daemon
        .accept_with(0, HOLD, vec![Capability::FourByteAsn(PEER_AS)])
        .await;
    let _alive = peer.keep_alive();

    let started = Instant::now();
    let mut read = 0;
    while peer.end_of_ribs == 0 {
        peer.next_update().await;
        read += 1;
        if read % 100 == 0 {
            // The reader's own pauses, well under the hold time.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    assert!(
        started.elapsed() > Duration::from_secs(u64::from(HOLD)),
        "precondition: the dump outlasts the hold time ({:?})",
        started.elapsed()
    );
    assert_eq!(peer.table, expected);
    let longest = peer.arrivals.windows(2).map(|w| w[1] - w[0]).max().unwrap();
    assert!(
        longest < Duration::from_secs(u64::from(HOLD)),
        "a {longest:?} gap between messages"
    );
}

// ── (g) Reconnecting during the dump ─────────────────────────────────────

/// RFC 4271 §9.1.3, RFC 4724 §2; #373. A session that ends mid-dump owes the
/// next one nothing: the new session gets the table as it is when it starts,
/// in full, with its own End-of-RIB, and none of what the old session still
/// had queued (a route withdrawn in between is never announced to it, and a
/// replaced one only in its new version).
#[tokio::test]
async fn a_session_that_ends_mid_dump_leaves_nothing_to_the_next() {
    let daemon = Daemon::start(&[FIRST_PEER], |_| {}).await;
    let mut expected = distinct_routes(LONG_DUMP);
    daemon.originate_large(&expected).await;

    let first = daemon.accept(0).await;
    let withdrawn = prefix(1);
    let replaced = prefix(2);
    drop(daemon.while_owed(FIRST_PEER, prefix(LONG_DUMP - 1)).await);
    drop(first);
    // Wait for the daemon to see the session end.
    let deadline = Instant::now() + TIMEOUT;
    while daemon
        .state
        .read()
        .await
        .rib
        .peer_types
        .contains_key(&FIRST_PEER)
    {
        assert!(Instant::now() < deadline, "the session never ended");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    daemon.withdraw(&[withdrawn]).await;
    let change = BTreeMap::from([(replaced, 5)]);
    daemon.originate(&change).await;
    expected.remove(&withdrawn);
    expected.extend(change);

    let mut second = daemon.accept(0).await;
    second.read_initial_update().await;
    assert_eq!(second.table, expected, "table at End-of-RIB");
    second.read_until_quiet(Duration::from_millis(500)).await;
    assert_eq!(second.table, expected);
    assert_eq!(second.end_of_ribs, 1);
    assert_eq!(
        times_announced(&second, withdrawn),
        0,
        "the old session's queue leaked"
    );
    assert_eq!(
        times_announced(&second, replaced),
        1,
        "an old version leaked"
    );
}

// ── Stopping with work owed ──────────────────────────────────────────────

/// ADR-017 (#349): a shutdown discards work in flight, it does not drain it.
/// Asked to stop while a dump waits for room, the event loop stops at once:
/// the waits for room are its own futures, not tasks, so nothing goes on
/// sending, and what was owed stays owed.
#[tokio::test]
async fn stopping_the_event_loop_mid_dump_discards_what_is_owed() {
    let mut daemon = Daemon::start(&[FIRST_PEER], |_| {}).await;
    daemon.originate_large(&distinct_routes(LONG_DUMP)).await;
    let mut peer = daemon.accept(0).await;
    let last = prefix(LONG_DUMP - 1);
    drop(daemon.while_owed(FIRST_PEER, last).await);

    let (hand_over, events) = oneshot::channel();
    assert!(daemon.quiesce.take().unwrap().send(hand_over).is_ok());
    tokio::time::timeout(Duration::from_secs(2), events)
        .await
        .expect("the event loop did not stop while work was owed")
        .expect("the event loop ended without handing over its events");

    // The peer reads what had already been handed to the session, then
    // nothing more: no End-of-RIB, and the rest still owed.
    peer.read_until_quiet(Duration::from_secs(1)).await;
    assert_eq!(peer.end_of_ribs, 0);
    assert!(peer.table.len() < LONG_DUMP as usize);
    assert!(
        daemon.state.read().await.outbound[&FIRST_PEER]
            .v4
            .dirty
            .contains(&last)
    );
}
