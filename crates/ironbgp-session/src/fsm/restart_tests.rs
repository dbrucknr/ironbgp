//! Which teardowns start the session again.
//!
//! RFC 4271 §8.2.2 leaves each of them in Idle with the `ConnectRetryTimer` at
//! zero; starting again is local policy (§8.1.1 `AllowAutomaticStart`), here
//! after the `IdleHoldTimer`. The policy: everything the caller did not ask for
//! is retried, except where an RFC says not to. The wire behaviour is in
//! `tests/error_recovery.rs`.

use std::net::Ipv4Addr;

use super::*;
use crate::message::RouteRefreshMessage;
use ironbgp_types::AfiSafi;

fn config() -> FsmConfig {
    FsmConfig {
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: vec![Capability::FourByteAsn(65001)],
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        send_hold_time: SendHoldTime::default(),
    }
}

fn open() -> OpenMessage {
    OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: vec![Capability::FourByteAsn(65002)],
    }
}

fn message(msg: BgpMessage) -> FsmInput {
    FsmInput::MessageReceived(msg)
}

fn drive(config: FsmConfig, state: State) -> Fsm {
    let mut fsm = Fsm::new(config);
    let steps = [
        (State::Connect, FsmInput::ManualStart),
        (State::OpenSent, FsmInput::TcpConnected),
        (State::OpenConfirm, message(BgpMessage::Open(open()))),
        (State::Established, message(BgpMessage::Keepalive)),
    ];
    for (reached, input) in steps {
        if fsm.state() == state {
            break;
        }
        fsm.process(input);
        assert_eq!(fsm.state(), reached);
    }
    assert_eq!(fsm.state(), state);
    fsm
}

fn schedules_restart(outputs: &[FsmOutput]) -> bool {
    outputs
        .iter()
        .any(|o| matches!(o, FsmOutput::StartIdleHoldTimer))
}

fn notification(outputs: &[FsmOutput]) -> Option<(NotificationError, Vec<u8>)> {
    outputs.iter().find_map(|o| match o {
        FsmOutput::SendMessage(BgpMessage::Notification(n)) => {
            Some((n.error.clone(), n.data.clone()))
        }
        _ => None,
    })
}

/// The retry must outlive the teardown: after it, the timer's expiry dials.
fn assert_retries(fsm: &mut Fsm, outputs: &[FsmOutput], label: &str) {
    assert_eq!(fsm.state(), State::Idle, "{label}");
    assert!(outputs.contains(&FsmOutput::CloseTcpConnection), "{label}");
    // Anything that cancels the timer must come before the restart.
    let last_timer_action = outputs.iter().rfind(|o| {
        matches!(
            o,
            FsmOutput::StartIdleHoldTimer | FsmOutput::StopIdleHoldTimer
        )
    });
    assert_eq!(
        last_timer_action,
        Some(&FsmOutput::StartIdleHoldTimer),
        "{label}: {outputs:?}"
    );
    let redial = fsm.process(FsmInput::IdleHoldTimerExpired);
    assert_eq!(fsm.state(), State::Connect, "{label}");
    assert!(redial.contains(&FsmOutput::InitiateTcpConnect), "{label}");
}

#[test]
fn every_rejected_open_but_unsupported_capability_is_retried() {
    let cases = [
        (
            OpenMessage {
                version: 3,
                ..open()
            },
            OpenMsgError::UnsupportedVersionNumber,
        ),
        (
            OpenMessage {
                bgp_id: Ipv4Addr::UNSPECIFIED,
                ..open()
            },
            OpenMsgError::BadBgpIdentifier,
        ),
        (
            OpenMessage {
                capabilities: vec![],
                my_as: 65099,
                ..open()
            },
            OpenMsgError::BadPeerAs,
        ),
        (
            OpenMessage {
                hold_time: 2,
                ..open()
            },
            OpenMsgError::UnacceptableHoldTime,
        ),
        (
            OpenMessage {
                capabilities: vec![
                    Capability::Role(ironbgp_types::Role::Provider),
                    Capability::Role(ironbgp_types::Role::Peer),
                ],
                my_as: 65002,
                ..open()
            },
            OpenMsgError::RoleMismatch,
        ),
    ];
    for (peer, subcode) in cases {
        let mut fsm = drive(config(), State::OpenSent);
        let out = fsm.process(message(BgpMessage::Open(peer)));
        let label = format!("{subcode:?}");
        assert_eq!(
            notification(&out).map(|(e, _)| e),
            Some(NotificationError::OpenMessage(subcode)),
            "{label}"
        );
        assert!(out.contains(&FsmOutput::StopHoldTimer), "{label}");
        assert_retries(&mut fsm, &out, &label);
    }
}

