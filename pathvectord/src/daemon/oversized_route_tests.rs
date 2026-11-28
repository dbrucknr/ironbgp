//! A route too large for one UPDATE toward a particular peer (issue #222).
//!
//! RFC 4271 §9.2: "If a single route doesn't fit into the message, the BGP
//! speaker MUST not advertise the route to its peers and MAY choose to log an
//! error locally."
//!
//! RFC 8654 §4: when propagating onward to a neighbor that has not advertised
//! the Extended Message Capability, "If the message is still too big, then it
//! must not be sent to the neighbor ([RFC4271], Section 9.2).  Additionally,
//! if the NLRI was previously advertised to that peer, it must be withdrawn
//! from service ([RFC4271], Section 9.1.3)." And: "A BGP speaker MAY send BGP
//! Extended Messages to a peer only if the BGP Extended Message Capability was
//! received from that peer."
//!
//! A learns the route from `PEER_A`; `PEER_B` accepts 4096 octets and `PEER_C`
//! advertised Extended Message.

use std::net::{IpAddr, Ipv4Addr};

use pathvector_session::message::{
    AsnWidth, BgpMessage, Capability, MAX_LEN, MpReachNlri, PathAttribute, Prefix, UpdateMessage,
};
use pathvector_types::{AfiSafi, AsPath, Asn, Community, NextHop, Origin, PeerType};

use super::DaemonState;
use super::last_feasible_tests::{
    AS_A, AS_C, PEER_A, PEER_B, PEER_C, RESOLVABLE_V4, RESOLVABLE_V6, Receivers, drain,
    established, expire_mrai, n4, n6, sent_to,
};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Family {
    V4,
    V6,
}

const FAMILIES: [Family; 2] = [Family::V4, Family::V6];

/// Fixture with `PEER_C` re-established as an Extended Message peer.
fn fixture() -> (DaemonState, Receivers) {
    let (mut state, mut rx) = established();
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        Capability::ExtendedMessage,
    ];
    let c = IpAddr::V4(PEER_C);
    state.on_established(c, PEER_C, PeerType::External, AS_C, 90, &caps, None);
    drain(&mut state, &mut rx);
    (state, rx)
}

/// The route from A, carrying `communities` communities (4 octets each).
fn announce(family: Family, communities: u32) -> UpdateMessage {
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(AS_A)])),
    ];
    if communities > 0 {
        attributes.push(PathAttribute::Communities(
            (0..communities)
                .map(|c| Community::new(0xFDE8_0000 + c))
                .collect(),
        ));
    }
    let mut announced = vec![];
    match family {
        Family::V4 => {
            attributes.push(PathAttribute::NextHop(RESOLVABLE_V4));
            announced.push(n4());
        }
        Family::V6 => attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            next_hop: NextHop::V6(RESOLVABLE_V6),
            prefixes: vec![Prefix::V6(n6())],
        })),
    }
    UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced,
    }
}

/// 1,100 communities are 4,400 octets: too large for 4096, not for 65535.
const TOO_LARGE: u32 = 1100;

fn learn(state: &mut DaemonState, update: UpdateMessage) {
    assert!(state.on_route_update(IpAddr::V4(PEER_A), update).is_none());
}

#[derive(Debug, PartialEq)]
enum Said {
    Announced,
    Withdrew,
}

