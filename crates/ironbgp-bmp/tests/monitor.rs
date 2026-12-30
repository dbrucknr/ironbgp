//! `RouterMonitor`: Route Monitoring feeds an Adj-RIB-In view per monitored
//! peer (issue #251), with each RFC 7854 session rule checked separately.

mod common;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use common::*;
use ironbgp_bmp::message::PeerType;
use ironbgp_bmp::monitor::{Action, Anomaly, Event, PeerKey, RibKind, RouterMonitor};
use ironbgp_bmp::{RibView, UpdateError};
use ironbgp_types::{AfiSafi, LocalPref, Nlri};

/// Feeds `frames`, returning every event and the last action.
fn feed(monitor: &mut RouterMonitor, frames: &[Vec<u8>]) -> (Vec<Event>, Action) {
    let mut events = Vec::new();
    let mut action = Action::Continue;
    for f in frames {
        action = monitor.handle_frame(f, &mut events);
    }
    (events, action)
}

fn key(peer: &Peer) -> PeerKey {
    PeerKey::Peer {
        peer_type: PeerType::Global,
        distinguisher: peer.distinguisher,
        address: peer.address,
    }
}

fn v4(s: &str) -> Nlri<Ipv4Addr> {
    s.parse().unwrap()
}

fn view<'a>(m: &'a RouterMonitor, peer: &Peer, rib: RibKind) -> Option<&'a RibView> {
    m.peer(&key(peer))?.view(rib)
}

fn anomalies(events: &[Event]) -> Vec<&Anomaly> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Anomaly(a) => Some(a),
            _ => None,
        })
        .collect()
}

/// A session that has sent Initiation and a Peer Up for each of `peers`.
fn up(peers: &[Peer]) -> RouterMonitor {
    let mut m = RouterMonitor::new();
    let mut frames = vec![initiation("Example OS", "rtr1")];
    frames.extend(peers.iter().map(simple_peer_up));
    let (events, _) = feed(&mut m, &frames);
    assert!(anomalies(&events).is_empty(), "{events:?}");
    m
}

#[test]
fn route_monitoring_builds_an_adj_rib_in_per_peer() {
    // Issue #251: "Received routes feed an Adj-RIB-In view per monitored
    // peer." RFC 7854 §3.3: Initiation, a Peer Up per Established peer, then
    // each peer's Adj-RIB-In in Route Monitoring messages, then End-of-RIB.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let b = Peer::v4([198, 51, 100, 2], 64502);
    let mut m = up(&[a, b]);
    let (events, _) = feed(
        &mut m,
        &[
            route_monitoring(
                &a,
                &announce_v4(64501, &[([203, 0, 113, 0], 24), ([10, 1, 0, 0], 16)]),
            ),
            route_monitoring(&b, &announce_v4(64502, &[([203, 0, 113, 0], 24)])),
            route_monitoring(&a, &update(&[], &[], &[])),
        ],
    );
    assert!(anomalies(&events).is_empty(), "{events:?}");

    let rib_a = m.peer(&key(&a)).unwrap().adj_rib_in().unwrap();
    let rib_b = m.peer(&key(&b)).unwrap().adj_rib_in().unwrap();
    assert_eq!(rib_a.v4.len(), 2);
    assert_eq!(rib_b.v4.len(), 1);
    let route = rib_b.v4.get(&v4("203.0.113.0/24")).unwrap();
    assert_eq!(route.as_path().to_string(), "64502");
    assert_eq!(route.peer_bgp_id(), Some(Ipv4Addr::new(198, 51, 100, 2)));

    // RFC 7854 §5: "When the initial dump is completed for a given peer,
    // this MUST be indicated by sending an End-of-RIB marker" (RFC 4724 §2:
    // an empty UPDATE for IPv4 unicast).
    assert!(rib_a.end_of_rib_received(AfiSafi::IPV4_UNICAST));
    assert!(!rib_b.end_of_rib_received(AfiSafi::IPV4_UNICAST));
    assert!(events.contains(&Event::EndOfRib {
        peer: key(&a),
        rib: RibKind::AdjRibInPre,
        afi_safi: AfiSafi::IPV4_UNICAST
    }));
}

#[test]
fn ipv6_routes_and_their_end_of_rib() {
    // RFC 4760 §3/§4: IPv6 unicast rides in MP_REACH_NLRI / MP_UNREACH_NLRI;
    // RFC 4724 §2: its End-of-RIB is an UPDATE holding only an empty
    // MP_UNREACH_NLRI for the family.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let nh: Ipv6Addr = "2001:db8::9".parse().unwrap();
    let attrs = [
        mp_reach_v6(
            nh,
            &prefix(&"2001:db8:1::".parse::<Ipv6Addr>().unwrap().octets(), 48),
        ),
        origin_igp(),
        as_path4(&[64501]),
    ]
    .concat();
    feed(
        &mut m,
        &[
            route_monitoring(&a, &update(&[], &attrs, &[])),
            route_monitoring(&a, &update(&[], &mp_unreach(2, 1, &[]), &[])),
        ],
    );
    let rib = view(&m, &a, RibKind::AdjRibInPre).unwrap();
    assert_eq!(rib.v6.len(), 1);
    assert!(rib.end_of_rib_received(AfiSafi::IPV6_UNICAST));

    let wd = mp_unreach(
        2,
        1,
        &prefix(&"2001:db8:1::".parse::<Ipv6Addr>().unwrap().octets(), 48),
    );
    feed(&mut m, &[route_monitoring(&a, &update(&[], &wd, &[]))]);
    assert!(view(&m, &a, RibKind::AdjRibInPre).unwrap().v6.is_empty());
}

