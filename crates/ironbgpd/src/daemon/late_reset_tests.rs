// daemon/late_reset_tests.rs — issue #173: a reset the daemon decides on
// reaches the session it was decided for, or none.
//
// RFC 4271 §8.2.2, Established, UpdateMsgErr (Event 28): "sends a NOTIFICATION
// message with an Update error, [...] drops the TCP connection, [...] changes
// its state to Idle." The events are those of one connection: §8.2.1, "Each FSM
// corresponds to exactly one TCP connection." An UPDATE received on a
// connection that has ended is therefore no event of the one that replaced it.
//
// The daemon learns of an UPDATE through a queue, and can be further behind
// than the session's restart takes (1 s, `IdleHoldTime`). Each test runs a real
// session task over loopback TCP against a hand-driven peer, and gives the
// session's events to the real event loop, late or in time.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::StreamExt;
use ironbgp_session::{
    framing::BgpCodec,
    message::{
        BgpMessage, Capability, NotificationError, NotificationMessage, OpenMessage, PathAttribute,
        RouteRefreshMessage, UpdateMessage, UpdateMsgError,
    },
    transport::{
        self, SessionCommand, SessionConfig, SessionEvent, SessionHandle, SpawnedSessionHandle,
    },
};
use ironbgp_types::{AfiSafi, AsPath, Asn};
use tokio::{
    io::AsyncWriteExt,
    net::{
        TcpListener,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{RwLock, mpsc},
};
use tokio_util::codec::FramedRead;

use super::{DaemonState, run_event_loop, tests::make_state};

const LOCAL_AS: u32 = 65001;
const PEER_AS: u32 = 65002;
/// The peer as the daemon knows it. The session dials a loopback port instead.
const PEER: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const PEER_IP: IpAddr = IpAddr::V4(PEER);
const TIMEOUT: Duration = Duration::from_secs(10);

/// One connection, from the peer's end.
struct Connection {
    reader: FramedRead<OwnedReadHalf, BgpCodec>,
    writer: OwnedWriteHalf,
}

impl Connection {
    async fn recv(&mut self) -> Option<BgpMessage> {
        tokio::time::timeout(TIMEOUT, self.reader.next())
            .await
            .expect("timed out waiting for the session")
            .map(|m| m.expect("decode error"))
    }

    async fn send(&mut self, msg: BgpMessage) {
        self.writer.write_all(&msg.encode()).await.unwrap();
    }

    /// Answers the session's OPEN: the session is then in `OpenConfirm`.
    async fn open_confirm(&mut self) {
        assert!(matches!(self.recv().await, Some(BgpMessage::Open(_))));
        self.send(BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: u16::try_from(PEER_AS).unwrap(),
            hold_time: 90,
            bgp_id: PEER,
            capabilities: vec![Capability::FourByteAsn(PEER_AS), Capability::RouteRefresh],
        }))
        .await;
        assert_eq!(self.recv().await, Some(BgpMessage::Keepalive));
    }

    /// The first message that is neither a KEEPALIVE nor an UPDATE.
    async fn first_of_interest(&mut self) -> Option<BgpMessage> {
        loop {
            match self.recv().await {
                Some(BgpMessage::Keepalive | BgpMessage::Update(_)) => {}
                other => return other,
            }
        }
    }
}

/// A daemon, one session of its, and the listener that session dials.
struct World {
    state: Arc<RwLock<DaemonState>>,
    session: SpawnedSessionHandle,
    listener: TcpListener,
    /// Events the session has emitted and the daemon has not yet seen.
    backlog: Vec<SessionEvent>,
}

