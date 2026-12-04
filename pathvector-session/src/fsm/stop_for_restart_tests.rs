//! Stopping for a planned restart (issue #340): when the connection is closed
//! without a NOTIFICATION, and what the FSM does then.
//!
//! The expectations come from the RFC text, not from the code:
//!
//! - RFC 4724 §4: "the normal BGP procedures MUST be followed when the TCP
//!   session terminates due to the sending or receiving of a BGP NOTIFICATION
//!   message", so a peer that did not exchange the RFC 8538 "N" bit flushes our
//!   routes on any NOTIFICATION.
//! - RFC 4724 §4.2: "When the Receiving Speaker detects termination of the TCP
//!   session for a BGP session with a peer that has advertised the Graceful
//!   Restart Capability, it MUST retain the routes received from the peer for
//!   all the address families that were previously received in the Graceful
//!   Restart Capability". §5 puts it in the FSM: on `TcpConnectionFails`
//!   (Event 18), "if ... the Graceful Restart Capability with one or more
//!   AFIs/SAFIs has been received for the session", the peer "retains all
//!   routes associated with this connection".
//! - RFC 8538 §4: with "N" exchanged, a NOTIFICATION other than a Hard Reset
//!   has the peer "follow the rules for the Receiving Speaker", so the Cease
//!   already keeps the routes and stays.

use std::net::Ipv4Addr;

use pathvector_types::AfiSafi;

use super::*;
use crate::message::GracefulRestartFamily;

const N: u8 = 0x04;

/// A Graceful Restart capability: `families` IPv4 unicast entries (0 or 1).
fn gr(restart_flags: u8, restart_time: u16, families: usize) -> Capability {
    Capability::GracefulRestart {
        restart_flags,
        restart_time,
        families: std::iter::repeat_n(
            GracefulRestartFamily {
                afi_safi: AfiSafi::IPV4_UNICAST,
                forwarding_preserved: false,
            },
            families,
        )
        .collect(),
    }
}

fn cease() -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
        data: vec![],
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
        send_hold_time: SendHoldTime::default(),
    })
}

fn to_open_sent(fsm: &mut Fsm) {
    fsm.process(FsmInput::ManualStart);
    fsm.process(FsmInput::TcpConnected);
    assert_eq!(fsm.state(), State::OpenSent);
}

fn to_open_confirm(fsm: &mut Fsm, peers: &[Capability]) {
    if fsm.state() == State::Idle {
        fsm.process(FsmInput::IdleHoldTimerExpired);
    }
    fsm.process(FsmInput::TcpConnected);
    fsm.process(FsmInput::MessageReceived(BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: peers.to_vec(),
    })));
    assert_eq!(fsm.state(), State::OpenConfirm);
}

fn establish(fsm: &mut Fsm, peers: &[Capability]) {
    to_open_confirm(fsm, peers);
    fsm.process(FsmInput::MessageReceived(BgpMessage::Keepalive));
    assert_eq!(fsm.state(), State::Established);
}

fn closes_silently(fsm: &Fsm) -> bool {
    matches!(
        fsm.stop_for_restart(cease()),
        FsmInput::CloseWithoutNotification
    )
}

