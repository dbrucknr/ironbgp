// daemon/originated_peer_next_hop_tests.rs — an originated route whose next hop
// is the address of the peer it is advertised to.
//
// RFC 4271 §5.1.3: "A route originated by a BGP speaker SHALL NOT be advertised
// to a peer using an address of that peer as NEXT_HOP."
//
// The same section says what an internal peer gets instead: "if the interface
// address of the router through which the announced network is reachable for
// the speaker is the internal peer's address, then the BGP speaker SHOULD use
// its own IP address for the NEXT_HOP attribute (the address of the interface
// that is used to reach the peer)."
//
// For the other peers the same section applies: "if the route is not locally
// originated, the BGP speaker SHOULD NOT modify the NEXT_HOP", and the address
// of one peer is a valid next hop to send another.
//
// RFC 4760 §3 gives the `MP_REACH_NLRI` next hop "the same" rules.
//
// The only address of a peer the daemon knows is the one its session is with.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use ironbgp_rib::oracle::NextHopOracle;
use ironbgp_session::message::{Capability, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AfiSafi, NextHop, Nlri, PeerType};
use tokio::sync::{RwLock, mpsc};
use tonic::Request;

use super::tests::make_state;
use super::{DaemonState, HashMap};
use crate::grpc::origination_service;
use crate::proto::{
    self, OriginateRouteRequest, OriginateRoutesRequest,
    origination_service_server::OriginationService,
};

type Receivers = HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>;

const LOCAL_AS: u32 = 65001;

// Peers with an IPv4 session.
const EBGP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
const IBGP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3));
const CONFED: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 4));
// An internal peer with an IPv6 session.
const IBGP6: IpAddr = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 3));

const PEERS: [(IpAddr, PeerType, u32); 4] = [
    (EBGP, PeerType::External, 65002),
    (IBGP, PeerType::Internal, LOCAL_AS),
    (CONFED, PeerType::ConfedMember, 65003),
    (IBGP6, PeerType::Internal, LOCAL_AS),
];

/// The daemon's end of the IPv4 sessions. Not its router ID, so the two can be
/// told apart.
const SESSION_LOCAL_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 9);
const LOCAL_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0xff);
const ELSEWHERE_V4: &str = "10.0.0.200";
const ELSEWHERE_V6: &str = "2001:db8::200";
const PREFIX_V4: &str = "198.51.100.0/24";
const PREFIX_V6: &str = "2001:db8:1::/48";

struct AllReachable;

impl NextHopOracle for AllReachable {
    fn is_reachable(&self, _: &NextHop) -> bool {
        true
    }

    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }
}

fn establish(state: &mut DaemonState, peer: IpAddr) {
    let (_, peer_type, asn) = PEERS.into_iter().find(|(ip, ..)| *ip == peer).unwrap();
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    let (bgp_id, local_addr) = match peer {
        IpAddr::V4(v4) => (v4, IpAddr::V4(SESSION_LOCAL_V4)),
        IpAddr::V6(_) => (Ipv4Addr::new(10, 0, 0, 6), IpAddr::V6(LOCAL_V6)),
    };
    state.on_established(peer, bgp_id, peer_type, asn, 90, &caps, Some(local_addr));
}

fn drain(state: &mut DaemonState, receivers: &mut Receivers) {
    state.flush_pending();
    for receiver in receivers.values_mut() {
        while receiver.try_recv().is_ok() {}
    }
}

/// A daemon with every peer configured and `established` of them up.
fn daemon(
    local_ipv6: Option<Ipv6Addr>,
    established: &[IpAddr],
) -> (Arc<RwLock<DaemonState>>, Receivers) {
    let (mut state, mut receivers) = make_state(LOCAL_AS, &PEERS.map(|(ip, _, asn)| (ip, asn)));
    state.set_oracles(AllReachable, AllReachable);
    Arc::make_mut(&mut state.rib).local_ipv6 = local_ipv6;
    for &peer in established {
        establish(&mut state, peer);
    }
    drain(&mut state, &mut receivers);
    (Arc::new(RwLock::new(state)), receivers)
}

/// [`all_up`] with no `local_ipv6`, and the IPv6 peer's session from a
/// link-local address: no IPv6 address of ours can replace the peer's own
/// (ADR-076).
fn all_up_with_link_local_session() -> (Arc<RwLock<DaemonState>>, Receivers) {
    let (state, mut receivers) = daemon(None, &[EBGP, IBGP, CONFED]);
    let mut guard = state.try_write().unwrap();
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    guard.on_established(
        IBGP6,
        Ipv4Addr::new(10, 0, 0, 6),
        PeerType::Internal,
        LOCAL_AS,
        90,
        &caps,
        Some(IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 9))),
    );
    drain(&mut guard, &mut receivers);
    drop(guard);
    (state, receivers)
}

fn all_up(local_ipv6: Option<Ipv6Addr>) -> (Arc<RwLock<DaemonState>>, Receivers) {
    daemon(local_ipv6, &PEERS.map(|(ip, ..)| ip))
}

