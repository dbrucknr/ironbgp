// daemon/originated_next_hop_setting_tests.rs — what a peer is sent as the
// NEXT_HOP of a route this speaker originated (issue #280, ADR-018).
//
// RFC 4271 §5.1.3, read from the RFC text:
//
// - external peer one hop away: a locally originated route may carry a "third
//   party" next hop only "provided that peer X shares a common subnet with
//   this address"; "By default (if none of the above conditions apply), the
//   BGP speaker SHOULD use the IP address of the interface that the speaker
//   uses to establish the BGP connection to peer X". Both are `SHOULD`/`can`,
//   so preserving the given next hop is a configured deviation, and the
//   default must stay the rewrite.
// - internal peer: "if the route is not locally originated, the BGP speaker
//   SHOULD NOT modify the NEXT_HOP"; for a locally originated route it
//   "SHOULD use the interface address of the router through which the
//   announced network is reachable".
// - "A route originated by a BGP speaker SHALL NOT be advertised to a peer
//   using an address of that peer as NEXT_HOP." That binds the preserved path
//   as much as the default one.
//
// RFC 2545 §3: an IPv6 next hop is "the global IPv6 address of the next hop";
// RFC 4760 §3 gives MP_REACH_NLRI's next hop the rules of NEXT_HOP.
//
// The expected values below come from those clauses and from the setting's
// documented meaning, not from what the code returned.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use ironbgp_rib::oracle::NextHopOracle;
use ironbgp_session::message::{Capability, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AfiSafi, NextHop, Nlri, PeerType};
use tokio::sync::{RwLock, mpsc};
use tonic::{Code, Request};

use super::tests::make_state_configured;
use super::{DaemonState, HashMap};
use crate::config::OriginatedNextHop::{Preserve, Rewrite};
use crate::grpc::origination_service;
use crate::proto::{
    self, NextHopRequirement, OriginateRouteRequest, OriginateRoutesRequest,
    origination_service_server::OriginationService,
};

type Receivers = HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>;

const LOCAL_AS: u32 = 65001;

/// An eBGP peer that rewrites (the default).
const EBGP_REWRITE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
/// An eBGP peer configured to preserve, for both families.
const EBGP_PRESERVE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
/// An eBGP peer that preserves IPv4 only.
const EBGP_PRESERVE_V4_ONLY: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 6));
const IBGP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3));
/// An iBGP peer with `next_hop_self`.
const IBGP_NHS: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7));
/// An iBGP peer with `next_hop_self` and `preserve`.
const IBGP_NHS_PRESERVE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 8));

const PEERS: [(IpAddr, PeerType, u32); 6] = [
    (EBGP_REWRITE, PeerType::External, 65002),
    (EBGP_PRESERVE, PeerType::External, 65005),
    (EBGP_PRESERVE_V4_ONLY, PeerType::External, 65006),
    (IBGP, PeerType::Internal, LOCAL_AS),
    (IBGP_NHS, PeerType::Internal, LOCAL_AS),
    (IBGP_NHS_PRESERVE, PeerType::Internal, LOCAL_AS),
];

/// The daemon's end of every session. Not its router ID (10.0.0.1).
const SESSION_LOCAL_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 9);
const LOCAL_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0xff);

/// An address on no peer's subnet: a "third party" next hop toward each of
/// them, which §5.1.3 allows only with a shared subnet.
const THIRD_PARTY_V4: &str = "192.0.2.99";
const THIRD_PARTY_V6: &str = "2001:db8:ffff::99";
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

/// The daemon built the way a config file builds it: the settings are
/// `PeerConfig` fields.
fn daemon(
    local_ipv6: Option<Ipv6Addr>,
    established: &[IpAddr],
) -> (Arc<RwLock<DaemonState>>, Receivers) {
    let (mut state, mut receivers) = make_state_configured(
        LOCAL_AS,
        &PEERS.map(|(ip, _, asn)| (ip, asn)),
        |peer| match peer.address {
            a if a == EBGP_PRESERVE => {
                peer.originated_next_hop_v4 = Preserve;
                peer.originated_next_hop_v6 = Preserve;
            }
            a if a == EBGP_PRESERVE_V4_ONLY => peer.originated_next_hop_v4 = Preserve,
            a if a == IBGP_NHS => peer.next_hop_self = true,
            a if a == IBGP_NHS_PRESERVE => {
                peer.next_hop_self = true;
                peer.originated_next_hop_v4 = Preserve;
                peer.originated_next_hop_v6 = Preserve;
            }
            _ => {}
        },
    );
    state.set_oracles(AllReachable, AllReachable);
    Arc::make_mut(&mut state.rib).local_ipv6 = local_ipv6;
    for &peer in established {
        establish(&mut state, peer);
    }
    drain(&mut state, &mut receivers);
    (Arc::new(RwLock::new(state)), receivers)
}

fn establish(state: &mut DaemonState, peer: IpAddr) {
    let (_, peer_type, asn) = PEERS.into_iter().find(|(ip, ..)| *ip == peer).unwrap();
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    let IpAddr::V4(bgp_id) = peer else {
        unreachable!("an IPv4 session")
    };
    state.on_established(
        peer,
        bgp_id,
        peer_type,
        asn,
        90,
        &caps,
        Some(IpAddr::V4(SESSION_LOCAL_V4)),
    );
}

fn drain(state: &mut DaemonState, receivers: &mut Receivers) {
    state.flush_pending();
    for receiver in receivers.values_mut() {
        while receiver.try_recv().is_ok() {}
    }
}

fn all_up(local_ipv6: Option<Ipv6Addr>) -> (Arc<RwLock<DaemonState>>, Receivers) {
    daemon(local_ipv6, &PEERS.map(|(ip, ..)| ip))
}

fn request(prefix: &str, next_hop: &str, requirement: NextHopRequirement) -> OriginateRouteRequest {
    OriginateRouteRequest {
        prefix: prefix.to_owned(),
        next_hop: next_hop.to_owned(),
        origin: proto::Origin::Igp as i32,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: requirement as i32,
        expect_daemon_instance_id: None,
    }
}

