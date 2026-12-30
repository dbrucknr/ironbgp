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

use ironbgp_session::message::{
    AsnWidth, BgpMessage, Capability, MAX_LEN, MpReachNlri, PathAttribute, Prefix, UpdateMessage,
};
use ironbgp_types::{AfiSafi, AsPath, Asn, Community, NextHop, Origin, PeerType};

use super::DaemonState;
use super::last_feasible_tests::{
    AS_A, AS_C, PEER_A, PEER_B, PEER_C, RESOLVABLE_V4, RESOLVABLE_V6, Receivers, drain,
    established, expire_mrai, n4, n6, sent_to,
};
use super::mutants::{self, Mutant};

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

/// RFC 4271 §9.2.1.1 separates "two UPDATE messages sent". B was sent none for
/// a route that did not fit, so `advertisement_interval` does not hold back
/// the version that does. Returns the families in which it was held.
fn held_after_a_route_too_large() -> Vec<Family> {
    let mut held = vec![];
    for family in FAMILIES {
        let (mut state, mut rx) = fixture();
        state.set_advertisement_interval(IpAddr::V4(PEER_B), 30);
        learn(&mut state, announce(family, TOO_LARGE));
        let first = told(&mut state, &mut rx, PEER_B, family, MAX_LEN);
        assert!(!first.contains(&Said::Announced), "{family:?}: {first:?}");

        learn(&mut state, announce(family, 1));
        if told(&mut state, &mut rx, PEER_B, family, MAX_LEN) != [Said::Announced] {
            held.push(family);
        }
    }
    held
}

#[test]
fn a_route_that_fits_is_not_held_behind_one_that_did_not() {
    assert_eq!(held_after_a_route_too_large(), []);
}

/// The stamp trusted alone, as before #673 (when it was also taken at the
/// decision, which the mutant puts back): the route too large leaves a stamp
/// that holds the one that fits.
#[test]
fn control_a_trusted_stamp_holds_the_route_that_fits() {
    let _trusted = mutants::activate(Mutant::MraiTrustsStamp);
    assert_eq!(held_after_a_route_too_large(), FAMILIES);
}

/// The version that fits arrives before the one that does not is packed,
/// inside an interval, so it is held: the peer is thought to be about to get
/// the first. Once the first turns out too large, the hold is due, and the
/// event loop is woken for it. Returns what went wrong.
///
/// With stamps taken at the send (#180) no path leaves an unsent route with
/// a stamp inside its interval: a hold always keeps a route already sent. The
/// stamp is set here directly, to keep the safeguard (`end_hold`) tested.
async fn hold_behind_a_route_too_large() -> Vec<String> {
    let mut wrong = vec![];
    for family in FAMILIES {
        let (mut state, mut rx) = fixture();
        state.set_advertisement_interval(IpAddr::V4(PEER_B), 30);
        learn(&mut state, announce(family, TOO_LARGE));
        let now = crate::daemon::MraiInstant::now();
        match family {
            Family::V4 => state.mrai.set_last_sent(IpAddr::V4(PEER_B), n4(), now),
            Family::V6 => state.mrai_v6.set_last_sent(IpAddr::V4(PEER_B), n6(), now),
        }
        learn(&mut state, announce(family, 1));
        // The premise: it is held. (Making the hold woke the loop once.)
        assert!(state.has_mrai_pending(), "{family:?}");
        let wake = std::sync::Arc::clone(&state.mrai_wake);
        wake.notified().await;

        // Packs the first, which does not fit.
        let first = told(&mut state, &mut rx, PEER_B, family, MAX_LEN);
        assert!(!first.contains(&Said::Announced), "{family:?}: {first:?}");
        if tokio::time::timeout(std::time::Duration::from_millis(1), wake.notified())
            .await
            .is_err()
        {
            wrong.push(format!("{family:?}: the event loop was not woken"));
        }
        // What the event loop then does.
        state.flush_mrai_pending();
        let then = told(&mut state, &mut rx, PEER_B, family, MAX_LEN);
        if then != [Said::Announced] {
            wrong.push(format!("{family:?}: {then:?}"));
        }
    }
    wrong
}

#[tokio::test(start_paused = true)]
async fn a_hold_ends_when_the_route_before_it_does_not_fit() {
    let wrong = hold_behind_a_route_too_large().await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test(start_paused = true)]
async fn control_a_hold_that_outlives_the_route_before_it_is_caught() {
    let _mutant = mutants::activate(Mutant::MraiHoldOutlivesWithheld);
    assert_eq!(hold_behind_a_route_too_large().await.len(), 4);
}
