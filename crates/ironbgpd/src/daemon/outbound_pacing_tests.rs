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
use ironbgp_rib::RouteBuilder;
use ironbgp_session::framing::BgpCodec;
use ironbgp_session::fsm::SendHoldTime;
use ironbgp_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
    PathAttribute, RouteRefreshMessage, UpdateMessage,
};
use ironbgp_session::transport::{self, SessionConfig, SessionEvent, SpawnedSessionHandle};
use ironbgp_types::AfiSafi;
use ironbgp_types::{AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{RwLock, RwLockWriteGuard, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::codec::{FramedRead, FramedWrite};

use super::{DaemonState, build_daemon};
use crate::config;
use crate::lock_timing::trace::Hold;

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
fn route(prefix: Nlri<Ipv4Addr>, med: u32) -> ironbgp_rib::Route<Ipv4Addr> {
    RouteBuilder::new(prefix, Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(NEXT_HOP))
        .med(med.into())
        .peer_type(PeerType::Local)
        .build()
}

/// [`route`], made about 3.6 KB on the wire by 900 communities, so that a
/// few thousand of them are more than the connection's buffers hold.
fn large_route(prefix: Nlri<Ipv4Addr>, med: u32) -> ironbgp_rib::Route<Ipv4Addr> {
    let mut builder = RouteBuilder::new(prefix, Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(NEXT_HOP))
        .med(med.into())
        .peer_type(PeerType::Local);
    for k in 0..900 {
        builder = builder.community(ironbgp_types::Community::new((LOCAL_AS << 16) | k));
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
                if queue.v4.owes(&prefix) {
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
            state.outbound[&FIRST_PEER].v4.owes(&unsent_replaced),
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
    // RFC 4271 §4.4: on a loaded machine the dump can outlast the 90 s hold
    // time, and a peer that sends nothing is then rightly closed (#253).
    let _alive = peer.keep_alive();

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

/// RFC 2918 sets no limit on how often a peer may ask. A burst of requests in
/// the middle of the dump is answered by one more pass over the table, not one
/// for each, and another peer is served meanwhile (#355).
#[tokio::test]
async fn a_burst_of_route_refreshes_is_answered_once_and_other_peers_are_served() {
    const BURST: u64 = 200;
    let daemon = Daemon::start(&[FIRST_PEER, SECOND_PEER], |_| {}).await;
    let mut expected = distinct_routes(LONG_DUMP);
    daemon.originate_large(&expected).await;
    let caps = || vec![Capability::FourByteAsn(PEER_AS), Capability::RouteRefresh];
    let mut other = daemon.accept_with(1, 90, caps()).await;
    // Both keep their session however long the tables take on a busy machine.
    let _other_alive = other.keep_alive();
    other.read_initial_update().await;

    // From here until it reads, this peer's dump cannot finish: the rest is
    // more than the connection holds.
    let mut asking = daemon.accept_with(0, 90, caps()).await;
    drop(daemon.while_owed(FIRST_PEER, prefix(LONG_DUMP - 1)).await);
    for _ in 0..BURST {
        asking
            .send(BgpMessage::RouteRefresh(RouteRefreshMessage::new(
                AfiSafi::IPV4_UNICAST,
            )))
            .await;
    }
    let _asking_alive = asking.keep_alive();
    // Every request has been handled, and the dump is still under way: the
    // initial pass and one for each request were asked for.
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let state = daemon.while_owed(FIRST_PEER, prefix(LONG_DUMP - 1)).await;
        let seen = state.outbound[&FIRST_PEER].v4.passes_seen;
        if seen == 1 + BURST {
            break;
        }
        assert!(seen <= BURST, "{seen} passes asked for");
        drop(state);
        assert!(Instant::now() < deadline, "{seen} passes asked for");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // The other peer gets a new route while all that is owed.
    let new = prefix(LONG_DUMP);
    daemon.originate(&Table::from([(new, 7)])).await;
    expected.insert(new, 7);
    other.read_until(&expected).await;
    drop(daemon.while_owed(FIRST_PEER, prefix(LONG_DUMP - 1)).await);

    asking.read_initial_update().await;
    asking.read_until_quiet(Duration::from_secs(1)).await;
    assert_eq!(asking.table, expected);
    let mut times = BTreeMap::new();
    for p in &asking.announced {
        *times.entry(*p).or_insert(0) += 1;
    }
    // The new route is a change as well, and may go once more as that.
    times.remove(&new);
    let not_twice: Vec<_> = times.iter().filter(|(_, n)| **n != 2).collect();
    assert!(not_twice.is_empty(), "not announced twice: {not_twice:?}");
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
    // No later than the stuck peer's session is established.
    let dialled = Instant::now();
    let mut stuck = daemon.accept_with(0, HOLD, caps()).await;
    let _stuck_alive = stuck.keep_alive();
    // When the daemon is first seen with the stuck peer's session up, and
    // then down: watched from now, while the healthy peer reads, so the close
    // is stamped when it happens and not when the test gets round to it.
    let watch = {
        let state = Arc::clone(&daemon.state);
        tokio::spawn(async move {
            let mut up = None;
            loop {
                let is_up = state.read().await.rib.peer_types.contains_key(&FIRST_PEER);
                match (is_up, up) {
                    (true, None) => up = Some(Instant::now()),
                    (false, Some(up)) => return (up, Instant::now()),
                    _ => {}
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
    let mut healthy = daemon.accept_with(1, HOLD, caps()).await;
    let _healthy_alive = healthy.keep_alive();

    healthy.read_initial_update().await;
    assert_eq!(healthy.table, expected);

    // Until the daemon has closed the stuck peer's session, then read what
    // it was sent. (A fixed wait of the SendHoldTime here made the bound
    // below hold whenever the close came: #253.)
    let (up, closed) = tokio::time::timeout(TIMEOUT, watch)
        .await
        .expect("the stuck peer's session was never closed")
        .unwrap();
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
    // Stamped no earlier than the close and no later than establishment, so
    // a shorter span is a close before the SendHoldTime, whatever the load.
    assert!(
        closed - dialled >= Duration::from_secs(u64::from(SEND_HOLD)),
        "closed before its SendHoldTime: seen up {:?} and down {:?} after the dial",
        up - dialled,
        closed - dialled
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
            .owes(&last)
    );
}

// ── Bounded holds of the state lock during a large dump (#281 part 3) ────

/// Routes in the large dump: enough that evaluating them all in one hold, as
/// the one-pass mark before #281 part 3 did, takes far longer than a hold may.
const LARGE_DUMP: u32 = 200_000;

/// The `i`th host route of the large dump, in 10.0.0.0/8.
fn host(i: u32) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap()
}

/// [`route`] with 200 communities: about 850 octets of attributes.
fn dump_route(prefix: Nlri<Ipv4Addr>, med: u32) -> ironbgp_rib::Route<Ipv4Addr> {
    let mut builder = RouteBuilder::new(prefix, Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(NEXT_HOP))
        .med(med.into())
        .peer_type(PeerType::Local);
    for k in 0..200 {
        builder = builder.community(ironbgp_types::Community::new((LOCAL_AS << 16) | k));
    }
    builder.build()
}

/// What a large dump showed, from a trace of the state lock and the peer.
struct LargeDump {
    /// Every timed hold of the state lock from the start of the dump.
    holds: Vec<Hold>,
    /// Each time a management request (a write every 2 ms through the dump,
    /// from another thread) found the lock taken: when it was queued for the
    /// lock, and when it had it.
    waits: Vec<(Instant, Instant)>,
    /// A block and its unblock made during the dump: how long each call took
    /// (wait and hold), and how long until the peer saw it.
    block: (Duration, Duration),
    unblock: (Duration, Duration),
    /// When the block and the unblock were asked for, by the kind of their
    /// holds.
    calls: [(&'static str, Instant); 2],
    /// End-of-RIB had not yet come when the block reached the peer.
    block_mid_dump: bool,
    /// The initial walk had yet to reach the block's prefix when it was made.
    block_ahead: bool,
    /// The longest the walk's pending list (its order list) was: what one
    /// window search may look through.
    walked_peak: usize,
    /// Prefixes of the dump the peer had received when the block was made,
    /// and when it arrived.
    block_received: (usize, usize),
}

/// Every sample of the histogram `name`, by its `kind` label.
fn samples_by_kind(
    snapshot: metrics_util::debugging::Snapshot,
    name: &str,
) -> BTreeMap<String, Vec<f64>> {
    use metrics_util::debugging::DebugValue;
    let mut out = BTreeMap::<String, Vec<f64>>::new();
    for (key, _, _, value) in snapshot.into_vec() {
        if key.key().name() != name {
            continue;
        }
        let kind = key
            .key()
            .labels()
            .find(|l| l.key() == "kind")
            .map(|l| l.value().to_string())
            .unwrap_or_default();
        if let DebugValue::Histogram(v) = value {
            out.entry(kind)
                .or_default()
                .extend(v.iter().map(|f| f.into_inner()));
        }
    }
    out
}

/// Sends a [`LARGE_DUMP`]-route table, 50 routes per attribute set, to a peer that reads
/// as fast as it can, with the daemon's own hold limits, while a management
/// writer takes the lock every 2 ms; blocks and unblocks a prefix once the
/// dump is under way. The lock's holds are traced (`lock_timing::trace`) on
/// this thread: the test's runtime runs the event loop, the sessions and the
/// peer on it.
async fn large_dump() -> LargeDump {
    large_dump_or_its_start(false)
        .await
        .expect("the whole dump")
}

/// How much work a hold did: the CPU time its thread spent in it. Its
/// wall-clock time also counts any time the OS gave the CPU to another
/// thread, which on a loaded machine can be tens of milliseconds of no work
/// of the daemon's (#253).
fn work(hold: &Hold) -> Duration {
    hold.cpu
        .expect("the test's runtime has one thread: a hold ends where it began")
}

/// The hold that did the most work, if any.
fn most_work(holds: &[Hold]) -> Option<&Hold> {
    holds.iter().max_by_key(|h| work(h))
}

/// The holds that did more than `bound` of work.
///
/// Time a hold's thread was blocked is printed, not bounded. Under load it
/// was: a pump hold of 2.5 ms of CPU time was blocked for 179 ms, while the
/// thread was not waiting for a CPU. Nothing in a pump sleeps or does
/// blocking I/O. The likeliest cause is a lock shared with another thread,
/// such as the allocator's or the kernel's memory map, held by a thread the
/// OS had descheduled. A test cannot tell that apart from the daemon
/// blocking, so a bound on it would fail for the machine's load (#253).
fn over_the_bound(holds: &[Hold], bound: Duration) -> Vec<&Hold> {
    holds.iter().filter(|h| work(h) > bound).collect()
}

/// The most holds of the event loop (every kind but the test's own `grpc_`
/// calls) that began while one of `waits` was queued, and that wait.
///
/// tokio's `RwLock` queues requests in order, and the event loop, one task,
/// asks for the lock again only after it lets it go. So a writer that queues
/// waits for the hold under way, or for the one the event loop had queued
/// already, and not for the one after: at most one begins while it waits.
/// (The hold under way can be stamped after the writer queued, if its
/// thread was descheduled in between; it is the only one then.) Counting
/// holds needs no real-time tolerance: a writer descheduled once it is
/// queued, or once it has the lock, waits longer but through no more holds.
fn most_holds_waited_through(
    holds: &[Hold],
    waits: &[(Instant, Instant)],
) -> (usize, Option<(Instant, Instant)>) {
    waits
        .iter()
        .map(|&(queued, granted)| {
            let n = holds
                .iter()
                .filter(|h| !h.kind.starts_with("grpc_"))
                .filter(|h| h.acquired > queued && h.acquired < granted)
                .count();
            (n, Some((queued, granted)))
        })
        .max_by_key(|&(n, _)| n)
        .unwrap_or((0, None))
}

/// [`large_dump`]; or, if `start_only`, the longest hold until the peer has
/// its first prefixes, and `None` (a negative control's whole-table hold
/// comes first, and the rest of such a dump can outlast the test peer's hold
/// timer on a slow machine).
async fn large_dump_or_its_start(start_only: bool) -> Option<LargeDump> {
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _recording = metrics::set_default_local_recorder(&recorder);

    let daemon = Daemon::start(&[FIRST_PEER], |_| {}).await;
    let tracing = crate::lock_timing::trace::start(&daemon.state);
    {
        let mut state = daemon.state.write().await;
        state.hold_limits = super::outbound_queue::HoldLimits::DAEMON;
        // 10 routes an attribute set of about 850 octets: some 20,000
        // UPDATEs and 17 MB, so that neither the session's queue (256
        // UPDATEs) nor the connection's buffers hold more than a small part
        // of the dump.
        state.originate_routes(
            (0..LARGE_DUMP)
                .map(|i| dump_route(host(i), 1000 + i / 10))
                .collect(),
        );
    }
    let mut peer = daemon.accept(0).await;
    // RFC 4271 §4.4: a peer sends KEEPALIVEs within its hold time. On a
    // loaded machine the dump can outlast the 90 s hold time, and a peer
    // that only reads is then closed with Hold Timer Expired (#253).
    let _alive = peer.keep_alive();
    if start_only {
        while peer.table.len() < 1000 {
            peer.next_update().await;
        }
        let holds = tracing.holds();
        let most = most_work(&holds).expect("holds were traced");
        eprintln!("one pass: {most:?}");
        let bound = super::outbound_queue::HOLD_TIME + HOLD_TOLERANCE;
        assert!(
            !over_the_bound(&holds, bound).is_empty(),
            "the check missed {most:?}"
        );
        return None;
    }

    // A management request every 2 ms, from its own thread and runtime, as
    // gRPC's would be on the daemon's multi-threaded runtime: its wait is the
    // lock's, not this test runtime's scheduling of the event loop and the
    // peer on one thread.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let manager = {
        let (state, stop) = (Arc::clone(&daemon.state), Arc::clone(&stop));
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let mut waits = Vec::new();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    // Polled once, a request that cannot have the lock is
                    // queued for it; the wait is timed from then.
                    let mut write = std::pin::pin!(state.write());
                    let ready = std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(match write.as_mut().poll(cx) {
                            std::task::Poll::Ready(guard) => Some(guard),
                            std::task::Poll::Pending => None,
                        })
                    })
                    .await;
                    if let Some(guard) = ready {
                        drop(guard);
                    } else {
                        let queued = Instant::now();
                        let guard = write.await;
                        waits.push((queued, Instant::now()));
                        drop(guard);
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                waits
            })
        })
    };

    // The dump is under way: a block, then its unblock, as gRPC makes them.
    while peer.table.len() < LARGE_DUMP as usize / 10 {
        peer.next_update().await;
    }
    // A new prefix inside the dump's range, which the walk has yet to reach:
    // the case of a block made during a dump, whose prefix sorts anywhere.
    let blocked = Nlri::new(Ipv4Addr::new(10, 3, 0, 0), 24).unwrap();
    let received_before = peer.table.len();
    let at = Instant::now();
    let block_called = at;
    let ahead = {
        let mut state = crate::lock_timing::write_timed(&daemon.state, "grpc_originate").await;
        let ahead = state.outbound.values().any(|q| {
            q.v4.walk.is_some_and(|w| {
                w.mode == super::outbound_queue::WalkMode::Initial && w.is_ahead(blocked)
            })
        });
        state.originate_routes(vec![route(blocked, 7)]);
        ahead
    };
    let call = at.elapsed();
    while !peer.table.contains_key(&blocked) {
        peer.next_update().await;
    }
    let block = (call, at.elapsed());
    let block_mid_dump = peer.end_of_ribs == 0;
    let block_received = (received_before, peer.table.len() - 1);
    let at = Instant::now();
    let unblock_called = at;
    crate::lock_timing::write_timed(&daemon.state, "grpc_withdraw")
        .await
        .withdraw_originated_routes(&[blocked]);
    let call = at.elapsed();
    while peer.table.contains_key(&blocked) {
        peer.next_update().await;
    }
    let unblock = (call, at.elapsed());

    peer.read_initial_update().await;
    assert_eq!(peer.table.len(), LARGE_DUMP as usize, "table at End-of-RIB");
    let walked_peak = daemon
        .state
        .read()
        .await
        .outbound
        .values()
        .map(|q| q.v4.walked.peak_order)
        .max()
        .unwrap_or_default();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let waits = manager.join().unwrap();

    // Wall-clock times, from the lock's metrics, for the record: they
    // include time the OS kept a thread off the CPU, so no check uses them.
    let wall = samples_by_kind(snapshotter.snapshot(), "ironbgpd_state_lock_hold_seconds");
    eprintln!(
        "wall-clock holds per kind (count, max s, total s): {:?}",
        wall.iter()
            .map(|(k, v)| (
                k,
                v.len(),
                v.iter().copied().fold(0.0, f64::max),
                v.iter().sum::<f64>()
            ))
            .collect::<Vec<_>>()
    );
    let longest_wait = waits.iter().map(|(q, g)| *g - *q).max();
    eprintln!(
        "management writes: {} waits, the longest {longest_wait:?} wall-clock",
        waits.len()
    );
    Some(LargeDump {
        holds: tracing.holds(),
        waits,
        block,
        unblock,
        calls: [
            ("grpc_originate", block_called),
            ("grpc_withdraw", unblock_called),
        ],
        block_mid_dump,
        block_ahead: ahead,
        walked_peak,
        block_received,
    })
}

/// How far past `HOLD_TIME` a hold's work (CPU time) may run in these tests:
/// the clock is read every 64 prefixes and after each UPDATE, and an
/// unoptimised test build is slow. Still two orders of magnitude below what
/// one pass over the table takes (see the negative control below).
const HOLD_TOLERANCE: Duration = Duration::from_millis(40);

/// #281 part 3: no hold of the state lock during a large dump does more than
/// `HOLD_TIME` plus [`HOLD_TOLERANCE`] of work (CPU time); and a management
/// request queued behind the dump waits through at most one of them (tokio's
/// `RwLock` is fair: a queued writer gets the lock before the event loop
/// takes it again). So it waits for no more than one bounded hold. And a
/// block made during the dump, and its unblock, reach the peer well before
/// the dump would otherwise end.
///
/// Work is CPU time and waits are counted in holds, not wall-clock time: on
/// a loaded machine the OS can keep the thread holding the lock, or the
/// writer once it has it, off the CPU for tens of milliseconds, which is no
/// work of the daemon's (#253: a wall-clock bound failed so, by 1.4 ms).
#[tokio::test]
async fn no_hold_of_the_state_lock_during_a_large_dump_outlasts_its_bound() {
    let bound = super::outbound_queue::HOLD_TIME + HOLD_TOLERANCE;
    let dump = large_dump().await;
    let most = most_work(&dump.holds).expect("holds were traced");
    eprintln!(
        "most work in one hold: {:?} of CPU time ({:?} wall-clock), at {}",
        work(most),
        most.wall,
        most.kind
    );
    eprintln!(
        "longest blocked in one hold: {:?}; longest wall-clock hold: {:?}",
        dump.holds.iter().filter_map(|h| h.blocked).max(),
        dump.holds.iter().map(|h| h.wall).max()
    );
    assert!(
        dump.holds.iter().any(|h| h.kind == "outbound_pump"),
        "precondition: the dump was pumped in holds of its own"
    );
    let over = over_the_bound(&dump.holds, bound);
    assert!(over.is_empty(), "holds over the {bound:?} bound: {over:?}");
    let (through, wait) = most_holds_waited_through(&dump.holds, &dump.waits);
    assert!(
        !dump.waits.is_empty(),
        "precondition: a management write queued behind a hold"
    );
    assert!(
        through <= 1,
        "a management write waited through {through} of the event loop's holds: {wait:?}"
    );
    eprintln!(
        "block: call {:?}, at the peer after {:?}, with {:?} of {LARGE_DUMP} dump prefixes \
         received before it was made and when it arrived; unblock: call {:?}, at the peer after {:?}",
        dump.block.0, dump.block.1, dump.block_received, dump.unblock.0, dump.unblock.1
    );
    // Each call's own hold is among those bounded above; it waited through
    // at most one of the event loop's.
    for (kind, called) in dump.calls {
        let hold = dump
            .holds
            .iter()
            .find(|h| h.kind == kind)
            .unwrap_or_else(|| panic!("no {kind} hold was traced"));
        let (through, _) = most_holds_waited_through(&dump.holds, &[(called, hold.acquired)]);
        assert!(
            through <= 1,
            "the {kind} call waited through {through} of the event loop's holds"
        );
    }
    // Not held back by the dump: it arrives before End-of-RIB, behind what
    // the connection had buffered and a few of the walk's UPDATEs, not
    // behind the rest of the dump.
    // The work of a window search is bounded by a hold's worth, not by the
    // table: the walk's pending list never held more than a few holds of
    // prefixes (here a table of 200,000). With #379's one dirty set for the
    // whole dump, it held the table.
    let bound = 2 * super::outbound_queue::HOLD_PREFIXES + 64;
    assert!(
        dump.walked_peak <= bound,
        "the walk's pending list reached {} items; bound {bound}",
        dump.walked_peak
    );
    assert!(
        dump.block_ahead,
        "precondition: the walk had yet to reach the block"
    );
    assert!(dump.block_mid_dump, "the block waited for the whole dump");
    let (before, arrived) = dump.block_received;
    assert!(
        arrived - before < LARGE_DUMP as usize / 2,
        "{} dump prefixes went out between the block and its arrival",
        arrived - before
    );
}

/// Negative control: with each walk step visiting the whole table in one
/// hold, as the one-pass mark did, the same check fails.
#[tokio::test]
async fn the_hold_bound_check_fails_against_a_one_pass_mark() {
    let _on = super::mutants::activate(super::mutants::Mutant::WholeTableInOneStep);
    assert!(large_dump_or_its_start(true).await.is_none());
}

/// Negative control for the checks on a recorded trace: a writer the event
/// loop took the lock ahead of twice, and a hold that did too much work, are
/// each caught; the test's own calls are not counted against a writer, and
/// a hold that took long only in wall-clock time (its thread off the CPU) is
/// not over the bound.
#[test]
fn the_trace_checks_catch_what_they_bound() {
    let t0 = Instant::now();
    let ms = Duration::from_millis;
    let hold = |kind, at, wall, cpu, blocked| Hold {
        kind,
        enqueued: None,
        granted: 0,
        released: 0,
        acquired: t0 + ms(at),
        wall: ms(wall),
        cpu: Some(ms(cpu)),
        blocked: Some(ms(blocked)),
        usage: None,
    };
    let holds = [
        hold("outbound_pump", 1, 2, 2, 0),
        hold("grpc_originate", 3, 1, 1, 0),
        hold("outbound_pump", 5, 2, 2, 0),
    ];
    // Queued from 0 to 4 ms: one of the event loop's holds and the test's call.
    assert_eq!(most_holds_waited_through(&holds, &[(t0, t0 + ms(4))]).0, 1);
    // Queued from 0 to 6 ms: two of the event loop's holds went first.
    assert_eq!(
        most_holds_waited_through(&holds, &[(t0, t0 + ms(4)), (t0, t0 + ms(6))]).0,
        2
    );

    let bound = ms(10);
    assert!(over_the_bound(&holds, bound).is_empty());
    let descheduled = hold("outbound_pump", 7, 500, 3, 0);
    assert!(over_the_bound(&[descheduled], bound).is_empty());
    let busy = hold("outbound_pump", 7, 11, 11, 0);
    assert_eq!(over_the_bound(&[busy], bound).len(), 1);
}

/// Negative control: with a change ahead of the initial walk left to the
/// walk, the block waits for the walk to reach its prefix, near the end of
/// the dump, and the latency check fails.
#[tokio::test]
async fn the_latency_check_fails_when_changes_ahead_wait_for_the_walk() {
    let _on = super::mutants::activate(super::mutants::Mutant::ChangesAheadWaitForTheWalk);
    let dump = large_dump().await;
    let (before, arrived) = dump.block_received;
    eprintln!(
        "ahead left to the walk: {} dump prefixes went out before the block",
        arrived - before
    );
    assert!(
        dump.block_ahead,
        "precondition: the walk had yet to reach the block"
    );
    assert!(
        arrived - before >= LARGE_DUMP as usize / 2,
        "the check missed a block that waited for the walk"
    );
}

// ── (i) A single change during a batch's backlog (ADR-082) ───────────────

/// What a peer that stopped reading during a large batch saw once it read
/// again: how many UPDATEs it read before a single block, and before a
/// single unblock, both made after the batch was applied (`OriginateRoute`
/// and `WithdrawOriginatedRoute` call `originate_route` and
/// `withdraw_originated_route`).
struct Backlog {
    batch: u32,
    /// UPDATEs read until the block was there, and until the unblocked
    /// prefix was gone.
    block_after: u32,
    unblock_after: u32,
}

async fn single_changes_during_a_batch_backlog() -> Backlog {
    // Twice the usual dump, so that what the connection's buffers hold
    // (up to a few megabytes, depending on the host) is well under half.
    const BATCH: u32 = 2 * LONG_DUMP;
    let daemon = Daemon::start(&[FIRST_PEER], |_| {}).await;
    // Announced, and at the peer, before the batch: the single unblock.
    let held = prefix(BATCH);
    daemon.originate(&BTreeMap::from([(held, 5)])).await;
    let mut peer = daemon.accept(0).await;
    // RFC 4271 §4.4: a peer that sends nothing during a long read is rightly
    // closed (#253).
    let _alive = peer.keep_alive();
    peer.read_initial_update().await;
    assert_eq!(peer.table, BTreeMap::from([(held, 5)]));

    // The batch, one request, while the peer does not read: its UPDATEs
    // fill the session's queue and the connection, and the rest stays owed
    // in the daemon.
    let batch = distinct_routes(BATCH);
    daemon.originate_large(&batch).await;
    drop(daemon.while_owed(FIRST_PEER, prefix(BATCH - 1)).await);

    // Single changes, as the management API makes them.
    let block = prefix(BATCH + 1);
    {
        let mut state = daemon.state.write().await;
        state.originate_route(route(block, 7));
        state.withdraw_originated_route(held);
    }

    let (mut read, mut block_after, mut unblock_after) = (0_u32, None, None);
    while block_after.is_none() || unblock_after.is_none() {
        peer.next_update().await;
        read += 1;
        if block_after.is_none() && peer.table.contains_key(&block) {
            block_after = Some(read);
        }
        if unblock_after.is_none() && !peer.table.contains_key(&held) {
            unblock_after = Some(read);
        }
    }
    // Nothing lost or reordered for any prefix: the peer ends with the
    // batch and the block, without the unblocked prefix, each sent once.
    let mut expected = batch;
    expected.insert(block, 7);
    peer.read_until(&expected).await;
    peer.read_until_quiet(Duration::from_millis(500)).await;
    assert_eq!(peer.table, expected);
    assert_eq!(times_announced(&peer, block), 1);
    Backlog {
        batch: BATCH,
        block_after: block_after.unwrap(),
        unblock_after: unblock_after.unwrap(),
    }
}

/// #281: a single change made while a large batch is still owed to a peer
/// that reads slower than the batch was applied goes ahead of the batch's
/// backlog, not behind it. It waits only for what is already in the
/// session's queue and the connection; on `main` before ADR-082 it waited
/// for the whole batch. Counted in UPDATEs read, not in time (TESTING.md
/// lessons 5 and 13).
#[tokio::test]
async fn a_single_change_during_a_batch_backlog_goes_ahead_of_it() {
    let seen = single_changes_during_a_batch_backlog().await;
    eprintln!(
        "block after {} and unblock after {} UPDATEs, of a {}-route batch",
        seen.block_after, seen.unblock_after, seen.batch
    );
    for (what, after) in [("block", seen.block_after), ("unblock", seen.unblock_after)] {
        assert!(
            after < seen.batch / 2,
            "the {what} was UPDATE {after} after it was made, behind a {}-route batch",
            seen.batch
        );
    }
}

/// Negative control: with single changes left in their place behind the
/// batch, both wait for nearly all of it, and the check above fails.
#[tokio::test]
async fn the_backlog_check_fails_when_single_changes_wait_behind_the_batch() {
    let _on = super::mutants::activate(super::mutants::Mutant::SingleChangesNotAhead);
    let seen = single_changes_during_a_batch_backlog().await;
    eprintln!(
        "not ahead: block after {} and unblock after {} UPDATEs, of a {}-route batch",
        seen.block_after, seen.unblock_after, seen.batch
    );
    assert!(
        seen.block_after >= seen.batch / 2,
        "the check missed a block behind the batch"
    );
    assert!(
        seen.unblock_after >= seen.batch / 2,
        "the check missed an unblock behind the batch"
    );
}

/// Issue #607, over a real session: the controller splits a block, making
/// before it breaks. The halves are the end of an answered `OriginateRoutes`
/// batch; then one `WithdrawOriginatedRoute` removes the block. Every set the
/// controller asked for covers the block's addresses, so the peer must hold a
/// route covering them after every UPDATE.
#[tokio::test]
async fn a_split_behind_a_batch_backlog_leaves_no_gap() {
    const BATCH: u32 = 2 * LONG_DUMP;
    let nlri = |s: &str| s.parse::<Nlri<Ipv4Addr>>().unwrap();
    let block = nlri("198.51.100.0/24");
    let halves = [nlri("198.51.100.0/25"), nlri("198.51.100.128/25")];
    let daemon = Daemon::start(&[FIRST_PEER], |_| {}).await;
    daemon.originate(&BTreeMap::from([(block, 5)])).await;
    let mut peer = daemon.accept(0).await;
    let _alive = peer.keep_alive();
    peer.read_initial_update().await;
    assert_eq!(peer.table, BTreeMap::from([(block, 5)]));

    daemon.originate_large(&distinct_routes(BATCH)).await;
    daemon
        .originate(&halves.iter().map(|&h| (h, 5)).collect())
        .await;
    drop(daemon.while_owed(FIRST_PEER, halves[1]).await);
    daemon.state.write().await.withdraw_originated_route(block);

    let (mut read, mut uncovered) = (0_u32, 0_u32);
    let mut opened = None;
    while !halves.iter().all(|h| peer.table.contains_key(h)) {
        peer.next_update().await;
        read += 1;
        if !peer.table.contains_key(&block) && !halves.iter().all(|h| peer.table.contains_key(h)) {
            uncovered += 1;
            opened.get_or_insert(Instant::now());
        }
    }
    assert_eq!(
        uncovered,
        0,
        "uncovered after {uncovered} of {read} UPDATEs, for {:?}",
        opened.map(|at| at.elapsed())
    );
}
