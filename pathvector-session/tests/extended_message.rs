//! RFC 8654 Extended Message over a real TCP connection (#96, #97).
//!
//! §3: "By advertising the BGP Extended Message Capability to a peer, a BGP
//! speaker conveys that it is able to receive and properly handle BGP Extended
//! Messages". §4: "A BGP speaker MAY send BGP Extended Messages to a peer only
//! if the BGP Extended Message Capability was received from that peer." The
//! two directions are independent, so all four combinations are covered.
//!
//! The peer side is raw bytes, so no expectation comes from the codec under
//! test.

use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use pathvector_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
    PathAttribute, UpdateMessage,
};
use pathvector_session::transport::{
    DEFAULT_CONNECT_RETRY_TIME, SessionCommand, SessionConfig, SessionEvent, SessionHandle,
    SpawnedSessionHandle, spawn,
};

const COMBINATIONS: [(bool, bool); 4] =
    [(false, false), (false, true), (true, false), (true, true)];

fn capabilities(asn: u32, extended: bool) -> Vec<Capability> {
    let mut caps = vec![Capability::FourByteAsn(asn)];
    if extended {
        caps.push(Capability::ExtendedMessage);
    }
    caps
}

fn config(peer_addr: std::net::SocketAddr, extended: bool) -> SessionConfig {
    SessionConfig {
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: capabilities(65001, extended),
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

/// The next whole frame, or `None` once the connection is closed.
async fn read_frame(s: &mut TcpStream) -> Option<Vec<u8>> {
    let mut frame = vec![0u8; 19];
    tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut frame))
        .await
        .expect("timed out reading a frame")
        .ok()?;
    let len = usize::from(u16::from_be_bytes([frame[16], frame[17]]));
    frame.resize(len, 0);
    s.read_exact(&mut frame[19..]).await.ok()?;
    Some(frame)
}

/// The next frame that is not a KEEPALIVE.
async fn read_non_keepalive(s: &mut TcpStream) -> Option<Vec<u8>> {
    loop {
        let frame = read_frame(s).await?;
        if frame[18] != 4 {
            return Some(frame);
        }
    }
}

async fn finish_handshake(s: &mut TcpStream, extended: bool) {
    let open = BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: capabilities(65002, extended),
    });
    s.write_all(&open.encode()).await.unwrap();
    assert_eq!(read_frame(s).await.unwrap()[18], 4, "local KEEPALIVE");
    s.write_all(&BgpMessage::Keepalive.encode()).await.unwrap();
}

/// A session Established with a raw peer.
async fn establish(local_extended: bool, peer_extended: bool) -> (SpawnedSessionHandle, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut handle = spawn(config(listener.local_addr().unwrap(), local_extended));
    handle.start().await;
    let (mut s, _) = listener.accept().await.unwrap();
    assert_eq!(read_frame(&mut s).await.unwrap()[18], 1, "local OPEN");
    finish_handshake(&mut s, peer_extended).await;
    expect_established(&mut handle).await;
    (handle, s)
}

async fn next_event(handle: &mut SpawnedSessionHandle) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(5), handle.next_event())
        .await
        .expect("timed out waiting for a session event")
        .expect("session exited")
}

async fn expect_established(handle: &mut SpawnedSessionHandle) {
    let event = next_event(handle).await;
    assert!(matches!(event, SessionEvent::Established(_)), "{event:?}");
}

/// A well-formed UPDATE of exactly `total` octets from AS 65002, padded with an
/// unrecognised optional transitive attribute.
fn raw_update(total: usize) -> Vec<u8> {
    let mut attrs = vec![0x40, 0x01, 0x01, 0x00]; // ORIGIN IGP
    attrs.extend_from_slice(&[0x40, 0x02, 0x06, 0x02, 0x01, 0, 0, 0xfd, 0xea]); // AS_PATH
    attrs.extend_from_slice(&[0x40, 0x03, 0x04, 192, 0, 2, 1]); // NEXT_HOP
    let nlri = [24, 198, 51, 100];
    let padding = total - 19 - 2 - 2 - attrs.len() - 4 - nlri.len();
    attrs.extend_from_slice(&[0xD0, 200]);
    attrs.extend_from_slice(&u16::try_from(padding).unwrap().to_be_bytes());
    attrs.resize(attrs.len() + padding, 0);

    let mut frame = vec![0xFF; 16];
    frame.extend_from_slice(&u16::try_from(total).unwrap().to_be_bytes());
    frame.push(2);
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(&u16::try_from(attrs.len()).unwrap().to_be_bytes());
    frame.extend_from_slice(&attrs);
    frame.extend_from_slice(&nlri);
    assert_eq!(frame.len(), total);
    frame
}

/// An outbound UPDATE of exactly `total` octets.
fn update(total: usize) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::Unknown {
            flags: 0xC0,
            type_code: 200,
            value: vec![0; total - 19 - 2 - 2 - 4],
        }],
        announced: vec![],
    }
}

