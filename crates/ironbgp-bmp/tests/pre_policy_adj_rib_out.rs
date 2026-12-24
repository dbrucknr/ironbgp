//! RFC 8671 §5.2, the pre-policy Adj-RIB-Out (issue #333): "All mandatory
//! attributes, such as next hop, MUST be either zero or have an empty length
//! if they are unknown at the pre-policy phase completion. The BMP receiver
//! will treat zero or empty mandatory attributes as self-originated."
//!
//! It is the only view with that rule. In the others an empty `ORIGIN`,
//! `NEXT_HOP` or multiprotocol next hop is malformed: RFC 7606 §7.1 and §7.3
//! treat-as-withdraw, §7.11 session reset.

mod common;

use std::net::{Ipv4Addr, Ipv6Addr};

use common::*;
use ironbgp_bmp::message::PeerType;
use ironbgp_bmp::monitor::{Anomaly, Event, PeerKey, RibKind, RouterMonitor};
use ironbgp_bmp::{RibView, UpdateError};
use ironbgp_rib::RouteRef;
use ironbgp_types::{NextHop, Origin, PeerType as BgpPeerType};

const V4: [u8; 4] = [203, 0, 113, 0];
const V6: [u8; 4] = [0x20, 0x01, 0x0d, 0xb8];

fn peer() -> Peer {
    Peer::v4([198, 51, 100, 1], 64501)
}

/// The peer of `view`, and the flags of its Route Monitoring messages (RFC
/// 7854 §4.2, RFC 8671 §4; a Loc-RIB peer is type 3, address zero, RFC 9069).
fn stream(rib: RibKind) -> (Peer, PeerKey) {
    let global = |flags| {
        let p = peer().flags(flags);
        let key = PeerKey::Peer {
            peer_type: PeerType::Global,
            distinguisher: 0,
            address: p.address,
        };
        (p, key)
    };
    match rib {
        RibKind::AdjRibInPre => global(0),
        RibKind::AdjRibInPost => global(FLAG_L),
        RibKind::AdjRibOutPre => global(FLAG_O),
        RibKind::AdjRibOutPost => global(FLAG_O | FLAG_L),
        RibKind::LocRib => {
            let mut p = Peer::v4([0; 4], 65000);
            p.peer_type = 3;
            p.bgp_id = Ipv4Addr::new(192, 0, 2, 254);
            let key = PeerKey::LocRib {
                distinguisher: 0,
                bgp_id: p.bgp_id,
            };
            (p, key)
        }
    }
}

const OTHER_VIEWS: [RibKind; 4] = [
    RibKind::AdjRibInPre,
    RibKind::AdjRibInPost,
    RibKind::AdjRibOutPost,
    RibKind::LocRib,
];

/// Sends `updates` to one view of a peer that is up.
fn send(rib: RibKind, updates: &[Vec<u8>]) -> (RibView, Vec<Event>) {
    let (peer, key) = stream(rib);
    let mut m = RouterMonitor::new();
    let mut events = Vec::new();
    m.handle_frame(&initiation("Example OS", "rtr1"), &mut events);
    m.handle_frame(&simple_peer_up(&peer), &mut events);
    events.clear();
    for u in updates {
        m.handle_frame(&route_monitoring(&peer, u), &mut events);
    }
    (m.peer(&key).unwrap().view(rib).unwrap().clone(), events)
}

fn errors(events: &[Event]) -> Vec<&UpdateError> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Anomaly(Anomaly::Update { error, .. }) => Some(error),
            _ => None,
        })
        .collect()
}

fn known_next_hop() -> Vec<u8> {
    next_hop([192, 0, 2, 9])
}

fn known_nh6() -> Ipv6Addr {
    "2001:db8:ffff::9".parse().unwrap()
}

/// An UPDATE announcing 203.0.113.0/24 with these attributes.
fn v4_update(attrs: &[Vec<u8>]) -> Vec<u8> {
    update(&[], &attrs.concat(), &prefix(&V4, 24))
}

/// The same route with every attribute known.
fn known_v4() -> Vec<u8> {
    v4_update(&[origin_igp(), as_path4(&[64999]), known_next_hop()])
}

/// `MP_REACH_NLRI` for `2001:db8::/32` with a next hop of length 0.
fn mp_reach_empty_next_hop() -> Vec<u8> {
    let mut v = vec![0, 2, 1, 0, 0];
    v.extend(prefix(&V6, 32));
    attr(0x80, 14, &v)
}