async fn originate(
    state: &Arc<RwLock<DaemonState>>,
    prefix: &str,
    next_hop: &str,
    requirement: NextHopRequirement,
) -> Result<proto::OriginateRouteResponse, tonic::Status> {
    origination_service(Arc::clone(state))
        .originate_route(Request::new(request(prefix, next_hop, requirement)))
        .await
        .map(tonic::Response::into_inner)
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

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

const POLICY: NextHopRequirement = NextHopRequirement::ExportPolicy;
const EXACT: NextHopRequirement = NextHopRequirement::Exact;

// ── The default stays the rewrite ────────────────────────────────────────────

/// §5.1.3, external peer, default: a third-party next hop needs a shared
/// subnet the daemon cannot show, so "SHOULD use the IP address of the
/// interface that the speaker uses to establish the BGP connection". Same for
/// IPv6 (RFC 4760 §3).
#[tokio::test]
async fn by_default_an_ebgp_peer_is_sent_our_own_address() {
    let (state, mut receivers) = all_up(Some(LOCAL_V6));
    originate(&state, PREFIX_V4, THIRD_PARTY_V4, POLICY)
        .await
        .unwrap();
    originate(&state, PREFIX_V6, THIRD_PARTY_V6, POLICY)
        .await
        .unwrap();

    let messages = sent(&state, &mut receivers, EBGP_REWRITE).await;
    assert_eq!(
        announced(&messages, PREFIX_V4),
        vec![IpAddr::V4(SESSION_LOCAL_V4)]
    );
    assert_eq!(announced(&messages, PREFIX_V6), vec![IpAddr::V6(LOCAL_V6)]);
}

/// §5.1.3, internal peer: the next hop of a locally originated route is the
/// address of the router through which the network is reachable, not our own.
#[tokio::test]
async fn by_default_an_ibgp_peer_is_sent_the_given_next_hop() {
    let (state, mut receivers) = all_up(Some(LOCAL_V6));
    originate(&state, PREFIX_V4, THIRD_PARTY_V4, POLICY)
        .await
        .unwrap();
    originate(&state, PREFIX_V6, THIRD_PARTY_V6, POLICY)
        .await
        .unwrap();

    let messages = sent(&state, &mut receivers, IBGP).await;
    assert_eq!(announced(&messages, PREFIX_V4), vec![ip(THIRD_PARTY_V4)]);
    assert_eq!(announced(&messages, PREFIX_V6), vec![ip(THIRD_PARTY_V6)]);
}

// ── The setting ──────────────────────────────────────────────────────────────

/// The setting is per peer and per address family: one peer keeps the given
/// next hop for IPv4 and is still rewritten for IPv6.
#[tokio::test]
async fn preserve_is_per_peer_and_per_family() {
    let (state, mut receivers) = all_up(Some(LOCAL_V6));
    originate(&state, PREFIX_V4, THIRD_PARTY_V4, POLICY)
        .await
        .unwrap();
    originate(&state, PREFIX_V6, THIRD_PARTY_V6, POLICY)
        .await
        .unwrap();

    let both = sent(&state, &mut receivers, EBGP_PRESERVE).await;
    assert_eq!(announced(&both, PREFIX_V4), vec![ip(THIRD_PARTY_V4)]);
    assert_eq!(announced(&both, PREFIX_V6), vec![ip(THIRD_PARTY_V6)]);

    let v4_only = sent(&state, &mut receivers, EBGP_PRESERVE_V4_ONLY).await;
    assert_eq!(announced(&v4_only, PREFIX_V4), vec![ip(THIRD_PARTY_V4)]);
    assert_eq!(announced(&v4_only, PREFIX_V6), vec![IpAddr::V6(LOCAL_V6)]);

    let rewriting = sent(&state, &mut receivers, EBGP_REWRITE).await;
    assert_eq!(
        announced(&rewriting, PREFIX_V4),
        vec![IpAddr::V4(SESSION_LOCAL_V4)]
    );
}

/// A preserving eBGP peer needs no `local_ipv6`: nothing is rewritten, so no
/// address of ours is needed (RFC 4271 §5.1.3 gives it only as the default).
#[tokio::test]
async fn preserve_does_not_need_a_local_ipv6() {
    let (state, mut receivers) = all_up(None);
    originate(&state, PREFIX_V6, THIRD_PARTY_V6, POLICY)
        .await
        .unwrap();

    let preserving = sent(&state, &mut receivers, EBGP_PRESERVE).await;
    assert_eq!(announced(&preserving, PREFIX_V6), vec![ip(THIRD_PARTY_V6)]);
    let rewriting = sent(&state, &mut receivers, EBGP_REWRITE).await;
    assert_eq!(announced(&rewriting, PREFIX_V6), Vec::<IpAddr>::new());
}

/// `next_hop_self` rewrites an iBGP peer's next hop; `preserve` for an
/// originated route overrides it for that peer only.
#[tokio::test]
async fn preserve_overrides_next_hop_self_for_originated_routes() {
    let (state, mut receivers) = all_up(Some(LOCAL_V6));
    originate(&state, PREFIX_V4, THIRD_PARTY_V4, POLICY)
        .await
        .unwrap();

    let nhs = sent(&state, &mut receivers, IBGP_NHS).await;
    assert_eq!(
        announced(&nhs, PREFIX_V4),
        vec![IpAddr::V4(SESSION_LOCAL_V4)]
    );
    let both = sent(&state, &mut receivers, IBGP_NHS_PRESERVE).await;
    assert_eq!(announced(&both, PREFIX_V4), vec![ip(THIRD_PARTY_V4)]);
}

/// §5.1.3: "A route originated by a BGP speaker SHALL NOT be advertised to a
/// peer using an address of that peer as NEXT_HOP." Preserving does not
/// suspend it: the preserving peer is sent our own address, not its own.
#[tokio::test]
async fn preserve_never_sends_a_peer_its_own_address() {
    let (state, mut receivers) = all_up(Some(LOCAL_V6));
    originate(&state, PREFIX_V4, &EBGP_PRESERVE.to_string(), POLICY)
        .await
        .unwrap();

    let own_peer = sent(&state, &mut receivers, EBGP_PRESERVE).await;
    assert_eq!(
        announced(&own_peer, PREFIX_V4),
        vec![IpAddr::V4(SESSION_LOCAL_V4)]
    );
    // Another peer's address is a valid next hop for the rest.
    let other = sent(&state, &mut receivers, EBGP_PRESERVE_V4_ONLY).await;
    assert_eq!(announced(&other, PREFIX_V4), vec![EBGP_PRESERVE]);
}

/// The setting is about originated routes. A route learned from a peer is
/// still rewritten toward an eBGP peer that preserves (§5.1.3 default).
#[tokio::test]
async fn preserve_does_not_touch_learned_routes() {
    use ironbgp_session::message::UpdateMessage as Update;
    let (state, mut receivers) = all_up(Some(LOCAL_V6));
    {
        let mut state = state.write().await;
        state.on_route_update(
            EBGP_REWRITE,
            Update {
                withdrawn: vec![],
                attributes: vec![
                    PathAttribute::Origin(ironbgp_types::Origin::Igp),
                    PathAttribute::AsPath(ironbgp_types::AsPath::from_sequence(vec![
                        ironbgp_types::Asn::new(65002),
                    ])),
                    PathAttribute::NextHop(Ipv4Addr::new(10, 0, 0, 2)),
                ],
                announced: vec!["203.0.113.0/24".parse().unwrap()],
            },
        );
    }

    let messages = sent(&state, &mut receivers, EBGP_PRESERVE).await;
    assert_eq!(
        announced(&messages, "203.0.113.0/24"),
        vec![IpAddr::V4(SESSION_LOCAL_V4)]
    );
}

// ── EXACT ────────────────────────────────────────────────────────────────────

/// An EXACT request that an established peer would be sent differently is
/// refused before anything is committed (ADR-018), naming the peers.
#[tokio::test]
async fn exact_is_refused_when_an_ebgp_peer_would_rewrite() {
    let (state, mut receivers) = all_up(Some(LOCAL_V6));

    let status = originate(&state, PREFIX_V4, THIRD_PARTY_V4, EXACT)
        .await
        .expect_err("a rewriting eBGP peer cannot be sent the required next hop");

    assert_eq!(status.code(), Code::FailedPrecondition);
    let message = status.message();
    assert!(message.contains(&EBGP_REWRITE.to_string()), "{message}");
    assert!(message.contains(&IBGP_NHS.to_string()), "{message}");
    assert!(message.contains(THIRD_PARTY_V4), "{message}");
    assert!(message.contains("originated_next_hop_v4"), "{message}");
    for peer in [
        EBGP_PRESERVE,
        EBGP_PRESERVE_V4_ONLY,
        IBGP,
        IBGP_NHS_PRESERVE,
    ] {
        assert!(
            !message.contains(&format!("{peer} (")),
            "{peer} is fine: {message}"
        );
    }
    // Nothing was committed, so nothing was sent and nothing is listed.
    {
        let state = state.read().await;
        assert!(state.rib.originated_routes.is_empty());
        assert!(state.rib.loc_rib.is_empty());
    }
    for peer in PEERS.map(|(ip, ..)| ip) {
        let messages = sent(&state, &mut receivers, peer).await;
        assert_eq!(
            announced(&messages, PREFIX_V4),
            Vec::<IpAddr>::new(),
            "{peer}"
        );
    }
}

/// When every peer that would get the route keeps the next hop, EXACT
/// succeeds, every peer is sent exactly it, and the response says so.
#[tokio::test]
async fn exact_succeeds_when_every_peer_is_sent_the_next_hop() {
    let (state, mut receivers) = daemon(
        Some(LOCAL_V6),
        &[
            EBGP_PRESERVE,
            EBGP_PRESERVE_V4_ONLY,
            IBGP,
            IBGP_NHS_PRESERVE,
        ],
    );

    let response = originate(&state, PREFIX_V4, THIRD_PARTY_V4, EXACT)
        .await
        .unwrap();

    let reported: Vec<(String, String)> = response
        .advertised_next_hops
        .iter()
        .map(|a| (a.peer_address.clone(), a.next_hop.clone()))
        .collect();
    let expected: Vec<(String, String)> = [
        IBGP,
        EBGP_PRESERVE,
        EBGP_PRESERVE_V4_ONLY,
        IBGP_NHS_PRESERVE,
    ]
    .iter()
    .map(|peer| (peer.to_string(), THIRD_PARTY_V4.to_owned()))
    .collect();
    assert_eq!(reported, expected, "sorted by peer address");
    for peer in [
        EBGP_PRESERVE,
        EBGP_PRESERVE_V4_ONLY,
        IBGP,
        IBGP_NHS_PRESERVE,
    ] {
        let messages = sent(&state, &mut receivers, peer).await;
        assert_eq!(
            announced(&messages, PREFIX_V4),
            vec![ip(THIRD_PARTY_V4)],
            "{peer}"
        );
    }
}

/// §5.1.3's SHALL NOT, on the EXACT path: the required next hop is a peer's
/// own address, so the request is refused, not answered with a substitute.
#[tokio::test]
async fn exact_with_a_peers_own_address_is_refused() {
    let (state, _receivers) = daemon(Some(LOCAL_V6), &[EBGP_PRESERVE, IBGP]);

    let status = originate(&state, PREFIX_V4, &EBGP_PRESERVE.to_string(), EXACT)
        .await
        .expect_err("the peer's own address cannot be sent to that peer");

    assert_eq!(status.code(), Code::FailedPrecondition);
    assert!(
        status
            .message()
            .contains(&format!("{EBGP_PRESERVE} (ebgp)")),
        "{}",
        status.message()
    );
    assert!(state.read().await.rib.originated_routes.is_empty());
}

/// A peer whose export policy keeps the route from it is sent nothing, so it
/// is not a reason to refuse.
#[tokio::test]
async fn exact_ignores_a_peer_that_export_policy_excludes() {
    let (state, mut receivers) = daemon(Some(LOCAL_V6), &[EBGP_PRESERVE, EBGP_REWRITE]);
    state
        .write()
        .await
        .set_export_default(EBGP_REWRITE, ironbgp_policy::DefaultAction::Reject);

    originate(&state, PREFIX_V4, THIRD_PARTY_V4, EXACT)
        .await
        .unwrap();

    let messages = sent(&state, &mut receivers, EBGP_PRESERVE).await;
    assert_eq!(announced(&messages, PREFIX_V4), vec![ip(THIRD_PARTY_V4)]);
    let messages = sent(&state, &mut receivers, EBGP_REWRITE).await;
    assert_eq!(announced(&messages, PREFIX_V4), Vec::<IpAddr>::new());
}

/// After a successful EXACT, a session that comes up later and would be sent
/// another next hop is not sent the route at all; a preserving one is.
#[tokio::test]
async fn exact_is_never_sent_with_another_next_hop_to_a_later_session() {
    let (state, mut receivers) = daemon(Some(LOCAL_V6), &[EBGP_PRESERVE]);
    originate(&state, PREFIX_V4, THIRD_PARTY_V4, EXACT)
        .await
        .unwrap();

    {
        let mut state = state.write().await;
        establish(&mut state, EBGP_REWRITE);
        establish(&mut state, EBGP_PRESERVE_V4_ONLY);
    }

    let rewriting = sent(&state, &mut receivers, EBGP_REWRITE).await;
    assert_eq!(announced(&rewriting, PREFIX_V4), Vec::<IpAddr>::new());
    let preserving = sent(&state, &mut receivers, EBGP_PRESERVE_V4_ONLY).await;
    assert_eq!(announced(&preserving, PREFIX_V4), vec![ip(THIRD_PARTY_V4)]);
}

/// A policy change that would route the EXACT route to a rewriting peer
/// withholds it rather than sending the rewritten one.
#[tokio::test]
async fn exact_is_withheld_when_a_later_policy_change_opens_a_rewriting_peer() {
    let (state, mut receivers) = daemon(Some(LOCAL_V6), &[EBGP_REWRITE, EBGP_PRESERVE]);
    state
        .write()
        .await
        .set_export_default(EBGP_REWRITE, ironbgp_policy::DefaultAction::Reject);
    originate(&state, PREFIX_V4, THIRD_PARTY_V4, EXACT)
        .await
        .unwrap();
    drain(&mut *state.write().await, &mut receivers);

    state
        .write()
        .await
        .set_export_default(EBGP_REWRITE, ironbgp_policy::DefaultAction::Accept);

    let messages = sent(&state, &mut receivers, EBGP_REWRITE).await;
    assert_eq!(announced(&messages, PREFIX_V4), Vec::<IpAddr>::new());
}

/// A batch with one entry that cannot be honoured originates none of them.
#[tokio::test]
async fn a_batch_with_an_unmet_exact_entry_originates_nothing() {
    let (state, _receivers) = daemon(Some(LOCAL_V6), &[EBGP_PRESERVE, EBGP_REWRITE]);
    state
        .write()
        .await
        .set_export_default(EBGP_REWRITE, ironbgp_policy::DefaultAction::Accept);

    let status = origination_service(Arc::clone(&state))
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: vec![
                request("203.0.113.0/24", "10.99.0.1", POLICY),
                request(PREFIX_V4, THIRD_PARTY_V4, EXACT),
            ],
            expect_daemon_instance_id: None,
        }))
        .await
        .expect_err("the second entry cannot be honoured toward the rewriting peer");

    assert_eq!(status.code(), Code::FailedPrecondition);
    let state = state.read().await;
    assert!(state.rib.originated_routes.is_empty(), "all or nothing");
}

