// daemon/session_isolation_tests.rs — what a peer is sent on a new session
// must come from that session, never from the one it replaced (#281).
//
// RFC 4271 §3.1: closing the connection "implicitly removes all routes the
// pair of speakers had advertised to each other from service", and §3: "The
// initial data flow is the portion of the BGP routing table that is allowed by
// the export policy, called the Adj-Ribs-Out". §9.1.3 runs Phase 3 "when a new
// BGP speaker connection has been established": "All routes in the Loc-RIB are
// processed into Adj-RIBs-Out according to configured policy". §9.2: "All
// newly installed routes and all newly unfeasible routes for which there is no
// replacement route SHALL be advertised to its peers by means of an UPDATE
// message." RFC 4724 §2: End-of-RIB marks "the completion of the initial
// routing update after the session is established".
//
// So the new session's peer starts from nothing, and what it receives up to
// End-of-RIB must be export(Loc-RIB) at the time of the dump. An UPDATE built
// for the previous session reflects an older Loc-RIB; if it reaches the new
// session, nothing ever withdraws what it announced, because the new session's
// Adj-RIB-Out starts empty and never recorded it.
//
// The window: the session task and the event loop run apart. The session
// emits `Terminated` for the old connection and, after a quick reconnect,
// `Established` for the new one, while the event loop is still behind both
// (busy with an earlier batch, or the events sit in the forwarding task or the
// event channel). Until the event loop handles `Terminated`, the daemon treats
// the old session as up and queues UPDATEs for it. Before #373 was fixed they
// went on the peer's one channel, which the new session shared: it discarded
// the channel when it reached Established, but anything queued after that was
// sent on the new session.
//
// The tests make that lag explicit instead of racing for it: a wrapper around
// the real session handle holds `Terminated`, and the `Established` behind it,
// back from the event loop until the test releases each one. Everything else
// is the real daemon: `build_daemon`, `run_event_loop`, real session tasks and
// a hand-driven peer over loopback TCP. The oracle is the peer: the table it
// builds from the UPDATEs it receives, against the routes the test originated.
//
// Both tests failed before #373 was fixed, when a peer's sessions shared one
// UPDATE queue: the peer's first UPDATE on the new session announced the route
// originated in the window, and the peer still held it after the dump and
// after later UPDATEs, although it was withdrawn. Each session now has its own
// queue, made when it is Established and closed when it ends, so what was
// queued for the old one cannot reach the new one.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use futures::SinkExt;
use ironbgp_rib::RouteBuilder;
use ironbgp_session::framing::BgpCodec;
use ironbgp_session::message::{
    BgpMessage, Capability, OpenMessage, RouteRefreshMessage, UpdateMessage,
};
use ironbgp_session::transport::{
    self, NotificationDelivery, SessionCommand, SessionConfig, SessionEvent, SessionHandle,
    SpawnedSessionHandle,
};
use ironbgp_types::{AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, mpsc, oneshot};
use tokio_util::codec::FramedWrite;

use super::session_restart_tests::PeerConn;
use super::{DaemonState, build_daemon, run_event_loop};
use crate::config;

const LOCAL_AS: u32 = 65001;
/// iBGP: over loopback the daemon's own address is the peer's, so an eBGP peer
/// would be sent no route at all (the rewritten NEXT_HOP would be the peer's
/// own address). Nothing here depends on the kind of peer.
const PEER_AS: u32 = LOCAL_AS;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const PEER_IP: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const CONNECT_RETRY: Duration = transport::MIN_CONNECT_RETRY_TIME;
const TIMEOUT: Duration = Duration::from_secs(5);
const NEXT_HOP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// Originated before the reconnect and kept throughout.
const KEPT: &str = "10.1.0.0/16";
/// Originated while the event loop has not yet seen the old session end, and
/// withdrawn before it sees the new one begin.
const TRANSIENT: &str = "10.2.0.0/16";
/// Originated after the new session's dump, to read the peer up to a known
/// point.
const MARKER: &str = "10.255.0.0/16";

fn nlri(s: &str) -> Nlri<Ipv4Addr> {
    s.parse().unwrap()
}

/// The destinations a peer holds. Every route here is originated with the same
/// attributes and exported by the same accept-all policy, so which destinations
/// the peer holds is what the oracle compares.
type Table = BTreeSet<Nlri<Ipv4Addr>>;

fn table(prefixes: &[&str]) -> Table {
    prefixes.iter().map(|p| nlri(p)).collect()
}