fn v6_update(attrs: &[Vec<u8>]) -> Vec<u8> {
    update(&[], &attrs.concat(), &[])
}

fn known_v6() -> Vec<u8> {
    v6_update(&[
        origin_igp(),
        as_path4(&[64999]),
        mp_reach_v6(known_nh6(), &prefix(&V6, 32)),
    ])
}

fn v4_route(view: &RibView) -> Option<RouteRef<'_, Ipv4Addr>> {
    view.v4.get(&"203.0.113.0/24".parse().unwrap())
}

fn v6_route(view: &RibView) -> Option<RouteRef<'_, Ipv6Addr>> {
    view.v6.get(&"2001:db8::/32".parse().unwrap())
}

/// UPDATEs for the IPv4 route in which one mandatory attribute is empty.
fn empty_v4() -> Vec<(&'static str, Vec<u8>)> {
    let path = || as_path4(&[64999]);
    vec![
        (
            "NEXT_HOP",
            v4_update(&[origin_igp(), path(), attr(0x40, 3, &[])]),
        ),
        (
            "ORIGIN",
            v4_update(&[attr(0x40, 1, &[]), path(), known_next_hop()]),
        ),
        (
            // The same length, in two octets (RFC 4271 §4.3).
            "NEXT_HOP with an extended length",
            v4_update(&[origin_igp(), path(), vec![0x50, 3, 0, 0]]),
        ),
        (
            "all three",
            v4_update(&[attr(0x40, 1, &[]), attr(0x40, 2, &[]), attr(0x40, 3, &[])]),
        ),
    ]
}

#[test]
fn a_route_with_an_empty_mandatory_attribute_is_kept_as_self_originated() {
    for (what, pdu) in empty_v4() {
        // Over a known route, so that a withdrawal would show too.
        let (view, events) = send(RibKind::AdjRibOutPre, &[known_v4(), pdu]);
        assert!(errors(&events).is_empty(), "{what}: {events:?}");
        assert_eq!(view.out_of_sync(), None, "{what}");
        let route = v4_route(&view).unwrap_or_else(|| panic!("{what}: withdrawn"));
        assert_eq!(route.peer_type(), BgpPeerType::Local, "{what}");
        let next_hop = (what == "ORIGIN").then_some(NextHop::V4(Ipv4Addr::new(192, 0, 2, 9)));
        assert_eq!(route.next_hop(), next_hop, "{what}: only what was sent");
        if what == "ORIGIN" || what == "all three" {
            // RFC 4271 §5.1.1 has no "unknown"; INCOMPLETE claims the least.
            assert_eq!(route.origin(), Origin::Incomplete, "{what}");
        } else {
            assert_eq!(route.origin(), Origin::Igp, "{what}");
        }
    }
}

#[test]
fn an_ipv6_route_with_an_empty_next_hop_is_kept_as_self_originated() {
    // RFC 4760 §3: an IPv6 route's next hop is in MP_REACH_NLRI, with a
    // length of its own.
    let pdu = v6_update(&[origin_igp(), as_path4(&[64999]), mp_reach_empty_next_hop()]);
    let (view, events) = send(RibKind::AdjRibOutPre, &[known_v6(), pdu]);
    assert!(errors(&events).is_empty(), "{events:?}");
    assert_eq!(view.out_of_sync(), None);
    let route = v6_route(&view).expect("kept");
    assert_eq!(route.peer_type(), BgpPeerType::Local);
    assert_eq!(route.next_hop(), None);
    assert_eq!(route.as_path().to_string(), "64999");
}

