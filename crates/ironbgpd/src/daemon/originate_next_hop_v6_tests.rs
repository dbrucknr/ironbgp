// daemon/originate_next_hop_v6_tests.rs — the `next_hop` of an originated IPv6
// route, from the management RPC to what each peer is sent.
//
// RFC 4760 §3: "The rules for the next hop information are the same as the
// rules for the information carried in the NEXT_HOP BGP attribute (see Section
// 5.1.3 of [BGP-4])."
//
// RFC 4271 §5.1.3: "When announcing a locally-originated route to an internal
// peer, the BGP speaker SHOULD use the interface address of the router through
// which the announced network is reachable for the speaker as the NEXT_HOP.
// If the route is directly connected to the speaker [...] then the BGP speaker
// SHOULD use its own IP address". Toward an external peer, "By default [...]
// the BGP speaker SHOULD use the IP address of the interface that the speaker
// uses to establish the BGP connection". `local_ipv6` is the configured form
// of "its own IP address".
//
// RFC 4271 §6.3: the NEXT_HOP must be "a valid IP host address", so `::` is
// never sent.
//
// RFC 4271 §9.1.2: a route whose NEXT_HOP is not resolvable "MUST be excluded
// from the Phase 2 decision function", and §9.1.3: a route so excluded that
// was advertised "MUST be withdrawn".

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ironbgp_rib::oracle::NextHopOracle;
use ironbgp_rib::{BestPathChange, RouteRef};
use ironbgp_session::message::{Capability, MpReachNlri, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AfiSafi, AsPath, Asn, NextHop, Nlri, Origin, PeerType};
use tokio::sync::RwLock;
use tonic::{Code, Request};

use super::DaemonState;
use super::last_feasible_tests::{Receivers, drain, sent_to};
use super::tests::{RecordingFib, make_state, with_recording_fib};
use crate::grpc::origination_service;
use crate::proto::{
    self, OriginateRouteRequest, OriginateRoutesRequest,
    origination_service_server::OriginationService,
};

const LOCAL_AS: u32 = 65001;
const EBGP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const IBGP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 3);
const CONFED: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 4);

const PEERS: [(Ipv4Addr, PeerType, u32); 3] = [
    (EBGP, PeerType::External, 65002),
    (IBGP, PeerType::Internal, LOCAL_AS),
    (CONFED, PeerType::ConfedMember, 65003),
];

const LOCAL_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0xff);
const SUPPLIED: &str = "2001:db8:aaaa::1";
const OTHER: &str = "2001:db8:aaaa::2";
const UNRESOLVABLE: &str = "2001:db8:ffff::99";
const PREFIX: &str = "2001:db8:1::/48";

/// Everything resolves except [`UNRESOLVABLE`], which does once `recovered`.
struct Oracle(Arc<AtomicBool>);

impl NextHopOracle for Oracle {
    fn is_reachable(&self, next_hop: &NextHop) -> bool {
        *next_hop != NextHop::V6(v6(UNRESOLVABLE)) || self.0.load(Ordering::SeqCst)
    }

    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }
}

fn v6(text: &str) -> Ipv6Addr {
    text.parse().unwrap()
}

fn nlri(text: &str) -> Nlri<Ipv6Addr> {
    text.parse().unwrap()
}

fn establish(state: &mut DaemonState, peer: Ipv4Addr) {
    let (_, peer_type, asn) = PEERS.into_iter().find(|(ip, ..)| *ip == peer).unwrap();
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    state.on_established(IpAddr::V4(peer), peer, peer_type, asn, 90, &caps, None);
}

