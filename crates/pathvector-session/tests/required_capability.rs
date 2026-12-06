//! Required capabilities over real loopback TCP: the peer's bytes in, the
//! session's bytes out.
//!
//! RFC 4760 §8 gives the Multiprotocol capability as code 1, length 4, `AFI`
//! (2 octets), a reserved octet "ignored by the receiver", `SAFI`. RFC 5492 §3
//! and §5 give the refusal: OPEN Message Error / Unsupported Capability (2, 7),
//! Data the capability as it would be in an OPEN, and the peering "SHOULD NOT
//! be re-established automatically".

use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use pathvector_types::AfiSafi;

use pathvector_session::fsm::{RequiredCapability, SendHoldTime};
use pathvector_session::message::Capability;
use pathvector_session::transport::{
    IdleHoldPolicy, SessionConfig, SessionHandle, SpawnedSessionHandle, spawn,
};

const TIMEOUT: Duration = Duration::from_secs(5);
/// Several times the restart intervals, so "no redial" means none is due.
const QUIET: Duration = Duration::from_millis(2500);

const OPEN: u8 = 1;
const NOTIFICATION: u8 = 3;
const KEEPALIVE: u8 = 4;

async fn start_requiring_ipv6() -> (SpawnedSessionHandle, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let handle = spawn(SessionConfig {
        ttl: pathvector_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: pathvector_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: vec![
            Capability::FourByteAsn(65001),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ],
        required_capabilities: vec![RequiredCapability::MultiProtocol(AfiSafi::IPV6_UNICAST)],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        peer_addr: listener.local_addr().unwrap(),
        tcp_md5: None,
        idle_hold: IdleHoldPolicy::default(),
        connect_retry_time: Duration::from_millis(100),
        send_hold_time: SendHoldTime::default(),
    });
    handle.start().await;
    (handle, listener)
}

/// The next message's type and body, or `None` once the session has closed.
async fn read_message(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    tokio::time::timeout(TIMEOUT, async {
        let mut header = [0u8; 19];
        stream.read_exact(&mut header).await.ok()?;
        let length = usize::from(u16::from_be_bytes([header[16], header[17]]));
        let mut body = vec![0; length - header.len()];
        stream.read_exact(&mut body).await.ok()?;
        Some((header[18], body))
    })
    .await
    .expect("timed out waiting for the session")
}

/// Accepts the session's dial, reads its OPEN and answers with an OPEN from AS
/// 65002 carrying `capabilities`, written as raw TLVs.
async fn open_with(listener: &TcpListener, capabilities: &[u8]) -> TcpStream {
    let (mut stream, _) = tokio::time::timeout(TIMEOUT, listener.accept())
        .await
        .expect("the session never dialled")
        .unwrap();
    assert_eq!(read_message(&mut stream).await.unwrap().0, OPEN);

    // Version 4, AS 65002, hold time 90, BGP Identifier 10.0.0.2.
    let mut body = vec![4, 0xfd, 0xea, 0, 90, 10, 0, 0, 2];
    let length = u8::try_from(capabilities.len()).unwrap();
    // One Capabilities Optional Parameter (type 2).
    body.extend([length + 2, 2, length]);
    body.extend_from_slice(capabilities);
    let mut message = vec![0xff; 16];
    message.extend(u16::try_from(19 + body.len()).unwrap().to_be_bytes());
    message.push(OPEN);
    message.extend(body);
    stream.write_all(&message).await.unwrap();
    stream
}

#[tokio::test]
async fn rfc5492_3_a_peer_without_the_required_family_is_refused_and_not_redialled() {
    let (_handle, listener) = start_requiring_ipv6().await;
    // Multiprotocol IPv4 unicast only.
    let mut peer = open_with(&listener, &[1, 4, 0, 1, 0, 1]).await;

    assert_eq!(
        read_message(&mut peer).await,
        Some((NOTIFICATION, vec![2, 7, 1, 4, 0, 2, 0, 1]))
    );
    assert_eq!(read_message(&mut peer).await, None);
    assert!(
        tokio::time::timeout(QUIET, listener.accept())
            .await
            .is_err(),
        "a peer refused for a capability was dialled again"
    );
}

#[tokio::test]
async fn rfc4760_8_the_reserved_octet_does_not_change_the_family() {
    let (_handle, listener) = start_requiring_ipv6().await;
    // IPv4 unicast, then IPv6 unicast with a non-zero reserved octet.
    let mut peer = open_with(&listener, &[1, 4, 0, 1, 0, 1, 1, 4, 0, 2, 0xff, 1]).await;

    assert_eq!(read_message(&mut peer).await, Some((KEEPALIVE, vec![])));
}