/// #281 (ADR-064): a batch whose `EXACT` entries are judged over several holds
/// of the read lock is still refused whole when only its last entry cannot be
/// honoured: every entry is judged before any is applied. 5,000 entries is
/// more than one hold judges (4,096), so the unmet one is judged in a later
/// hold than the first.
#[tokio::test]
async fn a_batch_judged_over_several_holds_with_its_last_entry_unmet_originates_nothing() {
    let (state, _receivers) = daemon(Some(LOCAL_V6), &[EBGP_PRESERVE]);
    let tracing = crate::lock_timing::trace::start(&state);
    let mut routes: Vec<_> = (0..5_000_u32)
        .map(|i| {
            let prefix = format!("{}/32", Ipv4Addr::from(0x6440_0000 + i));
            request(&prefix, THIRD_PARTY_V4, EXACT)
        })
        .collect();
    // RFC 4271 §5.1.3: an originated route "SHALL NOT be advertised to a peer
    // using an address of that peer as NEXT_HOP", so this one cannot be
    // honoured toward the preserving peer.
    routes.push(request(PREFIX_V4, &EBGP_PRESERVE.to_string(), EXACT));

    let status = batch(&state, routes)
        .await
        .expect_err("the last entry cannot be honoured");

    assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
    let checks = tracing
        .holds()
        .iter()
        .filter(|h| h.kind == "grpc_originate_batch_check")
        .count();
    assert!(checks >= 2, "precondition: judged in {checks} holds");
    assert!(
        state.read().await.rib.originated_routes.is_empty(),
        "all or nothing"
    );
}