fn request(prefix: &str, next_hop: &str) -> OriginateRouteRequest {
    OriginateRouteRequest {
        prefix: prefix.to_owned(),
        next_hop: next_hop.to_owned(),
        origin: proto::Origin::Igp as i32,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: Default::default(),
        expect_daemon_instance_id: None,
    }
}

async fn originate(state: &Arc<RwLock<DaemonState>>, prefix: &str, next_hop: &str) {
    origination_service(Arc::clone(state))
        .originate_route(Request::new(request(prefix, next_hop)))
        .await
        .unwrap();
}

async fn originate_batch(state: &Arc<RwLock<DaemonState>>, routes: &[(&str, &str)]) {
    origination_service(Arc::clone(state))
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: routes
                .iter()
                .map(|(prefix, next_hop)| request(prefix, next_hop))
                .collect(),
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
}

async fn sent(
    state: &Arc<RwLock<DaemonState>>,
    receivers: &mut Receivers,
    peer: IpAddr,
) -> Vec<UpdateMessage> {
    state.write().await.flush_pending();
    let receiver = receivers.get_mut(&peer).unwrap();
    std::iter::from_fn(|| receiver.try_recv().ok()).collect()
}

/// The next hops `prefix` was announced with in `messages`, either family.
fn announced(messages: &[UpdateMessage], prefix: &str) -> Vec<IpAddr> {
    if let Ok(v4) = prefix.parse::<Nlri<Ipv4Addr>>() {
        return messages
            .iter()
            .filter(|message| message.announced.contains(&v4))
            .flat_map(|message| &message.attributes)
            .filter_map(|attribute| match attribute {
                PathAttribute::NextHop(next_hop) => Some(IpAddr::V4(*next_hop)),
                _ => None,
            })
            .collect();
    }
    let wanted = Prefix::V6(prefix.parse().unwrap());
    messages
        .iter()
        .flat_map(|message| &message.attributes)
        .filter_map(|attribute| match attribute {
            PathAttribute::MpReachNlri(mp) if mp.prefixes.contains(&wanted) => match mp.next_hop {
                NextHop::V6(address) => Some(IpAddr::V6(address)),
                other => panic!("unexpected next hop {other:?}"),
            },
            _ => None,
        })
        .collect()
}

fn withdrawn(messages: &[UpdateMessage], prefix: &str) -> bool {
    if let Ok(v4) = prefix.parse::<Nlri<Ipv4Addr>>() {
        return messages
            .iter()
            .any(|message| message.withdrawn.contains(&v4));
    }
    let wanted = Prefix::V6(prefix.parse().unwrap());
    messages
        .iter()
        .flat_map(|message| &message.attributes)
        .any(|attribute| {
            matches!(attribute, PathAttribute::MpUnreachNlri(mp) if mp.prefixes.contains(&wanted))
        })
}

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

#[tokio::test]
async fn ipv4_internal_peer_is_not_sent_its_own_address() {
    for target in [IBGP, CONFED] {
        let (state, mut receivers) = all_up(Some(LOCAL_V6));

        originate(&state, PREFIX_V4, &target.to_string()).await;

        let messages = sent(&state, &mut receivers, target).await;
        assert_eq!(
            announced(&messages, PREFIX_V4),
            vec![IpAddr::V4(SESSION_LOCAL_V4)],
            "{target}"
        );
        for other in [IBGP, CONFED].into_iter().filter(|peer| *peer != target) {
            let messages = sent(&state, &mut receivers, other).await;
            assert_eq!(announced(&messages, PREFIX_V4), vec![target], "{other}");
        }
    }
}

#[tokio::test]
async fn ipv6_peer_with_an_ipv6_session_is_not_sent_its_own_address() {
    let (state, mut receivers) = all_up(Some(LOCAL_V6));

    originate(&state, PREFIX_V6, &IBGP6.to_string()).await;

    let messages = sent(&state, &mut receivers, IBGP6).await;
    assert_eq!(announced(&messages, PREFIX_V6), vec![IpAddr::V6(LOCAL_V6)]);
    for other in [IBGP, CONFED] {
        let messages = sent(&state, &mut receivers, other).await;
        assert_eq!(announced(&messages, PREFIX_V6), vec![IBGP6], "{other}");
    }
}

/// The address of ours that replaces the peer's own is the session's own
/// local address (RFC 4271 §5.1.3, ADR-076), so an IPv6 session needs no
/// `local_ipv6` for it.
#[tokio::test]
async fn without_local_ipv6_an_ipv6_session_is_sent_its_own_local_address() {
    let (state, mut receivers) = all_up(None);

    originate(&state, PREFIX_V6, &IBGP6.to_string()).await;

    let messages = sent(&state, &mut receivers, IBGP6).await;
    assert_eq!(announced(&messages, PREFIX_V6), vec![IpAddr::V6(LOCAL_V6)]);
}