#[test]
fn a_zero_next_hop_or_an_empty_as_path_is_self_originated() {
    // Valid to a BGP decoder, so only the mark is this view's.
    let v4 = [
        (
            "zero NEXT_HOP",
            v4_update(&[origin_igp(), as_path4(&[64999]), next_hop([0; 4])]),
        ),
        (
            "empty AS_PATH",
            v4_update(&[origin_igp(), attr(0x40, 2, &[]), known_next_hop()]),
        ),
    ];
    let zero_v6 = v6_update(&[
        origin_igp(),
        as_path4(&[64999]),
        mp_reach_v6(Ipv6Addr::UNSPECIFIED, &prefix(&V6, 32)),
    ]);
    for (what, pdu) in &v4 {
        let (view, events) = send(RibKind::AdjRibOutPre, std::slice::from_ref(pdu));
        assert!(errors(&events).is_empty(), "{what}: {events:?}");
        assert_eq!(
            v4_route(&view).unwrap().peer_type(),
            BgpPeerType::Local,
            "{what}"
        );
    }
    let (view, _) = send(RibKind::AdjRibOutPre, std::slice::from_ref(&zero_v6));
    assert_eq!(v6_route(&view).unwrap().peer_type(), BgpPeerType::Local);

    for rib in OTHER_VIEWS {
        for (what, pdu) in &v4 {
            let (view, events) = send(rib, std::slice::from_ref(pdu));
            assert!(errors(&events).is_empty(), "{rib:?} {what}: {events:?}");
            let route = v4_route(&view).unwrap();
            assert_ne!(route.peer_type(), BgpPeerType::Local, "{rib:?} {what}");
        }
        let (view, _) = send(rib, std::slice::from_ref(&zero_v6));
        assert_ne!(v6_route(&view).unwrap().peer_type(), BgpPeerType::Local);
    }
}

#[test]
fn a_route_whose_attributes_are_known_is_not_self_originated() {
    // ORIGIN is zero here, which is a known value: IGP (RFC 4271 §5.1.1).
    let (view, _) = send(RibKind::AdjRibOutPre, &[known_v4(), known_v6()]);
    assert_eq!(v4_route(&view).unwrap().peer_type(), BgpPeerType::External);
    assert_eq!(v6_route(&view).unwrap().peer_type(), BgpPeerType::External);
}

#[test]
fn an_empty_mandatory_attribute_in_any_other_view_is_an_error() {
    for rib in OTHER_VIEWS {
        for (what, pdu) in empty_v4() {
            let (view, events) = send(rib, &[known_v4(), pdu]);
            assert!(
                matches!(errors(&events)[..], [UpdateError::TreatedAsWithdraw { .. }]),
                "{rib:?} {what}: {events:?}"
            );
            assert!(v4_route(&view).is_none(), "{rib:?} {what}: withdrawn");
        }
        let pdu = v6_update(&[origin_igp(), as_path4(&[64999]), mp_reach_empty_next_hop()]);
        let (view, events) = send(rib, &[pdu]);
        assert!(
            matches!(errors(&events)[..], [UpdateError::SessionResetError { .. }]),
            "{rib:?}: {events:?}"
        );
        assert!(view.out_of_sync().is_some(), "{rib:?}");
    }
}

#[test]
fn other_errors_in_the_pre_policy_view_keep_their_rfc_7606_handling() {
    let path = || as_path4(&[64999]);
    for (what, attrs) in [
        // §5.2 is about attributes that are there and empty.
        ("no NEXT_HOP at all", vec![origin_igp(), path()]),
        (
            "a NEXT_HOP of 3 octets",
            vec![origin_igp(), path(), attr(0x40, 3, &[0; 3])],
        ),
        (
            "an empty NEXT_HOP flagged optional (RFC 7606 §3(c))",
            vec![origin_igp(), path(), attr(0xC0, 3, &[])],
        ),
        (
            "an empty NEXT_HOP beside a wrong ORIGIN",
            vec![attr(0x40, 1, &[9]), path(), attr(0x40, 3, &[])],
        ),
    ] {
        let (view, events) = send(RibKind::AdjRibOutPre, &[known_v4(), v4_update(&attrs)]);
        assert!(
            matches!(errors(&events)[..], [UpdateError::TreatedAsWithdraw { .. }]),
            "{what}: {events:?}"
        );
        assert!(v4_route(&view).is_none(), "{what}: withdrawn");
    }
}