/// What `msgs` told a peer about the family's prefix, in order.
fn said(family: Family, msgs: &[UpdateMessage]) -> Vec<Said> {
    let v6 = Prefix::V6(n6());
    let mut out = Vec::new();
    for msg in msgs {
        match family {
            Family::V4 => {
                if msg.withdrawn.contains(&n4()) {
                    out.push(Said::Withdrew);
                }
                if msg.announced.contains(&n4()) {
                    out.push(Said::Announced);
                }
            }
            Family::V6 => {
                for attr in &msg.attributes {
                    match attr {
                        PathAttribute::MpUnreachNlri(u) if u.prefixes.contains(&v6) => {
                            out.push(Said::Withdrew);
                        }
                        PathAttribute::MpReachNlri(r) if r.prefixes.contains(&v6) => {
                            out.push(Said::Announced);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    out
}

/// Every message queued for `peer`, checked against `limit` at the AS number
/// width its session negotiated (two octets in this fixture).
fn told(
    state: &mut DaemonState,
    rx: &mut Receivers,
    peer: Ipv4Addr,
    family: Family,
    limit: usize,
) -> Vec<Said> {
    let msgs = sent_to(state, rx, peer);
    for msg in &msgs {
        let len = BgpMessage::Update(msg.clone())
            .encode_with(AsnWidth::Two)
            .len();
        assert!(len <= limit, "{family:?}: {len} octets to {peer}");
    }
    said(family, &msgs)
}

fn advertised(state: &DaemonState, peer: Ipv4Addr, family: Family) -> bool {
    let peer = IpAddr::V4(peer);
    match family {
        Family::V4 => state.adj_ribs_out[&peer].get(&n4()).is_some(),
        Family::V6 => state.adj_ribs_out_v6[&peer].get(&n6()).is_some(),
    }
}

const EXTENDED: usize = 65535;

#[test]
fn a_route_that_grows_too_large_is_withdrawn_from_the_peer_that_cannot_take_it() {
    for family in FAMILIES {
        let (mut state, mut rx) = fixture();
        learn(&mut state, announce(family, 0));
        assert_eq!(
            told(&mut state, &mut rx, PEER_B, family, MAX_LEN),
            [Said::Announced]
        );
        drain(&mut state, &mut rx);
        assert!(advertised(&state, PEER_B, family), "{family:?}");

        learn(&mut state, announce(family, TOO_LARGE));
        expire_mrai(&mut state);
        assert_eq!(
            told(&mut state, &mut rx, PEER_B, family, MAX_LEN),
            [Said::Withdrew],
            "{family:?}"
        );
        assert!(
            !advertised(&state, PEER_B, family),
            "{family:?}: Adj-RIB-Out lists a route that was not sent"
        );
        assert_eq!(
            state.rib.prefixes_advertised[&IpAddr::V4(PEER_B)],
            0,
            "{family:?}"
        );
    }
}

#[test]
fn a_route_too_large_from_the_start_is_not_listed_as_advertised() {
    for family in FAMILIES {
        let (mut state, mut rx) = fixture();
        learn(&mut state, announce(family, TOO_LARGE));
        let b = told(&mut state, &mut rx, PEER_B, family, MAX_LEN);
        assert!(!b.contains(&Said::Announced), "{family:?}: {b:?}");
        assert!(!advertised(&state, PEER_B, family), "{family:?}");
    }
}

#[test]
fn an_extended_message_peer_receives_the_route() {
    for family in FAMILIES {
        let (mut state, mut rx) = fixture();
        learn(&mut state, announce(family, TOO_LARGE));
        assert_eq!(
            told(&mut state, &mut rx, PEER_C, family, EXTENDED),
            [Said::Announced],
            "{family:?}"
        );
        assert!(advertised(&state, PEER_C, family), "{family:?}");
    }
}

/// Once a smaller version replaces it, the route is advertised again.
#[test]
fn a_route_that_shrinks_again_is_advertised_again() {
    for family in FAMILIES {
        let (mut state, mut rx) = fixture();
        learn(&mut state, announce(family, TOO_LARGE));
        drain(&mut state, &mut rx);

        learn(&mut state, announce(family, 1));
        expire_mrai(&mut state);
        assert_eq!(
            told(&mut state, &mut rx, PEER_B, family, MAX_LEN),
            [Said::Announced],
            "{family:?}"
        );
        assert!(advertised(&state, PEER_B, family), "{family:?}");
    }
}