/// Runs a batch and returns the status.
async fn batch(
    state: &Arc<RwLock<DaemonState>>,
    routes: Vec<OriginateRouteRequest>,
) -> Result<proto::OriginateRoutesResponse, tonic::Status> {
    origination_service(Arc::clone(state))
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes,
            expect_daemon_instance_id: None,
        }))
        .await
        .map(tonic::Response::into_inner)
}

/// Two entries for one prefix that differ would share one local-origin slot:
/// the later one would replace the earlier after the earlier was validated.
/// So the batch is refused whole, whether the conflict is EXACT against the
/// default, EXACT against EXACT, or only a host-bit alias of the same prefix,
/// in either family.
#[tokio::test]
async fn a_batch_with_conflicting_entries_for_one_prefix_originates_nothing() {
    let cases: [(&str, [OriginateRouteRequest; 2]); 5] = [
        (
            "EXACT then the default, host-bit alias",
            [
                request(PREFIX_V4, THIRD_PARTY_V4, EXACT),
                request("198.51.100.42/24", "192.0.2.100", POLICY),
            ],
        ),
        (
            "EXACT then EXACT, another next hop",
            [
                request(PREFIX_V4, THIRD_PARTY_V4, EXACT),
                request(PREFIX_V4, "192.0.2.100", EXACT),
            ],
        ),
        (
            "same next hop, only the requirement differs",
            [
                request(PREFIX_V4, THIRD_PARTY_V4, EXACT),
                request(PREFIX_V4, THIRD_PARTY_V4, POLICY),
            ],
        ),
        (
            "IPv6, host-bit alias, another next hop",
            [
                request(PREFIX_V6, THIRD_PARTY_V6, EXACT),
                request("2001:db8:1::1/48", "2001:db8:ffff::100", EXACT),
            ],
        ),
        (
            "other attributes differ",
            [
                OriginateRouteRequest {
                    med: Some(10),
                    ..request(PREFIX_V4, THIRD_PARTY_V4, POLICY)
                },
                request(PREFIX_V4, THIRD_PARTY_V4, POLICY),
            ],
        ),
    ];
    for (case, entries) in cases {
        // Every entry on its own would be honoured: only preserving peers.
        let (state, mut receivers) = daemon(Some(LOCAL_V6), &[EBGP_PRESERVE]);
        let mut routes = vec![request("203.0.113.0/24", "10.99.0.1", POLICY)];
        routes.extend(entries);

        let status = batch(&state, routes)
            .await
            .expect_err(&format!("{case}: conflicting entries"));

        assert_eq!(status.code(), Code::InvalidArgument, "{case}");
        assert!(
            status.message().contains("routes[1] and routes[2]"),
            "{case}: {}",
            status.message()
        );
        {
            let state = state.read().await;
            assert!(state.rib.originated_routes.is_empty(), "{case}");
            assert!(state.rib.originated_routes_v6.is_empty(), "{case}");
        }
        let messages = sent(&state, &mut receivers, EBGP_PRESERVE).await;
        assert!(messages.is_empty(), "{case}: nothing was sent");
    }
}