#[test]
fn withdrawals_remove_routes_and_bogus_withdrawals_are_ignored() {
    // RFC 7854 §5: "When a route is withdrawn by a peer, a corresponding
    // withdraw is sent"; §9: "the monitoring station may receive a bogus
    // withdraw it can safely ignore."
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let (events, _) = feed(
        &mut m,
        &[
            route_monitoring(&a, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
            route_monitoring(
                &a,
                &withdraw_v4(&[([203, 0, 113, 0], 24), ([10, 9, 0, 0], 16)]),
            ),
        ],
    );
    assert!(anomalies(&events).is_empty());
    assert!(view(&m, &a, RibKind::AdjRibInPre).unwrap().is_empty());
    let Some(Event::RoutesChanged { update, .. }) = events.last() else {
        panic!("{events:?}")
    };
    assert_eq!((update.withdrawn, update.withdrawn_unknown), (1, 1));
}

#[test]
fn pre_and_post_policy_streams_are_separate_views() {
    // RFC 7854 §5: pre-policy routes have the L flag clear, post-policy set;
    // sending both "is effectively multiplexing two update streams", and a
    // withdraw "MUST have its L flag set to correspond to that of any
    // previous announcement". So a post-policy withdraw leaves the
    // pre-policy route in place.
    let pre = Peer::v4([198, 51, 100, 1], 64501);
    let post = pre.flags(FLAG_L);
    let mut m = up(&[pre]);
    let p = ([203, 0, 113, 0], 24);
    feed(
        &mut m,
        &[
            route_monitoring(&pre, &announce_v4(64501, &[p])),
            route_monitoring(&post, &announce_v4(64501, &[p])),
            route_monitoring(&post, &withdraw_v4(&[p])),
        ],
    );
    assert_eq!(view(&m, &pre, RibKind::AdjRibInPre).unwrap().v4.len(), 1);
    assert!(view(&m, &pre, RibKind::AdjRibInPost).unwrap().is_empty());
}

#[test]
fn adj_rib_out_is_not_mixed_into_adj_rib_in() {
    // RFC 8671 §4: "The O flag indicates Adj-RIB-In if set to 0 and
    // Adj-RIB-Out if set to 1"; §5.1: post-policy Adj-RIB-Out has L = 1.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    feed(
        &mut m,
        &[route_monitoring(
            &a.flags(FLAG_O | FLAG_L),
            &announce_v4(65000, &[([192, 0, 2, 0], 24)]),
        )],
    );
    assert!(view(&m, &a, RibKind::AdjRibInPre).is_none());
    assert_eq!(view(&m, &a, RibKind::AdjRibOutPost).unwrap().v4.len(), 1);
}

#[test]
fn a_flag_decodes_a_two_octet_as_path() {
    // RFC 7854 §4.2: "The A flag, if set to 1, indicates that the message is
    // formatted using the legacy 2-byte AS_PATH format." The same AS_PATH
    // bytes, read as four-octet, would be one ASN (64501 << 16 | 64502).
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let attrs = [
        origin_igp(),
        as_path2(&[64501, 64502]),
        next_hop([192, 0, 2, 9]),
    ]
    .concat();
    let pdu = update(&[], &attrs, &prefix(&[203, 0, 113, 0], 24));
    let (events, _) = feed(&mut m, &[route_monitoring(&a.flags(FLAG_A), &pdu)]);
    assert!(anomalies(&events).is_empty(), "{events:?}");
    let route = view(&m, &a, RibKind::AdjRibInPre)
        .unwrap()
        .v4
        .get(&v4("203.0.113.0/24"))
        .unwrap();
    assert_eq!(route.as_path().to_string(), "64501 64502");
}

#[test]
fn a_two_octet_update_merges_as4_path() {
    // RFC 7854 §4.2 lets a router "propagate the AS_PATH information as
    // received from its peer", so an A-flagged UPDATE may carry AS4_PATH;
    // RFC 6793 §4.2.3 says how a receiver merges it.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let mut as4 = vec![2, 1];
    as4.extend_from_slice(&4_200_000_000u32.to_be_bytes());
    let attrs = [
        origin_igp(),
        as_path2(&[23456]),
        next_hop([192, 0, 2, 9]),
        attr(0xC0, 17, &as4),
    ]
    .concat();
    let pdu = update(&[], &attrs, &prefix(&[203, 0, 113, 0], 24));
    feed(&mut m, &[route_monitoring(&a.flags(FLAG_A), &pdu)]);
    let rib = view(&m, &a, RibKind::AdjRibInPre).unwrap();
    let route = rib.v4.get(&v4("203.0.113.0/24")).unwrap();
    assert_eq!(route.as_path().to_string(), "4200000000");
}

#[test]
fn route_monitoring_before_peer_up_is_ignored() {
    // RFC 7854 §3.3: a Peer Up precedes a peer's routes, and Peer Down
    // withdraws them all, so routes for a peer that is not up are stale.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[]);
    let (events, _) = feed(
        &mut m,
        &[route_monitoring(
            &a,
            &announce_v4(64501, &[([203, 0, 113, 0], 24)]),
        )],
    );
    assert_eq!(anomalies(&events), [&Anomaly::PeerNotUp { peer: key(&a) }]);
    assert!(m.peer(&key(&a)).is_none());
}