fn is_end_of_rib(update: &UpdateMessage) -> bool {
    update.withdrawn.is_empty() && update.attributes.is_empty() && update.announced.is_empty()
}

// ── The gate between the session task and the event loop ──────────────────

/// A session event held back from the event loop, and its release.
struct Held {
    /// What the held event is, by [`kind`].
    kind: &'static str,
    release: oneshot::Sender<()>,
}

fn kind(event: &SessionEvent) -> &'static str {
    match event {
        SessionEvent::Established(_) => "Established",
        SessionEvent::Terminated(_) => "Terminated",
        SessionEvent::RouteUpdate(_) => "RouteUpdate",
        SessionEvent::RouteRefresh(_) => "RouteRefresh",
        SessionEvent::Retired(_) => "Retired",
    }
}

/// A real session handle that holds each `Terminated`, and the event the
/// session emits after it, back from the event loop until the test releases
/// each one.
///
/// `Terminated` is reported only once the session has also emitted the next
/// event, so when the test sees it, the session has already done everything
/// that comes before that event (for `Established`: made its UPDATE queue,
/// and closed the old one). The forwarding task asks for the next event only once the
/// previous one is queued for the event loop, so while an event is held,
/// nothing the session emitted after it reaches the event loop.
struct Gated {
    inner: SpawnedSessionHandle,
    gate: mpsc::Sender<Held>,
    /// The event read after a `Terminated`, held until released in turn.
    next: Option<SessionEvent>,
}

impl Gated {
    async fn hold(&self, event: SessionEvent) -> SessionEvent {
        let (release, released) = oneshot::channel();
        let shown = Held {
            kind: kind(&event),
            release,
        };
        if self.gate.send(shown).await.is_ok() {
            let _ = released.await;
        }
        event
    }
}

impl SessionHandle for Gated {
    async fn start(&self) {
        self.inner.start().await;
    }
    async fn next_event(&mut self) -> Option<SessionEvent> {
        if let Some(event) = self.next.take() {
            return Some(self.hold(event).await);
        }
        let event = self.inner.next_event().await?;
        if !matches!(event, SessionEvent::Terminated(_)) {
            return Some(event);
        }
        self.next = self.inner.next_event().await;
        Some(self.hold(event).await)
    }
    fn stop_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.inner.stop_sender()
    }
    fn incoming_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.inner.incoming_sender()
    }
    async fn send_route_refresh(&self, rr: RouteRefreshMessage) {
        self.inner.send_route_refresh(rr).await;
    }
    async fn set_reconnect_capabilities(&self, caps: Vec<Capability>) {
        self.inner.set_reconnect_capabilities(caps).await;
    }
}

// ── The daemon and its peer ──────────────────────────────────────────────

struct Daemon {
    /// Where the session dials the peer.
    listener: TcpListener,
    state: Arc<RwLock<DaemonState>>,
    event_tx: mpsc::Sender<(IpAddr, SessionEvent)>,
    incoming: Arc<RwLock<std::collections::HashMap<IpAddr, mpsc::Sender<SessionCommand>>>>,
    gate: mpsc::Receiver<Held>,
    /// Whether both ends advertise Graceful Restart.
    graceful_restart: bool,
}

impl Daemon {
    /// The daemon with one iBGP peer, as `run_with` assembles it, minus the
    /// management API and command processor, which these tests do not use.
    async fn start(graceful_restart: bool) -> Self {
        let listener = TcpListener::bind((PEER_IP, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let graceful_restart_time = if graceful_restart { 120 } else { 0 };
        let cfg: config::Config = toml::from_str(&format!(
            "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\nbgp_port = 0\n\
             graceful_restart_time = {graceful_restart_time}\n\
             [[peers]]\naddress = \"{PEER_IP}\"\nport = {port}\nremote_as = {PEER_AS}\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n"
        ))
        .unwrap();
        let (gate_tx, gate) = mpsc::channel(1);
        let spawn = move |mut session: SessionConfig| -> Gated {
            session.connect_retry_time = CONNECT_RETRY;
            Gated {
                inner: transport::spawn(session),
                gate: gate_tx.clone(),
                next: None,
            }
        };
        let (state, event_rx, event_tx, stop_senders, incoming, _md5) =
            build_daemon(&cfg, spawn).await;
        tokio::spawn(run_event_loop(
            event_rx,
            Arc::clone(&state),
            Arc::clone(&stop_senders),
            None,
        ));
        Self {
            listener,
            state,
            event_tx,
            incoming,
            gate,
            graceful_restart,
        }
    }

    fn peer_capabilities(&self) -> Vec<Capability> {
        let mut capabilities = vec![Capability::FourByteAsn(PEER_AS)];
        if self.graceful_restart {
            // A family, so that a new connection replaces the session: RFC
            // 4724 §5 applies the override only "if the Graceful Restart
            // Capability with one or more AFIs/SAFIs has been received" (#531).
            capabilities.push(Capability::GracefulRestart {
                restart_flags: 0,
                restart_time: 120,
                families: vec![ironbgp_session::message::GracefulRestartFamily {
                    afi_safi: ironbgp_types::AfiSafi::IPV4_UNICAST,
                    forwarding_preserved: false,
                }],
            });
        }
        capabilities
    }

    fn open(&self) -> BgpMessage {
        BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: u16::try_from(PEER_AS).unwrap(),
            hold_time: 90,
            bgp_id: PEER_ID,
            capabilities: self.peer_capabilities(),
        })
    }