/// What `OriginateRoutes` answers with: the count and the persistence class,
/// and nothing per route or per peer, so its size does not grow with the batch
/// or the peers (ADR-061, #461).
fn count_only(count: u32) -> proto::OriginateRoutesResponse {
    proto::OriginateRoutesResponse {
        count,
        persistence: proto::Persistence::Ephemeral as i32,
        ..proto::OriginateRoutesResponse::default()
    }
}

/// Each originated prefix with what each peer has for it, as
/// `ListOriginatedRoutes` reports it (IPv4 first, then IPv6).
async fn listed(state: &Arc<RwLock<DaemonState>>) -> Vec<(String, Vec<(String, String)>)> {
    origination_service(Arc::clone(state))
        .list_originated_routes(Request::new(proto::ListOriginatedRoutesRequest::default()))
        .await
        .unwrap()
        .into_inner()
        .routes
        .into_iter()
        .map(|r| {
            (
                r.prefix,
                r.advertised_next_hops
                    .into_iter()
                    .map(|a| (a.peer_address, a.next_hop))
                    .collect(),
            )
        })
        .collect()
}

/// The same route given twice, literally or with host bits set, is one route:
/// accepted, counted per entry, and listed once with the one next hop.
#[tokio::test]
async fn a_batch_repeating_one_route_is_accepted() {
    let (state, mut receivers) = daemon(Some(LOCAL_V6), &[EBGP_PRESERVE]);

    let response = batch(
        &state,
        vec![
            request(PREFIX_V4, THIRD_PARTY_V4, EXACT),
            request(PREFIX_V4, THIRD_PARTY_V4, EXACT),
            request("198.51.100.42/24", THIRD_PARTY_V4, EXACT),
            request(PREFIX_V6, THIRD_PARTY_V6, EXACT),
            request("2001:db8:1::1/48", THIRD_PARTY_V6, EXACT),
        ],
    )
    .await
    .unwrap();

    assert_eq!(response, count_only(5));
    let peer = EBGP_PRESERVE.to_string();
    assert_eq!(
        listed(&state).await,
        vec![
            (
                PREFIX_V4.to_owned(),
                vec![(peer.clone(), THIRD_PARTY_V4.to_owned())]
            ),
            (
                PREFIX_V6.to_owned(),
                vec![(peer, THIRD_PARTY_V6.to_owned())]
            ),
        ]
    );
    let messages = sent(&state, &mut receivers, EBGP_PRESERVE).await;
    assert_eq!(announced(&messages, PREFIX_V4), vec![ip(THIRD_PARTY_V4)]);
    assert_eq!(announced(&messages, PREFIX_V6), vec![ip(THIRD_PARTY_V6)]);
}

/// A batch is answered with its count alone, however many peers have its
/// routes; what each peer has for each prefix is read from the listing.
#[tokio::test]
async fn a_batch_is_answered_with_its_count_and_listed_per_peer() {
    let (state, _receivers) = daemon(Some(LOCAL_V6), &[EBGP_PRESERVE, EBGP_REWRITE]);

    let response = origination_service(Arc::clone(&state))
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: vec![
                request(PREFIX_V6, THIRD_PARTY_V6, POLICY),
                request(PREFIX_V4, THIRD_PARTY_V4, POLICY),
            ],
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap()
        .into_inner();

    assert_eq!(response, count_only(2));
    let pair = |peer: &str, next_hop: &str| (peer.to_owned(), next_hop.to_owned());
    assert_eq!(
        listed(&state).await,
        vec![
            (
                PREFIX_V4.to_owned(),
                vec![
                    pair("10.0.0.2", "10.0.0.9"),
                    pair("10.0.0.5", THIRD_PARTY_V4)
                ]
            ),
            (
                PREFIX_V6.to_owned(),
                vec![
                    pair("10.0.0.2", "2001:db8::ff"),
                    pair("10.0.0.5", THIRD_PARTY_V6)
                ]
            ),
        ]
    );
}