/// A daemon with the three peers configured and `established` of them up.
fn daemon(local_ipv6: Option<Ipv6Addr>, established: &[Ipv4Addr]) -> (DaemonState, Receivers) {
    let (mut state, mut receivers) =
        make_state(LOCAL_AS, &PEERS.map(|(ip, _, asn)| (IpAddr::V4(ip), asn)));
    state.set_oracles(
        Oracle(Arc::new(AtomicBool::new(false))),
        Oracle(Arc::new(AtomicBool::new(false))),
    );
    Arc::make_mut(&mut state.rib).local_ipv6 = local_ipv6;
    for &peer in established {
        establish(&mut state, peer);
    }
    drain(&mut state, &mut receivers);
    (state, receivers)
}

fn all_up(local_ipv6: Option<Ipv6Addr>) -> (Arc<RwLock<DaemonState>>, Receivers) {
    let (state, receivers) = daemon(local_ipv6, &[EBGP, IBGP, CONFED]);
    (Arc::new(RwLock::new(state)), receivers)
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

async fn originate(
    state: &Arc<RwLock<DaemonState>>,
    prefix: &str,
    next_hop: &str,
) -> Result<(), tonic::Status> {
    origination_service(Arc::clone(state))
        .originate_route(Request::new(request(prefix, next_hop)))
        .await
        .map(drop)
}

async fn originate_batch(
    state: &Arc<RwLock<DaemonState>>,
    routes: &[(&str, &str)],
) -> Result<u32, tonic::Status> {
    origination_service(Arc::clone(state))
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: routes
                .iter()
                .map(|(prefix, next_hop)| request(prefix, next_hop))
                .collect(),
            expect_daemon_instance_id: None,
        }))
        .await
        .map(|response| response.into_inner().count)
}

/// The next hops `prefix` was announced with in `messages`.
fn announced(messages: &[UpdateMessage], prefix: &str) -> Vec<NextHop> {
    let wanted = Prefix::V6(nlri(prefix));
    messages
        .iter()
        .flat_map(|message| &message.attributes)
        .filter_map(|attribute| match attribute {
            PathAttribute::MpReachNlri(mp) if mp.prefixes.contains(&wanted) => Some(mp.next_hop),
            _ => None,
        })
        .collect()
}

fn withdrawn(messages: &[UpdateMessage], prefix: &str) -> bool {
    let wanted = Prefix::V6(nlri(prefix));
    messages
        .iter()
        .flat_map(|message| &message.attributes)
        .any(|attribute| {
            matches!(attribute, PathAttribute::MpUnreachNlri(mp) if mp.prefixes.contains(&wanted))
        })
}

async fn sent(
    state: &Arc<RwLock<DaemonState>>,
    receivers: &mut Receivers,
    peer: Ipv4Addr,
) -> Vec<UpdateMessage> {
    sent_to(&mut *state.write().await, receivers, peer)
}

fn global(address: Ipv6Addr) -> Vec<NextHop> {
    vec![NextHop::V6(address)]
}

/// RFC 4271 §5.1.3: internal peers and fellow member ASes get the next hop the
/// route was originated with; a one-hop external peer gets our own address.
#[tokio::test]
async fn a_supplied_next_hop_is_stored_and_sent_to_internal_peers() {
    let (state, mut receivers) = all_up(Some(LOCAL_V6));

    originate(&state, PREFIX, SUPPLIED).await.unwrap();

    let stored = state
        .read()
        .await
        .rib
        .loc_rib_v6
        .best(&nlri(PREFIX))
        .map(RouteRef::to_route);
    assert_eq!(stored.unwrap().next_hop, Some(NextHop::V6(v6(SUPPLIED))));
    for peer in [IBGP, CONFED] {
        let messages = sent(&state, &mut receivers, peer).await;
        assert_eq!(announced(&messages, PREFIX), global(v6(SUPPLIED)), "{peer}");
    }
    let messages = sent(&state, &mut receivers, EBGP).await;
    assert_eq!(announced(&messages, PREFIX), global(LOCAL_V6));
}