    /// Accepts the session's next dial and completes the handshake. The
    /// session is Established once it has read the final KEEPALIVE.
    async fn accept(&self) -> PeerConn {
        let (stream, _) = tokio::time::timeout(TIMEOUT, self.listener.accept())
            .await
            .expect("the session never dialled the peer")
            .unwrap();
        let mut conn = PeerConn::receive_open(stream).await;
        conn.send(self.open()).await;
        assert!(matches!(conn.recv().await, BgpMessage::Keepalive));
        conn.send(BgpMessage::Keepalive).await;
        conn
    }

    /// RFC 4724 §4.2: the peer opens a new connection while the session still
    /// considers the old one Established. The peer speaks first, as a
    /// restarting speaker that dials out does; the session reads its OPEN,
    /// closes the old connection and carries on with this one.
    async fn reconnect_inbound(&self) -> PeerConn {
        let listener = TcpListener::bind((PEER_IP, 0)).await.unwrap();
        let (peer, accepted) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let session = self.incoming.read().await[&PEER_IP].clone();
        session
            .send(SessionCommand::IncomingConnection(accepted.unwrap().0))
            .await
            .unwrap();
        let mut writer = FramedWrite::new(peer.unwrap(), BgpCodec::new());
        writer.send(self.open()).await.unwrap();
        let mut conn = PeerConn::receive_open(writer.into_inner()).await;
        assert!(matches!(conn.recv().await, BgpMessage::Keepalive));
        conn.send(BgpMessage::Keepalive).await;
        conn
    }

    /// The next event held back from the event loop.
    async fn held(&mut self) -> Held {
        tokio::time::timeout(TIMEOUT, self.gate.recv())
            .await
            .expect("the session emitted no Terminated")
            .expect("no session is running")
    }

    /// Returns once the event loop has handled every event queued for it
    /// before this call. See `session_restart_tests::Daemon::event_loop_caught_up`.
    async fn event_loop_caught_up(&self) {
        const MARKER_PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 255));
        let mut dead = self.state.read().await.dead_sessions.subscribe();
        self.event_tx
            .send((
                MARKER_PEER,
                SessionEvent::Retired(NotificationDelivery::NotOwed),
            ))
            .await
            .unwrap();
        tokio::time::timeout(TIMEOUT, dead.wait_for(|dead| dead.contains(&MARKER_PEER)))
            .await
            .expect("the event loop never reached the marker")
            .unwrap();
        self.state.write().await.clear_dead_session(MARKER_PEER);
    }

    /// Originates `prefix` as a gRPC request would: under the write lock, with
    /// the UPDATEs queued before it is released.
    async fn originate(&self, prefix: &str) {
        let route = RouteBuilder::new(nlri(prefix), Origin::Igp, AsPath::from_sequence(vec![]))
            .next_hop(NextHop::V4(NEXT_HOP))
            .peer_type(PeerType::Local)
            .build();
        self.state.write().await.originate_route(route);
    }

    async fn withdraw(&self, prefix: &str) {
        self.state
            .write()
            .await
            .withdraw_originated_route(nlri(prefix));
    }
}

/// What the peer of one session has received on it.
struct Peer {
    conn: PeerConn,
    table: Table,
    /// Every destination any UPDATE on this session has named, in order.
    named: Vec<Nlri<Ipv4Addr>>,
}

impl Peer {
    fn new(conn: PeerConn) -> Self {
        Self {
            conn,
            table: Table::new(),
            named: Vec::new(),
        }
    }