/// Without EXACT a successful call can mean a different next hop; the
/// response is how a caller sees that, and ListOriginatedRoutes repeats it.
#[tokio::test]
async fn the_response_and_the_listing_report_what_each_peer_was_sent() {
    let (state, _receivers) = daemon(Some(LOCAL_V6), &[EBGP_REWRITE, EBGP_PRESERVE, IBGP]);

    let response = originate(&state, PREFIX_V4, THIRD_PARTY_V4, POLICY)
        .await
        .unwrap();

    let seen = |list: &[proto::AdvertisedNextHop]| -> Vec<(String, String)> {
        list.iter()
            .map(|a| (a.peer_address.clone(), a.next_hop.clone()))
            .collect()
    };
    let expected = vec![
        (EBGP_REWRITE.to_string(), SESSION_LOCAL_V4.to_string()),
        (IBGP.to_string(), THIRD_PARTY_V4.to_owned()),
        (EBGP_PRESERVE.to_string(), THIRD_PARTY_V4.to_owned()),
    ];
    assert_eq!(seen(&response.advertised_next_hops), expected);

    let listed = origination_service(Arc::clone(&state))
        .list_originated_routes(Request::new(proto::ListOriginatedRoutesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let [route] = listed.routes.as_slice() else {
        panic!("one route: {listed:?}")
    };
    assert_eq!(route.next_hop, THIRD_PARTY_V4, "as originated");
    assert!(!route.next_hop_required);
    assert_eq!(seen(&route.advertised_next_hops), expected);

    // The paged form reads it too.
    let paged = origination_service(Arc::clone(&state))
        .list_originated_routes(Request::new(proto::ListOriginatedRoutesRequest {
            page_size: 10,
            page_token: String::new(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(seen(&paged.routes[0].advertised_next_hops), expected);
}

#[tokio::test]
async fn the_listing_says_which_routes_require_their_next_hop() {
    let (state, _receivers) = daemon(Some(LOCAL_V6), &[EBGP_PRESERVE]);
    originate(&state, PREFIX_V4, THIRD_PARTY_V4, EXACT)
        .await
        .unwrap();

    let listed = origination_service(Arc::clone(&state))
        .list_originated_routes(Request::new(proto::ListOriginatedRoutesRequest::default()))
        .await
        .unwrap()
        .into_inner();

    assert!(listed.routes[0].next_hop_required);
}

// ── Requests that cannot be exact ────────────────────────────────────────────

/// "" and "::" mean this speaker, whose address differs per peer: there is no
/// one next hop to require.
#[tokio::test]
async fn exact_needs_an_address() {
    let (state, _receivers) = all_up(Some(LOCAL_V6));
    for next_hop in ["", "::"] {
        let status = originate(&state, PREFIX_V6, next_hop, EXACT)
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{next_hop:?}");
    }
    let status = originate(&state, PREFIX_V4, "0.0.0.0", EXACT)
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
}

#[tokio::test]
async fn an_unknown_requirement_is_refused_not_read_as_the_default() {
    let (state, _receivers) = all_up(Some(LOCAL_V6));
    let status = origination_service(Arc::clone(&state))
        .originate_route(Request::new(OriginateRouteRequest {
            next_hop_requirement: 77,
            ..request(PREFIX_V4, THIRD_PARTY_V4, POLICY)
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
}

// ── IPv6 ─────────────────────────────────────────────────────────────────────

/// RFC 2545 §3 / RFC 4760 §3, EXACT toward IPv6 peers: refused while an eBGP
/// peer would be sent `local_ipv6`, accepted once it preserves.
#[tokio::test]
async fn exact_ipv6_follows_the_ipv6_setting_not_the_ipv4_one() {
    // EBGP_PRESERVE_V4_ONLY preserves IPv4 only, so an IPv6 EXACT is refused
    // while it is up, though the same peer would pass for IPv4.
    let (state, _receivers) = daemon(Some(LOCAL_V6), &[EBGP_PRESERVE_V4_ONLY]);
    let status = originate(&state, PREFIX_V6, THIRD_PARTY_V6, EXACT)
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
    assert!(
        status.message().contains("originated_next_hop_v6"),
        "{}",
        status.message()
    );
    originate(&state, PREFIX_V4, THIRD_PARTY_V4, EXACT)
        .await
        .unwrap();

    let (state, mut receivers) = daemon(Some(LOCAL_V6), &[EBGP_PRESERVE]);
    originate(&state, PREFIX_V6, THIRD_PARTY_V6, EXACT)
        .await
        .unwrap();
    let messages = sent(&state, &mut receivers, EBGP_PRESERVE).await;
    assert_eq!(announced(&messages, PREFIX_V6), vec![ip(THIRD_PARTY_V6)]);
}

/// §5.1.3's SHALL NOT for IPv6: the required next hop is the peer's address
/// (here the session of an IPv6 peer).
#[tokio::test]
async fn exact_ipv6_with_a_peers_own_session_address_is_refused() {
    let v6_peer: IpAddr = "2001:db8::3".parse().unwrap();
    let (mut state, _receivers) = make_state_configured(LOCAL_AS, &[(v6_peer, LOCAL_AS)], |peer| {
        peer.originated_next_hop_v6 = Preserve;
    });
    state.set_oracles(AllReachable, AllReachable);
    Arc::make_mut(&mut state.rib).local_ipv6 = Some(LOCAL_V6);
    state.on_established(
        v6_peer,
        Ipv4Addr::new(10, 0, 0, 77),
        PeerType::Internal,
        LOCAL_AS,
        90,
        &[Capability::MultiProtocol(AfiSafi::IPV6_UNICAST)],
        Some(IpAddr::V6(LOCAL_V6)),
    );
    let state = Arc::new(RwLock::new(state));

    let status = originate(&state, PREFIX_V6, &v6_peer.to_string(), EXACT)
        .await
        .unwrap_err();

    assert_eq!(status.code(), Code::FailedPrecondition);
    assert!(state.read().await.rib.originated_routes_v6.is_empty());
    let _ = Rewrite;
}

// ── EXACT does not bind a learned route that wins ────────────────────────────
//
// RFC 4271 §9.1.1: "If the route is learned from an internal peer, either the
// value of the LOCAL_PREF attribute is taken as the degree of preference ...".
// §9.1.2: the speaker "identifies the route that has: a) the highest degree
// of preference of any route to the same set of destinations". The locally
// originated route (LOCAL_PREF 100 by default) has no claim to win against an
// iBGP-learned one with LOCAL_PREF 200, whatever its next-hop requirement.
//
// §5.1.3 governs the winner's NEXT_HOP toward each peer: toward an external
// peer the learned route is "learned from an internal peer", and with no
// shared subnet known the speaker "SHOULD use the IP address of the interface
// that the speaker uses to establish the BGP connection to peer X".
//
// EXACT (README, proto: "constrains exports of this locally originated route
// only. It does not constrain a competing learned route for the same prefix,
// and it does not require this route to win best-path selection") therefore
// leaves the learned winner's exports alone, and binds the originated route
// only once it is the one selected.

/// The AS that originated the learned route; it marks the learned route in
/// what a peer is sent (our originated route's AS_PATH does not carry it).
const LEARNED_ORIGIN_AS: u32 = 65010;
const LEARNED_V4: &str = "203.0.113.1";
const LEARNED_V6: &str = "2001:db8:ffff::3";

/// `IBGP` announces `prefix` with `next_hop`, `LOCAL_PREF` 200 and AS_PATH
/// `[LEARNED_ORIGIN_AS]`.
async fn learn_from_ibgp(state: &Arc<RwLock<DaemonState>>, prefix: &str, next_hop: &str) {
    use ironbgp_session::message::MpReachNlri;
    use ironbgp_types::{AsPath, Asn, Origin};
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(LEARNED_ORIGIN_AS)])),
        PathAttribute::LocalPref(200),
    ];
    let mut announced = vec![];
    match ip(next_hop) {
        IpAddr::V4(next_hop) => {
            attributes.push(PathAttribute::NextHop(next_hop));
            announced.push(prefix.parse().unwrap());
        }
        IpAddr::V6(next_hop) => attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            next_hop: NextHop::V6(next_hop),
            prefixes: vec![Prefix::V6(prefix.parse().unwrap())],
        })),
    }
    state.write().await.on_route_update(
        IBGP,
        UpdateMessage {
            withdrawn: vec![],
            attributes,
            announced,
        },
    );
}

/// `IBGP` withdraws `prefix`.
async fn withdraw_from_ibgp(state: &Arc<RwLock<DaemonState>>, prefix: &str) {
    use ironbgp_session::message::MpUnreachNlri;
    let update = match prefix.parse::<Nlri<Ipv4Addr>>() {
        Ok(v4) => UpdateMessage {
            withdrawn: vec![v4],
            attributes: vec![],
            announced: vec![],
        },
        Err(_) => UpdateMessage {
            withdrawn: vec![],
            attributes: vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                prefixes: vec![Prefix::V6(prefix.parse().unwrap())],
            })],
            announced: vec![],
        },
    };
    state.write().await.on_route_update(IBGP, update);
}

