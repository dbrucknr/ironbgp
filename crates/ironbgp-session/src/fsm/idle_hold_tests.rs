//! The `IdleHoldTimer` as the FSM sees it (RFC 4271 §8.1.1, §8.1.3 Event 13,
//! §8.2.2 Idle).
//!
//! Every automatic restart goes through Idle: the FSM starts the
//! `IdleHoldTimer` on the way in, and its expiry is the `AutomaticStart` that
//! leaves. The `ConnectRetryTimer` paces dials in Connect and Active only.
//! How long the hold lasts is the transport's choice (`idle_hold.rs`).

use std::net::Ipv4Addr;

use super::*;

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

fn cease(subcode: CeaseError) -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    }
}

fn drive(state: State) -> Fsm {
    let mut fsm = Fsm::new(config());
    let steps = [
        (State::Connect, FsmInput::ManualStart),
        (State::Active, FsmInput::TcpFailed),
        (State::OpenSent, FsmInput::TcpConnected),
        (State::OpenConfirm, message(BgpMessage::Open(open()))),
        (State::Established, message(BgpMessage::Keepalive)),
    ];
    for (reached, input) in steps {
        if fsm.state() == state {
            break;
        }
        // Active is only on the way when it is the target.
        if reached == State::Active && state != State::Active {
            continue;
        }
        fsm.process(input);
        assert_eq!(fsm.state(), reached);
    }
    assert_eq!(fsm.state(), state);
    fsm
}

/// Every teardown that ends in Idle and should come back starts the
/// `IdleHoldTimer`, and leaves no `ConnectRetryTimer` running in Idle.
///
/// RFC 4271 §8.2.2: in `OpenSent`, `OpenConfirm` and Established each of these
/// "sets the `ConnectRetryTimer` to zero" and "changes its state to Idle";
/// Connect and Active, "In response to any other events": "if the
/// `ConnectRetryTimer` is running, stops and resets the `ConnectRetryTimer` (sets
/// to zero)". The restart is §8.1.1's "`IdleHoldTime` specifies the length of
/// time the BGP peer is held in the Idle state prior to allowing the next
/// automatic restart."
#[test]
fn every_automatic_teardown_to_idle_starts_the_idle_hold_timer() {
    let update = || {
        message(BgpMessage::Update(UpdateMessage {
            withdrawn: vec![],
            attributes: vec![],
            announced: vec![],
        }))
    };
    let automatic_stop = || FsmInput::AutomaticStop(cease(CeaseError::OutOfResources));
    let cases: Vec<(State, FsmInput)> = vec![
        (State::Connect, update()),
        (State::Connect, automatic_stop()),
        (State::Active, update()),
        (State::Active, automatic_stop()),
        (State::OpenSent, automatic_stop()),
        (State::OpenConfirm, automatic_stop()),
        (
            State::OpenSent,
            message(BgpMessage::Notification(cease(
                CeaseError::AdministrativeShutdown,
            ))),
        ),
        (State::OpenSent, FsmInput::HoldTimerExpired),
        (State::OpenSent, message(BgpMessage::Keepalive)),
        (
            State::OpenConfirm,
            message(BgpMessage::Notification(cease(
                CeaseError::ConnectionRejected,
            ))),
        ),
        (State::OpenConfirm, FsmInput::TcpFailed),
        (State::OpenConfirm, FsmInput::HoldTimerExpired),
        (State::Established, FsmInput::TcpFailed),
        (
            State::Established,
            message(BgpMessage::Notification(cease(
                CeaseError::AdministrativeReset,
            ))),
        ),
        (State::Established, FsmInput::HoldTimerExpired),
        (State::Established, FsmInput::SendHoldTimerExpired),
        (State::Established, automatic_stop()),
        (State::Established, message(BgpMessage::Open(open()))),
    ];
    for (state, input) in cases {
        let label = format!("{state:?} / {input:?}");
        let mut fsm = drive(state);
        let out = fsm.process(input);
        assert_eq!(fsm.state(), State::Idle, "{label}");
        assert!(out.contains(&FsmOutput::StartIdleHoldTimer), "{label}");
        let retry_started = out
            .iter()
            .any(|o| matches!(o, FsmOutput::StartConnectRetryTimer(_)));
        assert!(!retry_started, "{label}: {out:?}");
        if matches!(state, State::Connect | State::Active) {
            let stop = out
                .iter()
                .position(|o| *o == FsmOutput::StopConnectRetryTimer);
            let start = out.iter().position(|o| *o == FsmOutput::StartIdleHoldTimer);
            assert!(stop.is_some() && stop < start, "{label}: {out:?}");
        }
    }
}

