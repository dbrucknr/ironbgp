//! What each FSM state does with a message that does not decode.
//!
//! The expectations come from RFC 4271 §8.2.2's event lists and §6:
//!
//! - Connect and Active: Events 21 and 22 drop the connection and go to Idle,
//!   with a NOTIFICATION only under `SendNOTIFICATIONwithoutOPEN` (not set).
//! - `OpenSent` and `OpenConfirm`: Events 21 and 22 send "a NOTIFICATION
//!   message with the appropriate error code"; Event 28 is among the "any
//!   other event" answered with a Finite State Machine Error.
//! - Established: Event 28 sends "a NOTIFICATION message with an Update
//!   error"; Event 22 is listed with the events answered by an FSM Error. A
//!   header error keeps its §6.1 NOTIFICATION.
//! - §6.4: a malformed NOTIFICATION is never answered.
//! - RFC 6608 §4: FSM Error subcodes 1 to 3, data the message type.

use std::net::Ipv4Addr;

use super::*;
use crate::message::{MsgHeaderError, UpdateMsgError};

fn fsm_in(state: State) -> Fsm {
    let mut fsm = Fsm::new(FsmConfig {
        local_as: 65001,
        public_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: vec![],
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        send_hold_time: SendHoldTime::default(),
    });
    let inputs = [
        FsmInput::ManualStart,
        FsmInput::TcpConnected,
        FsmInput::MessageReceived(BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: 65002,
            hold_time: 90,
            bgp_id: Ipv4Addr::new(10, 0, 0, 2),
            capabilities: vec![],
        })),
        FsmInput::MessageReceived(BgpMessage::Keepalive),
    ];
    let count = match state {
        State::Idle => 0,
        State::Connect | State::Active => 1,
        State::OpenSent => 2,
        State::OpenConfirm => 3,
        State::Established => 4,
    };
    for input in inputs.into_iter().take(count) {
        fsm.process(input);
    }
    if state == State::Active {
        fsm.process(FsmInput::TcpFailed);
    }
    assert_eq!(fsm.state(), state);
    fsm
}

/// A failure of each §6 class, from the bytes that cause it.
fn failure(message_type: u8, body: &[u8]) -> DecodeFailure {
    let mut bytes = vec![0xFF; 16];
    bytes.extend(u16::try_from(19 + body.len()).unwrap().to_be_bytes());
    bytes.push(message_type);
    bytes.extend(body);
    let error = BgpMessage::decode(&bytes).expect_err("it decoded");
    DecodeFailure::classify(&bytes, error)
}

fn header_failure() -> DecodeFailure {
    // Type 9 does not exist.
    failure(9, &[])
}

fn open_failure() -> DecodeFailure {
    // Version 3.
    failure(1, &[3, 0xFD, 0xEA, 0, 90, 10, 0, 0, 2, 0])
}

fn update_failure() -> DecodeFailure {
    // Withdrawn Routes Length past the message.
    failure(2, &[0, 9, 0, 0])
}

fn notification_failure() -> DecodeFailure {
    failure(3, &[6])
}

fn notification(error: NotificationError, data: &[u8]) -> NotificationMessage {
    NotificationMessage {
        error,
        data: data.to_vec(),
    }
}

fn header_reply() -> NotificationMessage {
    notification(
        NotificationError::MessageHeader(MsgHeaderError::BadMessageType),
        &[9],
    )
}

fn open_reply() -> NotificationMessage {
    notification(
        NotificationError::OpenMessage(OpenMsgError::UnsupportedVersionNumber),
        &[0, 4],
    )
}

fn sent(outputs: &[FsmOutput]) -> Vec<NotificationMessage> {
    outputs
        .iter()
        .filter_map(|o| match o {
            FsmOutput::SendMessage(BgpMessage::Notification(n)) => Some(n.clone()),
            FsmOutput::SendMessage(other) => panic!("sent {other:?}"),
            _ => None,
        })
        .collect()
}

/// Every state with a connection ends in Idle, closes it, and restarts after
/// the `IdleHoldTimer`; only leaving Established reports a termination.
fn check(state: State, failure: DecodeFailure, reply: Option<NotificationMessage>) {
    let mut fsm = fsm_in(state);
    let label = format!("{state:?} {:?}", failure.class());
    let out = fsm.process(FsmInput::DecodeFailed(failure));

    assert_eq!(fsm.state(), State::Idle, "{label}");
    assert_eq!(sent(&out), reply.into_iter().collect::<Vec<_>>(), "{label}");
    assert!(out.contains(&FsmOutput::CloseTcpConnection), "{label}");
    assert!(out.contains(&FsmOutput::StartIdleHoldTimer), "{label}");
    assert_eq!(
        out.contains(&FsmOutput::SessionTerminated),
        state == State::Established,
        "{label}"
    );
}

#[test]
fn connect_and_active_send_nothing() {
    for state in [State::Connect, State::Active] {
        for f in [
            header_failure(),
            open_failure(),
            update_failure(),
            notification_failure(),
        ] {
            check(state, f, None);
        }
    }
}

#[test]
fn open_sent_replies() {
    check(State::OpenSent, header_failure(), Some(header_reply()));
    check(State::OpenSent, open_failure(), Some(open_reply()));
    check(
        State::OpenSent,
        update_failure(),
        Some(notification(NotificationError::FsmErrorOpenSent, &[2])),
    );
    check(State::OpenSent, notification_failure(), None);
}

#[test]
fn open_confirm_replies() {
    check(State::OpenConfirm, header_failure(), Some(header_reply()));
    check(State::OpenConfirm, open_failure(), Some(open_reply()));
    check(
        State::OpenConfirm,
        update_failure(),
        Some(notification(NotificationError::FsmErrorOpenConfirm, &[2])),
    );
    check(State::OpenConfirm, notification_failure(), None);
}

#[test]
fn established_replies() {
    check(State::Established, header_failure(), Some(header_reply()));
    check(
        State::Established,
        open_failure(),
        Some(notification(NotificationError::FsmErrorEstablished, &[1])),
    );
    check(
        State::Established,
        update_failure(),
        Some(notification(
            NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList),
            &[],
        )),
    );
    check(State::Established, notification_failure(), None);
}

/// §8.2.2 Idle: such events do "not cause change in the state of the local
/// system".
#[test]
fn idle_ignores_it() {
    let mut fsm = fsm_in(State::Idle);
    assert!(
        fsm.process(FsmInput::DecodeFailed(header_failure()))
            .is_empty()
    );
    assert_eq!(fsm.state(), State::Idle);
}
