//! A NOTIFICATION received in each state that can read one: RFC 4271 §8.2.2
//! Events 24 (`NotifMsgVerErr`) and 25 (`NotifMsg`), issue #391.
//!
//! RFC 4271 §8.1.5 defines Event 24 as "a NOTIFICATION message with
//! \"version error\"" and Event 25 as one whose "error code is anything but
//! \"version error\"". The expected reply in each cell comes from §8.2.2:
//!
//! | state       | Event 24                     | Event 25                                     |
//! |-------------|------------------------------|----------------------------------------------|
//! | OpenSent    | drop TCP, Idle, no NOTIFICATION | "any other event (Events 9, 11-13, 20, 25-28)": "sends the NOTIFICATION with the Error Code Finite State Machine Error", drop TCP, Idle |
//! | OpenConfirm | drop TCP, Idle, no NOTIFICATION | "a NOTIFICATION message (Event 25)": drop TCP, Idle, no NOTIFICATION |
//! | Established | "a NOTIFICATION message (Event 24 or Event 25)": drop TCP, Idle, no NOTIFICATION | same |
//!
//! RFC 6608 §4 makes the OpenSent FSM Error subcode 1 ("Receive Unexpected
//! Message in OpenSent State"), Data "a 1-octet, unsigned integer that
//! indicates the type of the unexpected message": 3 for a NOTIFICATION
//! (RFC 4271 §4.1). RFC 4271 §6.4 does not remove the OpenSent reply: it
//! says only that an error detected *in* a received NOTIFICATION cannot be
//! reported back with one. RFC 7606 and RFC 8538 do not touch these clauses.

#![allow(clippy::doc_markdown)] // RFC prose and event names, not identifiers

use std::net::Ipv4Addr;

use super::*;

fn config() -> FsmConfig {
    FsmConfig {
        local_as: 64496,
        local_bgp_id: Ipv4Addr::new(192, 0, 2, 1),
        hold_time: 90,
        capabilities: vec![Capability::FourByteAsn(64496)],
        required_capabilities: vec![],
        peer_as: Some(64497),
        confederation_member: false,
        public_as: 64496,
        send_hold_time: crate::fsm::SendHoldTime::default(),
    }
}

fn peer_open() -> BgpMessage {
    BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 64497,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(192, 0, 2, 2),
        capabilities: vec![Capability::FourByteAsn(64497)],
    })
}

/// A fresh FSM driven through the public event API into `target`.
fn fsm_in(target: State) -> Fsm {
    let mut fsm = Fsm::new(config());
    fsm.process(FsmInput::ManualStart);
    fsm.process(FsmInput::TcpConnected);
    if matches!(target, State::OpenConfirm | State::Established) {
        fsm.process(FsmInput::MessageReceived(peer_open()));
    }
    if target == State::Established {
        fsm.process(FsmInput::MessageReceived(BgpMessage::Keepalive));
    }
    assert_eq!(fsm.state(), target, "helper failed to reach {target:?}");
    fsm
}

fn received(error: NotificationError, data: Vec<u8>) -> FsmInput {
    FsmInput::MessageReceived(BgpMessage::Notification(NotificationMessage {
        error,
        data,
    }))
}

/// Event 24: OPEN Message Error / Unsupported Version Number (RFC 4271 §6.2;
/// Data "a 2-octet unsigned integer, which indicates the largest, locally-
/// supported version number less than the version the remote BGP peer
/// bid").
fn version_error() -> FsmInput {
    received(
        NotificationError::OpenMessage(OpenMsgError::UnsupportedVersionNumber),
        vec![0, 3],
    )
}

/// Event 25: every error code that is not a version error, including other
/// OPEN Message Error subcodes and an FSM Error of our own kind.
fn non_version_errors() -> Vec<(&'static str, FsmInput)> {
    vec![
        (
            "Cease/Administrative Shutdown",
            received(
                NotificationError::Cease(CeaseError::AdministrativeShutdown),
                vec![],
            ),
        ),
        (
            "Cease/Hard Reset",
            received(NotificationError::Cease(CeaseError::HardReset), vec![]),
        ),
        (
            "OPEN/Bad Peer AS",
            received(
                NotificationError::OpenMessage(OpenMsgError::BadPeerAs),
                vec![],
            ),
        ),
        (
            "OPEN/Unsupported Capability",
            received(
                NotificationError::OpenMessage(OpenMsgError::UnsupportedCapability),
                vec![],
            ),
        ),
        (
            "Hold Timer Expired",
            received(NotificationError::HoldTimerExpired, vec![]),
        ),
        (
            "FSM Error/OpenSent",
            received(NotificationError::FsmErrorOpenSent, vec![1]),
        ),
        (
            "unknown code",
            received(
                NotificationError::Unknown {
                    code: 200,
                    subcode: 1,
                },
                vec![],
            ),
        ),
    ]
}

fn sent_notifications(out: &[FsmOutput]) -> Vec<&NotificationMessage> {
    out.iter()
        .filter_map(|o| match o {
            FsmOutput::SendMessage(BgpMessage::Notification(n)) => Some(n),
            _ => None,
        })
        .collect()
}

/// RFC 4271 §8.2.2 OpenSent, Event 25 → "sends the NOTIFICATION with the
/// Error Code Finite State Machine Error", "drops the TCP connection",
/// "changes its state to Idle"; RFC 6608 §4 subcode 1, Data 3.
#[test]
fn rfc4271_8_2_2_open_sent_answers_a_notification_with_an_fsm_error() {
    for (label, input) in non_version_errors() {
        let mut fsm = fsm_in(State::OpenSent);
        let out = fsm.process(input);
        assert_eq!(fsm.state(), State::Idle, "{label}");
        assert_eq!(
            out,
            vec![
                FsmOutput::SendMessage(BgpMessage::Notification(NotificationMessage {
                    error: NotificationError::FsmErrorOpenSent,
                    data: vec![3],
                })),
                FsmOutput::StopHoldTimer,
                FsmOutput::CloseTcpConnection,
                FsmOutput::StartIdleHoldTimer,
            ],
            "{label}"
        );
    }
}

/// RFC 4271 §8.2.2 OpenSent, Event 24: "sets the ConnectRetryTimer to zero,
/// releases all BGP resources, drops the TCP connection, and changes its
/// state to Idle" — the list has no NOTIFICATION.
#[test]
fn rfc4271_8_2_2_open_sent_sends_nothing_for_a_version_error() {
    let mut fsm = fsm_in(State::OpenSent);
    let out = fsm.process(version_error());
    assert_eq!(fsm.state(), State::Idle);
    assert!(sent_notifications(&out).is_empty(), "{out:?}");
    assert!(out.contains(&FsmOutput::CloseTcpConnection), "{out:?}");
}

/// RFC 4271 §8.2.2 OpenConfirm, Events 24 and 25, and Established, "a
/// NOTIFICATION message (Event 24 or Event 25)": drop the connection and go
/// Idle, sending nothing.
#[test]
fn rfc4271_8_2_2_open_confirm_and_established_send_nothing_for_any_notification() {
    for state in [State::OpenConfirm, State::Established] {
        let mut inputs = non_version_errors();
        inputs.push(("version error", version_error()));
        for (label, input) in inputs {
            let mut fsm = fsm_in(state);
            let out = fsm.process(input);
            assert_eq!(fsm.state(), State::Idle, "{state:?} / {label}");
            assert!(
                sent_notifications(&out).is_empty(),
                "{state:?} / {label}: {out:?}"
            );
            assert!(
                out.contains(&FsmOutput::CloseTcpConnection),
                "{state:?} / {label}: {out:?}"
            );
        }
    }
}
