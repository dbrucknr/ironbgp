//! `SessionCommand::StopForRestart` over real loopback TCP (issue #340): what
//! the peer reads before the connection ends.
//!
//! RFC 4724 §4: "the normal BGP procedures MUST be followed when the TCP
//! session terminates due to the sending or receiving of a BGP NOTIFICATION
//! message", while on a TCP failure a peer that received our Graceful Restart
//! capability "MUST retain the routes" (§4.2). So for a Graceful Restart peer
//! that did not exchange the RFC 8538 "N" bit the connection must end with
//! **no** NOTIFICATION. With "N" exchanged a NOTIFICATION other than a Hard
//! Reset already keeps the routes (RFC 8538 §4), and without Graceful Restart
//! nothing does, so the Cease is sent as given in both.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio_util::codec::{FramedRead, FramedWrite};

use ironbgp_session::framing::BgpCodec;
use ironbgp_session::message::{
    BgpMessage, Capability, CeaseError, GracefulRestartFamily, NotificationError,
    NotificationMessage, OpenMessage,
};
use ironbgp_session::transport::{
    NotificationDelivery, SessionCommand, SessionConfig, SessionEvent, SessionHandle,
    SpawnedSessionHandle, TerminationReason, spawn,
};
use ironbgp_types::AfiSafi;

const TIMEOUT: Duration = Duration::from_secs(5);
/// Past the session's one-second floor on the `ConnectRetry` interval.
const QUIET: Duration = Duration::from_millis(2500);
const N: u8 = 0x04;

type Reader = FramedRead<OwnedReadHalf, BgpCodec>;
type Writer = FramedWrite<OwnedWriteHalf, BgpCodec>;

/// A Graceful Restart capability listing IPv4 unicast with Restart Time 120.
fn gr(restart_flags: u8) -> Capability {
    Capability::GracefulRestart {
        restart_flags,
        restart_time: 120,
        families: vec![GracefulRestartFamily {
            afi_safi: AfiSafi::IPV4_UNICAST,
            forwarding_preserved: false,
        }],
    }
}

fn cease() -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
        data: vec![],
    }
}

fn config(peer_addr: SocketAddr, ours: Vec<Capability>) -> SessionConfig {
    SessionConfig {
        ttl: ironbgp_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: ironbgp_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: ours,
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        peer_addr,
        tcp_md5: None,
        idle_hold: ironbgp_session::transport::IdleHoldPolicy::default(),
        connect_retry_time: Duration::from_millis(100),
        send_hold_time: ironbgp_session::fsm::SendHoldTime::default(),
    }
}

async fn recv(reader: &mut Reader) -> Option<BgpMessage> {
    tokio::time::timeout(TIMEOUT, reader.next())
        .await
        .expect("timed out waiting for the session")
        .map(|m| m.expect("decode error"))
}

/// A session with our `ours` capabilities, Established with a peer that sent
/// `peers`.
async fn established(
    ours: Vec<Capability>,
    peers: Vec<Capability>,
) -> (SpawnedSessionHandle, TcpListener, Reader, Writer) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut handle = spawn(config(listener.local_addr().unwrap(), ours));
    handle.start().await;
    let (stream, _) = listener.accept().await.unwrap();
    let (r, w) = stream.into_split();
    let mut reader = FramedRead::new(r, BgpCodec::new());
    let mut writer = FramedWrite::new(w, BgpCodec::new());
    assert!(matches!(recv(&mut reader).await, Some(BgpMessage::Open(_))));
    writer
        .send(BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: 65002,
            hold_time: 90,
            bgp_id: Ipv4Addr::new(10, 0, 0, 2),
            capabilities: peers,
        }))
        .await
        .unwrap();
    assert!(matches!(
        recv(&mut reader).await,
        Some(BgpMessage::Keepalive)
    ));
    writer.send(BgpMessage::Keepalive).await.unwrap();
    assert!(matches!(
        handle.next_event().await,
        Some(SessionEvent::Established(_))
    ));
    (handle, listener, reader, writer)
}

/// Everything the peer reads until the connection ends, KEEPALIVEs left out.
async fn read_to_the_end(reader: &mut Reader) -> Vec<BgpMessage> {
    let mut read = vec![];
    while let Some(message) = recv(reader).await {
        if message != BgpMessage::Keepalive {
            read.push(message);
        }
    }
    read
}

/// Stops the session for a restart, then retires it; what the peer read, and
/// what `Retired` said.
async fn stop_for_restart(
    ours: Vec<Capability>,
    peers: Vec<Capability>,
) -> (Vec<BgpMessage>, NotificationDelivery) {
    let (mut handle, listener, mut reader, _writer) = established(ours, peers).await;
    let commands = handle.stop_sender();
    commands
        .send(SessionCommand::StopForRestart(cease()))
        .await
        .unwrap();
    commands.send(SessionCommand::Retire).await.unwrap();

    let read = read_to_the_end(&mut reader).await;

    let mut retired = None;
    let mut terminated = None;
    while let Some(event) = tokio::time::timeout(TIMEOUT, handle.next_event())
        .await
        .expect("the session never retired")
    {
        match event {
            SessionEvent::Terminated(reason) => terminated = Some(reason),
            SessionEvent::Retired(delivery) => retired = Some(delivery),
            _ => {}
        }
    }
    // What a monitoring station is told (RFC 7854 §4.9) is what the peer read.
    let sent = read.iter().find_map(|message| match message {
        BgpMessage::Notification(n) => Some(n.clone()),
        _ => None,
    });
    assert_eq!(terminated, Some(TerminationReason::OperatorStop(sent)));
    assert!(
        tokio::time::timeout(QUIET, listener.accept())
            .await
            .is_err(),
        "a session stopped for a restart dialled the peer again"
    );
    (read, retired.expect("no Retired event"))
}

/// The issue #340 case: Graceful Restart negotiated, no "N". The peer sees the
/// connection end with nothing before it.
#[tokio::test]
async fn a_graceful_restart_peer_without_n_sees_the_connection_close_with_no_notification() {
    let (read, delivery) = stop_for_restart(vec![gr(N)], vec![gr(0)]).await;
    assert_eq!(read, vec![], "no NOTIFICATION, nothing at all");
    assert_eq!(delivery, NotificationDelivery::NotOwed);
}

/// RFC 8538 §4: with "N" exchanged, the Cease as given (not a Hard Reset).
#[tokio::test]
async fn a_peer_that_exchanged_n_gets_the_cease() {
    let (read, delivery) = stop_for_restart(vec![gr(N)], vec![gr(N)]).await;
    assert_eq!(read, vec![BgpMessage::Notification(cease())]);
    assert_eq!(delivery, NotificationDelivery::Written);
}

/// A peer without Graceful Restart retains nothing on a TCP failure, so it is
/// told (RFC 4486 §4).
#[tokio::test]
async fn a_peer_without_graceful_restart_gets_the_cease() {
    let (read, delivery) = stop_for_restart(vec![gr(N)], vec![]).await;
    assert_eq!(read, vec![BgpMessage::Notification(cease())]);
    assert_eq!(delivery, NotificationDelivery::Written);
}