/// RFC 4271 §5.1.3 "SHOULD use its own IP address", and §6.3: `::` is not a
/// host address.
#[tokio::test]
async fn empty_or_unspecified_sends_every_peer_our_own_address() {
    for next_hop in ["", "::"] {
        let (state, mut receivers) = all_up(Some(LOCAL_V6));

        originate(&state, PREFIX, next_hop).await.unwrap();

        for (peer, ..) in PEERS {
            let messages = sent(&state, &mut receivers, peer).await;
            assert_eq!(
                announced(&messages, PREFIX),
                global(LOCAL_V6),
                "{next_hop:?} to {peer}"
            );
        }
    }
}

/// With no address of our own there is no valid next hop to put in
/// `MP_REACH_NLRI`, so the route is held back rather than sent with `::`.
#[tokio::test]
async fn without_local_ipv6_a_route_via_this_speaker_is_sent_to_nobody() {
    for next_hop in ["", "::"] {
        let (state, mut receivers) = all_up(None);

        originate(&state, PREFIX, next_hop).await.unwrap();

        assert!(
            state
                .read()
                .await
                .rib
                .loc_rib_v6
                .best(&nlri(PREFIX))
                .is_some(),
            "still originated locally"
        );
        for (peer, ..) in PEERS {
            let messages = sent(&state, &mut receivers, peer).await;
            assert_eq!(announced(&messages, PREFIX), vec![], "{peer}");
        }
    }
}

#[tokio::test]
async fn without_local_ipv6_a_supplied_next_hop_still_reaches_internal_peers() {
    let (state, mut receivers) = all_up(None);

    originate(&state, PREFIX, SUPPLIED).await.unwrap();

    for peer in [IBGP, CONFED] {
        let messages = sent(&state, &mut receivers, peer).await;
        assert_eq!(announced(&messages, PREFIX), global(v6(SUPPLIED)), "{peer}");
    }
    let messages = sent(&state, &mut receivers, EBGP).await;
    assert_eq!(announced(&messages, PREFIX), vec![]);
}

/// RFC 4271 §9.1.2: an unresolvable next hop keeps the route out of the
/// decision process, for external peers too, though they would be sent our own
/// address.
#[tokio::test]
async fn an_unresolvable_next_hop_is_not_advertised_until_it_resolves() {
    let (state, mut receivers) = all_up(Some(LOCAL_V6));
    let recovered = Arc::new(AtomicBool::new(false));
    state
        .write()
        .await
        .set_oracles(Oracle(recovered.clone()), Oracle(recovered.clone()));

    originate(&state, PREFIX, UNRESOLVABLE).await.unwrap();

    assert!(
        state
            .read()
            .await
            .rib
            .loc_rib_v6
            .best(&nlri(PREFIX))
            .is_none()
    );
    for (peer, ..) in PEERS {
        let messages = sent(&state, &mut receivers, peer).await;
        assert_eq!(announced(&messages, PREFIX), vec![], "{peer}");
    }

    recovered.store(true, Ordering::SeqCst);
    state.write().await.on_fib_change();

    let messages = sent(&state, &mut receivers, IBGP).await;
    assert_eq!(announced(&messages, PREFIX), global(v6(UNRESOLVABLE)));
}

/// RFC 4271 §9.1.3: re-originating with a next hop that cannot be used takes
/// the advertised route back.
#[tokio::test]
async fn re_originating_with_an_unusable_next_hop_withdraws() {
    for (local_ipv6, unusable) in [(Some(LOCAL_V6), UNRESOLVABLE), (None, "::")] {
        let (state, mut receivers) = all_up(local_ipv6);
        originate(&state, PREFIX, SUPPLIED).await.unwrap();
        sent(&state, &mut receivers, IBGP).await;

        originate(&state, PREFIX, unusable).await.unwrap();

        let messages = sent(&state, &mut receivers, IBGP).await;
        assert!(withdrawn(&messages, PREFIX), "{unusable}: {messages:?}");
        assert_eq!(announced(&messages, PREFIX), vec![], "{unusable}");
    }
}