/// A refused extended message: NOTIFICATION, Message Header Error (1), Bad
/// Message Length (2), with the offending length as data (RFC 4271 §6.1).
async fn assert_refused(s: &mut TcpStream, length: u16) {
    let frame = read_non_keepalive(s).await.expect("a NOTIFICATION");
    assert_eq!(frame[18], 3, "NOTIFICATION");
    assert_eq!(frame[19..21], [1, 2]);
    assert_eq!(frame[21..], length.to_be_bytes());
}

#[tokio::test]
async fn what_is_accepted_follows_only_our_own_advertisement() {
    for (local, peer) in COMBINATIONS {
        let (mut handle, mut s) = establish(local, peer).await;
        s.write_all(&raw_update(5000)).await.unwrap();
        if local {
            let event = next_event(&mut handle).await;
            assert!(
                matches!(event, SessionEvent::RouteUpdate(_)),
                "local={local} peer={peer}: {event:?}"
            );
        } else {
            assert_refused(&mut s, 5000).await;
        }
    }
}

#[tokio::test]
async fn what_is_sent_follows_only_the_peer_advertisement() {
    for (local, peer) in COMBINATIONS {
        let (mut handle, mut s) = establish(local, peer).await;
        handle.update_sender().send(update(5000)).await.unwrap();
        if peer {
            let frame = read_non_keepalive(&mut s).await.expect("the UPDATE");
            assert_eq!((frame[18], frame.len()), (2, 5000), "local={local}");
        } else {
            // It cannot be sent, so nothing of it reaches the wire and the
            // session ends rather than carry on with the peer's view wrong.
            let frame = read_non_keepalive(&mut s).await;
            assert_eq!(frame, None, "local={local}");
            let event = next_event(&mut handle).await;
            assert!(matches!(event, SessionEvent::Terminated(_)), "{event:?}");
        }
    }
}

/// RFC 8654 §5: a NOTIFICATION to a speaker that did not advertise the
/// capability "MUST NOT exceed 4,096 octets", whether or not we did.
#[tokio::test]
async fn an_oversized_notification_is_cut_to_what_the_peer_accepts() {
    for (peer, length) in [(false, 4096), (true, 5021)] {
        let (handle, mut s) = establish(true, peer).await;
        handle
            .stop_sender()
            .send(SessionCommand::Notification(NotificationMessage {
                error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
                data: vec![0xAB; 5000],
            }))
            .await
            .unwrap();
        let frame = read_non_keepalive(&mut s).await.expect("a NOTIFICATION");
        assert_eq!((frame[18], frame.len()), (3, length), "peer={peer}");
    }
}

/// The limit and the OPEN must come from the same capability set: one replaced
/// after the OPEN has left applies to the next connection, not to this one.
#[tokio::test]
async fn capabilities_replaced_after_the_open_do_not_apply_to_this_connection() {
    for advertised in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut handle = spawn(config(listener.local_addr().unwrap(), advertised));
        handle.start().await;
        let (mut s, _) = listener.accept().await.unwrap();
        assert_eq!(read_frame(&mut s).await.unwrap()[18], 1, "local OPEN");

        handle
            .set_capabilities(capabilities(65001, !advertised))
            .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        finish_handshake(&mut s, false).await;
        expect_established(&mut handle).await;

        s.write_all(&raw_update(5000)).await.unwrap();
        if advertised {
            let event = next_event(&mut handle).await;
            assert!(matches!(event, SessionEvent::RouteUpdate(_)), "{event:?}");
        } else {
            assert_refused(&mut s, 5000).await;
        }
    }
}

/// Capabilities replaced between connections govern the next one, in the OPEN
/// and in the limit alike.
#[tokio::test]
async fn capabilities_replaced_between_connections_apply_to_the_next_one() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = config(listener.local_addr().unwrap(), false);
    config.connect_retry_time = Duration::from_millis(200);
    let mut handle = spawn(config);
    handle.start().await;
    let (mut s, _) = listener.accept().await.unwrap();
    assert_eq!(read_frame(&mut s).await.unwrap()[18], 1, "local OPEN");
    finish_handshake(&mut s, false).await;
    expect_established(&mut handle).await;

    drop(s);
    let event = next_event(&mut handle).await;
    assert!(matches!(event, SessionEvent::Terminated(_)), "{event:?}");
    handle.set_capabilities(capabilities(65001, true)).await;
    handle.start().await;

    let (mut s, _) = listener.accept().await.unwrap();
    let open = read_frame(&mut s).await.unwrap();
    assert_eq!(open[18], 1, "second OPEN");
    assert!(
        open.windows(2).any(|w| w == [6, 0]),
        "the OPEN advertises Extended Message: {open:02x?}"
    );
    finish_handshake(&mut s, false).await;
    expect_established(&mut handle).await;
    s.write_all(&raw_update(5000)).await.unwrap();
    let event = next_event(&mut handle).await;
    assert!(matches!(event, SessionEvent::RouteUpdate(_)), "{event:?}");
}