/// RFC 4271 §8.2.2 Idle: "In response to a `ManualStart` event (Event 1) or an
/// `AutomaticStart` event (Event 3), the local system: ... starts the
/// `ConnectRetryTimer` with the initial value, initiates a TCP connection to the
/// other BGP peer, ... and changes its state to Connect." The
/// `IdleHoldTimer`'s expiry (Event 13) is that `AutomaticStart`.
#[test]
fn idle_hold_expiry_starts_the_session_in_connect() {
    let mut fsm = drive(State::Established);
    fsm.process(FsmInput::TcpFailed);
    let out = fsm.process(FsmInput::IdleHoldTimerExpired);
    assert_eq!(fsm.state(), State::Connect);
    assert_eq!(
        out,
        vec![
            FsmOutput::StopIdleHoldTimer,
            FsmOutput::StartConnectRetryTimer(CONNECT_RETRY_INTERVAL),
            FsmOutput::InitiateTcpConnect,
        ]
    );
}

/// RFC 4271 §8.2.2 Idle: "Any other event (Events 9-12, 15-28) received in
/// the Idle state does not cause change in the state of the local system."
/// Event 9 is `ConnectRetryTimer_Expires`: a stale one must not start the
/// session before its `IdleHoldTimer` has run out.
///
/// Negative control: before the `IdleHoldTimer`, this expiry restarted the
/// session from Idle.
#[test]
fn rfc4271_8_2_2_idle_ignores_connect_retry_expiry() {
    let mut fsm = drive(State::Established);
    fsm.process(FsmInput::TcpFailed);
    let out = fsm.process(FsmInput::ConnectRetryTimerExpired);
    assert_eq!(fsm.state(), State::Idle);
    assert!(out.is_empty(), "{out:?}");
}

/// A `ManualStart` while a restart is pending starts the session at once and
/// cancels the hold, so its later expiry cannot reach the FSM.
#[test]
fn manual_start_in_idle_cancels_a_pending_idle_hold() {
    let mut fsm = drive(State::Established);
    fsm.process(FsmInput::TcpFailed);
    let out = fsm.process(FsmInput::ManualStart);
    assert_eq!(fsm.state(), State::Connect);
    assert_eq!(out.first(), Some(&FsmOutput::StopIdleHoldTimer));
    assert!(out.contains(&FsmOutput::InitiateTcpConnect));
}

/// An expiry that arrives after the session has left Idle is ignored: it is
/// not an event any other state lists.
#[test]
fn idle_hold_expiry_outside_idle_is_ignored() {
    for state in [
        State::Connect,
        State::Active,
        State::OpenSent,
        State::OpenConfirm,
        State::Established,
    ] {
        let mut fsm = drive(state);
        let out = fsm.process(FsmInput::IdleHoldTimerExpired);
        assert_eq!(fsm.state(), state);
        assert!(out.is_empty(), "{state:?}: {out:?}");
    }
}

/// Teardowns the caller holds down start no `IdleHoldTimer`: `ManualStop`
/// (RFC 4271 §8.1.2 Event 2) and `NotificationToSend`. Connect and Active
/// still stop their `ConnectRetryTimer`.
#[test]
fn stops_start_no_idle_hold_timer() {
    for state in [
        State::Connect,
        State::Active,
        State::OpenSent,
        State::OpenConfirm,
        State::Established,
    ] {
        for stop in [
            FsmInput::ManualStop,
            FsmInput::NotificationToSend(cease(CeaseError::MaximumNumberOfPrefixesReached)),
        ] {
            let mut fsm = drive(state);
            let out = fsm.process(stop.clone());
            assert_eq!(fsm.state(), State::Idle, "{state:?} / {stop:?}");
            assert!(
                !out.contains(&FsmOutput::StartIdleHoldTimer),
                "{state:?} / {stop:?}: {out:?}"
            );
        }
    }
}
