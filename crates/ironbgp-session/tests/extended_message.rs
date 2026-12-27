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

use proptest::prelude::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use ironbgp_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
    PathAttribute, UpdateMessage,
};
use ironbgp_session::transport::{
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
        ttl: ironbgp_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: ironbgp_session::transport::CloseDrains::default(),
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
        idle_hold: ironbgp_session::transport::IdleHoldPolicy::default(),
        connect_retry_time: DEFAULT_CONNECT_RETRY_TIME,
        send_hold_time: ironbgp_session::fsm::SendHoldTime::default(),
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

/// A session Established with a raw peer, and the session's UPDATE queue.
async fn establish(
    local_extended: bool,
    peer_extended: bool,
) -> (SpawnedSessionHandle, TcpStream, mpsc::Sender<UpdateMessage>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut handle = spawn(config(listener.local_addr().unwrap(), local_extended));
    handle.start().await;
    let (mut s, _) = listener.accept().await.unwrap();
    assert_eq!(read_frame(&mut s).await.unwrap()[18], 1, "local OPEN");
    finish_handshake(&mut s, peer_extended).await;
    let updates = expect_established(&mut handle).await;
    (handle, s, updates)
}

async fn next_event(handle: &mut SpawnedSessionHandle) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(5), handle.next_event())
        .await
        .expect("timed out waiting for a session event")
        .expect("session exited")
}

