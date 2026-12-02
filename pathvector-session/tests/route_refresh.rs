//! A ROUTE-REFRESH received over a real connection reaches the session's
//! consumer as [`SessionEvent::RouteRefresh`] only when it is a request it
//! must answer.
//!
//! RFC 2918 §3 wire format: type 5, body `AFI (16) | Res. (8) | SAFI (8)`.
//! RFC 7313 §3.2 redefines `Res.` as the Message Subtype (0 request, 1 `BoRR`,
//! 2 `EoRR`). What the daemon sends back is tested in `pathvectord`.

use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use pathvector_session::message::{BgpMessage, Capability, OpenMessage};
use pathvector_session::transport::{
    DEFAULT_CONNECT_RETRY_TIME, SessionConfig, SessionEvent, SessionHandle, spawn,
};
use pathvector_types::AfiSafi;

const UNICAST: [Capability; 4] = [
    Capability::FourByteAsn(65001),
    Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
    Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    Capability::RouteRefresh,
];

fn config(peer_addr: std::net::SocketAddr) -> SessionConfig {
    SessionConfig {
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: UNICAST.to_vec(),
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        peer_addr,
        tcp_md5: None,
        connect_retry_time: DEFAULT_CONNECT_RETRY_TIME,
        send_hold_time: pathvector_session::fsm::SendHoldTime::default(),
    }
}

async fn read_frame(s: &mut TcpStream) -> Vec<u8> {
    let mut hdr = [0u8; 19];
    s.read_exact(&mut hdr).await.unwrap();
    let len = usize::from(u16::from_be_bytes([hdr[16], hdr[17]]));
    let mut frame = hdr.to_vec();
    frame.resize(len, 0);
    s.read_exact(&mut frame[19..]).await.unwrap();
    frame
}

/// A ROUTE-REFRESH exactly as RFC 2918 §3 lays it out, with the octet RFC 7313
/// §3.2 calls the Message Subtype.
fn raw_route_refresh(afi: u16, subtype: u8, safi: u8) -> Vec<u8> {
    let mut f = vec![0xFF; 16];
    f.extend_from_slice(&23u16.to_be_bytes());
    f.push(5);
    f.extend_from_slice(&afi.to_be_bytes());
    f.push(subtype);
    f.push(safi);
    f
}

async fn next_event(handle: &mut impl SessionHandle) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(5), handle.next_event())
        .await
        .expect("timed out waiting for a session event")
        .expect("session exited")
}

async fn established() -> (
    pathvector_session::transport::SpawnedSessionHandle,
    TcpStream,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut handle = spawn(config(addr));
    handle.start().await;
    let (mut s, _) = listener.accept().await.unwrap();
    assert_eq!(read_frame(&mut s).await[18], 1, "local OPEN");
    let open = BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: vec![
            Capability::FourByteAsn(65002),
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            Capability::RouteRefresh,
        ],
    });
    s.write_all(&open.encode()).await.unwrap();
    assert_eq!(read_frame(&mut s).await[18], 4, "local KEEPALIVE");
    s.write_all(&BgpMessage::Keepalive.encode()).await.unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        SessionEvent::Established(_)
    ));
    (handle, s)
}

/// Messages are handled in order, so the first event after the ignored ones
/// being the request proves they produced no event and no teardown.
///
/// - RFC 7313 §3.2/§4: `BoRR` (1) and `EoRR` (2) are not requests, and their
///   procedures apply only with Enhanced Route Refresh, which we did not
///   advertise.
/// - RFC 7313 §5: any other non-zero subtype "MUST" be ignored.
/// - RFC 2918 §4: a request for a family we "didn't advertise ... shall
///   ignore" (EVPN, AFI 25 / SAFI 70).
/// - RFC 2918 §4: a normal request for IPv6 unicast, which we advertised, is
///   passed on.
#[tokio::test]
async fn only_a_request_for_an_advertised_family_reaches_the_consumer() {
    let (mut handle, mut s) = established().await;
    for frame in [
        raw_route_refresh(1, 1, 1),
        raw_route_refresh(1, 2, 1),
        raw_route_refresh(1, 3, 1),
        raw_route_refresh(1, 255, 1),
        raw_route_refresh(25, 0, 70),
        raw_route_refresh(2, 0, 1),
        raw_route_refresh(1, 0, 1),
    ] {
        s.write_all(&frame).await.unwrap();
    }
    assert!(matches!(
        next_event(&mut handle).await,
        SessionEvent::RouteRefresh(AfiSafi::IPV6_UNICAST)
    ));
    assert!(matches!(
        next_event(&mut handle).await,
        SessionEvent::RouteRefresh(AfiSafi::IPV4_UNICAST)
    ));
}