/// The matrix of issue #340: close without a NOTIFICATION only where Graceful
/// Restart was negotiated, our capability lists a family, and "N" was not
/// exchanged.
#[test]
fn closes_without_a_notification_only_for_a_graceful_restart_peer_without_n() {
    let cases: [(&str, &[Capability], &[Capability], bool); 8] = [
        (
            "GR both sides, no N",
            &[gr(N, 120, 1)],
            &[gr(0, 120, 1)],
            true,
        ),
        (
            "peer lists no family",
            &[gr(N, 120, 1)],
            &[gr(0, 0, 0)],
            true,
        ),
        ("neither sets N", &[gr(0, 120, 1)], &[gr(0, 120, 1)], true),
        // RFC 8538 §4: the Cease is "Graceful".
        ("N exchanged", &[gr(N, 120, 1)], &[gr(N, 120, 1)], false),
        // RFC 4724 §4: nothing to retain without the peer's procedures.
        ("peer without GR", &[gr(N, 120, 1)], &[], false),
        // §3/§4.2: only "the address families that were previously received".
        (
            "ours lists no family",
            &[gr(0, 0, 0)],
            &[gr(0, 120, 1)],
            false,
        ),
        // §4.2: not re-established "within the Restart Time" of zero.
        (
            "our Restart Time is 0",
            &[gr(0, 0, 1)],
            &[gr(0, 120, 1)],
            false,
        ),
        ("ours without GR", &[], &[gr(0, 120, 1)], false),
    ];
    for (case, ours, peers, silent) in cases {
        let mut fsm = fsm(ours);
        to_open_sent(&mut fsm);
        fsm.process(FsmInput::TcpFailed);
        establish(&mut fsm, peers);
        assert_eq!(closes_silently(&fsm), silent, "{case}");
        if !silent {
            assert!(
                matches!(fsm.stop_for_restart(cease()), FsmInput::NotificationToSend(n) if n == cease()),
                "{case}: the Cease is sent as given"
            );
        }
    }
}

/// RFC 4724 §3: "the receiver of the advertisement MUST ignore all but the
/// last instance of the Graceful Restart Capability" (both directions).
#[test]
fn only_the_last_graceful_restart_capability_counts() {
    let cases: [(&[Capability], &[Capability], bool); 4] = [
        (&[gr(0, 120, 1), gr(0, 0, 0)], &[gr(0, 120, 1)], false),
        (&[gr(0, 0, 0), gr(0, 120, 1)], &[gr(0, 120, 1)], true),
        (&[gr(0, 120, 1)], &[gr(0, 120, 1), gr(N, 120, 1)], true),
        (&[gr(N, 120, 1)], &[gr(0, 120, 1), gr(N, 120, 1)], false),
    ];
    for (ours, peers, silent) in cases {
        let mut fsm = fsm(ours);
        to_open_sent(&mut fsm);
        fsm.process(FsmInput::TcpFailed);
        establish(&mut fsm, peers);
        assert_eq!(
            closes_silently(&fsm),
            silent,
            "ours={ours:?} peer={peers:?}"
        );
    }
}

/// Before any session is established nothing is negotiated: the Cease goes.
#[test]
fn before_a_session_is_established_the_cease_is_sent() {
    let mut fsm = fsm(&[gr(0, 120, 1)]);
    assert!(!closes_silently(&fsm));
    to_open_sent(&mut fsm);
    fsm.process(FsmInput::TcpFailed);
    to_open_confirm(&mut fsm, &[gr(0, 120, 1)]);
    assert!(!closes_silently(&fsm), "OpenConfirm negotiates nothing yet");
}

/// RFC 8538 §2: new parameters "apply once the session has transitioned into
/// ESTABLISHED state". A session that ended keeps deciding, as for the Hard
/// Reset: the peer may still hold what that session sent.
#[test]
fn the_last_established_session_decides() {
    let mut fsm = fsm(&[gr(N, 120, 1)]);
    to_open_sent(&mut fsm);
    fsm.process(FsmInput::TcpFailed);
    establish(&mut fsm, &[gr(0, 120, 1)]);
    fsm.process(FsmInput::TcpFailed);
    assert!(closes_silently(&fsm), "after the loss");

    to_open_confirm(&mut fsm, &[gr(N, 120, 1)]);
    assert!(closes_silently(&fsm), "not yet established");
    fsm.process(FsmInput::MessageReceived(BgpMessage::Keepalive));
    assert!(!closes_silently(&fsm), "the new session exchanged N");
}

fn sends_a_notification(out: &[FsmOutput]) -> bool {
    out.iter()
        .any(|o| matches!(o, FsmOutput::SendMessage(BgpMessage::Notification(_))))
}

fn restarts(out: &[FsmOutput]) -> bool {
    out.iter().any(|o| {
        matches!(
            o,
            FsmOutput::StartIdleHoldTimer
                | FsmOutput::StartConnectRetryTimer(_)
                | FsmOutput::InitiateTcpConnect
        )
    })
}