#[test]
fn peer_down_withdraws_every_route_of_every_view() {
    // RFC 7854 §4.9: "A Peer Down message implicitly withdraws all routes
    // that were associated with the peer in question."
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let b = Peer::v4([198, 51, 100, 2], 64502);
    let mut m = up(&[a, b]);
    let (events, _) = feed(
        &mut m,
        &[
            route_monitoring(&a, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
            route_monitoring(
                &a.flags(FLAG_L),
                &announce_v4(64501, &[([203, 0, 113, 0], 24)]),
            ),
            route_monitoring(&b, &announce_v4(64502, &[([203, 0, 113, 0], 24)])),
            peer_down(&a, 4, &[]),
        ],
    );
    assert!(m.peer(&key(&a)).is_none());
    assert_eq!(view(&m, &b, RibKind::AdjRibInPre).unwrap().len(), 1);
    assert!(events.iter().any(|e| matches!(
        e,
        Event::PeerDown {
            routes_removed: 2,
            ..
        }
    )));
}

#[test]
fn peer_down_with_a_malformed_notification_still_withdraws() {
    // RFC 7854 §4.9: the implicit withdraw does not depend on the data.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    feed(
        &mut m,
        &[
            route_monitoring(&a, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
            peer_down(&a, 1, &[0xAB; 7]),
        ],
    );
    assert!(m.peer(&key(&a)).is_none());
}

#[test]
fn a_repeated_peer_up_discards_the_earlier_sessions_routes() {
    // RFC 7854 §4.10: Peer Up marks a transition to Established. A second
    // one without a Peer Down means the session restarted unreported, so
    // routes from before it are not current (see `RouterMonitor` docs).
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let (events, _) = feed(
        &mut m,
        &[
            route_monitoring(&a, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
            simple_peer_up(&a),
        ],
    );
    assert!(events.contains(&Event::PeerUp {
        peer: key(&a),
        routes_discarded: 1
    }));
    assert!(m.peer(&key(&a)).unwrap().adj_rib_in().is_none());
}

#[test]
fn a_repeated_loc_rib_peer_up_keeps_its_routes() {
    // RFC 9069 §6.1.1: several emulated peers may share a distinguisher and
    // BGP ID "to convey different address families for the same Loc-RIB",
    // each with a Peer Up, so a second Peer Up is not a restart.
    let mut loc = Peer::v4([0, 0, 0, 0], 65000);
    loc.peer_type = 3;
    loc.bgp_id = Ipv4Addr::new(192, 0, 2, 254);
    let loc_key = PeerKey::LocRib {
        distinguisher: 0,
        bgp_id: loc.bgp_id,
    };
    let mut m = up(&[loc]);
    let (events, _) = feed(
        &mut m,
        &[
            route_monitoring(&loc, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
            simple_peer_up(&loc),
        ],
    );
    assert!(events.contains(&Event::PeerUp {
        peer: loc_key,
        routes_discarded: 0
    }));
    let rib = m.peer(&loc_key).unwrap().view(RibKind::LocRib).unwrap();
    assert_eq!(rib.v4.len(), 1);
}

#[test]
fn add_path_inbound_refuses_adj_rib_in_but_not_adj_rib_out() {
    // RFC 7911 §5: Path Identifiers are sent by a speaker that advertised
    // Send (2/3) to one that advertised Receive (1/3). Here the peer sends
    // and the router receives, so the UPDATEs the router received — its
    // Adj-RIB-In — carry them; its Adj-RIB-Out does not. The codec cannot
    // read Path Identifiers, so Adj-RIB-In Route Monitoring is refused
    // rather than misread.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let sent = open(
        65000,
        Ipv4Addr::new(192, 0, 2, 254),
        &[add_path(&[(1, 1, 1)])],
    );
    let received = open(64501, a.bgp_id, &[add_path(&[(1, 1, 2)])]);
    let mut m = RouterMonitor::new();
    let (events, _) = feed(
        &mut m,
        &[
            initiation("d", "n"),
            peer_up(&a, "192.0.2.254".parse().unwrap(), &sent, &received, &[]),
            route_monitoring(&a, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
            route_monitoring(
                &a.flags(FLAG_O | FLAG_L),
                &announce_v4(65000, &[([192, 0, 2, 0], 24)]),
            ),
        ],
    );
    assert_eq!(
        anomalies(&events),
        [&Anomaly::AddPathUnsupported {
            peer: key(&a),
            rib: RibKind::AdjRibInPre
        }]
    );
    assert!(view(&m, &a, RibKind::AdjRibInPre).is_none());
    assert_eq!(view(&m, &a, RibKind::AdjRibOutPost).unwrap().len(), 1);
}

#[test]
fn add_path_advertised_by_one_side_only_is_not_in_use() {
    // RFC 7911 §5 needs both sides; Send from the peer alone is not enough.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let sent = open(65000, Ipv4Addr::new(192, 0, 2, 254), &[]);
    let received = open(64501, a.bgp_id, &[add_path(&[(1, 1, 3)])]);
    let mut m = RouterMonitor::new();
    feed(
        &mut m,
        &[
            initiation("d", "n"),
            peer_up(&a, "192.0.2.254".parse().unwrap(), &sent, &received, &[]),
            route_monitoring(&a, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
        ],
    );
    assert_eq!(view(&m, &a, RibKind::AdjRibInPre).unwrap().len(), 1);
}

#[test]
fn an_add_path_capability_with_an_invalid_send_receive_is_ignored() {
    // RFC 7911 §4: "If any other value is received, then the capability
    // SHOULD be treated as not understood and ignored."
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let sent = open(
        65000,
        Ipv4Addr::new(192, 0, 2, 254),
        &[add_path(&[(1, 1, 1)])],
    );
    let received = open(64501, a.bgp_id, &[add_path(&[(1, 1, 2), (2, 1, 7)])]);
    let mut m = RouterMonitor::new();
    feed(
        &mut m,
        &[
            initiation("d", "n"),
            peer_up(&a, "192.0.2.254".parse().unwrap(), &sent, &received, &[]),
        ],
    );
    let state = m.peer(&key(&a)).unwrap();
    assert!(!state.add_path().inbound);
}

#[test]
fn missing_mandatory_attribute_is_treat_as_withdraw() {
    // RFC 7606 §3(d): "If any of the well-known mandatory attributes are not
    // present in an UPDATE message, then 'treat-as-withdraw' MUST be used."
    // The earlier route for the prefix is removed, not left in place.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let p = ([203, 0, 113, 0], 24);
    let no_origin = update(
        &[],
        &[as_path4(&[64501]), next_hop([192, 0, 2, 9])].concat(),
        &prefix(&p.0, p.1),
    );
    let (events, _) = feed(
        &mut m,
        &[
            route_monitoring(&a, &announce_v4(64501, &[p])),
            route_monitoring(&a, &no_origin),
        ],
    );
    assert!(view(&m, &a, RibKind::AdjRibInPre).unwrap().is_empty());
    assert!(matches!(
        anomalies(&events)[..],
        [Anomaly::Update {
            error: UpdateError::TreatedAsWithdraw { .. },
            ..
        }]
    ));
}

#[test]
fn local_pref_from_an_ebgp_peer_is_recorded_as_received() {
    // RFC 4271 §5.1.5 tells a BGP *speaker* to ignore LOCAL_PREF from an
    // external peer. The station is not that speaker: the pre-policy
    // Adj-RIB-In is "unprocessed routing information that has been
    // advertised to the local BGP speaker" (RFC 7854 §2), so it shows what
    // the peer sent.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let attrs = [
        origin_igp(),
        as_path4(&[64501]),
        next_hop([192, 0, 2, 9]),
        local_pref(500),
    ]
    .concat();
    feed(
        &mut m,
        &[route_monitoring(
            &a,
            &update(&[], &attrs, &prefix(&[203, 0, 113, 0], 24)),
        )],
    );
    let rib = view(&m, &a, RibKind::AdjRibInPre).unwrap();
    let route = rib.v4.get(&v4("203.0.113.0/24")).unwrap();
    assert_eq!(route.local_pref(), Some(LocalPref::new(500)));
}

#[test]
fn the_per_peer_timestamp_becomes_the_routes_receive_time() {
    // RFC 7854 §4.2: the timestamp is "the time when the encapsulated routes
    // were received"; zero means unavailable.
    let mut a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    a.ts_secs = 1_700_000_000;
    feed(
        &mut m,
        &[
            route_monitoring(&a, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
            route_monitoring(
                &Peer { ts_secs: 0, ..a },
                &announce_v4(64501, &[([10, 0, 0, 0], 8)]),
            ),
        ],
    );
    let rib = view(&m, &a, RibKind::AdjRibInPre).unwrap();
    assert_eq!(
        rib.received_at_v4(&v4("203.0.113.0/24")),
        Some(1_700_000_000)
    );
    // Any spelling of the prefix, as for the route itself.
    assert_eq!(
        rib.received_at_v4(&v4("203.0.113.9/24")),
        Some(1_700_000_000)
    );
    assert!(
        rib.received_at_v4(&v4("10.0.0.0/8"))
            .is_some_and(|t| t != 0)
    );

    // Announced again later: the later time. Withdrawn: none is kept.
    a.ts_secs = 1_700_000_060;
    let withdrawn = update(&prefix(&[10, 0, 0, 0], 8), &[], &[]);
    feed(
        &mut m,
        &[
            route_monitoring(&a, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
            route_monitoring(&a, &withdrawn),
        ],
    );
    let rib = view(&m, &a, RibKind::AdjRibInPre).unwrap();
    assert_eq!(
        rib.received_at_v4(&v4("203.0.113.0/24")),
        Some(1_700_000_060)
    );
    assert_eq!(rib.v4.len(), 1);
    assert_eq!(rib.received_at_v4(&v4("10.0.0.0/8")), None);
}

/// The same for IPv6, whose routes come in `MP_REACH_NLRI`.
#[test]
fn the_per_peer_timestamp_becomes_the_ipv6_routes_receive_time() {
    let mut a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let nlri = prefix(&"2001:db8:1::".parse::<Ipv6Addr>().unwrap().octets(), 48);
    let attrs = [
        mp_reach_v6("2001:db8::9".parse().unwrap(), &nlri),
        origin_igp(),
        as_path4(&[64501]),
    ]
    .concat();
    let peer = a;
    let received = |m: &_, prefix: &str| {
        view(m, &peer, RibKind::AdjRibInPre)
            .unwrap()
            .received_at_v6(&prefix.parse().unwrap())
    };
    for time in [1_700_000_000, 1_700_000_060] {
        a.ts_secs = time;
        feed(&mut m, &[route_monitoring(&a, &update(&[], &attrs, &[]))]);
        assert_eq!(received(&m, "2001:db8:1::/48"), Some(time));
        // Any spelling of the prefix.
        assert_eq!(received(&m, "2001:db8:1::9/48"), Some(time));
    }
    let withdrawn = update(&[], &mp_unreach(2, 1, &nlri), &[]);
    feed(&mut m, &[route_monitoring(&a, &withdrawn)]);
    assert_eq!(received(&m, "2001:db8:1::/48"), None);
}

#[test]
fn termination_closes_the_session_even_when_malformed() {
    // RFC 7854 §4.5: "the monitoring station MUST close the TCP session
    // after receiving a termination message."
    let mut m = up(&[]);
    assert_eq!(feed(&mut m, &[termination(0)]).1, Action::Close);
    let mut m = up(&[]);
    // A TLV claiming 10 bytes with 1 present.
    assert_eq!(
        feed(&mut m, &[bmp(TERMINATION, &[0, 1, 0, 10, 0])]).1,
        Action::Close
    );
}

#[test]
fn unknown_message_and_peer_types_are_ignored() {
    // RFC 7854 §4.1: unrecognized message types MUST be ignored. A peer type
    // this crate does not define has flags it cannot read (RFC 9069 §4.2
    // shows they are per-type), so its messages are ignored too.
    let mut odd = Peer::v4([198, 51, 100, 1], 64501);
    odd.peer_type = 9;
    let mut m = up(&[]);
    let (events, action) = feed(
        &mut m,
        &[
            bmp(42, &[1, 2, 3]),
            route_monitoring(&odd, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
        ],
    );
    assert_eq!(action, Action::Continue);
    assert!(matches!(
        anomalies(&events)[..],
        [
            Anomaly::UnknownMessageType(42),
            Anomaly::UnknownPeerType { peer_type: 9, .. }
        ]
    ));
    assert_eq!(m.peers().count(), 0);
}

#[test]
fn a_session_not_starting_with_initiation_is_flagged_but_processed() {
    // RFC 7854 §4.3: "An initiation message MUST be sent as the first
    // message after the TCP session comes up."
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = RouterMonitor::new();
    let (events, _) = feed(&mut m, &[simple_peer_up(&a)]);
    assert!(matches!(
        anomalies(&events)[..],
        [Anomaly::NotInitiatedFirst { .. }]
    ));
    assert!(m.peer(&key(&a)).is_some());
}

#[test]
fn a_malformed_message_is_skipped_and_the_session_continues() {
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let (events, action) = feed(
        &mut m,
        &[
            bmp(PEER_DOWN, &a.bytes()[..20]),
            route_monitoring(&a, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
        ],
    );
    assert_eq!(action, Action::Continue);
    assert!(matches!(
        anomalies(&events)[..],
        [Anomaly::Malformed { .. }]
    ));
    assert_eq!(view(&m, &a, RibKind::AdjRibInPre).unwrap().len(), 1);
}

#[test]
fn a_later_initiation_replaces_the_earlier() {
    // RFC 7854 §4.3: one "MAY be sent at any point thereafter, if warranted
    // by a change on the monitored router."
    let mut m = up(&[]);
    feed(&mut m, &[initiation("Example OS 2.0", "rtr1-renamed")]);
    assert_eq!(
        m.initiation().unwrap().sys_name().as_deref(),
        Some("rtr1-renamed")
    );
}

#[test]
fn statistics_are_kept_per_peer() {
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let mut body = a.bytes();
    body.extend_from_slice(&1u32.to_be_bytes());
    body.extend(tlv(7, &42u64.to_be_bytes()));
    feed(&mut m, &[bmp(STATISTICS_REPORT, &body)]);
    assert_eq!(m.peer(&key(&a)).unwrap().last_stats().len(), 1);
}

#[test]
fn ipv6_peers_are_keyed_by_their_ipv6_address() {
    let mut a = Peer::v4([0; 4], 64501).flags(FLAG_V);
    a.address = "2001:db8::1".parse().unwrap();
    let mut m = up(&[a]);
    feed(
        &mut m,
        &[route_monitoring(
            &a,
            &announce_v4(64501, &[([203, 0, 113, 0], 24)]),
        )],
    );
    let k = PeerKey::Peer {
        peer_type: PeerType::Global,
        distinguisher: 0,
        address: IpAddr::V6("2001:db8::1".parse().unwrap()),
    };
    assert_eq!(m.peer(&k).unwrap().adj_rib_in().unwrap().len(), 1);
}

#[test]
fn an_update_left_empty_by_decoding_is_not_end_of_rib() {
    // RFC 4724 §2: the IPv4 End-of-RIB is "an UPDATE message with the
    // minimum length" (23 bytes). This one carries an AS4_PATH (A flag clear,
    // so the decoder discards it, RFC 6793 §4.1) and is 32 bytes: decoded, it
    // looks empty, but it is not the marker.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let as4 = attr(0xC0, 17, &[2, 1, 0, 0, 0xFC, 0x01]);
    let pdu = update(&[], &as4, &[]);
    assert_eq!(pdu.len(), 32);
    let (events, _) = feed(&mut m, &[route_monitoring(&a, &pdu)]);
    assert!(
        !events.iter().any(|e| matches!(e, Event::EndOfRib { .. })),
        "{events:?}"
    );
    let marked = view(&m, &a, RibKind::AdjRibInPre)
        .is_some_and(|v| v.end_of_rib_received(AfiSafi::IPV4_UNICAST));
    assert!(!marked);
}

#[test]
fn an_mp_unreach_with_another_attribute_is_not_end_of_rib() {
    // RFC 4724 §2: for other families the marker "contains only the
    // MP_UNREACH_NLRI attribute". An attribute the decoder discards does not
    // make it one.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let attrs = [
        mp_unreach(2, 1, &[]),
        attr(0xC0, 17, &[2, 1, 0, 0, 0xFC, 0x01]),
    ]
    .concat();
    let (events, _) = feed(&mut m, &[route_monitoring(&a, &update(&[], &attrs, &[]))]);
    assert!(
        !events.iter().any(|e| matches!(e, Event::EndOfRib { .. })),
        "{events:?}"
    );
}

#[test]
fn an_extended_length_mp_unreach_end_of_rib_is_recognized() {
    // RFC 4271 §4.3: the Extended Length bit (0x10) gives the attribute a
    // two-octet length; the marker is the same attribute either way.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let mp = [0x90, 15, 0, 3, 0, 2, 1];
    let (events, _) = feed(&mut m, &[route_monitoring(&a, &update(&[], &mp, &[]))]);
    assert!(events.iter().any(|e| matches!(
        e,
        Event::EndOfRib { afi_safi, .. } if *afi_safi == AfiSafi::IPV6_UNICAST
    )));
}

// ── A prefix both withdrawn and announced in one UPDATE ──────────────────────

#[test]
fn a_prefix_withdrawn_and_announced_in_the_classic_fields_is_announced() {
    // RFC 4271 §4.3: "a BGP speaker MUST be able to process UPDATE messages
    // in this form. A BGP speaker SHOULD treat an UPDATE message of this
    // form as though the WITHDRAWN ROUTES do not contain the address
    // prefix." So the withdrawal is not counted either.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let p = ([203, 0, 113, 0], 24);
    let attrs = [
        origin_igp(),
        as_path4(&[64501, 64600]),
        next_hop([192, 0, 2, 9]),
    ]
    .concat();
    let both = update(&prefix(&p.0, p.1), &attrs, &prefix(&p.0, p.1));
    let (events, _) = feed(
        &mut m,
        &[
            route_monitoring(&a, &announce_v4(64501, &[p])),
            route_monitoring(&a, &both),
        ],
    );
    assert!(anomalies(&events).is_empty(), "{events:?}");
    let rib = view(&m, &a, RibKind::AdjRibInPre).unwrap();
    let route = rib.v4.get(&v4("203.0.113.0/24")).expect("announced");
    assert_eq!(
        route.as_path().path_length(),
        2,
        "the new route replaced the old"
    );
    let Some(Event::RoutesChanged { update, .. }) = events.last() else {
        panic!("{events:?}")
    };
    assert_eq!(
        (update.announced, update.withdrawn, update.withdrawn_unknown),
        (1, 0, 0)
    );
}

#[test]
fn a_prefix_in_both_mp_unreach_and_mp_reach_is_announced() {
    // RFC 4760 §3: "The processing of an UPDATE message in this form is
    // undefined"; RFC 7606 §5.1: a receiver "MUST still be prepared to
    // receive these fields in any position or combination". The station
    // applies RFC 4271 §4.3's rule here too, so the result does not depend
    // on the encoding.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let p6 = prefix(&"2001:db8:1::".parse::<Ipv6Addr>().unwrap().octets(), 48);
    let attrs = [
        mp_unreach(2, 1, &p6),
        mp_reach_v6("2001:db8::9".parse().unwrap(), &p6),
        origin_igp(),
        as_path4(&[64501]),
    ]
    .concat();
    let (events, _) = feed(&mut m, &[route_monitoring(&a, &update(&[], &attrs, &[]))]);
    assert!(anomalies(&events).is_empty(), "{events:?}");
    assert_eq!(view(&m, &a, RibKind::AdjRibInPre).unwrap().v6.len(), 1);
}

// ── A view that can no longer be trusted ─────────────────────────────────────

fn out_of_sync_events(events: &[Event]) -> usize {
    events
        .iter()
        .filter(|e| {
            matches!(
                e,
                Event::ViewOutOfSync { .. } | Event::RouterOutOfSync { .. }
            )
        })
        .count()
}

/// A BGP PDU whose Marker is not all ones (RFC 4271 §4.1), which no decoder
/// accepts: the station cannot tell what it announced or withdrew.
fn undecodable_update() -> Vec<u8> {
    let mut pdu = announce_v4(64501, &[([203, 0, 113, 0], 24)]);
    pdu[0] = 0;
    pdu
}

#[test]
fn an_undecodable_update_marks_the_view_out_of_sync_once() {
    // The UPDATE may have withdrawn a route the view still holds; RFC 7854
    // has no way to ask the router again, so the view says it may be stale.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let (events, _) = feed(
        &mut m,
        &[
            route_monitoring(&a, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
            route_monitoring(&a, &undecodable_update()),
            route_monitoring(&a, &undecodable_update()),
        ],
    );
    assert_eq!(out_of_sync_events(&events), 1, "{events:?}");
    assert!(events.iter().any(|e| matches!(
        e,
        Event::ViewOutOfSync {
            rib: RibKind::AdjRibInPre,
            ..
        }
    )));
    let rib = view(&m, &a, RibKind::AdjRibInPre).unwrap();
    assert!(rib.out_of_sync().unwrap().contains("undecodable"));
    assert_eq!(rib.len(), 1, "what it held is kept, but marked");
    // Only that view: the peer's post-policy view is untouched.
    feed(
        &mut m,
        &[route_monitoring(
            &a.flags(FLAG_L),
            &announce_v4(64501, &[([203, 0, 113, 0], 24)]),
        )],
    );
    assert!(
        view(&m, &a, RibKind::AdjRibInPost)
            .unwrap()
            .out_of_sync()
            .is_none()
    );
}

#[test]
fn an_undecodable_first_update_still_marks_the_view() {
    // Nothing was ever applied, but an empty view would otherwise look like
    // a peer with no routes.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    feed(&mut m, &[route_monitoring(&a, &undecodable_update())]);
    let rib = view(&m, &a, RibKind::AdjRibInPre).unwrap();
    assert!(rib.is_empty());
    assert!(rib.out_of_sync().is_some());
}

#[test]
fn a_session_reset_class_error_marks_the_view_out_of_sync() {
    // RFC 7606 §3(g): MP_REACH_NLRI "appears more than once in the UPDATE
    // message, then a NOTIFICATION message MUST be sent" — a session reset,
    // which §3(j) also requires when the NLRI cannot be located. The station
    // has no session to reset and cannot be sure which prefixes the UPDATE
    // carried, so the view is marked; nothing from it is announced.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let nh: Ipv6Addr = "2001:db8::9".parse().unwrap();
    let p6 = prefix(&"2001:db8:1::".parse::<Ipv6Addr>().unwrap().octets(), 48);
    let q6 = prefix(&"2001:db8:2::".parse::<Ipv6Addr>().unwrap().octets(), 48);
    let attrs = [
        mp_reach_v6(nh, &p6),
        mp_reach_v6(nh, &q6),
        origin_igp(),
        as_path4(&[64501]),
    ]
    .concat();
    let (events, _) = feed(&mut m, &[route_monitoring(&a, &update(&[], &attrs, &[]))]);
    assert!(
        matches!(
            anomalies(&events)[..],
            [Anomaly::Update {
                error: UpdateError::SessionResetError { .. },
                ..
            }]
        ),
        "{events:?}"
    );
    assert_eq!(out_of_sync_events(&events), 1);
    let rib = view(&m, &a, RibKind::AdjRibInPre).unwrap();
    assert!(rib.is_empty(), "nothing from the UPDATE is announced");
    assert!(rib.out_of_sync().is_some());
}

#[test]
fn a_broken_mp_reach_beside_classic_nlri_marks_the_view_out_of_sync() {
    // RFC 7606 §7.11: an unexpected next-hop length means the NLRI of
    // MP_REACH_NLRI cannot be reliably located, and §3(j) then rules out
    // treat-as-withdraw. The classic NLRI is readable and is withdrawn, but
    // the prefix the broken attribute carried is unknown.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let p = ([203, 0, 113, 0], 24);
    // AFI 2, SAFI 1, a 4-octet next hop, Reserved, 2001:db8:1::/48.
    let broken = attr(
        0x80,
        14,
        &[
            0, 2, 1, 4, 192, 0, 2, 9, 0, 48, 0x20, 0x01, 0x0d, 0xb8, 0, 1,
        ],
    );
    let attrs = [
        broken,
        origin_igp(),
        as_path4(&[64501]),
        next_hop([192, 0, 2, 9]),
    ]
    .concat();
    let (events, _) = feed(
        &mut m,
        &[
            route_monitoring(&a, &announce_v4(64501, &[p])),
            route_monitoring(&a, &update(&[], &attrs, &prefix(&p.0, p.1))),
        ],
    );
    assert!(
        matches!(
            anomalies(&events)[..],
            [Anomaly::Update {
                error: UpdateError::SessionResetError { .. },
                ..
            }]
        ),
        "{events:?}"
    );
    assert_eq!(out_of_sync_events(&events), 1);
    let rib = view(&m, &a, RibKind::AdjRibInPre).unwrap();
    assert!(rib.is_empty(), "the replaced route is withdrawn");
    assert!(rib.out_of_sync().is_some());
}

#[test]
fn treat_as_withdraw_does_not_mark_the_view() {
    // RFC 7606 §2: under treat-as-withdraw every prefix the UPDATE carried
    // is known and withdrawn, so the view still matches the router's, which
    // did the same.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let p = ([203, 0, 113, 0], 24);
    let no_origin = update(
        &[],
        &[as_path4(&[64501]), next_hop([192, 0, 2, 9])].concat(),
        &prefix(&p.0, p.1),
    );
    let (events, _) = feed(&mut m, &[route_monitoring(&a, &no_origin)]);
    assert_eq!(out_of_sync_events(&events), 0, "{events:?}");
    assert!(
        view(&m, &a, RibKind::AdjRibInPre)
            .unwrap()
            .out_of_sync()
            .is_none()
    );
}

#[test]
fn a_new_peer_up_replaces_an_out_of_sync_view() {
    // RFC 7854 §4.10 / §5: after a Peer Up the router sends the peer's routes
    // again, so the new view starts in sync. A Peer Down removes the peer
    // and its views altogether (§4.9).
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    feed(&mut m, &[route_monitoring(&a, &undecodable_update())]);
    assert!(
        view(&m, &a, RibKind::AdjRibInPre)
            .unwrap()
            .out_of_sync()
            .is_some()
    );
    feed(
        &mut m,
        &[
            simple_peer_up(&a),
            route_monitoring(&a, &announce_v4(64501, &[([203, 0, 113, 0], 24)])),
        ],
    );
    assert!(
        view(&m, &a, RibKind::AdjRibInPre)
            .unwrap()
            .out_of_sync()
            .is_none()
    );
}

#[test]
fn a_repeated_loc_rib_peer_up_keeps_the_mark() {
    // RFC 9069 §6.1.1: a second Loc-RIB Peer Up describes the same Loc-RIB
    // and its routes are kept, so whatever made them doubtful still holds.
    let mut loc = Peer::v4([0, 0, 0, 0], 65000);
    loc.peer_type = 3;
    loc.bgp_id = Ipv4Addr::new(192, 0, 2, 254);
    let loc_key = PeerKey::LocRib {
        distinguisher: 0,
        bgp_id: loc.bgp_id,
    };
    let mut m = up(&[loc]);
    feed(
        &mut m,
        &[
            route_monitoring(&loc, &undecodable_update()),
            simple_peer_up(&loc),
        ],
    );
    let rib = m.peer(&loc_key).unwrap().view(RibKind::LocRib).unwrap();
    assert!(rib.out_of_sync().is_some());
}

#[test]
fn a_malformed_peer_message_marks_the_whole_router_out_of_sync() {
    // A Route Monitoring, Peer Up or Peer Down whose BMP body does not
    // decode cannot be tied to a peer: its routes, or its going down or up,
    // are lost for some peer of this router.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    assert!(m.out_of_sync().is_none());
    let (events, action) = feed(
        &mut m,
        &[
            bmp(PEER_DOWN, &a.bytes()[..20]),
            bmp(ROUTE_MONITORING, &a.bytes()[..20]),
        ],
    );
    assert_eq!(action, Action::Continue);
    assert_eq!(out_of_sync_events(&events), 1, "{events:?}");
    assert!(m.out_of_sync().unwrap().contains("PeerDown"));
}

#[test]
fn a_malformed_statistics_report_does_not_mark_the_router() {
    // Statistics carry no routes (RFC 7854 §4.8), so losing one loses none.
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = up(&[a]);
    let (events, _) = feed(&mut m, &[bmp(STATISTICS_REPORT, &a.bytes()[..20])]);
    assert_eq!(out_of_sync_events(&events), 0, "{events:?}");
    assert!(m.out_of_sync().is_none());
}

// ── Repeated Initiation TLVs ─────────────────────────────────────────────────

#[test]
fn conflicting_sys_names_are_reported_and_the_first_is_kept() {
    // RFC 7854 §4.3: "The sysDescr and sysName Information TLVs MUST be
    // sent"; only "The string TLV MAY be included multiple times".
    let body = [
        tlv(1, b"Example OS"),
        tlv(2, b"rtr1"),
        tlv(2, b"rtr1-other"),
    ]
    .concat();
    let mut m = RouterMonitor::new();
    let (events, _) = feed(&mut m, &[bmp(INITIATION, &body)]);
    assert_eq!(
        anomalies(&events),
        [&Anomaly::ConflictingInitiation {
            tlv_type: 2,
            values: vec!["rtr1".into(), "rtr1-other".into()],
        }]
    );
    assert_eq!(m.initiation().unwrap().sys_name().as_deref(), Some("rtr1"));
}

#[test]
fn a_repeated_identical_sys_descr_is_not_a_conflict() {
    let body = [
        tlv(1, b"Example OS"),
        tlv(1, b"Example OS"),
        tlv(2, b"rtr1"),
    ]
    .concat();
    let mut m = RouterMonitor::new();
    let (events, _) = feed(&mut m, &[bmp(INITIATION, &body)]);
    assert!(anomalies(&events).is_empty(), "{events:?}");
}

// ── Repeated ADD-PATH capabilities ───────────────────────────────────────────

/// Whether ADD-PATH is in use for UPDATEs the router received from `a`,
/// given the router's (`sent`) and the peer's (`received`) capabilities.
fn inbound_add_path(sent: &[Vec<u8>], received: &[Vec<u8>]) -> bool {
    let a = Peer::v4([198, 51, 100, 1], 64501);
    let mut m = RouterMonitor::new();
    feed(
        &mut m,
        &[
            initiation("d", "n"),
            peer_up(
                &a,
                "192.0.2.254".parse().unwrap(),
                &open(65000, Ipv4Addr::new(192, 0, 2, 254), sent),
                &open(64501, a.bgp_id, received),
                &[],
            ),
        ],
    );
    m.peer(&key(&a)).unwrap().add_path().inbound
}

#[test]
fn an_identical_repeated_add_path_capability_is_accepted() {
    // RFC 5492 §4: additional identical instances "do not change the meaning
    // of the announced capability; thus, a BGP speaker MUST be prepared to
    // accept such multiple instances". Same result as one instance.
    let sent = [add_path(&[(1, 1, 1)])];
    assert!(inbound_add_path(&sent, &[add_path(&[(1, 1, 2)])]));
    assert!(inbound_add_path(
        &sent,
        &[add_path(&[(1, 1, 2)]), add_path(&[(1, 1, 2)])]
    ));
}

#[test]
fn add_path_instances_for_different_families_all_count() {
    // RFC 7911 §4: several families "MUST" go in "a single instance". A
    // speaker that splits them anyway still sends Path Identifiers for the
    // family in its second instance, so ignoring it would misread them.
    let sent = [add_path(&[(2, 1, 1)])];
    assert!(inbound_add_path(
        &sent,
        &[add_path(&[(1, 1, 2)]), add_path(&[(2, 1, 2)])]
    ));
}

#[test]
fn conflicting_add_path_instances_for_one_family_count_as_in_use() {
    // RFC 5492 §4 leaves differing instances to the capability's RFC, and
    // RFC 7911 does not say. Receive in one instance and Send in another
    // for IPv4 unicast: if the speaker meant Send, its UPDATEs carry Path
    // Identifiers. Refusing them can lose a view; assuming not would misread
    // every prefix. So any Send counts (a refusal detector, not a
    // negotiation rule for when Path Identifiers can be decoded, #331).
    let sent = [add_path(&[(1, 1, 1)])];
    assert!(inbound_add_path(
        &sent,
        &[add_path(&[(1, 1, 1)]), add_path(&[(1, 1, 2)])]
    ));
}