/// RFC 5492 §3: "If terminated, such peering SHOULD NOT be re-established
/// automatically." Only `ManualStart` brings it back.
#[test]
fn rfc5492_3_unsupported_capability_is_not_retried() {
    let mut fsm = drive(
        FsmConfig {
            required_capabilities: vec![RequiredCapability::RouteRefresh],
            ..config()
        },
        State::OpenSent,
    );
    let out = fsm.process(message(BgpMessage::Open(open())));
    assert_eq!(fsm.state(), State::Idle);
    assert_eq!(
        notification(&out).map(|(e, _)| e),
        Some(NotificationError::OpenMessage(
            OpenMsgError::UnsupportedCapability
        ))
    );
    assert!(!schedules_restart(&out), "{out:?}");
    fsm.process(FsmInput::ManualStart);
    assert_eq!(fsm.state(), State::Connect);
}

/// RFC 6608 §4: subcode by state, Data the type of the unexpected message.
#[test]
fn fsm_errors_notify_clean_up_and_retry() {
    let refresh = || BgpMessage::RouteRefresh(RouteRefreshMessage::new(AfiSafi::IPV4_UNICAST));
    let cases = [
        (State::OpenSent, BgpMessage::Keepalive, 4),
        (State::OpenSent, refresh(), 5),
        (State::OpenConfirm, BgpMessage::Open(open()), 1),
        (State::OpenConfirm, refresh(), 5),
        (State::Established, BgpMessage::Open(open()), 1),
        (State::Established, refresh(), 5),
    ];
    for (state, msg, type_code) in cases {
        let label = format!("{state:?} / type {type_code}");
        let mut fsm = drive(config(), state);
        let out = fsm.process(message(msg));
        let expected = match state {
            State::OpenSent => NotificationError::FsmErrorOpenSent,
            State::OpenConfirm => NotificationError::FsmErrorOpenConfirm,
            _ => NotificationError::FsmErrorEstablished,
        };
        assert_eq!(
            notification(&out),
            Some((expected, vec![type_code])),
            "{label}"
        );
        assert!(out.contains(&FsmOutput::StopHoldTimer), "{label}");
        assert_eq!(
            out.contains(&FsmOutput::StopKeepaliveTimer),
            state != State::OpenSent,
            "{label}"
        );
        assert_eq!(
            out.contains(&FsmOutput::SessionTerminated),
            state == State::Established,
            "{label}: routes are deleted only if there were any"
        );
        assert_retries(&mut fsm, &out, &label);
    }
}

/// A latch or operator stop arriving after an error teardown cancels the retry
/// it left pending, and the stale expiry cannot be re-armed by `AutomaticStop`.
#[test]
fn stop_and_notification_cancel_the_retry_left_by_an_error() {
    let cease = NotificationMessage {
        error: NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached),
        data: vec![],
    };
    for stop in [
        FsmInput::ManualStop,
        FsmInput::NotificationToSend(cease.clone()),
    ] {
        let mut fsm = drive(config(), State::Established);
        assert!(schedules_restart(
            &fsm.process(message(BgpMessage::Open(open())))
        ));
        assert_eq!(
            fsm.process(stop.clone()),
            vec![FsmOutput::StopIdleHoldTimer],
            "{stop:?}"
        );
        assert_eq!(fsm.state(), State::Idle);
        assert!(
            fsm.process(FsmInput::AutomaticStop(cease.clone()))
                .is_empty()
        );
    }
}

fn cease(subcode: CeaseError) -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    }
}

/// [`drive`], also to Active: a session whose first dial failed.
fn drive_before_established(state: State) -> Fsm {
    if state != State::Active {
        return drive(config(), state);
    }
    let mut fsm = drive(config(), State::Connect);
    fsm.process(FsmInput::TcpFailed);
    assert_eq!(fsm.state(), State::Active);
    fsm
}

