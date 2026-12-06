//! What a session negotiates after it has switched to its reconnect
//! capability set, over real loopback TCP.
//!
//! RFC 8654 §4: a speaker that advertised the BGP Extended Message Capability
//! "MUST be capable of receiving a message with a Length up to and including
//! 65,535 octets". What counts as advertised is what the OPEN of this
//! connection carried.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_util::codec::{FramedRead, FramedWrite};

use pathvector_session::framing::BgpCodec;
use pathvector_session::message::{
    BgpMessage, Capability, MAX_LEN, MessageSizeLimit, OpenMessage, PathAttribute, UpdateMessage,
};
use pathvector_session::transport::{
    SessionConfig, SessionEvent, SessionHandle, SpawnedSessionHandle, spawn,
};
use pathvector_types::{AsPath, Asn, Nlri, Origin};

const TIMEOUT: Duration = Duration::from_secs(5);

async fn next_event(handle: &mut SpawnedSessionHandle) -> SessionEvent {
    tokio::time::timeout(TIMEOUT, handle.next_event())
        .await
        .expect("timed out waiting for an event")
        .expect("session task ended")
}

/// An UPDATE longer than [`MAX_LEN`].
fn long_update() -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
            PathAttribute::NextHop(Ipv4Addr::new(10, 0, 0, 2)),
        ],
        announced: (0..2000u32)
            .map(|i| Nlri::new(Ipv4Addr::from(0x0a00_0000 + (i << 8)), 24).unwrap())
            .collect(),
    }
}

/// Accepts the session's next dial, completes the handshake offering Extended
/// Message, and returns the capabilities the session's OPEN carried.
async fn accept(
    listener: &TcpListener,
) -> (
    Vec<Capability>,
    FramedRead<tokio::net::tcp::OwnedReadHalf, BgpCodec>,
    FramedWrite<tokio::net::tcp::OwnedWriteHalf, BgpCodec>,
) {
    let (stream, _) = tokio::time::timeout(TIMEOUT, listener.accept())
        .await
        .expect("the session never dialled")
        .unwrap();
    let (r, w) = stream.into_split();
    let mut reader = FramedRead::new(r, BgpCodec::new());
    let mut writer = FramedWrite::new(w, BgpCodec::new());
    let Some(Ok(BgpMessage::Open(open))) = reader.next().await else {
        panic!("expected an OPEN");
    };
    writer
        .send(BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: 65002,
            hold_time: 90,
            bgp_id: Ipv4Addr::new(10, 0, 0, 2),
            capabilities: vec![Capability::FourByteAsn(65002), Capability::ExtendedMessage],
        }))
        .await
        .unwrap();
    assert!(matches!(
        reader.next().await,
        Some(Ok(BgpMessage::Keepalive))
    ));
    writer.send(BgpMessage::Keepalive).await.unwrap();
    (open.capabilities, reader, writer)
}

#[tokio::test]
async fn reconnect_set_is_what_the_new_connection_negotiates() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_addr: SocketAddr = listener.local_addr().unwrap();
    let first = vec![Capability::FourByteAsn(65001)];
    let reconnect = vec![Capability::FourByteAsn(65001), Capability::ExtendedMessage];
    let mut handle = spawn(SessionConfig {
        ttl: pathvector_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: pathvector_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: first.clone(),
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        peer_addr,
        tcp_md5: None,
        idle_hold: pathvector_session::transport::IdleHoldPolicy::default(),
        connect_retry_time: Duration::from_millis(100),
        send_hold_time: pathvector_session::fsm::SendHoldTime::default(),
    });
    handle.set_reconnect_capabilities(reconnect.clone()).await;
    handle.start().await;

    let (sent, reader, writer) = accept(&listener).await;
    assert_eq!(sent, first);
    assert!(matches!(
        next_event(&mut handle).await,
        SessionEvent::Established(_)
    ));
    drop((reader, writer));
    assert!(matches!(
        next_event(&mut handle).await,
        SessionEvent::Terminated(_)
    ));

    let (sent, _reader, mut writer) = accept(&listener).await;
    assert_eq!(sent, reconnect);
    assert!(matches!(
        next_event(&mut handle).await,
        SessionEvent::Established(_)
    ));
    let update = long_update();
    let mut encoded = bytes::BytesMut::new();
    tokio_util::codec::Encoder::encode(
        &mut {
            let mut codec = BgpCodec::new();
            codec.set_send_limit(MessageSizeLimit::Extended);
            codec
        },
        BgpMessage::Update(update.clone()),
        &mut encoded,
    )
    .unwrap();
    assert!(encoded.len() > MAX_LEN, "precondition: a long message");
    tokio::io::AsyncWriteExt::write_all(writer.get_mut(), &encoded)
        .await
        .unwrap();
    writer.flush().await.unwrap();

    match next_event(&mut handle).await {
        SessionEvent::RouteUpdate(received) => {
            assert_eq!(received.announced.len(), update.announced.len());
        }
        other => panic!("expected the long UPDATE, got {other:?}"),
    }
}
