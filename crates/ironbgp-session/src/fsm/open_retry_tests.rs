//! RFC 5492 §3: one OPEN without the Capabilities parameter after a peer
//! refuses it, and when not.
//!
//! The expectations come from the RFC text quoted at each test, fetched from
//! <https://www.rfc-editor.org/rfc/rfc5492.txt> and its neighbours. §3, as a
//! whole: "if, in response to an OPEN message that carries the Capabilities
//! Optional Parameter, the speaker receives a NOTIFICATION message with the
//! Error Subcode set to Unsupported Optional Parameter [...] the speaker SHOULD
//! attempt to re-establish a BGP connection with the peer without sending to
//! the peer the Capabilities Optional Parameter."

use std::net::Ipv4Addr;

use super::*;
use crate::message::RouteRefreshMessage;

fn graceful_restart(restart_time: u16, families: &[AfiSafi]) -> Capability {
    Capability::GracefulRestart {
        restart_flags: 0x04,
        restart_time,
        families: families
            .iter()
            .map(|&afi_safi| crate::message::GracefulRestartFamily {
                afi_safi,
                forwarding_preserved: false,
            })
            .collect(),
    }
}

/// What a daemon with default settings advertises: Graceful Restart with no
/// family, so nothing is retained.
fn offered() -> Vec<Capability> {
    vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        Capability::RouteRefresh,
        Capability::FourByteAsn(65001),
        Capability::ExtendedMessage,
        graceful_restart(0, &[]),
    ]
}

fn config() -> FsmConfig {
    FsmConfig {
        local_as: 65001,
        public_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: offered(),
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        send_hold_time: SendHoldTime::default(),
    }
}

fn notification(code: u8, subcode: u8) -> FsmInput {
    FsmInput::MessageReceived(BgpMessage::Notification(NotificationMessage {
        error: NotificationError::from_codes(code, subcode),
        data: vec![],
    }))
}

/// RFC 4271 §4.5: OPEN Message Error (2), Unsupported Optional Parameter (4).
fn refusal() -> FsmInput {
    notification(2, 4)
}

fn peer_open(capabilities: Vec<Capability>) -> FsmInput {
    FsmInput::MessageReceived(BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities,
    }))
}

/// Leaves Idle if it has to, connects, and returns the capabilities of the
/// OPEN sent.
fn next_open(fsm: &mut Fsm) -> Vec<Capability> {
    if fsm.state() == State::Idle {
        fsm.process(FsmInput::IdleHoldTimerExpired);
    }
    fsm.process(FsmInput::TcpConnected)
        .into_iter()
        .find_map(|output| match output {
            FsmOutput::SendMessage(BgpMessage::Open(open)) => Some(open.capabilities),
            _ => None,
        })
        .expect("an OPEN")
}

/// From `OpenSent` to Established.
fn establish(fsm: &mut Fsm, peer: Vec<Capability>) -> SessionInfo {
    fsm.process(peer_open(peer));
    fsm.process(FsmInput::MessageReceived(BgpMessage::Keepalive))
        .into_iter()
        .find_map(|output| match output {
            FsmOutput::SessionEstablished(info) => Some(info),
            _ => None,
        })
        .expect("Established")
}

/// The capabilities of the OPEN that follows a refusal of the first.
fn open_after_refusal(config: FsmConfig) -> Vec<Capability> {
    let mut fsm = Fsm::new(config);
    assert!(!next_open(&mut fsm).is_empty(), "precondition");
    fsm.process(refusal());
    next_open(&mut fsm)
}

/// §3, whichever of the two states "in response to an OPEN" arrives in: a peer
/// may send its own OPEN before it has read ours.
#[test]
fn rfc5492_3_the_open_after_a_refusal_has_no_capabilities() {
    for peer_opened_first in [false, true] {
        let mut fsm = Fsm::new(config());
        assert_eq!(next_open(&mut fsm), offered());
        if peer_opened_first {
            fsm.process(peer_open(vec![]));
            assert_eq!(fsm.state(), State::OpenConfirm);
        }
        let out = fsm.process(refusal());
        assert_eq!(fsm.state(), State::Idle);
        assert!(
            out.contains(&FsmOutput::StartIdleHoldTimer),
            "it waits the damped IdleHoldTime like any failure: {out:?}"
        );
        assert_eq!(
            next_open(&mut fsm),
            [],
            "peer opened first: {peer_opened_first}"
        );
    }
}