/// For each announcement of `prefix` in `messages`: its next hop, and whether
/// its AS_PATH carries [`LEARNED_ORIGIN_AS`] (the learned route) or not (ours).
fn exports(messages: &[UpdateMessage], prefix: &str) -> Vec<(IpAddr, bool)> {
    let v4 = prefix.parse::<Nlri<Ipv4Addr>>().ok();
    let v6 = prefix.parse().ok().map(Prefix::V6);
    messages
        .iter()
        .filter(|message| {
            v4.is_some_and(|v4| message.announced.contains(&v4))
                || message.attributes.iter().any(|attribute| {
                    matches!(attribute, PathAttribute::MpReachNlri(mp)
                        if v6.as_ref().is_some_and(|v6| mp.prefixes.contains(v6)))
                })
        })
        .map(|message| {
            let learned = message.attributes.iter().any(|attribute| {
                matches!(attribute, PathAttribute::AsPath(path)
                    if path.contains(ironbgp_types::Asn::new(LEARNED_ORIGIN_AS)))
            });
            let [next_hop] = announced(std::slice::from_ref(message), prefix)[..] else {
                panic!("one next hop for {prefix}: {message:?}")
            };
            (next_hop, learned)
        })
        .collect()
}

/// Whether `prefix` is withdrawn in `messages`, either family.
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

/// `advertised_next_hops` as `(peer, next hop)` addresses.
fn advertised(list: &[proto::AdvertisedNextHop]) -> Vec<(IpAddr, IpAddr)> {
    list.iter()
        .map(|a| (ip(&a.peer_address), ip(&a.next_hop)))
        .collect()
}