async fn expect_established(handle: &mut SpawnedSessionHandle) -> mpsc::Sender<UpdateMessage> {
    let event = next_event(handle).await;
    let SessionEvent::Established(info) = event else {
        panic!("expected Established, got {event:?}");
    };
    info.updates
        .expect("a spawned session has a queue")
        .sender
        .0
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
        let (mut handle, mut s, _) = establish(local, peer).await;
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
        let (mut handle, mut s, updates) = establish(local, peer).await;
        updates.send(update(5000)).await.unwrap();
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
        let (handle, mut s, _) = establish(true, peer).await;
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

/// The limit and the OPEN must come from the same capability set: one given for
/// reconnecting, after the OPEN has left, does not apply to this connection.
/// What the next connection negotiates is `tests/reconnect_capabilities.rs`.
#[tokio::test]
async fn capabilities_set_for_reconnecting_do_not_apply_to_this_connection() {
    for advertised in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut handle = spawn(config(listener.local_addr().unwrap(), advertised));
        handle.start().await;
        let (mut s, _) = listener.accept().await.unwrap();
        assert_eq!(read_frame(&mut s).await.unwrap()[18], 1, "local OPEN");

        handle
            .set_reconnect_capabilities(capabilities(65001, !advertised))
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

// ── Before Established (#545) ───────────────────────────────────────────────
//
// RFC 8654 §6: "For all messages except for OPEN and KEEPALIVE messages, if
// the receiver has advertised the BGP Extended Message Capability, this
// document raises that limit to 65,535." §4: "An implementation that
// advertises the BGP Extended Message Capability MUST be capable of receiving
// a message with a length up to and including 65,535 octets." The capability
// is advertised by sending the OPEN (RFC 5492 §3), which RFC 4271 §8.2.2 does
// on entering OpenSent; nothing in either RFC waits for the peer's OPEN or
// KEEPALIVE. So from OpenSent on, an early message that fits the advertised
// limit is judged by the FSM, not by its length.
//
// RFC 6608 §4: an unexpected message in OpenSent "MUST send to the neighbor a
// NOTIFICATION message with the Error Code Finite State Machine Error and the
// Error Subcode 'Receive Unexpected Message in OpenSent State'" (5/1); in
// OpenConfirm, "Receive Unexpected Message in OpenConfirm State" (5/2); in
// Established, subcode 3. "The Data field is a 1-octet, unsigned integer that
// indicates the type of the unexpected message."

/// Where the session under test is when the probe's message arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Our OPEN has been read; the peer's has not been sent.
    OpenSent,
    /// The peer's OPEN was sent and our KEEPALIVE read: the session took the
    /// OPEN and is in `OpenConfirm`. The peer's KEEPALIVE is withheld.
    OpenConfirm,
    Established,
}

/// A session with `local_extended` in its OPEN, in `phase` with a raw peer
/// whose OPEN (if sent) has `peer_extended`.
async fn session_in(
    phase: Phase,
    local_extended: bool,
    peer_extended: bool,
) -> (SpawnedSessionHandle, TcpStream) {
    if phase == Phase::Established {
        let (handle, s, _) = establish(local_extended, peer_extended).await;
        return (handle, s);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let handle = spawn(config(listener.local_addr().unwrap(), local_extended));
    handle.start().await;
    let (mut s, _) = listener.accept().await.unwrap();
    let open = read_frame(&mut s).await.expect("local OPEN");
    assert_eq!(open[18], 1, "local OPEN");
    let BgpMessage::Open(open) = BgpMessage::decode(&open).unwrap() else {
        panic!("not an OPEN")
    };
    assert_eq!(
        open.capabilities.contains(&Capability::ExtendedMessage),
        local_extended,
        "the OPEN carries the capability under test"
    );
    if phase == Phase::OpenConfirm {
        s.write_all(
            &BgpMessage::Open(OpenMessage {
                version: 4,
                my_as: 65002,
                hold_time: 90,
                bgp_id: Ipv4Addr::new(10, 0, 0, 2),
                capabilities: capabilities(65002, peer_extended),
            })
            .encode(),
        )
        .await
        .unwrap();
        // Our KEEPALIVE: the OPEN was accepted and the session is in
        // OpenConfirm (RFC 4271 §8.2.2 OpenSent, Event 19).
        assert_eq!(read_frame(&mut s).await.unwrap()[18], 4, "local KEEPALIVE");
    }
    (handle, s)
}

/// A frame of `length` octets of message type `message_type`, its body
/// `body` padded with zeros to the length.
fn raw_frame(message_type: u8, length: usize, body: &[u8]) -> Vec<u8> {
    let mut frame = vec![0xFF; 16];
    frame.extend_from_slice(&u16::try_from(length).unwrap().to_be_bytes());
    frame.push(message_type);
    frame.extend_from_slice(body);
    frame.resize(length, 0);
    frame
}

/// What the session sends back for `message` in `phase`: the NOTIFICATION's
/// type, code, subcode and Data.
async fn notification_for(
    phase: Phase,
    local_extended: bool,
    peer_extended: bool,
    message: &[u8],
) -> Vec<u8> {
    let (handle, mut s) = session_in(phase, local_extended, peer_extended).await;
    s.write_all(message).await.unwrap();
    let response = read_non_keepalive(&mut s).await.expect("a NOTIFICATION");
    handle.stop().await;
    response[18..].to_vec()
}

/// Bad Message Length (1/2) with the length as Data (RFC 4271 §6.1).
fn bad_length(length: usize) -> Vec<u8> {
    let mut expected = vec![3, 1, 2];
    expected.extend_from_slice(&u16::try_from(length).unwrap().to_be_bytes());
    expected
}

/// #544 F3's probe, unchanged in substance: a 4,097-octet UPDATE in
/// `OpenConfirm`, after we advertised the capability, is unexpected, not too
/// long.
#[tokio::test]
async fn audit_extended_early_update_is_fsm_error_not_bad_length() {
    let response = notification_for(Phase::OpenConfirm, true, true, &raw_update(4097)).await;
    assert_eq!(response, [3, 5, 2, 2]);
}

/// #544 F3's control: the same early UPDATE at 100 octets.
#[tokio::test]
async fn audit_short_early_update_control() {
    let response = notification_for(Phase::OpenConfirm, true, true, &raw_update(100)).await;
    assert_eq!(response, [3, 5, 2, 2]);
}

/// The limit follows our advertisement only: a peer that did not advertise
/// the capability may still send us up to 65,535 octets (RFC 8654 §4, §6),
/// and the largest length the field can hold is "up to and including".
#[tokio::test]
async fn an_early_update_up_to_65535_from_a_peer_without_the_capability_is_unexpected() {
    for length in [4097, 65_535] {
        let response = notification_for(Phase::OpenConfirm, true, false, &raw_update(length)).await;
        assert_eq!(response, [3, 5, 2, 2], "length {length}");
    }
}

/// Our OPEN went out with the capability on entering `OpenSent`: an UPDATE then,
/// before the peer's OPEN, is unexpected in `OpenSent` (RFC 6608 §4, 5/1).
#[tokio::test]
async fn an_extended_update_in_open_sent_is_unexpected_not_too_long() {
    let response = notification_for(Phase::OpenSent, true, false, &raw_update(4097)).await;
    assert_eq!(response, [3, 5, 1, 2]);
}

/// Without our advertisement nothing over 4,096 octets is accepted, in any
/// phase, whatever the peer advertised (RFC 8654 §5: "MUST NOT accept a BGP
/// Extended Message"; RFC 4271 §6.1). The Length field cannot state more than
/// 65,535, so with the capability there is no length past the limit to try:
/// what remains past it is OPEN and KEEPALIVE, below.
#[tokio::test]
async fn without_our_advertisement_an_early_extended_update_is_too_long() {
    for phase in [Phase::OpenSent, Phase::OpenConfirm] {
        for peer in [false, true] {
            let response = notification_for(phase, false, peer, &raw_update(4097)).await;
            assert_eq!(response, bad_length(4097), "{phase:?} peer={peer}");
        }
    }
}

/// RFC 8654 §4: the capability "applies to all messages except for OPEN and
/// KEEPALIVE messages". An OPEN or KEEPALIVE over 4,096 octets is Bad Message
/// Length although the receive limit is already raised.
#[tokio::test]
async fn an_open_or_keepalive_over_4096_is_too_long_once_the_limit_is_raised() {
    let open = raw_frame(1, 5000, &[4, 0xfd, 0xea, 0, 90, 10, 0, 0, 2, 0]);
    let keepalive = raw_frame(4, 5000, &[]);
    for phase in [Phase::OpenSent, Phase::OpenConfirm, Phase::Established] {
        for message in [&open, &keepalive] {
            let response = notification_for(phase, true, true, message).await;
            assert_eq!(response, bad_length(5000), "{phase:?} type {}", message[18]);
        }
    }
}

/// The other direction waits for the peer's capability: §4 "A BGP speaker MAY
/// send BGP Extended Messages to a peer only if the BGP Extended Message
/// Capability was received from that peer", and §5: a NOTIFICATION to a
/// speaker that has not advertised it "MUST NOT exceed 4,096 octets". In
/// `OpenSent` the peer's OPEN has not arrived; in `OpenConfirm` it arrived without
/// the capability. Our own advertisement does not lift it.
#[tokio::test]
async fn before_the_peers_capability_is_known_what_is_sent_stays_within_4096() {
    for (phase, peer) in [(Phase::OpenSent, true), (Phase::OpenConfirm, false)] {
        let (handle, mut s) = session_in(phase, true, peer).await;
        handle
            .stop_sender()
            .send(SessionCommand::Notification(NotificationMessage {
                error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
                data: vec![0xAB; 5000],
            }))
            .await
            .unwrap();
        let frame = read_non_keepalive(&mut s).await.expect("a NOTIFICATION");
        assert_eq!((frame[18], frame.len()), (3, 4096), "{phase:?}");
    }
}

// ── Property: every phase, type and length ──────────────────────────────────

/// The response the RFCs require. Derived from the RFC text, not the codec:
/// RFC 4271 §4.1, §4.4 and §6.1 (lengths; a KEEPALIVE is exactly 19 octets;
/// an OPEN is not padded), RFC 2918 §3 (a ROUTE-REFRESH body is 4 octets),
/// RFC 8654 §4 and §6 (the raised limit, for all but OPEN and KEEPALIVE, when
/// we advertised it), RFC 6608 §4 (FSM Error subcodes 1–3, Data the type), and
/// RFC 2918 §4 (a ROUTE-REFRESH without our capability is unexpected).
#[derive(Debug, PartialEq, Eq)]
enum Required {
    Notification(Vec<u8>),
    /// An UPDATE taken in Established.
    Accepted,
}

fn required(phase: Phase, local_extended: bool, message_type: u8, length: usize) -> Required {
    let raised = local_extended && !matches!(message_type, 1 | 4);
    let max = if raised { 65_535 } else { 4096 };
    let well_formed_length = match message_type {
        1 => length == 29,
        2 => length >= 23,
        4 => length == 19,
        5 => length == 23,
        _ => unreachable!(),
    };
    if length > max || !well_formed_length {
        return Required::Notification(bad_length(length));
    }
    match (phase, message_type) {
        (Phase::OpenSent, t) => Required::Notification(vec![3, 5, 1, t]),
        (Phase::OpenConfirm, t) => Required::Notification(vec![3, 5, 2, t]),
        (Phase::Established, 2) => Required::Accepted,
        (Phase::Established, t) => Required::Notification(vec![3, 5, 3, t]),
    }
}

/// A message of `message_type` and `length` octets: a well-formed one when
/// the length allows (`raw_update`, a minimal OPEN, an IPv4 unicast
/// ROUTE-REFRESH), zero-padded to the length otherwise.
fn probe_message(message_type: u8, length: usize) -> Vec<u8> {
    match message_type {
        2 if length >= 51 => raw_update(length),
        1 => raw_frame(1, length, &[4, 0xfd, 0xea, 0, 90, 10, 0, 0, 2, 0]),
        5 => raw_frame(5, length, &[0, 1, 0, 1]),
        t => raw_frame(t, length, &[]),
    }
}

async fn observe(
    phase: Phase,
    local_extended: bool,
    peer_extended: bool,
    message: &[u8],
) -> Required {
    let (mut handle, mut s) = session_in(phase, local_extended, peer_extended).await;
    s.write_all(message).await.unwrap();
    let observed = if phase == Phase::Established
        && required(phase, local_extended, message[18], message.len()) == Required::Accepted
    {
        let event = next_event(&mut handle).await;
        assert!(matches!(event, SessionEvent::RouteUpdate(_)), "{event:?}");
        Required::Accepted
    } else {
        let frame = read_non_keepalive(&mut s).await.expect("a NOTIFICATION");
        Required::Notification(frame[18..].to_vec())
    };
    handle.stop().await;
    observed
}

fn arb_phase() -> impl Strategy<Value = Phase> {
    prop_oneof![
        Just(Phase::OpenSent),
        Just(Phase::OpenConfirm),
        Just(Phase::Established)
    ]
}

/// Lengths around both limits and the types' own minimums, then anywhere.
fn arb_length() -> impl Strategy<Value = usize> {
    prop_oneof![
        prop::sample::select(vec![19, 22, 23, 29, 51, 4095, 4096, 4097, 65_534, 65_535]),
        19usize..=4200,
        4000usize..=65_535,
    ]
}

/// OPEN, UPDATE, KEEPALIVE and ROUTE-REFRESH. NOTIFICATION is left out: it is
/// the peer closing, and is not answered. An UPDATE of 24–50 octets is left
/// out because `raw_update` cannot build one and a zero-padded one is a
/// malformed UPDATE, a different question.
fn arb_message() -> impl Strategy<Value = (u8, usize)> {
    (prop::sample::select(vec![1u8, 2, 4, 5]), arb_length())
        .prop_filter("no well-formed UPDATE body", |&(t, len)| {
            t != 2 || !(24..51).contains(&len)
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn every_phase_type_and_length_gets_the_required_response(
        phase in arb_phase(),
        local_extended in any::<bool>(),
        peer_extended in any::<bool>(),
        (message_type, length) in arb_message(),
    ) {
        // A well-formed OPEN is the handshake in OpenSent and a collision
        // question later (RFC 4271 §6.8), not a length question; a KEEPALIVE
        // after OpenSent completes the handshake or keeps the session up.
        // Neither has a NOTIFICATION to judge.
        prop_assume!(!(message_type == 1 && length == 29));
        prop_assume!(!(message_type == 4 && length == 19 && phase != Phase::OpenSent));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let message = probe_message(message_type, length);
        let observed =
            runtime.block_on(observe(phase, local_extended, peer_extended, &message));
        prop_assert_eq!(observed, required(phase, local_extended, message_type, length));
    }
}