/// Only that subcode "determines that its peer doesn't support capabilities
/// advertisement". Unsupported Capability (2, 7) comes from a peer that does.
#[test]
fn rfc5492_3_no_other_notification_drops_the_capabilities() {
    for (code, subcode) in [
        (2, 0),
        (2, 1),
        (2, 2),
        (2, 6),
        (2, 7),
        (2, 11),
        (1, 4),
        (6, 4),
    ] {
        let mut fsm = Fsm::new(config());
        next_open(&mut fsm);
        fsm.process(notification(code, subcode));
        assert_eq!(next_open(&mut fsm), offered(), "({code}, {subcode})");
    }
}

/// "in response to an OPEN message": not once the session is Established.
#[test]
fn rfc5492_3_the_subcode_in_established_is_not_a_response_to_an_open() {
    let mut fsm = Fsm::new(config());
    next_open(&mut fsm);
    establish(&mut fsm, vec![]);
    // So that only the state can be what keeps them.
    fsm.capabilities_accepted = false;
    fsm.process(refusal());
    assert_eq!(next_open(&mut fsm), offered());
}

/// One refusal, one OPEN without: a peer that refuses that one too is offered
/// the capabilities again, not left without them for good.
#[test]
fn each_refusal_drops_them_from_one_open_only() {
    let mut fsm = Fsm::new(config());
    for round in 0..3 {
        assert_eq!(next_open(&mut fsm), offered(), "round {round}");
        fsm.process(refusal());
        assert_eq!(next_open(&mut fsm), [], "round {round}");
        fsm.process(refusal());
        assert_eq!(fsm.state(), State::Idle);
    }
}

/// The retry is for an OPEN, so a dial that fails before one is sent does not
/// use it up; a connection lost after it was sent does.
#[test]
fn a_failed_dial_keeps_the_retry_and_a_lost_connection_ends_it() {
    let mut fsm = Fsm::new(config());
    next_open(&mut fsm);
    fsm.process(refusal());
    fsm.process(FsmInput::IdleHoldTimerExpired);
    fsm.process(FsmInput::TcpFailed);
    fsm.process(FsmInput::ConnectRetryTimerExpired);
    assert_eq!(next_open(&mut fsm), []);
    fsm.process(FsmInput::TcpFailed);
    assert_eq!(fsm.state(), State::Active);
    assert_eq!(next_open(&mut fsm), offered());
}

/// §3: "If either peer has not advertised it, the capability cannot be used."
/// Ours was not advertised on this session, so whatever the peer lists, none
/// is reported to the consumer, retains routes, or is honoured from it.
#[test]
fn rfc5492_3_a_session_without_our_capabilities_uses_none_of_the_peers() {
    let mut fsm = Fsm::new(config());
    next_open(&mut fsm);
    fsm.process(refusal());
    assert_eq!(next_open(&mut fsm), []);
    let info = establish(
        &mut fsm,
        vec![
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            Capability::RouteRefresh,
            Capability::FourByteAsn(65002),
            graceful_restart(120, &[AfiSafi::IPV4_UNICAST]),
        ],
    );
    assert_eq!(info.peer_capabilities, []);
    assert!(info.without_capabilities);
    assert_eq!(info.peer_as, 65002);
    assert_eq!(fsm.local_capabilities(), []);
    assert!(!fsm.peer_has_graceful_restart(), "RFC 4724 §5 override");
    // RFC 2918 §4: the peer may send ROUTE-REFRESH "only if it has received the
    // Route Refresh Capability from its peer". It has not.
    let out = fsm.process(FsmInput::MessageReceived(BgpMessage::RouteRefresh(
        RouteRefreshMessage::new(AfiSafi::IPV4_UNICAST),
    )));
    assert!(
        matches!(
            out.iter().find_map(|o| match o {
                FsmOutput::SendMessage(BgpMessage::Notification(n)) => Some(&n.error),
                _ => None,
            }),
            Some(NotificationError::FsmErrorEstablished)
        ),
        "{out:?}"
    );
    assert_eq!(next_open(&mut fsm), offered(), "the next session has them");
    let info = establish(&mut fsm, vec![]);
    assert!(!info.without_capabilities, "and says so");
}