/// The one originated route `ListOriginatedRoutes` lists.
async fn listed_route(state: &Arc<RwLock<DaemonState>>) -> proto::Route {
    let listed = origination_service(Arc::clone(state))
        .list_originated_routes(Request::new(proto::ListOriginatedRoutesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let [route] = listed.routes.as_slice() else {
        panic!("one originated route: {listed:?}")
    };
    route.clone()
}

/// Runs out every peer's MinRouteAdvertisementIntervalTimer (RFC 4271
/// §9.2.1.1), as the timer arm in `run_with` would, so a held-back
/// replacement is sent now.
async fn expire_mrai(state: &Arc<RwLock<DaemonState>>) {
    let mut state = state.write().await;
    let past = crate::daemon::MraiInstant::now()
        .checked_sub(super::MRAI + std::time::Duration::from_secs(1))
        .expect("monotonic clock far enough from its epoch");
    for (peer, ..) in PEERS {
        state.mrai.backdate_peer(peer, past);
        state.mrai_v6.backdate_peer(peer, past);
    }
    state.flush_mrai_pending();
}

/// The peer whose route the Loc-RIB selected for `prefix`, either family.
async fn selected_from(state: &Arc<RwLock<DaemonState>>, prefix: &str) -> Option<IpAddr> {
    let state = state.read().await;
    let peer = match prefix.parse::<Nlri<Ipv4Addr>>() {
        Ok(v4) => state.rib.loc_rib.best_peer(&v4),
        Err(_) => state.rib.loc_rib_v6.best_peer(&prefix.parse().unwrap()),
    };
    peer.map(ironbgp_rib::PeerId::ip)
}

/// The whole contract, for one family. `own` is the address of ours an eBGP
/// peer is sent for a learned route (§5.1.3 default).
async fn exact_binds_only_the_originated_candidate(
    prefix: &str,
    required: &str,
    learned: &str,
    own: IpAddr,
) {
    // A preserving eBGP peer and an iBGP peer are both compatible with EXACT;
    // EBGP_REWRITE, which would be sent our own address, is not, and comes up
    // later (an established one would get the request refused).
    let (state, mut receivers) = daemon(Some(LOCAL_V6), &[IBGP, EBGP_PRESERVE]);

    learn_from_ibgp(&state, prefix, learned).await;
    assert_eq!(
        exports(&sent(&state, &mut receivers, EBGP_PRESERVE).await, prefix),
        vec![(own, true)],
        "the learned route is exported with our address (§5.1.3)"
    );

    // 2. Originating EXACT succeeds and is stored as asked, though it loses.
    let response = originate(&state, prefix, required, EXACT).await.unwrap();
    let route = listed_route(&state).await;
    assert_eq!(ip(&route.next_hop), ip(required), "stored as originated");
    assert!(route.next_hop_required, "stored with the EXACT requirement");

    // 1. The learned route stays selected (§9.1.2 a: LOCAL_PREF 200 > 100),
    // and no peer is sent the originated route, even once MRAI has run out:
    // the preserving peer keeps the learned one, IBGP (split horizon) none.
    assert_eq!(selected_from(&state, prefix).await, Some(IBGP));
    expire_mrai(&state).await;
    for peer in [IBGP, EBGP_PRESERVE] {
        let after = sent(&state, &mut receivers, peer).await;
        assert_eq!(
            exports(&after, prefix),
            vec![],
            "{peer}: the originated route lost"
        );
        assert!(!withdrawn(&after, prefix), "{peer}");
    }

    // 3. The readback is the learned winner's next hop toward each peer: our
    // own address, not `required`, and nothing for IBGP (split horizon).
    let learned_winner = vec![(EBGP_PRESERVE, own)];
    assert_eq!(advertised(&response.advertised_next_hops), learned_winner);
    assert_eq!(advertised(&route.advertised_next_hops), learned_winner);

    // 1. A peer EXACT would withhold the originated route from is still sent
    // the learned winner, with its own next hop: EXACT does not reach it.
    establish(&mut *state.write().await, EBGP_REWRITE);
    assert_eq!(
        exports(&sent(&state, &mut receivers, EBGP_REWRITE).await, prefix),
        vec![(own, true)],
        "the learned winner goes to a rewriting peer as usual"
    );
    assert_eq!(
        advertised(&listed_route(&state).await.advertised_next_hops),
        vec![(EBGP_REWRITE, own), (EBGP_PRESERVE, own)]
    );

    // 4. With the learned route withdrawn, the originated one is selected
    // (§9.1.2 b: "the only route to that destination"), and EXACT binds:
    // compatible peers are sent exactly `required`, the rewriting peer is
    // sent no route at all (its learned one is withdrawn, not replaced).
    withdraw_from_ibgp(&state, prefix).await;
    // EBGP_PRESERVE was sent the learned route recently, so a replacement
    // waits for its MinRouteAdvertisementIntervalTimer (§9.2.1.1); run it out.
    expire_mrai(&state).await;
    for peer in [IBGP, EBGP_PRESERVE] {
        assert_eq!(
            exports(&sent(&state, &mut receivers, peer).await, prefix),
            vec![(ip(required), false)],
            "{peer}"
        );
    }
    let rewriting = sent(&state, &mut receivers, EBGP_REWRITE).await;
    assert_eq!(exports(&rewriting, prefix), vec![], "never rewritten");
    assert!(
        withdrawn(&rewriting, prefix),
        "the learned route is withdrawn"
    );
    assert_eq!(
        advertised(&listed_route(&state).await.advertised_next_hops),
        vec![(IBGP, ip(required)), (EBGP_PRESERVE, ip(required))]
    );
}

#[tokio::test]
async fn exact_does_not_bind_a_better_learned_route_ipv4() {
    exact_binds_only_the_originated_candidate(
        PREFIX_V4,
        THIRD_PARTY_V4,
        LEARNED_V4,
        IpAddr::V4(SESSION_LOCAL_V4),
    )
    .await;
}

#[tokio::test]
async fn exact_does_not_bind_a_better_learned_route_ipv6() {
    exact_binds_only_the_originated_candidate(
        PREFIX_V6,
        THIRD_PARTY_V6,
        LEARNED_V6,
        IpAddr::V6(LOCAL_V6),
    )
    .await;
}

/// §5.1.3's SHALL NOT when there is nothing to send instead: the required
/// IPv6 next hop is the eBGP peer's own address, and the daemon has no IPv6
/// address of its own to substitute: `local_ipv6` is unset, and the session's
/// local address is link-local, which RFC 2545 §3 does not let stand alone
/// (ADR-076). The route cannot be sent to that peer as required, so EXACT is
/// refused before anything is committed (ADR-018), and the refusal says why.
#[tokio::test]
async fn exact_ipv6_with_a_peers_own_address_and_no_local_ipv6_is_refused() {
    let v6_peer: IpAddr = "2001:db8::3".parse().unwrap();
    let (mut state, _receivers) = make_state_configured(LOCAL_AS, &[(v6_peer, 65003)], |peer| {
        peer.originated_next_hop_v6 = Preserve;
    });
    state.set_oracles(AllReachable, AllReachable);
    assert_eq!(state.rib.local_ipv6, None);
    state.on_established(
        v6_peer,
        Ipv4Addr::new(10, 0, 0, 77),
        PeerType::External,
        65003,
        90,
        &[Capability::MultiProtocol(AfiSafi::IPV6_UNICAST)],
        Some("fe80::9".parse().unwrap()),
    );
    let state = Arc::new(RwLock::new(state));

    let status = originate(&state, PREFIX_V6, &v6_peer.to_string(), EXACT)
        .await
        .expect_err("the peer's own address cannot be sent to that peer");

    assert_eq!(status.code(), Code::FailedPrecondition);
    let message = status.message();
    assert!(message.contains(&v6_peer.to_string()), "{message}");
    assert!(message.contains("own address"), "{message}");
    assert!(message.contains("nothing was originated"), "{message}");
    assert!(state.read().await.rib.originated_routes_v6.is_empty());
}

// ── Another peer's session loss (#405) ───────────────────────────────────────

/// Another peer's session loss changes nothing a preserving peer was sent.
/// `EBGP_REWRITE` would rewrite, but its export policy keeps the routes from
/// it, so EXACT succeeds; `EBGP_PRESERVE` holds an EXACT route and an
/// export-policy one, both with the given next hop; `IBGP` holds both too.
/// When the rewriting peer's session ends, no route changed in the Loc-RIB
/// (RFC 4271 §9.2 has nothing to advertise), so neither of the others is sent
/// anything, and what they hold keeps the given next hop (ADR-018).
#[tokio::test]
async fn another_peers_session_loss_leaves_a_preserving_peer_unchanged() {
    use ironbgp_session::transport::TerminationReason;
    const EXACT_V4: &str = "198.51.100.0/25";
    let (state, mut receivers) = daemon(Some(LOCAL_V6), &[EBGP_REWRITE, EBGP_PRESERVE, IBGP]);
    state
        .write()
        .await
        .set_export_default(EBGP_REWRITE, ironbgp_policy::DefaultAction::Reject);
    originate(&state, EXACT_V4, THIRD_PARTY_V4, EXACT)
        .await
        .unwrap();
    originate(&state, PREFIX_V4, THIRD_PARTY_V4, POLICY)
        .await
        .unwrap();
    for peer in [EBGP_PRESERVE, IBGP] {
        let before = sent(&state, &mut receivers, peer).await;
        for prefix in [EXACT_V4, PREFIX_V4] {
            assert_eq!(
                announced(&before, prefix),
                vec![ip(THIRD_PARTY_V4)],
                "precondition: {peer} holds {prefix}"
            );
        }
    }
    sent(&state, &mut receivers, EBGP_REWRITE).await;

    state
        .write()
        .await
        .on_terminated(EBGP_REWRITE, TerminationReason::Unclean, true);

    for peer in [EBGP_PRESERVE, IBGP] {
        let after = sent(&state, &mut receivers, peer).await;
        assert!(after.is_empty(), "{peer} was sent {after:?}");
        let state = state.read().await;
        for prefix in [EXACT_V4, PREFIX_V4] {
            let nlri: Nlri<Ipv4Addr> = prefix.parse().unwrap();
            let held = state.adj_ribs_out[&peer]
                .get(&nlri)
                .unwrap_or_else(|| panic!("{peer} no longer holds {prefix}"));
            assert_eq!(
                held.next_hop,
                Some(NextHop::V4(THIRD_PARTY_V4.parse().unwrap())),
                "{peer} {prefix}"
            );
        }
    }
}
