//! Which capability set each OPEN carries.
//!
//! [`Fsm::set_reconnect_capabilities`] takes effect with the first OPEN sent
//! after the session has been Established. RFC 4724 §4.1 and §4.2 give the
//! Restart State and Forwarding State bits of a re-establishing OPEN meanings
//! that differ from a first one, and "re-establishing" presupposes a session
//! that was established: an attempt that fails earlier changes nothing.

use std::net::Ipv4Addr;

use super::*;

fn first() -> Vec<Capability> {
    vec![Capability::FourByteAsn(65001), Capability::RouteRefresh]
}

fn reconnect() -> Vec<Capability> {
    vec![Capability::FourByteAsn(65001), Capability::ExtendedMessage]
}

fn fsm() -> Fsm {
    Fsm::new(FsmConfig {
        local_as: 65001,
        public_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: first(),
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        send_hold_time: crate::fsm::SendHoldTime::default(),
    })
}

fn peer_open() -> FsmInput {
    FsmInput::MessageReceived(BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: vec![],
    }))
}

/// The capabilities of the OPEN the next TCP connection sends.
fn connect(fsm: &mut Fsm) -> Vec<Capability> {
    match fsm.state() {
        State::Idle if fsm.has_been_established => {
            fsm.process(FsmInput::IdleHoldTimerExpired);
        }
        State::Idle => {
            fsm.process(FsmInput::ManualStart);
        }
        _ => {}
    }
    fsm.process(FsmInput::TcpConnected)
        .into_iter()
        .find_map(|output| match output {
            FsmOutput::SendMessage(BgpMessage::Open(open)) => Some(open.capabilities),
            _ => None,
        })
        .expect("an OPEN")
}

/// From `OpenSent`.
fn complete_handshake(fsm: &mut Fsm) {
    fsm.process(peer_open());
    fsm.process(FsmInput::MessageReceived(BgpMessage::Keepalive));
    assert_eq!(fsm.state(), State::Established);
}

pub(super) fn establish_and_lose(fsm: &mut Fsm) {
    fsm.process(FsmInput::ManualStart);
    fsm.process(FsmInput::TcpConnected);
    complete_handshake(fsm);
    fsm.process(FsmInput::TcpFailed);
    assert_eq!(fsm.state(), State::Idle);
}

#[test]
fn every_open_after_an_established_session_carries_the_reconnect_set() {
    let mut fsm = fsm();
    fsm.set_reconnect_capabilities(reconnect());
    assert_eq!(connect(&mut fsm), first(), "first OPEN");
    complete_handshake(&mut fsm);
    assert_eq!(
        fsm.local_capabilities(),
        first(),
        "the Established session keeps what its OPEN advertised"
    );
    fsm.process(FsmInput::TcpFailed);
    for attempt in 1..=3 {
        assert_eq!(connect(&mut fsm), reconnect(), "attempt {attempt}");
        fsm.process(FsmInput::TcpFailed);
        fsm.process(FsmInput::ManualStop);
    }
}

/// `OpenSent` and `OpenConfirm` are left without the session having been
/// Established; `OpenConfirm` even reports it as a teardown.
#[test]
fn attempts_that_never_established_keep_the_first_set() {
    for reach_open_confirm in [false, true] {
        let mut fsm = fsm();
        fsm.set_reconnect_capabilities(reconnect());
        assert_eq!(connect(&mut fsm), first());
        if reach_open_confirm {
            fsm.process(peer_open());
            assert_eq!(fsm.state(), State::OpenConfirm);
        }
        fsm.process(FsmInput::TcpFailed);
        fsm.process(FsmInput::ManualStop);
        fsm.process(FsmInput::ManualStart);
        assert_eq!(
            connect(&mut fsm),
            first(),
            "reached OpenConfirm: {reach_open_confirm}"
        );
    }
}

#[test]
fn reconnect_set_given_while_established_applies_to_the_next_open() {
    let mut fsm = fsm();
    connect(&mut fsm);
    complete_handshake(&mut fsm);
    fsm.set_reconnect_capabilities(reconnect());
    assert_eq!(fsm.local_capabilities(), first());
    fsm.process(FsmInput::TcpFailed);
    assert_eq!(connect(&mut fsm), reconnect());
}

#[test]
fn without_a_reconnect_set_every_open_carries_the_configured_one() {
    let mut fsm = fsm();
    establish_and_lose(&mut fsm);
    assert_eq!(connect(&mut fsm), first());
}

fn replaced() -> Vec<Capability> {
    vec![Capability::FourByteAsn(65001)]
}

/// `SetCapabilities` before the session starts: the first OPEN, and every
/// attempt until the first Established session, carry the new set.
#[test]
fn a_first_set_given_before_the_start_is_the_one_sent() {
    let mut fsm = fsm();
    assert!(fsm.set_first_capabilities(replaced()));
    assert_eq!(connect(&mut fsm), replaced(), "first OPEN");
    fsm.process(FsmInput::TcpFailed);
    fsm.process(FsmInput::ManualStop);
    assert_eq!(connect(&mut fsm), replaced(), "a failed attempt keeps it");
}

/// Never once an OPEN is outstanding (its negotiation reads the set it was
/// sent with), and never once Established (the reconnect set applies then).
#[test]
fn a_first_set_given_too_late_changes_nothing() {
    let mut fsm = fsm();
    fsm.set_reconnect_capabilities(reconnect());
    connect(&mut fsm);
    assert_eq!(fsm.state(), State::OpenSent);
    assert!(!fsm.set_first_capabilities(replaced()), "OpenSent");
    assert_eq!(fsm.local_capabilities(), first());
    complete_handshake(&mut fsm);
    assert!(!fsm.set_first_capabilities(replaced()), "Established");
    fsm.process(FsmInput::TcpFailed);
    assert_eq!(fsm.state(), State::Idle);
    assert!(
        !fsm.set_first_capabilities(replaced()),
        "Idle, after Established"
    );
    assert_eq!(connect(&mut fsm), reconnect());
}
