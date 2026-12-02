//! A ROUTE-REFRESH received in Established: which ones are requests.
//!
//! Each expectation is taken from the RFC text quoted on the test. What the
//! peer then receives is tested in `pathvectord` (`route_refresh_tests.rs`).

use std::net::Ipv4Addr;

use super::*;
use crate::message::{RouteRefreshMessage, RouteRefreshSubtype};
use pathvector_types::AfiSafi;

const UNICAST: [Capability; 3] = [
    Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
    Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    Capability::RouteRefresh,
];

fn established(local: Vec<Capability>, peer: Vec<Capability>) -> Fsm {
    let mut fsm = Fsm::new(FsmConfig {
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: local,
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        send_hold_time: SendHoldTime::default(),
    });
    fsm.process(FsmInput::ManualStart);
    fsm.process(FsmInput::TcpConnected);
    fsm.process(FsmInput::MessageReceived(BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: peer,
    })));
    fsm.process(FsmInput::MessageReceived(BgpMessage::Keepalive));
    assert_eq!(fsm.state(), State::Established);
    fsm
}

fn refresh(fsm: &mut Fsm, afi_safi: AfiSafi, subtype: RouteRefreshSubtype) -> Vec<FsmOutput> {
    let out = fsm.process(FsmInput::MessageReceived(BgpMessage::RouteRefresh(
        RouteRefreshMessage { afi_safi, subtype },
    )));
    assert_eq!(fsm.state(), State::Established, "the session stays up");
    out
}

/// RFC 2918 §4: "Otherwise, the BGP speaker shall re-advertise to that peer
/// the Adj-RIB-Out of the <AFI, SAFI> carried in the message". Nothing else is
/// done: no timer is touched and nothing is sent by the FSM itself.
#[test]
fn rfc2918_4_request_for_an_advertised_family_asks_for_its_adj_rib_out() {
    for family in [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST] {
        let mut fsm = established(UNICAST.to_vec(), UNICAST.to_vec());
        assert_eq!(
            refresh(&mut fsm, family, RouteRefreshSubtype::Refresh),
            vec![FsmOutput::RouteRefreshRequested(family)],
            "{family}"
        );
    }
}

/// RFC 2918 §4: "If a BGP speaker receives from its peer a ROUTE-REFRESH
/// message with the <AFI, SAFI> that the speaker didn't advertise to the peer
/// at the session establishment time via capability advertisement, the
/// speaker shall ignore such a message." Ignored, so neither a request nor an
/// error.
#[test]
fn rfc2918_4_request_for_a_family_we_did_not_advertise_is_ignored() {
    for family in [
        AfiSafi::EVPN,
        AfiSafi::new(pathvector_types::Afi::IPV4, pathvector_types::Safi::new(2)),
    ] {
        let mut fsm = established(UNICAST.to_vec(), UNICAST.to_vec());
        assert_eq!(
            refresh(&mut fsm, family, RouteRefreshSubtype::Refresh),
            vec![],
            "{family}"
        );
    }
}

/// The same clause when only one family was advertised: IPv6 unicast is then
/// "not advertised", even though the peer advertised it.
#[test]
fn rfc2918_4_the_family_must_be_in_our_open_not_only_the_peers() {
    let local = vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::RouteRefresh,
    ];
    let mut fsm = established(local, UNICAST.to_vec());
    assert_eq!(
        refresh(
            &mut fsm,
            AfiSafi::IPV6_UNICAST,
            RouteRefreshSubtype::Refresh
        ),
        vec![]
    );
    assert_eq!(
        refresh(
            &mut fsm,
            AfiSafi::IPV4_UNICAST,
            RouteRefreshSubtype::Refresh
        ),
        vec![FsmOutput::RouteRefreshRequested(AfiSafi::IPV4_UNICAST)]
    );
}

/// An OPEN without any Multiprotocol capability carries IPv4 unicast only
/// (RFC 4271, the base protocol, before RFC 4760 §8's capability).
#[test]
fn without_multiprotocol_capabilities_only_ipv4_unicast_was_advertised() {
    let mut fsm = established(
        vec![Capability::RouteRefresh],
        vec![Capability::RouteRefresh],
    );
    assert_eq!(
        refresh(
            &mut fsm,
            AfiSafi::IPV4_UNICAST,
            RouteRefreshSubtype::Refresh
        ),
        vec![FsmOutput::RouteRefreshRequested(AfiSafi::IPV4_UNICAST)]
    );
    assert_eq!(
        refresh(
            &mut fsm,
            AfiSafi::IPV6_UNICAST,
            RouteRefreshSubtype::Refresh
        ),
        vec![]
    );
}

