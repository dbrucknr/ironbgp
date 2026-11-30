//! When a NOTIFICATION that ends a session for good is sent as a Hard Reset
//! (RFC 8538 §3.1, §4).

use std::net::Ipv4Addr;

use super::*;

const N: u8 = 0x04;
const R: u8 = 0x08;

fn gr(restart_flags: u8) -> Capability {
    Capability::GracefulRestart {
        restart_flags,
        restart_time: 120,
        families: vec![],
    }
}

fn cease() -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
        data: vec![3, b'b', b'y', b'e'],
    }
}

/// RFC 8538 §3.1: the data is the encapsulated error code, subcode and data.
fn hard_reset() -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(CeaseError::HardReset),
        data: vec![6, 2, 3, b'b', b'y', b'e'],
    }
}

fn fsm(ours: &[Capability]) -> Fsm {
    Fsm::new(FsmConfig {
        local_as: 65001,
        public_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: ours.to_vec(),
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        send_hold_time: crate::fsm::SendHoldTime::default(),
    })
}

/// Takes the FSM to `OpenConfirm` with a peer advertising `capabilities`.
fn open_confirm(fsm: &mut Fsm, capabilities: &[Capability]) {
    if fsm.state() == State::Idle {
        fsm.process(FsmInput::ManualStart);
    }
    fsm.process(FsmInput::TcpConnected);
    fsm.process(FsmInput::MessageReceived(BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: capabilities.to_vec(),
    })));
    assert_eq!(fsm.state(), State::OpenConfirm);
}

fn establish(fsm: &mut Fsm, capabilities: &[Capability]) {
    open_confirm(fsm, capabilities);
    fsm.process(FsmInput::MessageReceived(BgpMessage::Keepalive));
    assert_eq!(fsm.state(), State::Established);
}

/// §4: "A BGP speaker SHOULD NOT send a Hard Reset to a peer from which it has
/// not received the "N" bit." §4 also requires advertising it to use these
/// procedures at all.
#[test]
fn both_speakers_must_have_set_the_n_bit() {
    let cases: [(&[Capability], &[Capability], bool); 6] = [
        (&[gr(N)], &[gr(N)], true),
        (&[gr(N | R)], &[gr(N)], true),
        (&[gr(N)], &[gr(R)], false),
        (&[gr(R)], &[gr(N)], false),
        (&[gr(N)], &[], false),
        (&[], &[gr(N)], false),
    ];
    for (ours, peers, expected) in cases {
        let mut fsm = fsm(ours);
        establish(&mut fsm, peers);
        let sent = fsm.hard_reset_if_negotiated(cease());
        let want = if expected { hard_reset() } else { cease() };
        assert_eq!(sent, want, "ours={ours:?} peer={peers:?}");
    }
}

/// RFC 4724 §3: "ignore all but the last instance".
#[test]
fn only_the_last_capability_instance_counts() {
    for (peers, expected) in [([gr(N), gr(0)], false), ([gr(0), gr(N)], true)] {
        let mut fsm = fsm(&[gr(N)]);
        establish(&mut fsm, &peers);
        assert_eq!(
            fsm.hard_reset_if_negotiated(cease()) == hard_reset(),
            expected,
            "{peers:?}"
        );
    }
}

/// RFC 8538 §2: new parameters "apply once the session has transitioned into
/// ESTABLISHED state", so until then the last established session's do.
#[test]
fn the_last_established_session_decides() {
    for (first, second) in [(N, 0), (0, N)] {
        let mut fsm = fsm(&[gr(N)]);
        establish(&mut fsm, &[gr(first)]);
        fsm.process(FsmInput::TcpFailed);
        let of_first = fsm.hard_reset_if_negotiated(cease());
        assert_eq!(of_first == hard_reset(), first == N, "after the loss");

        fsm.process(FsmInput::ConnectRetryTimerExpired);
        open_confirm(&mut fsm, &[gr(second)]);
        assert_eq!(
            fsm.hard_reset_if_negotiated(cease()),
            of_first,
            "a session not yet established changes nothing"
        );

        fsm.process(FsmInput::MessageReceived(BgpMessage::Keepalive));
        assert_eq!(
            fsm.hard_reset_if_negotiated(cease()) == hard_reset(),
            second == N,
            "the new session's apply"
        );
    }
}

#[test]
fn nothing_is_hard_reset_before_a_session_is_established() {
    let mut fsm = fsm(&[gr(N)]);
    open_confirm(&mut fsm, &[gr(N)]);
    assert_eq!(fsm.hard_reset_if_negotiated(cease()), cease());
}

#[test]
fn a_hard_reset_is_not_encapsulated_again() {
    let mut fsm = fsm(&[gr(N)]);
    establish(&mut fsm, &[gr(N)]);
    assert_eq!(fsm.hard_reset_if_negotiated(hard_reset()), hard_reset());
}
