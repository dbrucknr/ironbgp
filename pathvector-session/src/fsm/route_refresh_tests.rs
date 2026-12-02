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

/// RFC 7313 §3.2 redefines RFC 2918's Reserved octet: only "0 - Normal route
/// refresh request" is a request; 1 (`BoRR`) and 2 (`EoRR`) demarcate the
/// *sender's* own re-advertisement. RFC 7313 §4: those procedures "are
/// applicable only if a BGP speaker has received the 'Enhanced Route Refresh
/// Capability' from a peer", and we do not advertise it, so neither triggers a
/// re-advertisement nor resets the session.
#[test]
fn rfc7313_3_2_borr_and_eorr_are_not_requests_without_enhanced_route_refresh() {
    for subtype in [
        RouteRefreshSubtype::BeginRefresh,
        RouteRefreshSubtype::EndRefresh,
    ] {
        // The peer advertising the capability does not change that: we never
        // told it we support the subtypes.
        let mut peer = UNICAST.to_vec();
        peer.push(Capability::Unknown {
            code: 70,
            value: vec![],
        });
        let mut fsm = established(UNICAST.to_vec(), peer);
        assert_eq!(
            refresh(&mut fsm, AfiSafi::IPV4_UNICAST, subtype),
            vec![],
            "{subtype:?}"
        );
    }
}

/// RFC 7313 §5: "When the BGP speaker receives a ROUTE-REFRESH message with a
/// 'Message Subtype' field other than 0, 1, or 2, it MUST ignore the received
/// ROUTE-REFRESH message."
#[test]
fn rfc7313_5_unknown_subtype_is_ignored() {
    for value in [3, 127, 255] {
        let mut fsm = established(UNICAST.to_vec(), UNICAST.to_vec());
        assert_eq!(
            refresh(
                &mut fsm,
                AfiSafi::IPV4_UNICAST,
                RouteRefreshSubtype::Unknown(value)
            ),
            vec![],
            "subtype {value}"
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