/// With no `local_ipv6`, and a session whose local address is link-local
/// (which RFC 2545 §3 does not let stand alone), there is no address of our
/// own to use, so the route is not advertised to that peer at all. Others are
/// unaffected.
#[tokio::test]
async fn without_local_ipv6_the_route_is_withheld_from_that_peer() {
    let (state, mut receivers) = all_up_with_link_local_session();

    originate(&state, PREFIX_V6, &IBGP6.to_string()).await;

    let messages = sent(&state, &mut receivers, IBGP6).await;
    assert_eq!(announced(&messages, PREFIX_V6), Vec::<IpAddr>::new());
    let messages = sent(&state, &mut receivers, IBGP).await;
    assert_eq!(announced(&messages, PREFIX_V6), vec![IBGP6]);
}

/// RFC 4271 §9.1.3: a route that was advertised and may no longer be is
/// withdrawn.
#[tokio::test]
async fn moving_the_next_hop_onto_a_peer_withdraws_when_it_cannot_be_replaced() {
    let (state, mut receivers) = all_up_with_link_local_session();
    originate(&state, PREFIX_V6, ELSEWHERE_V6).await;
    let messages = sent(&state, &mut receivers, IBGP6).await;
    assert_eq!(announced(&messages, PREFIX_V6), vec![ip(ELSEWHERE_V6)]);

    originate(&state, PREFIX_V6, &IBGP6.to_string()).await;

    let messages = sent(&state, &mut receivers, IBGP6).await;
    assert!(withdrawn(&messages, PREFIX_V6), "{messages:?}");
    assert_eq!(announced(&messages, PREFIX_V6), Vec::<IpAddr>::new());
}

#[tokio::test]
async fn re_originating_onto_a_peer_replaces_what_it_was_sent() {
    for (prefix, elsewhere, target, own) in [
        (PREFIX_V4, ELSEWHERE_V4, IBGP, IpAddr::V4(SESSION_LOCAL_V4)),
        (PREFIX_V6, ELSEWHERE_V6, IBGP6, IpAddr::V6(LOCAL_V6)),
    ] {
        let (state, mut receivers) = all_up(Some(LOCAL_V6));
        originate(&state, prefix, elsewhere).await;
        let messages = sent(&state, &mut receivers, target).await;
        assert_eq!(announced(&messages, prefix), vec![ip(elsewhere)]);

        originate(&state, prefix, &target.to_string()).await;

        let messages = sent(&state, &mut receivers, target).await;
        assert_eq!(announced(&messages, prefix), vec![own], "{prefix}");
    }
}

/// The table sent to a peer that establishes later, and the batch RPC, follow
/// the same rule.
#[tokio::test]
async fn a_later_session_is_not_sent_its_own_address() {
    let (state, mut receivers) = daemon(Some(LOCAL_V6), &[]);
    originate_batch(
        &state,
        &[
            (PREFIX_V4, &IBGP.to_string()),
            (PREFIX_V6, &IBGP6.to_string()),
        ],
    )
    .await;

    {
        let mut state = state.write().await;
        establish(&mut state, IBGP);
        establish(&mut state, IBGP6);
    }

    let messages = sent(&state, &mut receivers, IBGP).await;
    assert_eq!(
        announced(&messages, PREFIX_V4),
        vec![IpAddr::V4(SESSION_LOCAL_V4)]
    );
    let messages = sent(&state, &mut receivers, IBGP6).await;
    assert_eq!(announced(&messages, PREFIX_V6), vec![IpAddr::V6(LOCAL_V6)]);
}

/// Both ends of the session on one address, as between two speakers on one
/// host: toward an external peer our own end is then "an address of that peer"
/// too, and the same holds for it. There is no exception for this case, so the
/// route is not sent, whatever next hop was requested.
#[tokio::test]
async fn nothing_is_sent_when_our_end_of_the_session_is_the_peers_address() {
    for peer in [EBGP, IBGP] {
        let (state, mut receivers) = daemon(Some(LOCAL_V6), &[]);
        {
            let mut state = state.write().await;
            let (_, peer_type, asn) = PEERS.into_iter().find(|(ip, ..)| *ip == peer).unwrap();
            let caps = [Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)];
            let IpAddr::V4(bgp_id) = peer else {
                unreachable!("an IPv4 peer")
            };
            state.on_established(peer, bgp_id, peer_type, asn, 90, &caps, Some(peer));
            drain(&mut state, &mut receivers);
        }
        // An external peer is given our end whatever was asked for; an
        // internal one is given what was asked for.
        let next_hop = if peer == EBGP {
            ELSEWHERE_V4.to_owned()
        } else {
            peer.to_string()
        };

        originate(&state, PREFIX_V4, &next_hop).await;

        let messages = sent(&state, &mut receivers, peer).await;
        assert_eq!(
            announced(&messages, PREFIX_V4),
            Vec::<IpAddr>::new(),
            "{peer}"
        );
    }
}