/// The table sent to a peer that establishes later follows the same rules.
#[tokio::test]
async fn a_later_session_is_sent_the_same_next_hops() {
    for (local_ipv6, own) in [(Some(LOCAL_V6), global(LOCAL_V6)), (None, vec![])] {
        let (state, mut receivers) = daemon(local_ipv6, &[]);
        let state = Arc::new(RwLock::new(state));
        originate_batch(&state, &[(PREFIX, SUPPLIED), ("2001:db8:2::/48", "::")])
            .await
            .unwrap();

        establish(&mut *state.write().await, IBGP);

        let messages = sent(&state, &mut receivers, IBGP).await;
        assert_eq!(announced(&messages, PREFIX), global(v6(SUPPLIED)));
        assert_eq!(announced(&messages, "2001:db8:2::/48"), own);
    }
}

/// RFC 4760 §3: the next hop in `MP_REACH_NLRI` applies to every prefix listed
/// in it, so a batch with different next hops keeps them apart.
#[tokio::test]
async fn a_batch_keeps_each_routes_next_hop() {
    let (state, mut receivers) = all_up(Some(LOCAL_V6));

    let count = originate_batch(
        &state,
        &[
            (PREFIX, SUPPLIED),
            ("2001:db8:2::/48", OTHER),
            ("2001:db8:3::/48", ""),
            ("2001:db8:4::/48", UNRESOLVABLE),
        ],
    )
    .await
    .unwrap();

    assert_eq!(count, 4);
    let messages = sent(&state, &mut receivers, IBGP).await;
    assert_eq!(announced(&messages, PREFIX), global(v6(SUPPLIED)));
    assert_eq!(announced(&messages, "2001:db8:2::/48"), global(v6(OTHER)));
    assert_eq!(announced(&messages, "2001:db8:3::/48"), global(LOCAL_V6));
    assert_eq!(announced(&messages, "2001:db8:4::/48"), vec![]);
}

/// A next hop that cannot be a `NEXT_HOP` is refused by both RPCs, and a batch
/// holding one originates nothing, whichever family its other entries are.
#[tokio::test]
async fn an_invalid_next_hop_is_refused_and_nothing_is_originated() {
    let (state, mut receivers) = all_up(Some(LOCAL_V6));

    for bad in [
        "none",
        "192.0.2.1",
        "ff02::1",
        "::1",
        "fe80::1",
        "::ffff:192.0.2.1",
    ] {
        let single = originate(&state, PREFIX, bad).await.unwrap_err();
        assert_eq!(single.code(), Code::InvalidArgument, "{bad}");
        assert!(single.message().contains(bad), "{}", single.message());

        let batch = originate_batch(
            &state,
            &[
                ("2001:db8:2::/48", SUPPLIED),
                ("192.0.2.0/24", "192.0.2.1"),
                (PREFIX, bad),
            ],
        )
        .await
        .unwrap_err();
        assert_eq!(batch.code(), Code::InvalidArgument, "{bad}");
    }

    {
        let state = state.read().await;
        assert!(state.rib.originated_routes_v6.is_empty());
        assert!(state.rib.originated_routes.is_empty());
    }
    for (peer, ..) in PEERS {
        assert_eq!(sent(&state, &mut receivers, peer).await, vec![], "{peer}");
    }
}