/// The answer to our OPEN on a collision candidate is the same peer's answer to
/// the same OPEN, so it counts as one to the session's own (§3).
#[test]
fn rfc5492_3_a_refusal_on_a_candidate_counts() {
    let FsmInput::MessageReceived(BgpMessage::Notification(refusal)) = refusal() else {
        unreachable!()
    };
    let mut fsm = Fsm::new(config());
    next_open(&mut fsm);
    let sent = fsm.current_open().unwrap();
    fsm.note_candidate_refusal(&sent, &refusal);
    fsm.process(FsmInput::TcpFailed);
    assert_eq!(next_open(&mut fsm), []);

    // The candidate's OPEN had none to refuse.
    let sent = fsm.current_open().unwrap();
    fsm.note_candidate_refusal(&sent, &refusal);
    fsm.process(FsmInput::TcpFailed);
    assert_eq!(next_open(&mut fsm), offered(), "sent without");

    // The session's own connection was then accepted, with the capabilities.
    let sent = fsm.current_open().unwrap();
    fsm.note_candidate_refusal(&sent, &refusal);
    establish(&mut fsm, vec![]);
    assert_eq!(fsm.next_open, open_retry::NextOpen::Advertise);
    fsm.note_candidate_refusal(&sent, &refusal);
    assert_eq!(
        fsm.next_open,
        open_retry::NextOpen::Advertise,
        "refused after the session was established"
    );
}

/// Four-octet AS numbers. RFC 6793 §4.2.1: peering with an OLD speaker "is
/// possible only if the NEW BGP speaker has a two-octet AS number". 65535 is
/// the last of those.
#[test]
fn rfc6793_4_2_1_an_as_number_that_needs_four_octets_keeps_the_capabilities() {
    for (public_as, peer_as, dropped) in [
        (65535, 65002, true),
        (65536, 65002, false),
        (65001, 65535, true),
        (65001, 65536, false),
    ] {
        let sent = open_after_refusal(FsmConfig {
            local_as: public_as,
            public_as,
            peer_as: Some(peer_as),
            ..config()
        });
        assert_eq!(sent.is_empty(), dropped, "{public_as} to {peer_as}");
    }
}

/// - RFC 9234 §4.1: "If the BGP Role is locally configured, the eBGP speaker
///   MUST advertise the BGP Role Capability in the BGP OPEN message."
/// - RFC 4724 §4.2: a peer holding stale routes "MUST immediately remove" them
///   if the capability "is not received in the re-established session at all".
///   With no family or no Restart Time it holds none.
/// - RFC 4760 §8: without a Multiprotocol capability there is only IPv4
///   unicast; a session for another family would carry nothing.
#[test]
fn what_was_configured_is_not_given_up_for_a_session() {
    let with = |extra: Capability| {
        let mut capabilities = offered();
        capabilities.retain(|c| c.code() != extra.code());
        capabilities.push(extra);
        capabilities
    };
    let both = [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST];
    let cases = [
        ("a Role", with(Capability::Role(Role::Customer)), false),
        (
            "Graceful Restart",
            with(graceful_restart(120, &both)),
            false,
        ),
        ("Restart Time 0", with(graceful_restart(0, &both)), true),
        ("no families", with(graceful_restart(120, &[])), true),
        (
            "IPv6 unicast alone",
            with(Capability::MultiProtocol(AfiSafi::IPV6_UNICAST)),
            false,
        ),
        ("no Multiprotocol", vec![Capability::RouteRefresh], true),
    ];
    for (case, capabilities, dropped) in cases {
        let sent = open_after_refusal(FsmConfig {
            capabilities: capabilities.clone(),
            ..config()
        });
        let want = if dropped { vec![] } else { capabilities };
        assert_eq!(sent, want, "{case}");
    }
}

/// §3 lets a speaker require a capability of its peer; one that supports none
/// cannot have it.
#[test]
fn a_required_capability_keeps_the_capabilities() {
    let sent = open_after_refusal(FsmConfig {
        required_capabilities: vec![RequiredCapability::MultiProtocol(AfiSafi::IPV6_UNICAST)],
        ..config()
    });
    assert_eq!(sent, offered());
}