impl World {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let session = transport::spawn(SessionConfig {
            ttl: transport::ttl::SessionTtl::OsDefault,
            close_drains: transport::CloseDrains::default(),
            local_as: LOCAL_AS,
            local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
            hold_time: 90,
            idle_hold: transport::IdleHoldPolicy::default(),
            connect_retry_time: Duration::from_secs(60),
            send_hold_time: ironbgp_session::fsm::SendHoldTime::RECOMMENDED,
            capabilities: vec![Capability::FourByteAsn(LOCAL_AS), Capability::RouteRefresh],
            required_capabilities: vec![],
            peer_as: Some(PEER_AS),
            confederation_member: false,
            public_as: LOCAL_AS,
            peer_addr: listener.local_addr().unwrap(),
            tcp_md5: None,
        });
        session.start().await;
        let (state, _updates) = make_state(LOCAL_AS, &[(PEER_IP, PEER_AS)]);
        Self {
            state: Arc::new(RwLock::new(state)),
            session,
            listener,
            backlog: Vec::new(),
        }
    }

    async fn accept(&self) -> Connection {
        let (stream, _) = tokio::time::timeout(TIMEOUT, self.listener.accept())
            .await
            .expect("the session did not dial")
            .unwrap();
        let (reader, writer) = stream.into_split();
        Connection {
            reader: FramedRead::new(reader, BgpCodec::new()),
            writer,
        }
    }

    /// Queues the session's events for the daemon up to the first that `last`
    /// accepts.
    async fn events_until(&mut self, last: impl Fn(&SessionEvent) -> bool) {
        loop {
            let event = tokio::time::timeout(TIMEOUT, self.session.next_event())
                .await
                .expect("timed out waiting for a session event")
                .expect("the session ended");
            let done = last(&event);
            self.backlog.push(event);
            if done {
                return;
            }
        }
    }

    async fn establish(&mut self, connection: &mut Connection) {
        connection.send(BgpMessage::Keepalive).await;
        self.events_until(|e| matches!(e, SessionEvent::Established(_)))
            .await;
    }

    /// Runs the event loop over the backlog. When this returns, every command
    /// it had for the session is in the session's queue.
    async fn daemon_catches_up(&mut self) {
        let (tx, rx) = mpsc::channel(self.backlog.len());
        for event in self.backlog.drain(..) {
            tx.send((PEER_IP, event)).await.unwrap();
        }
        drop(tx);
        let senders = HashMap::from([(PEER_IP, self.session.stop_sender())]);
        run_event_loop(
            rx,
            Arc::clone(&self.state),
            Arc::new(Mutex::new(senders)),
            None,
        )
        .await;
    }

    /// Waits until the session has taken every command queued for it, each of
    /// which it acts on before it reads its connection again.
    async fn commands_taken(&self) {
        let commands = self.session.stop_sender();
        let taken = async {
            while commands.capacity() < commands.max_capacity() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(TIMEOUT, taken)
            .await
            .expect("the session took no commands");
    }

    /// Asks the session for a ROUTE-REFRESH. Commands are taken in order, and
    /// only an Established session sends one, so a peer that receives it knows
    /// that every earlier command left the session up.
    async fn request_refresh(&self) {
        self.session
            .stop_sender()
            .send(SessionCommand::RouteRefresh(refresh()))
            .await
            .unwrap();
    }
}

fn refresh() -> RouteRefreshMessage {
    RouteRefreshMessage::new(AfiSafi::IPV4_UNICAST)
}

/// An UPDATE that resets its session: path attributes with no ORIGIN, and no
/// reachable NLRI (RFC 7606 §5.2). The session forwards it; the daemon judges.
fn session_reset_update() -> BgpMessage {
    BgpMessage::Update(UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::AsPath(AsPath::from_sequence(vec![
            Asn::new(PEER_AS),
        ]))],
        announced: vec![],
    })
}

/// A session that has sent the bad UPDATE to a daemon that has not looked yet.
async fn offending_session() -> (World, Connection) {
    let mut world = World::start().await;
    let mut first = world.accept().await;
    first.open_confirm().await;
    world.establish(&mut first).await;
    first.send(session_reset_update()).await;
    world
        .events_until(|e| matches!(e, SessionEvent::RouteUpdate(_)))
        .await;
    (world, first)
}

/// In time: the reset reaches the session that sent the UPDATE. This is also
/// what shows that the UPDATE in the tests below is one the daemon resets for.
#[tokio::test]
async fn a_reset_in_time_ends_the_session_it_was_decided_for() {
    let (mut world, mut first) = offending_session().await;
    world.daemon_catches_up().await;
    // RFC 4271 §6.3: "If any of the well-known mandatory attributes are not
    // present, then the Error Subcode MUST be set to Missing Well-known
    // Attribute. The Data field MUST contain the Attribute Type Code of the
    // missing, well-known attribute." ORIGIN is type 1.
    assert_eq!(
        first.first_of_interest().await,
        Some(BgpMessage::Notification(NotificationMessage {
            error: NotificationError::UpdateMessage(UpdateMsgError::MissingWellKnownAttribute),
            data: vec![1],
        }))
    );
}

/// The peer closed that connection and is Established on another by the time
/// the daemon reads the UPDATE.
#[tokio::test]
async fn a_late_reset_leaves_the_session_that_replaced_it_established() {
    let (mut world, first) = offending_session().await;
    drop(first);
    world
        .events_until(|e| matches!(e, SessionEvent::Terminated(_)))
        .await;
    let mut second = world.accept().await;
    second.open_confirm().await;
    world.establish(&mut second).await;

    world.daemon_catches_up().await;
    world.request_refresh().await;
    assert_eq!(
        second.first_of_interest().await,
        Some(BgpMessage::RouteRefresh(refresh())),
        "the new session was reset for an UPDATE of the one before it"
    );
}

/// The same with the new connection still in `OpenConfirm`.
#[tokio::test]
async fn a_late_reset_leaves_a_connection_attempt_alone() {
    let (mut world, first) = offending_session().await;
    drop(first);
    world
        .events_until(|e| matches!(e, SessionEvent::Terminated(_)))
        .await;
    let mut second = world.accept().await;
    second.open_confirm().await;

    world.daemon_catches_up().await;
    world.commands_taken().await;
    world.establish(&mut second).await;
    world.request_refresh().await;
    assert_eq!(
        second.first_of_interest().await,
        Some(BgpMessage::RouteRefresh(refresh())),
        "the new connection was dropped for an UPDATE of the one before it"
    );
}
