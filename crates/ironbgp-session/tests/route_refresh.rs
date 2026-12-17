//! A ROUTE-REFRESH received over a real connection reaches the session's
//! consumer as [`SessionEvent::RouteRefresh`] only when it is a request it
//! must answer.
//!
//! RFC 2918 §3 wire format: type 5, body `AFI (16) | Res. (8) | SAFI (8)`,
//! where Res. is "ignored by the receiver". RFC 7313 §3 reinterprets that
//! octet only where Enhanced Route Refresh applies, which it never does here
//! (not implemented, so neither side's code 70 counts: RFC 5492 §3). What the
//! daemon sends back is tested in `ironbgpd`.

use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use ironbgp_session::message::{BgpMessage, Capability, OpenMessage};
use ironbgp_session::transport::{
    DEFAULT_CONNECT_RETRY_TIME, SessionConfig, SessionEvent, SessionHandle, spawn,
};
use ironbgp_types::AfiSafi;

const UNICAST: [Capability; 4] = [
    Capability::FourByteAsn(65001),
    Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
    Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    Capability::RouteRefresh,
];

fn config(peer_addr: std::net::SocketAddr) -> SessionConfig {
    SessionConfig {
        ttl: ironbgp_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: ironbgp_session::transport::CloseDrains::default(),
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
        idle_hold: ironbgp_session::transport::IdleHoldPolicy::default(),
        connect_retry_time: DEFAULT_CONNECT_RETRY_TIME,
        send_hold_time: ironbgp_session::fsm::SendHoldTime::default(),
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

/// A ROUTE-REFRESH exactly as RFC 2918 §3 lays it out.
fn raw_route_refresh(afi: u16, reserved: u8, safi: u8) -> Vec<u8> {
    let mut f = vec![0xFF; 16];
    f.extend_from_slice(&23u16.to_be_bytes());
    f.push(5);
    f.extend_from_slice(&afi.to_be_bytes());
    f.push(reserved);
    f.push(safi);
    f
}

async fn next_event(handle: &mut impl SessionHandle) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(5), handle.next_event())
        .await
        .expect("timed out waiting for a session event")
        .expect("session exited")
}

async fn established() -> (ironbgp_session::transport::SpawnedSessionHandle, TcpStream) {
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

/// Messages are handled in order, so the events arriving in the order sent,
/// with nothing for the ignored ones in between, proves which produced none.
/// Neither OPEN carries Enhanced Route Refresh (code 70).
///
/// - RFC 2918 §3: Res. "ignored by the receiver" — IPv4 unicast requests
///   with Reserved 1, 2, 3 and 255 are requests like Reserved 0.
/// - RFC 2918 §4: a request for a family we "didn't advertise ... shall
///   ignore" (EVPN, AFI 25 / SAFI 70), with Reserved 0 or not.
/// - RFC 2918 §4: a request for IPv6 unicast, which we advertised, is passed
///   on.
#[tokio::test]
async fn every_request_for_an_advertised_family_reaches_the_consumer() {
    let (mut handle, mut s) = established().await;
    let frames = [
        raw_route_refresh(1, 1, 1),
        raw_route_refresh(25, 0, 70),
        raw_route_refresh(1, 2, 1),
        raw_route_refresh(25, 1, 70),
        raw_route_refresh(1, 3, 1),
        raw_route_refresh(1, 255, 1),
        raw_route_refresh(2, 0, 1),
        raw_route_refresh(1, 0, 1),
    ];
    for frame in frames {
        s.write_all(&frame).await.unwrap();
    }
    let expected = [
        AfiSafi::IPV4_UNICAST,
        AfiSafi::IPV4_UNICAST,
        AfiSafi::IPV4_UNICAST,
        AfiSafi::IPV4_UNICAST,
        AfiSafi::IPV6_UNICAST,
        AfiSafi::IPV4_UNICAST,
    ];
    for (i, want) in expected.into_iter().enumerate() {
        match next_event(&mut handle).await {
            SessionEvent::RouteRefresh(got) => assert_eq!(got, want, "event {i}"),
            other => panic!("event {i}: expected RouteRefresh({want}), got {other:?}"),
        }
    }
}

/// Sending one: only on an Established session. RFC 6608 §4: "If a BGP
/// speaker receives an unexpected message (e.g., OPEN/UPDATE/ROUTE-REFRESH
/// message) on a session in `OpenConfirm` state, it MUST send a NOTIFICATION
/// message with the Error Code Finite State Machine Error", so a ROUTE-REFRESH
/// sent before Established would have the peer reset the session. The
/// consumer's request in `OpenConfirm` is dropped ("Silently ignored if the
/// session is not currently established", `SessionHandle::send_route_refresh`).
///
/// Commands are applied in the order sent, so the stop after the request
/// orders the wire: the next message the peer reads after our KEEPALIVE is
/// the stop's Cease, with no ROUTE-REFRESH ahead of it.
#[tokio::test]
async fn a_route_refresh_requested_before_established_is_not_sent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let handle = spawn(config(listener.local_addr().unwrap()));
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
            Capability::RouteRefresh,
        ],
    });
    s.write_all(&open.encode()).await.unwrap();
    // OpenConfirm: our KEEPALIVE is out, the peer's is withheld.
    assert_eq!(read_frame(&mut s).await[18], 4, "local KEEPALIVE");

    handle
        .send_route_refresh(ironbgp_session::message::RouteRefreshMessage::new(
            AfiSafi::IPV4_UNICAST,
        ))
        .await;
    handle.stop().await;
    let next = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut s))
        .await
        .expect("timed out waiting for the Cease");
    assert_eq!(
        next[18], 3,
        "expected the stop's NOTIFICATION, got a message of type {}",
        next[18]
    );
}