/// RFC 2918 §4: "A BGP speaker may send a ROUTE-REFRESH message to its peer
/// only if it has received the Route Refresh Capability from its peer." The
/// permission depends on what *we* advertised; a peer that did not advertise
/// the capability itself may still ask, and must not be reset for it.
#[test]
fn rfc2918_4_a_peer_that_did_not_advertise_the_capability_may_still_request() {
    let peer = vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    let mut fsm = established(UNICAST.to_vec(), peer);
    assert_eq!(
        refresh(
            &mut fsm,
            AfiSafi::IPV4_UNICAST,
            RouteRefreshSubtype::Refresh
        ),
        vec![FsmOutput::RouteRefreshRequested(AfiSafi::IPV4_UNICAST)]
    );
}

/// Every value a Reserved octet can carry other than 0, as the decoder
/// classifies them.
const NONZERO_RESERVED: [RouteRefreshSubtype; 5] = [
    RouteRefreshSubtype::BeginRefresh,
    RouteRefreshSubtype::EndRefresh,
    RouteRefreshSubtype::Unknown(3),
    RouteRefreshSubtype::Unknown(127),
    RouteRefreshSubtype::Unknown(255),
];

/// RFC 2918 §3: "Res. - Reserved (8 bit) field. Should be set to 0 by the
/// sender and ignored by the receiver." With ordinary Route Refresh in both
/// OPENs and no Enhanced Route Refresh capability (code 70) anywhere, a
/// request whose Reserved octet is nonzero is still a request: RFC 7313's
/// subtype rules (§4, §5) apply "only if a BGP speaker has received the
/// 'Enhanced Route Refresh Capability' from a peer", which has not happened.
#[test]
fn rfc2918_3_a_nonzero_reserved_octet_is_ignored() {
    for reserved in NONZERO_RESERVED {
        for family in [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST] {
            let mut fsm = established(UNICAST.to_vec(), UNICAST.to_vec());
            assert_eq!(
                refresh(&mut fsm, family, reserved),
                vec![FsmOutput::RouteRefreshRequested(family)],
                "{family}, Reserved {reserved:?}"
            );
        }
    }
}

/// RFC 2918 §4's family check still applies when the Reserved octet is
/// nonzero: ignoring the octet does not make a request for a family we "didn't
/// advertise" one we must answer.
#[test]
fn rfc2918_3_4_a_nonzero_reserved_octet_does_not_bypass_the_family_check() {
    for reserved in NONZERO_RESERVED {
        let mut fsm = established(UNICAST.to_vec(), UNICAST.to_vec());
        assert_eq!(
            refresh(&mut fsm, AfiSafi::EVPN, reserved),
            vec![],
            "Reserved {reserved:?}"
        );
    }
}

/// A peer advertising Enhanced Route Refresh (code 70) does not switch on RFC
/// 7313's subtype semantics here. RFC 5492 §3: "If a BGP speaker receives
/// from its peer a capability that it does not itself support or recognize, it
/// MUST ignore that capability." This crate does not implement Enhanced Route
/// Refresh, so the octet is RFC 2918 §3's Reserved field on every session.
#[test]
fn rfc5492_3_unsupported_enhanced_route_refresh_capability_is_ignored() {
    let mut peer = UNICAST.to_vec();
    peer.push(Capability::Unknown {
        code: 70,
        value: vec![],
    });
    for reserved in NONZERO_RESERVED {
        let mut fsm = established(UNICAST.to_vec(), peer.clone());
        assert_eq!(
            refresh(&mut fsm, AfiSafi::IPV4_UNICAST, reserved),
            vec![FsmOutput::RouteRefreshRequested(AfiSafi::IPV4_UNICAST)],
            "Reserved {reserved:?}"
        );
    }
}

/// RFC 2918 §4 again, from the other side: without our capability the peer
/// may not send ROUTE-REFRESH at all. RFC 4271 §8.2.2 Established: any other
/// event "sends a NOTIFICATION with the Error Code Finite State Machine Error";
/// RFC 6608 §4 gives subcode 3 and the message type as data.
#[test]
fn rfc2918_4_without_our_capability_a_refresh_is_an_fsm_error() {
    let local = vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    let mut fsm = established(local, UNICAST.to_vec());
    let out = fsm.process(FsmInput::MessageReceived(BgpMessage::RouteRefresh(
        RouteRefreshMessage::new(AfiSafi::IPV4_UNICAST),
    )));
    assert_eq!(fsm.state(), State::Idle);
    assert!(
        out.contains(&FsmOutput::SendMessage(BgpMessage::Notification(
            NotificationMessage {
                error: NotificationError::FsmErrorEstablished,
                data: vec![5],
            }
        )))
    );
    assert!(
        !out.iter()
            .any(|o| matches!(o, FsmOutput::RouteRefreshRequested(_)))
    );
}