/// In Established: no NOTIFICATION, the connection dropped, the session
/// reported ended, every timer stopped (RFC 9687 §4.3: "The `SendHoldTimer` is
/// stopped following any transition out of the Established state"), Idle,
/// and nothing that would start it again.
#[test]
fn in_established_the_connection_closes_without_a_notification() {
    // The default SendHoldTime runs whenever the hold time is not zero.
    let mut fsm = fsm(&[gr(0, 120, 1)]);
    to_open_sent(&mut fsm);
    fsm.process(FsmInput::TcpFailed);
    establish(&mut fsm, &[gr(0, 120, 1)]);

    let out = fsm.process(FsmInput::CloseWithoutNotification);

    assert_eq!(fsm.state(), State::Idle);
    assert!(!sends_a_notification(&out), "{out:?}");
    assert!(!restarts(&out), "{out:?}");
    for wanted in [
        FsmOutput::StopSendHoldTimer,
        FsmOutput::StopHoldTimer,
        FsmOutput::StopKeepaliveTimer,
        FsmOutput::CloseTcpConnection,
        FsmOutput::SessionTerminated,
    ] {
        assert!(out.contains(&wanted), "{wanted:?} missing from {out:?}");
    }
}

/// A state's name, how to reach it, and what the FSM does there.
type Case = (&'static str, fn(&mut Fsm), &'static [FsmOutput]);

/// In every other state the same: no NOTIFICATION, the running timers
/// stopped, the connection (if any) dropped, Idle, no restart and no
/// `SessionTerminated` (no session was established).
#[test]
fn in_every_other_state_it_stops_without_a_notification() {
    let ours = [gr(0, 120, 1)];
    let reach: [Case; 5] = [
        ("Idle", |_| {}, &[FsmOutput::StopIdleHoldTimer]),
        (
            "Connect",
            |f| {
                f.process(FsmInput::ManualStart);
            },
            &[
                FsmOutput::StopConnectRetryTimer,
                FsmOutput::CloseTcpConnection,
            ],
        ),
        (
            "Active",
            |f| {
                f.process(FsmInput::ManualStart);
                f.process(FsmInput::TcpFailed);
            },
            &[
                FsmOutput::StopConnectRetryTimer,
                FsmOutput::CloseTcpConnection,
            ],
        ),
        (
            "OpenSent",
            to_open_sent,
            &[FsmOutput::StopHoldTimer, FsmOutput::CloseTcpConnection],
        ),
        (
            "OpenConfirm",
            |f| {
                to_open_sent(f);
                f.process(FsmInput::TcpFailed);
                to_open_confirm(f, &[gr(0, 120, 1)]);
            },
            &[
                FsmOutput::StopHoldTimer,
                FsmOutput::StopKeepaliveTimer,
                FsmOutput::CloseTcpConnection,
            ],
        ),
    ];
    for (state, get_there, expected) in reach {
        let mut fsm = fsm(&ours);
        get_there(&mut fsm);
        assert_eq!(format!("{:?}", fsm.state()), state);

        let out = fsm.process(FsmInput::CloseWithoutNotification);

        assert_eq!(fsm.state(), State::Idle, "{state}");
        assert_eq!(out, expected, "{state}");
        assert!(!sends_a_notification(&out) && !restarts(&out), "{state}");
    }
}

/// Stopped means stopped: a pending automatic restart is cancelled, and only
/// `ManualStart` brings the session back.
#[test]
fn only_a_manual_start_brings_it_back() {
    let mut fsm = fsm(&[gr(0, 120, 1)]);
    to_open_sent(&mut fsm);
    fsm.process(FsmInput::TcpFailed);
    establish(&mut fsm, &[gr(0, 120, 1)]);
    fsm.process(FsmInput::CloseWithoutNotification);

    for input in [
        FsmInput::ConnectRetryTimerExpired,
        FsmInput::HoldTimerExpired,
        FsmInput::KeepaliveTimerExpired,
    ] {
        assert!(fsm.process(input).is_empty());
        assert_eq!(fsm.state(), State::Idle);
    }
    fsm.process(FsmInput::ManualStart);
    assert_eq!(fsm.state(), State::Connect);
}
