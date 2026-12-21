// daemon/session_next_hop_tests.rs — which address of ours each session is
// sent as the next hop, per address family and transport (issue #309,
// ADR-076).
//
// RFC 4271 §5.1.3, toward an external peer X one hop away: "By default (if
// none of the above conditions apply), the BGP speaker SHOULD use the IP
// address of the interface that the speaker uses to establish the BGP
// connection to peer X in the NEXT_HOP attribute."
//
// RFC 4760 §3: "The rules for the next hop information are the same as the
// rules for the information carried in the NEXT_HOP BGP attribute (see Section
// 5.1.3 of [BGP-4])" — so the same default holds for the IPv6 next hop in
// MP_REACH_NLRI.
//
// RFC 2545 §3: "A BGP speaker shall advertise to its peer in the Network
// Address of Next Hop field the global IPv6 address of the next hop,
// potentially followed by the link-local IPv6 address of the next hop." A
// link-local session address can therefore never be the next hop on its own.
//
// RFC 8950 §4: "A BGP speaker MUST only advertise the IPv4 or VPN-IPv4 NLRI
// with an IPv6 next hop to a BGP peer if the BGP speaker has first ascertained
// via the BGP Capability Advertisement that the BGP peer supports the Extended
// Next Hop Encoding capability". ironbgpd does not negotiate it, so an IPv4
// route over an IPv6 session needs an IPv4 address of ours, and the session
// has none.
//
// RFC 4271 §6.3: "Syntactic correctness means that the NEXT_HOP attribute
// represents a valid IP host address", and RFC 7606 §3(e) makes the receiver
// treat-as-withdraw an UPDATE that breaks it. RFC 6286 §2.1 makes the BGP
// Identifier "a 4-octet, unsigned, non-zero integer", so it is not one to send
// in its place (issue #686): such a session is sent no IPv4 route that needs
// our address, and the gauge `ironbgpd_bgp_ipv4_next_hop_missing` shows it.
//
// Every expected address below is derived from those clauses and the test's
// own topology, not from the implementation: each session's local address is
// the one the test hands `on_established`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use ironbgp_rib::{PeerId, RouteBuilder};
use ironbgp_session::message::{Capability, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AfiSafi, AsPath, Asn, NextHop, Nlri, Origin, PeerType};
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use tokio::sync::RwLock;
use tonic::Request;

use super::DaemonState;
use super::last_feasible_tests::{Receivers, drain};
use super::tests::make_state;
use crate::grpc::origination_service;
use crate::proto::{self, OriginateRouteRequest, origination_service_server::OriginationService};

const LOCAL_AS: u32 = 64496;
const BGP_ID: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 1);
/// `[daemon] local_ipv6`: on no session's subnet.
const LOCAL_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0xff, 0, 0, 0, 0, 1);

/// A peer: its address, AS, and our end of its session.
struct Peer {
    address: IpAddr,
    asn: u32,
    local: IpAddr,
}

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

/// Two IPv6 sessions on different subnets, an IPv4 session, and a session to
/// a link-local address. All are eBGP, so every route is rewritten to our
/// own address (RFC 4271 §5.1.3).
fn peers() -> [Peer; 4] {
    [
        Peer {
            address: ip("2001:db8:1::2"),
            asn: 64497,
            local: ip("2001:db8:1::1"),
        },
        Peer {
            address: ip("2001:db8:2::2"),
            asn: 64498,
            local: ip("2001:db8:2::1"),
        },
        Peer {
            address: ip("192.0.2.2"),
            asn: 64499,
            local: ip("192.0.2.1"),
        },
        Peer {
            address: ip("fe80::2"),
            asn: 64500,
            local: ip("fe80::1"),
        },
    ]
}

const V6_A: usize = 0;
const V6_B: usize = 1;
const V4: usize = 2;
const LINK_LOCAL: usize = 3;

/// Where learned routes come from: not a configured peer.
const SOURCE: &str = "198.51.100.9";
const V4_PREFIX: &str = "198.51.100.0/24";
const V6_PREFIX: &str = "2001:db8:aaaa::/48";