/// RFC 4724 erratum 6217: a forged refusal could "downgrade the session so it
/// will be devoided of capabilities". A peer whose session our capabilities
/// established does support them, until the operator starts the session anew.
#[test]
fn a_peer_that_accepted_the_capabilities_is_not_downgraded() {
    let mut fsm = Fsm::new(config());
    next_open(&mut fsm);
    establish(&mut fsm, vec![Capability::RouteRefresh]);
    fsm.process(FsmInput::TcpFailed);
    assert_eq!(next_open(&mut fsm), offered());
    fsm.process(refusal());
    assert_eq!(next_open(&mut fsm), offered(), "after a refusal");

    fsm.process(FsmInput::ManualStop);
    fsm.process(FsmInput::ManualStart);
    assert_eq!(next_open(&mut fsm), offered(), "a new start offers them");
    fsm.process(refusal());
    assert_eq!(next_open(&mut fsm), [], "and forgets the old peer");
}

/// A session established without them is no evidence that the peer takes them:
/// it gets the retry each time it reconnects.
#[test]
fn a_session_without_capabilities_can_be_had_again() {
    let mut fsm = Fsm::new(config());
    for round in 0..3 {
        assert_eq!(next_open(&mut fsm), offered(), "round {round}");
        fsm.process(refusal());
        assert_eq!(next_open(&mut fsm), [], "round {round}");
        establish(&mut fsm, vec![]);
        fsm.process(FsmInput::TcpFailed);
    }
}

/// A `ManualStart` starts with the configured OPEN, whatever was refused.
#[test]
fn a_manual_start_forgets_the_refusal() {
    let mut fsm = Fsm::new(config());
    next_open(&mut fsm);
    fsm.process(refusal());
    fsm.process(FsmInput::ManualStop);
    fsm.process(FsmInput::ManualStart);
    assert_eq!(next_open(&mut fsm), offered());
}

/// The transport repeats the current OPEN on a collision candidate. Adopting
/// it after the session's own connection failed must stand by what was sent,
/// here an OPEN without capabilities where the next would have them.
#[test]
fn an_adopted_connection_keeps_the_open_it_was_sent() {
    let mut fsm = Fsm::new(config());
    next_open(&mut fsm);
    fsm.process(refusal());
    next_open(&mut fsm);
    let sent = fsm.current_open().expect("OpenSent");
    assert_eq!(sent.capabilities, []);
    fsm.process(FsmInput::TcpFailed);
    fsm.next_open_was_sent(&sent);
    assert_eq!(next_open(&mut fsm), []);
    assert_eq!(fsm.current_open(), Some(sent));
}

/// RFC 5492 §3: "If either peer has not advertised it, the capability cannot
/// be used." What we advertised is what the OPEN on that connection said. The
/// set for later OPENs replaces the first once a session has been Established,
/// and a connection from before that has had the first.
///
/// Both ways back to such a connection: a new `TcpConnected` for it, and
/// taking it up in `OpenSent`.
#[test]
fn a_connection_keeps_the_capabilities_it_was_sent_after_they_change() {
    let mut fsm = Fsm::new(config());
    assert_eq!(next_open(&mut fsm), offered());
    let first = fsm.current_open().expect("OpenSent");
    let later = vec![Capability::FourByteAsn(65001)];
    fsm.set_reconnect_capabilities(later.clone());
    fsm.process(peer_open(vec![Capability::FourByteAsn(65002)]));
    fsm.process(FsmInput::MessageReceived(BgpMessage::Keepalive));
    assert_eq!(fsm.state(), State::Established);
    fsm.process(FsmInput::TcpFailed);

    fsm.next_open_was_sent(&first);
    assert_eq!(next_open(&mut fsm), offered(), "adopted");
    fsm.process(FsmInput::HoldTimerExpired);

    assert_eq!(next_open(&mut fsm), later, "a new connection");
    fsm.current_open_was(&first);
    assert_eq!(fsm.local_capabilities(), offered(), "taken up in OpenSent");
    assert_eq!(fsm.current_open(), Some(first));
}