const BEFORE_ESTABLISHED: [State; 4] = [
    State::Connect,
    State::Active,
    State::OpenSent,
    State::OpenConfirm,
];

/// `AutomaticStop` (Event 8) before Established (issue #173).
///
/// RFC 4271 §8.2.2, Connect and Active, "In response to any other events
/// (Events 8, 10-11, 13, 19, 23, 25-28)": "if the `ConnectRetryTimer` is
/// running, stops and resets the `ConnectRetryTimer` (sets to zero)", "releases
/// all BGP resources", "drops the TCP connection", "changes its state to Idle".
/// No NOTIFICATION is listed.
///
/// `OpenSent` and `OpenConfirm`: "sends the NOTIFICATION with a Cease", "sets
/// the `ConnectRetryTimer` to zero", "releases all [the] BGP resources", "drops
/// the TCP connection", "changes its state to Idle". The resources are the
/// timers those states run: the `HoldTimer`, and in `OpenConfirm` the
/// `KeepaliveTimer`. The restart is §8.1.1's `IdleHoldTime`. No session was
/// Established, so none is reported terminated.
#[test]
fn automatic_stop_before_established_drops_the_connection_and_retries() {
    let reset = cease(CeaseError::OutOfResources);
    let notification = FsmOutput::SendMessage(BgpMessage::Notification(reset.clone()));
    let expected = |state| match state {
        State::Connect | State::Active => vec![
            FsmOutput::StopConnectRetryTimer,
            FsmOutput::CloseTcpConnection,
            FsmOutput::StartIdleHoldTimer,
        ],
        State::OpenSent => vec![
            FsmOutput::StopHoldTimer,
            notification.clone(),
            FsmOutput::CloseTcpConnection,
            FsmOutput::StartIdleHoldTimer,
        ],
        State::OpenConfirm => vec![
            FsmOutput::StopHoldTimer,
            FsmOutput::StopKeepaliveTimer,
            notification.clone(),
            FsmOutput::CloseTcpConnection,
            FsmOutput::StartIdleHoldTimer,
        ],
        other => unreachable!("{other:?}"),
    };
    for state in BEFORE_ESTABLISHED {
        let mut fsm = drive_before_established(state);
        let out = fsm.process(FsmInput::AutomaticStop(reset.clone()));
        assert_eq!(out, expected(state), "{state:?}");
        assert_eq!(fsm.state(), State::Idle, "{state:?}");
        // What it knew of the peer went with the connection.
        assert_eq!(fsm.peer_bgp_id(), None, "{state:?}");
        // §8.1.3 Event 13: the hold ends in a start.
        fsm.process(FsmInput::IdleHoldTimerExpired);
        assert_eq!(fsm.state(), State::Connect, "{state:?}");
    }
}

/// A stop the caller wants to last does, in either order with an
/// `AutomaticStop`: after it, the stop cancels the restart it scheduled; before
/// it, §8.2.2 Idle, "`AutomaticStop` (Event 8) event are ignored in the Idle
/// state", so nothing is scheduled. A prefix limit's latch is
/// `NotificationToSend`, an operator's stop `ManualStop`.
#[test]
fn a_lasting_stop_holds_whichever_side_of_an_automatic_stop_it_falls() {
    let reset = || FsmInput::AutomaticStop(cease(CeaseError::OutOfResources));
    for state in BEFORE_ESTABLISHED {
        for stop in [
            FsmInput::ManualStop,
            FsmInput::NotificationToSend(cease(CeaseError::MaximumNumberOfPrefixesReached)),
        ] {
            let label = format!("{state:?} / {stop:?}");
            let mut fsm = drive_before_established(state);
            assert!(schedules_restart(&fsm.process(reset())), "{label}");
            assert_eq!(
                fsm.process(stop.clone()),
                vec![FsmOutput::StopIdleHoldTimer],
                "{label}"
            );
            assert_eq!(fsm.state(), State::Idle, "{label}");

            let mut fsm = drive_before_established(state);
            assert!(!schedules_restart(&fsm.process(stop)), "{label}");
            assert!(fsm.process(reset()).is_empty(), "{label}");
            assert_eq!(fsm.state(), State::Idle, "{label}");
        }
    }
}