/// An originated route says what to advertise; it is never a forwarding route.
/// That holds when it is originated and when its next hop comes back, and a
/// route no best path backs any more is removed.
#[tokio::test]
async fn an_originated_route_is_never_installed_in_the_kernel() {
    let (state, _receivers) = all_up(Some(LOCAL_V6));
    let recovered = Arc::new(AtomicBool::new(false));
    let fib = {
        let mut state = state.write().await;
        state.set_oracles(Oracle(recovered.clone()), Oracle(recovered.clone()));
        with_recording_fib(&mut state)
    };

    originate(&state, PREFIX, SUPPLIED).await.unwrap();
    originate(&state, "2001:db8:2::/48", "::").await.unwrap();
    originate(&state, "2001:db8:3::/48", UNRESOLVABLE)
        .await
        .unwrap();
    recovered.store(true, Ordering::SeqCst);
    state.write().await.on_fib_change();
    recovered.store(false, Ordering::SeqCst);
    state.write().await.on_fib_change();

    let changes = fib.v6.lock().unwrap().clone();
    assert!(
        changes
            .iter()
            .all(|c| !matches!(c, BestPathChange::Announced(..))),
        "{changes:?}"
    );
    assert!(
        changes.contains(&BestPathChange::Withdrawn(nlri("2001:db8:3::/48"))),
        "{changes:?}"
    );
}

fn learned(prefix: &str) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
            PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6(v6(OTHER)),
                prefixes: vec![Prefix::V6(nlri(prefix))],
            }),
        ],
        announced: vec![],
    }
}

/// A daemon that has installed the external peer's route for [`PREFIX`], with
/// [`UNRESOLVABLE`] resolving once the flag is set.
async fn with_installed_learned_route() -> (
    Arc<RwLock<DaemonState>>,
    Receivers,
    Arc<RecordingFib>,
    Arc<AtomicBool>,
) {
    let (state, receivers) = all_up(Some(LOCAL_V6));
    let recovered = Arc::new(AtomicBool::new(false));
    let fib = {
        let mut state = state.write().await;
        state.set_oracles(Oracle(recovered.clone()), Oracle(recovered.clone()));
        let fib = with_recording_fib(&mut state);
        assert!(
            state
                .on_route_update(IpAddr::V4(EBGP), learned(PREFIX))
                .is_none()
        );
        fib
    };
    let installed = std::mem::take(&mut *fib.v6.lock().unwrap());
    assert!(
        matches!(installed[..], [BestPathChange::Announced(..)]),
        "precondition: {installed:?}"
    );
    (state, receivers, fib, recovered)
}

/// RFC 4271 §9.1.2: "care must be taken to ensure that existing routes to the
/// same destination that are now considered invalid are removed from the
/// Routing Table". An originated route that wins is not installed, so the
/// learned route it displaced has to go.
#[tokio::test]
async fn an_originated_winner_removes_the_learned_kernel_route() {
    for next_hop in ["", "::", SUPPLIED] {
        let (state, _receivers, fib, _) = with_installed_learned_route().await;

        originate(&state, PREFIX, next_hop).await.unwrap();

        assert_eq!(
            *fib.v6.lock().unwrap(),
            [BestPathChange::Withdrawn(nlri(PREFIX))],
            "{next_hop:?}"
        );
    }
}

/// The same when the originated route only wins once its next hop resolves.
/// Withdrawing it puts the learned route back.
#[tokio::test]
async fn an_originated_route_that_wins_on_recovery_removes_the_learned_kernel_route() {
    let (state, _receivers, fib, recovered) = with_installed_learned_route().await;
    originate(&state, PREFIX, UNRESOLVABLE).await.unwrap();
    assert_eq!(*fib.v6.lock().unwrap(), [], "the learned route still wins");

    recovered.store(true, Ordering::SeqCst);
    state.write().await.on_fib_change();

    assert_eq!(
        std::mem::take(&mut *fib.v6.lock().unwrap()),
        [BestPathChange::Withdrawn(nlri(PREFIX))]
    );

    state
        .write()
        .await
        .withdraw_originated_route_v6(nlri(PREFIX));

    let restored = fib.v6.lock().unwrap().clone();
    assert!(
        matches!(
            &restored[..],
            [BestPathChange::Announced(_, route)] if route.next_hop == Some(NextHop::V6(v6(OTHER)))
        ),
        "{restored:?}"
    );
}