#[test]
fn only_the_first_of_a_repeated_attribute_says_whether_it_is_empty() {
    // RFC 7606 §3(g): "all the occurrences of the attribute other than the
    // first one SHALL be discarded".
    let known = NextHop::V4(Ipv4Addr::new(192, 0, 2, 9));
    let empty = || attr(0x40, 3, &[]);
    for (first, second, kept, peer_type) in [
        (empty(), known_next_hop(), None, BgpPeerType::Local),
        (
            known_next_hop(),
            empty(),
            Some(known),
            BgpPeerType::External,
        ),
    ] {
        let pdu = v4_update(&[origin_igp(), as_path4(&[64999]), first, second]);
        let (view, _) = send(RibKind::AdjRibOutPre, &[pdu]);
        let route = v4_route(&view).expect("kept");
        assert_eq!((route.next_hop(), route.peer_type()), (kept, peer_type));
    }
    let empty = || attr(0x40, 1, &[]);
    for (first, second, kept, peer_type) in [
        (
            empty(),
            origin_igp(),
            Origin::Incomplete,
            BgpPeerType::Local,
        ),
        (origin_igp(), empty(), Origin::Igp, BgpPeerType::External),
    ] {
        let pdu = v4_update(&[first, as_path4(&[64999]), known_next_hop(), second]);
        let (view, _) = send(RibKind::AdjRibOutPre, &[pdu]);
        let route = v4_route(&view).expect("kept");
        assert_eq!((route.origin(), route.peer_type()), (kept, peer_type));
    }
}

#[test]
fn each_route_is_judged_by_its_own_next_hop() {
    // RFC 4760 §3: the NEXT_HOP attribute says nothing about the prefixes in
    // MP_REACH_NLRI.
    let pdu = update(
        &[],
        &[
            origin_igp(),
            as_path4(&[64999]),
            attr(0x40, 3, &[]),
            mp_reach_v6(known_nh6(), &prefix(&V6, 32)),
        ]
        .concat(),
        &prefix(&V4, 24),
    );
    let (view, events) = send(RibKind::AdjRibOutPre, &[pdu]);
    assert!(errors(&events).is_empty(), "{events:?}");
    assert_eq!(v4_route(&view).unwrap().peer_type(), BgpPeerType::Local);
    let v6 = v6_route(&view).unwrap();
    assert_eq!(v6.peer_type(), BgpPeerType::External);
    assert_eq!(v6.next_hop(), Some(NextHop::V6(known_nh6())));
}

/// An UPDATE cut short anywhere, its own lengths left as they were, is refused
/// as in every view: nothing is guessed, and nothing panics. (Under 19 octets
/// it has no BGP header, and the BMP message itself does not decode.)
#[test]
fn a_truncated_update_with_empty_attributes_is_refused() {
    let whole = v4_update(&[attr(0x40, 1, &[]), as_path4(&[64999]), attr(0x40, 3, &[])]);
    // Up to the last attribute; past it only the NLRI is cut.
    for len in 19..whole.len() - 4 {
        let mut cut = whole[..len].to_vec();
        cut[16..18].copy_from_slice(&u16::try_from(len).unwrap().to_be_bytes());
        let (view, events) = send(RibKind::AdjRibOutPre, &[known_v4(), cut]);
        assert_eq!(errors(&events).len(), 1, "{len} octets: {events:?}");
        let stale = view.out_of_sync().is_some() || v4_route(&view).is_none();
        assert!(stale, "{len} octets: the error must not pass unnoticed");
    }
}

/// An UPDATE of the largest size a BGP message can have (65 535 octets, RFC
/// 8654) has no room for a next hop in place of the empty one. It cannot be
/// read, and the view says so.
#[test]
fn an_update_too_large_to_complete_marks_the_view_out_of_sync() {
    let fixed = [origin_igp(), as_path4(&[64999])].concat();
    // Header 19, two lengths 4, MP_REACH_NLRI header 4 and fixed part 5.
    let room = 65_535 - 19 - 4 - fixed.len() - 4 - 5;
    let mut nlri: Vec<u8> = (0..=u16::MAX)
        .flat_map(|n| {
            let [a, b] = n.to_be_bytes();
            [48, 0x20, 0x01, 0x0d, 0xb8, a, b]
        })
        .take(room - room % 7)
        .collect();
    nlri.extend(std::iter::repeat_n(0, room % 7)); // ::/0, one octet each
    let mut value = vec![0, 2, 1, 0, 0];
    value.extend(nlri);
    let mut mp = vec![0x90, 14];
    mp.extend(u16::try_from(value.len()).unwrap().to_be_bytes());
    mp.extend(value);
    let pdu = update(&[], &[fixed, mp].concat(), &[]);
    assert_eq!(pdu.len(), 65_535);
    let (view, events) = send(RibKind::AdjRibOutPre, &[pdu]);
    assert_eq!(errors(&events).len(), 1);
    assert!(view.out_of_sync().is_some());
}