fn daemon(local_ipv6: Option<Ipv6Addr>) -> (DaemonState, Receivers) {
    let peers = peers();
    let (mut state, receivers) = make_state(
        LOCAL_AS,
        &peers.iter().map(|p| (p.address, p.asn)).collect::<Vec<_>>(),
    );
    let rib = Arc::make_mut(&mut state.rib);
    rib.local_ipv6 = local_ipv6;
    rib.local_bgp_id = BGP_ID;
    (state, receivers)
}

fn establish(state: &mut DaemonState, peer: &Peer) {
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    state.on_established(
        peer.address,
        Ipv4Addr::new(192, 0, 2, 100),
        PeerType::External,
        peer.asn,
        90,
        &caps,
        Some(peer.local),
    );
}

fn establish_all(state: &mut DaemonState, receivers: &mut Receivers) {
    for peer in &peers() {
        establish(state, peer);
    }
    drain(state, receivers);
}

fn learned_v4() -> ironbgp_rib::Route<Ipv4Addr> {
    RouteBuilder::new(
        V4_PREFIX.parse().unwrap(),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(64510)]),
    )
    .next_hop(NextHop::V4("198.51.100.9".parse().unwrap()))
    .peer_type(PeerType::External)
    .build()
}

fn learned_v6() -> ironbgp_rib::Route<Ipv6Addr> {
    RouteBuilder::new(
        V6_PREFIX.parse().unwrap(),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(64510)]),
    )
    .next_hop(NextHop::V6("2001:db8:9::9".parse().unwrap()))
    .peer_type(PeerType::External)
    .build()
}

/// Puts both learned routes in the Loc-RIB without sending anything.
fn learn(state: &mut DaemonState) {
    let source = PeerId::new(ip(SOURCE));
    state.rib_insert_v4(source, learned_v4());
    state.rib_insert_v6(source, learned_v6());
}

