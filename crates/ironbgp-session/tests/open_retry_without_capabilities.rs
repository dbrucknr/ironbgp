//! A peer that does not know the Capabilities Optional Parameter, over real
//! loopback TCP: the session's bytes out.
//!
//! RFC 5492 §3: after a NOTIFICATION "with the Error Subcode set to Unsupported
//! Optional Parameter", "the speaker SHOULD attempt to re-establish a BGP
//! connection with the peer without sending to the peer the Capabilities
//! Optional Parameter." RFC 4271 §4.2 gives the OPEN: version, My Autonomous
//! System, Hold Time, BGP Identifier, Optional Parameters Length ("If the value
//! of this field is zero, no Optional Parameters are present"), 10 octets in
//! all. §6.2 has the peer refuse a parameter that is "not recognized" with OPEN
//! Message Error (2) / Unsupported Optional Parameters (4).

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use ironbgp_session::fsm::SendHoldTime;
use ironbgp_session::message::Capability;
use ironbgp_session::transport::{
    IdleHoldPolicy, MIN_IDLE_HOLD_TIME, SessionConfig, SessionEvent, SessionHandle,
    SpawnedSessionHandle, spawn,
};
use ironbgp_types::AfiSafi;

/// Longer than the longest `IdleHoldTime` these tests reach (4 s).
const TIMEOUT: Duration = Duration::from_secs(15);

const OPEN: u8 = 1;
const UPDATE: u8 = 2;
const NOTIFICATION: u8 = 3;
const KEEPALIVE: u8 = 4;

/// AS 65001, hold time 90, 10.0.0.1, and no optional parameters.
const BARE_OPEN: [u8; 10] = [4, 0xfd, 0xe9, 0, 90, 10, 0, 0, 1, 0];

async fn start() -> (SpawnedSessionHandle, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let handle = spawn(SessionConfig {
        ttl: ironbgp_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: ironbgp_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: vec![
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            Capability::FourByteAsn(65001),
        ],
        required_capabilities: vec![],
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

async fn read_message(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    tokio::time::timeout(TIMEOUT, async {
        let mut header = [0u8; 19];
        stream.read_exact(&mut header).await.unwrap();
        let length = usize::from(u16::from_be_bytes([header[16], header[17]]));
        let mut body = vec![0; length - header.len()];
        stream.read_exact(&mut body).await.unwrap();
        (header[18], body)
    })
    .await
    .expect("timed out waiting for the session")
}

async fn write_message(stream: &mut TcpStream, message_type: u8, body: &[u8]) {
    let mut message = vec![0xff; 16];
    message.extend(u16::try_from(19 + body.len()).unwrap().to_be_bytes());
    message.push(message_type);
    message.extend_from_slice(body);
    stream.write_all(&message).await.unwrap();
}

/// Accepts the session's dial and returns its OPEN's body.
async fn accept(listener: &TcpListener) -> (TcpStream, Vec<u8>) {
    let (mut stream, _) = tokio::time::timeout(TIMEOUT, listener.accept())
        .await
        .expect("the session never dialled")
        .unwrap();
    let (message_type, body) = read_message(&mut stream).await;
    assert_eq!(message_type, OPEN);
    (stream, body)
}

/// An OPEN whose optional parameters begin with type 2, Capabilities.
fn has_capabilities(open: &[u8]) -> bool {
    open[9] > 0 && open[10] == 2
}

/// The peer of RFC 4271 with no extension: refuses the parameter, then takes
/// the OPEN without it, and the session carries two-octet AS numbers.
#[tokio::test]
async fn rfc5492_3_a_peer_that_refuses_the_parameter_gets_an_open_without_it() {
    let (mut handle, listener) = start().await;
    let (mut peer, open) = accept(&listener).await;
    assert!(has_capabilities(&open), "precondition: {open:?}");
    write_message(&mut peer, NOTIFICATION, &[2, 4]).await;
    drop(peer);

    let (mut peer, open) = accept(&listener).await;
    assert_eq!(open, BARE_OPEN);
    write_message(&mut peer, OPEN, &[4, 0xfd, 0xea, 0, 90, 10, 0, 0, 2, 0]).await;
    assert_eq!(read_message(&mut peer).await, (KEEPALIVE, vec![]));
    write_message(&mut peer, KEEPALIVE, &[]).await;
    let event = tokio::time::timeout(TIMEOUT, handle.next_event())
        .await
        .unwrap();
    let Some(SessionEvent::Established(info)) = event else {
        panic!("expected Established, got {event:?}");
    };
    assert_eq!(info.peer_as, 65002);
    assert_eq!(info.peer_capabilities, []);
    assert!(info.without_capabilities);

    // RFC 4271 §4.3, an AS number in AS_PATH is 2 octets: ORIGIN IGP, AS_PATH
    // (65002), NEXT_HOP 10.0.0.2, then 192.0.2.0/24.
    let attributes = [
        &[0x40, 1, 1, 0][..],
        &[0x40, 2, 4, 2, 1, 0xfd, 0xea],
        &[0x40, 3, 4, 10, 0, 0, 2],
    ]
    .concat();
    let mut update = vec![0, 0, 0, u8::try_from(attributes.len()).unwrap()];
    update.extend(attributes);
    update.extend([24, 192, 0, 2]);
    write_message(&mut peer, UPDATE, &update).await;
    let event = tokio::time::timeout(TIMEOUT, handle.next_event())
        .await
        .unwrap();
    let Some(SessionEvent::RouteUpdate(update)) = event else {
        panic!("expected the UPDATE, got {event:?}");
    };
    assert_eq!(update.announced.len(), 1);

    // The peer comes back knowing capabilities: the next session is full.
    drop(peer);
    let (mut peer, open) = accept(&listener).await;
    assert!(has_capabilities(&open), "{open:?}");
    write_message(&mut peer, OPEN, &[4, 0xfd, 0xea, 0, 90, 10, 0, 0, 2, 0]).await;
    assert_eq!(read_message(&mut peer).await, (KEEPALIVE, vec![]));
    write_message(&mut peer, KEEPALIVE, &[]).await;
    let established = tokio::time::timeout(TIMEOUT, async {
        loop {
            match handle.next_event().await {
                Some(SessionEvent::Established(info)) => return info,
                Some(_) => {}
                None => panic!("session ended"),
            }
        }
    })
    .await
    .unwrap();
    assert!(!established.without_capabilities);
}

/// A peer that refuses every OPEN: with and without the parameter in turn, and
/// never sooner than the damped `IdleHoldTime` (RFC 4271 §8.1.1), which
/// doubles from its minimum. The clock starts before the refusal is sent, so a
/// slow machine can only lengthen what is measured.
#[tokio::test]
async fn a_peer_that_refuses_both_is_retried_in_turn_at_the_damped_rate() {
    let (_handle, listener) = start().await;
    let mut refused_at: Option<Instant> = None;
    for attempt in 0..4u32 {
        let (mut peer, open) = accept(&listener).await;
        if let Some(at) = refused_at {
            let waited = at.elapsed();
            let hold = MIN_IDLE_HOLD_TIME * 2u32.pow(attempt - 1);
            assert!(waited >= hold, "attempt {attempt}: {waited:?} < {hold:?}");
        }
        assert_eq!(has_capabilities(&open), attempt % 2 == 0, "{attempt}");
        assert_eq!(open == BARE_OPEN, attempt % 2 == 1, "{attempt}");
        refused_at = Some(Instant::now());
        write_message(&mut peer, NOTIFICATION, &[2, 4]).await;
    }
}