    /// The next UPDATE. Panics on a NOTIFICATION.
    async fn next_update(&mut self) -> UpdateMessage {
        loop {
            match self.conn.recv().await {
                BgpMessage::Update(update) => return update,
                BgpMessage::Keepalive => {}
                other => panic!("expected an UPDATE, got {other:?}"),
            }
        }
    }

    fn apply(&mut self, update: &UpdateMessage) {
        for prefix in &update.withdrawn {
            self.table.remove(prefix);
            self.named.push(*prefix);
        }
        for &prefix in &update.announced {
            self.table.insert(prefix);
            self.named.push(prefix);
        }
    }

    /// Reads up to End-of-RIB, applying each UPDATE.
    async fn read_initial_update(&mut self) {
        loop {
            let update = self.next_update().await;
            if is_end_of_rib(&update) {
                return;
            }
            self.apply(&update);
        }
    }

    /// Reads UPDATEs until `prefix` is announced.
    async fn read_until(&mut self, prefix: &str) {
        while !self.table.contains(&nlri(prefix)) {
            let update = self.next_update().await;
            self.apply(&update);
        }
    }
}

/// How the new session comes up.
#[derive(Clone, Copy)]
enum Reconnect {
    /// The old connection is lost and the session dials the peer again.
    Redial,
    /// RFC 4724 §4.2: the peer connects while the old session is Established.
    GracefulRestart,
}

/// The old session ends and a new one is Established while the event loop is
/// behind both. The daemon originates and withdraws a route in that window, as
/// a management request can.
async fn reconnect_with_the_event_loop_behind(reconnect: Reconnect) {
    let mut daemon = Daemon::start(matches!(reconnect, Reconnect::GracefulRestart)).await;
    let mut old = Peer::new(daemon.accept().await);
    old.read_initial_update().await;
    daemon.originate(KEPT).await;
    old.read_until(KEPT).await;
    assert_eq!(old.table, table(&[KEPT]));

    // The old connection ends and the new session reaches Established; the
    // event loop has seen neither.
    let new = match reconnect {
        Reconnect::Redial => {
            drop(old.conn);
            daemon.accept().await
        }
        Reconnect::GracefulRestart => daemon.reconnect_inbound().await,
    };
    let terminated = daemon.held().await;
    assert_eq!(terminated.kind, "Terminated");

    // A request while the daemon still considers the old session up: the
    // daemon queues the announcement for that session.
    daemon.originate(TRANSIENT).await;

    // The event loop learns that the old session ended, and the route is
    // withdrawn while the peer has no session as far as the daemon knows.
    terminated.release.send(()).unwrap();
    let established = daemon.held().await;
    assert_eq!(
        established.kind, "Established",
        "the session did not re-establish"
    );
    daemon.event_loop_caught_up().await;
    daemon.withdraw(TRANSIENT).await;

    // The event loop learns of the new session and dumps the table.
    established.release.send(()).unwrap();
    let mut new = Peer::new(new);
    new.read_initial_update().await;

    // RFC 4271 §3, §9.1.3, RFC 4724 §2: up to End-of-RIB the new session
    // carries export(Loc-RIB) and nothing else.
    let expected = table(&[KEPT]);
    assert!(
        !new.named.contains(&nlri(TRANSIENT)),
        "the new session was sent an UPDATE built for the old one: {:?}",
        new.named
    );
    assert_eq!(new.table, expected, "table at End-of-RIB");

    // And nothing sent later corrects or contradicts it: the peer converges on
    // export(Loc-RIB).
    daemon.originate(MARKER).await;
    new.read_until(MARKER).await;
    assert_eq!(new.table, table(&[KEPT, MARKER]), "table after the marker");
}

/// The connection is lost and the session redials the peer at once.
#[tokio::test]
async fn updates_queued_for_a_lost_session_are_not_sent_on_its_replacement() {
    reconnect_with_the_event_loop_behind(Reconnect::Redial).await;
}

/// RFC 4724 §4.2: the peer, which advertised Graceful Restart, connects again
/// while the old session is still Established. "the previous TCP session MUST
/// be closed, and the new one retained" — the fastest replacement there is:
/// no connect-retry wait and no dial.
#[tokio::test]
async fn updates_queued_for_a_replaced_graceful_restart_session_are_not_sent_on_its_replacement() {
    reconnect_with_the_event_loop_behind(Reconnect::GracefulRestart).await;
}