fn sent(state: &mut DaemonState, receivers: &mut Receivers, peer: IpAddr) -> Vec<UpdateMessage> {
    state.flush_pending();
    let rx = receivers.get_mut(&peer).unwrap();
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

/// The next hops `V4_PREFIX` and `V6_PREFIX` were announced with.
fn next_hops(messages: &[UpdateMessage]) -> (Vec<Ipv4Addr>, Vec<NextHop>) {
    let v4: Nlri<Ipv4Addr> = V4_PREFIX.parse().unwrap();
    let v6 = Prefix::V6(V6_PREFIX.parse().unwrap());
    let mut v4_hops = Vec::new();
    let mut v6_hops = Vec::new();
    for message in messages {
        let has_v4 = message.announced.contains(&v4);
        for attribute in &message.attributes {
            match attribute {
                PathAttribute::NextHop(address) if has_v4 => v4_hops.push(*address),
                PathAttribute::MpReachNlri(mp) if mp.prefixes.contains(&v6) => {
                    v6_hops.push(mp.next_hop);
                }
                _ => {}
            }
        }
    }
    (v4_hops, v6_hops)
}

fn v6(address: IpAddr) -> Vec<NextHop> {
    match address {
        IpAddr::V6(address) => vec![NextHop::V6(address)],
        IpAddr::V4(_) => panic!("not IPv6"),
    }
}

fn v4(address: IpAddr) -> Vec<Ipv4Addr> {
    match address {
        IpAddr::V4(address) => vec![address],
        IpAddr::V6(_) => panic!("not IPv4"),
    }
}

/// What each peer must be sent, from RFC 4271 §5.1.3, RFC 2545 §3 and RFC
/// 8950 §4 applied to the topology: `(IPv4 next hops, IPv6 next hops)`.
fn expected(local_ipv6: Option<Ipv6Addr>) -> [(Vec<Ipv4Addr>, Vec<NextHop>); 4] {
    let peers = peers();
    let configured: Vec<NextHop> = local_ipv6.map(NextHop::V6).into_iter().collect();
    [
        // IPv6 sessions: the session's address for IPv6, whatever
        // `local_ipv6` is; no IPv4 route (no RFC 8950, and the BGP
        // Identifier is not a next hop, #686).
        (vec![], v6(peers[V6_A].local)),
        (vec![], v6(peers[V6_B].local)),
        // IPv4 session: its address for IPv4; for IPv6, `local_ipv6`, or
        // nothing at all when there is none.
        (v4(peers[V4].local), configured.clone()),
        // Link-local session: may not stand alone (RFC 2545 §3); no IPv4
        // address of ours either.
        (vec![], configured),
    ]
}

fn check(
    state: &mut DaemonState,
    receivers: &mut Receivers,
    local_ipv6: Option<Ipv6Addr>,
    path: &str,
) {
    for (peer, want) in peers().iter().zip(expected(local_ipv6)) {
        let got = next_hops(&sent(state, receivers, peer.address));
        assert_eq!(
            got, want,
            "{path}: {} (session from {}), local_ipv6 {local_ipv6:?}",
            peer.address, peer.local
        );
    }
}

/// A route learned while every session is up (the per-change path,
/// `propagate_to_all_peers`).
#[test]
fn a_change_is_sent_with_each_sessions_own_address() {
    for local_ipv6 in [Some(LOCAL_V6), None] {
        let (mut state, mut receivers) = daemon(local_ipv6);
        establish_all(&mut state, &mut receivers);

        learn(&mut state);
        state.propagate_to_all_peers(&[V4_PREFIX.parse().unwrap()]);
        state.propagate_to_all_peers_v6(&[V6_PREFIX.parse().unwrap()]);

        check(&mut state, &mut receivers, local_ipv6, "change");
    }
}

/// Routes already in the table when each session comes up (the initial
/// table walk).
#[test]
fn the_initial_table_is_sent_with_each_sessions_own_address() {
    for local_ipv6 in [Some(LOCAL_V6), None] {
        let (mut state, mut receivers) = daemon(local_ipv6);
        learn(&mut state);
        for peer in &peers() {
            establish(&mut state, peer);
        }
        // Two routes: one pass finishes them; the loop is bounded by the work.
        while state.has_outbound_work() {
            state.pump_all();
        }

        check(&mut state, &mut receivers, local_ipv6, "initial table");
    }
}

/// A route originated over the management API with our own address as its
/// next hop (`""`): RFC 4271 §5.1.3 for a locally originated route.
#[tokio::test]
async fn an_originated_route_is_sent_with_each_sessions_own_address() {
    let (mut state, mut receivers) = daemon(Some(LOCAL_V6));
    establish_all(&mut state, &mut receivers);
    let state = Arc::new(RwLock::new(state));

    origination_service(Arc::clone(&state))
        .originate_route(Request::new(OriginateRouteRequest {
            prefix: V6_PREFIX.to_owned(),
            next_hop: String::new(),
            origin: proto::Origin::Igp as i32,
            communities: vec![],
            large_communities: vec![],
            extended_communities: vec![],
            local_pref: None,
            med: None,
            next_hop_requirement: Default::default(),
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();

    let mut state = state.write().await;
    for (peer, (_, want)) in peers().iter().zip(expected(Some(LOCAL_V6))) {
        let (_, got) = next_hops(&sent(&mut state, &mut receivers, peer.address));
        assert_eq!(got, want, "{}", peer.address);
    }
}

fn gauge(metrics: &Snapshotter, peer: IpAddr) -> Option<f64> {
    gauge_named(metrics, "ironbgpd_bgp_ipv6_next_hop_missing", peer)
}

fn gauge_named(metrics: &Snapshotter, name: &str, peer: IpAddr) -> Option<f64> {
    metrics
        .snapshot()
        .into_vec()
        .into_iter()
        .find_map(|(key, _, _, value)| {
            let (_, key) = key.into_parts();
            let is_peer = key
                .labels()
                .any(|l| l.key() == "peer" && l.value() == peer.to_string());
            match value {
                DebugValue::Gauge(g) if key.name() == name && is_peer => Some(g.into_inner()),
                _ => None,
            }
        })
}

/// A peer that negotiated IPv6 unicast and has no IPv6 next hop of ours is
/// sent none of the IPv6 routes that need one. That must not be silent: the
/// gauge reads 1 for exactly those peers, and 0 again when the session ends.
#[test]
fn a_session_with_no_ipv6_next_hop_is_shown() {
    let recorder: &'static DebuggingRecorder = Box::leak(Box::default());
    let metrics = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(recorder);
    let peers = peers();

    for (local_ipv6, missing) in [
        (None, [false, false, true, true]),
        (Some(LOCAL_V6), [false; 4]),
    ] {
        let (mut state, mut receivers) = daemon(local_ipv6);
        establish_all(&mut state, &mut receivers);
        for (peer, missing) in peers.iter().zip(missing) {
            assert_eq!(
                gauge(&metrics, peer.address),
                Some(if missing { 1.0 } else { 0.0 }),
                "{} with local_ipv6 {local_ipv6:?}",
                peer.address
            );
        }
    }

    // Without IPv6 unicast there is nothing to miss.
    let (mut state, _receivers) = daemon(None);
    state.on_established(
        peers[V4].address,
        Ipv4Addr::new(192, 0, 2, 100),
        PeerType::External,
        peers[V4].asn,
        90,
        &[Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)],
        Some(peers[V4].local),
    );
    assert_eq!(gauge(&metrics, peers[V4].address), Some(0.0));

    // A session that ends is no longer missing anything.
    let (mut state, mut receivers) = daemon(None);
    establish_all(&mut state, &mut receivers);
    assert_eq!(gauge(&metrics, peers[LINK_LOCAL].address), Some(1.0));
    crate::metrics::on_session_terminated(
        peers[LINK_LOCAL].address,
        &ironbgp_session::transport::TerminationReason::Unclean,
    );
    assert_eq!(gauge(&metrics, peers[LINK_LOCAL].address), Some(0.0));
}

/// (session's local address, `local_ipv6`, IPv4 next hop, IPv6 next hop)
type Case = (
    Option<&'static str>,
    Option<Ipv6Addr>,
    Option<Ipv4Addr>,
    Option<Ipv6Addr>,
);

/// The rule itself, for every kind of session address, including ones the
/// tests above do not set up: an IPv4-mapped address is an IPv4 session, and
/// `::` or multicast cannot stand alone (RFC 4271 §6.3).
#[test]
fn our_address_for_each_kind_of_session() {
    let peer = ip("2001:db8:5::2");
    let session_v6: Ipv6Addr = "2001:db8:5::1".parse().unwrap();
    let session_v4 = Ipv4Addr::new(192, 0, 2, 1);
    let cases: [Case; 9] = [
        (None, None, None, None),
        (None, Some(LOCAL_V6), None, Some(LOCAL_V6)),
        (Some("192.0.2.1"), None, Some(session_v4), None),
        (
            Some("::ffff:192.0.2.1"),
            Some(LOCAL_V6),
            Some(session_v4),
            Some(LOCAL_V6),
        ),
        (Some("2001:db8:5::1"), None, None, Some(session_v6)),
        (
            Some("2001:db8:5::1"),
            Some(LOCAL_V6),
            None,
            Some(session_v6),
        ),
        (Some("fe80::1"), Some(LOCAL_V6), None, Some(LOCAL_V6)),
        (Some("::"), None, None, None),
        (Some("ff02::1"), Some(LOCAL_V6), None, Some(LOCAL_V6)),
    ];
    for (session, local_ipv6, want_v4, want_v6) in cases {
        let (mut state, _receivers) = daemon(local_ipv6);
        let rib = Arc::make_mut(&mut state.rib);
        if let Some(session) = session {
            rib.local_addrs.insert(peer, ip(session));
        }
        assert_eq!(
            (rib.own_next_hop_v4(&peer), rib.own_next_hop_v6(&peer)),
            (want_v4, want_v6),
            "session {session:?}, local_ipv6 {local_ipv6:?}"
        );
    }
}

/// Issue #686. IPv4 unicast over an IPv6-only session, with `bgp_id` a
/// loopback address, which RFC 6286 §2.1 allows ("a 4-octet, unsigned,
/// non-zero integer"). The session has no IPv4 address of ours, and RFC 8950
/// is not negotiated, so a route that needs our address as its NEXT_HOP has
/// none to carry. Sending the BGP Identifier would put 127.0.0.2 on the wire,
/// which is not "a valid IP host address" (RFC 4271 §6.3; RFC 1122 §3.2.1.3
/// (g): loopback "MUST NOT appear outside a host"), and the receiver would
/// treat the whole UPDATE as withdrawn (RFC 7606 §3(e)).
///
/// So the eBGP peer is sent no IPv4 route, and the gauge shows it. An iBGP
/// peer over IPv6 without `next_hop_self` keeps the learned next hop (RFC 4271
/// §5.1.3 (1): "SHOULD NOT modify the NEXT_HOP"), so it is still sent the
/// route: only routes that need our address are withheld.
#[test]
fn ipv4_over_an_ipv6_session_is_never_sent_the_bgp_identifier() {
    let recorder: &'static DebuggingRecorder = Box::leak(Box::default());
    let metrics = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(recorder);

    let ebgp = Peer {
        address: ip("2001:db8:1::2"),
        asn: 64497,
        local: ip("2001:db8:1::1"),
    };
    let ibgp = Peer {
        address: ip("2001:db8:3::2"),
        asn: LOCAL_AS,
        local: ip("2001:db8:3::1"),
    };
    let loopback_id = Ipv4Addr::new(127, 0, 0, 2);
    let (mut state, mut receivers) = make_state(
        LOCAL_AS,
        &[(ebgp.address, ebgp.asn), (ibgp.address, ibgp.asn)],
    );
    Arc::make_mut(&mut state.rib).local_bgp_id = loopback_id;
    let caps = [Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)];
    for (peer, peer_type) in [(&ebgp, PeerType::External), (&ibgp, PeerType::Internal)] {
        state.on_established(
            peer.address,
            Ipv4Addr::new(192, 0, 2, 100),
            peer_type,
            peer.asn,
            90,
            &caps,
            Some(peer.local),
        );
    }
    drain(&mut state, &mut receivers);

    let source = PeerId::new(ip(SOURCE));
    state.rib_insert_v4(source, learned_v4());
    state.propagate_to_all_peers(&[V4_PREFIX.parse().unwrap()]);

    let v4: Nlri<Ipv4Addr> = V4_PREFIX.parse().unwrap();
    let to_ebgp = sent(&mut state, &mut receivers, ebgp.address);
    assert_eq!(
        next_hops(&to_ebgp).0,
        Vec::<Ipv4Addr>::new(),
        "the eBGP peer over IPv6 must not be sent the BGP Identifier {loopback_id} as next hop"
    );
    assert!(
        to_ebgp.iter().all(|m| !m.announced.contains(&v4)),
        "no IPv4 announcement at all: {to_ebgp:?}"
    );
    assert_eq!(
        next_hops(&sent(&mut state, &mut receivers, ibgp.address)).0,
        vec![Ipv4Addr::new(198, 51, 100, 9)],
        "an iBGP peer is sent the learned next hop, unchanged"
    );

    for peer in [&ebgp, &ibgp] {
        assert_eq!(
            gauge_named(&metrics, "ironbgpd_bgp_ipv4_next_hop_missing", peer.address),
            Some(1.0),
            "{}: IPv4 unicast with no IPv4 address of ours",
            peer.address
        );
    }
    // An IPv4 session is missing nothing, and an ended session is reset.
    let peers = peers();
    let (mut state, mut receivers) = daemon(None);
    establish_all(&mut state, &mut receivers);
    let ipv4_missing =
        |peer: &Peer| gauge_named(&metrics, "ironbgpd_bgp_ipv4_next_hop_missing", peer.address);
    assert_eq!(ipv4_missing(&peers[V4]), Some(0.0));
    assert_eq!(ipv4_missing(&peers[V6_A]), Some(1.0));
    crate::metrics::on_session_terminated(
        peers[V6_A].address,
        &ironbgp_session::transport::TerminationReason::Unclean,
    );
    assert_eq!(ipv4_missing(&peers[V6_A]), Some(0.0));
}
