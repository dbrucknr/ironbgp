// daemon/origination_interning_tests.rs — originated routes with equal
// attributes share one `RareAttrs` allocation (ADR-025), and that sharing
// changes nothing a peer is sent.
//
// The wire test's expected bytes are a golden file recorded from the code
// before interning existed (`testdata/origination_wire.golden`): it proves the
// UPDATEs are byte-identical to the old code path, not that they are correct
// BGP. Their correctness is covered by the origination, next-hop and export
// tests, which this change leaves untouched.
//
// Re-recorded once since, for #369: each announcement to the iBGP peer
// 10.0.0.3 that had no LOCAL_PREF now carries LOCAL_PREF 100 (`40 05 04
// 00000064`, RFC 4271 §5.1.5), with its lengths 7 octets longer. Every other
// octet is unchanged, checked by removing LOCAL_PREF from both versions and
// comparing.
//
// Edited by hand for #530, from RFC 4271 §4.3: 198.51.108.0/24 is originated
// with a MED of 50, which the external peers 10.0.0.2 and 10.0.0.5 are now
// sent (`80 04 04 00000032`). It leaves the UPDATE it shared with the routes
// that have no MED, which is 4 octets shorter, for one of its own.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use ironbgp_rib::oracle::NextHopOracle;
use ironbgp_rib::{RareAttrs, RouteRef};
use ironbgp_session::message::{AsnWidth, BgpMessage, Capability, UpdateMessage};
use ironbgp_types::{AfiSafi, NextHop, Nlri, PeerType};
use tokio::sync::{RwLock, mpsc};
use tonic::Request;

use super::tests::make_state_configured;
use super::{DaemonState, HashMap, MRAI};
use crate::config::OriginatedNextHop::Preserve;
use crate::grpc::origination_service;
use crate::proto::{
    self, NextHopRequirement, OriginateRouteRequest, OriginateRoutesRequest,
    WithdrawOriginatedRoutesRequest, origination_service_server::OriginationService,
};

type Receivers = HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>;

const LOCAL_AS: u32 = 65001;

/// eBGP, four-octet AS numbers negotiated (RFC 6793).
const EBGP_4: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
/// eBGP, two-octet AS numbers only.
const EBGP_2: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
const IBGP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3));

const PEERS: [(IpAddr, PeerType, u32); 3] = [
    (EBGP_4, PeerType::External, 65002),
    (EBGP_2, PeerType::External, 65005),
    (IBGP, PeerType::Internal, LOCAL_AS),
];

const SESSION_LOCAL_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 9);
const LOCAL_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0xff);

/// The standard community `65001:value` (RFC 1997).
const fn community(value: u32) -> u32 {
    (LOCAL_AS << 16) | value
}

struct AllReachable;

impl NextHopOracle for AllReachable {
    fn is_reachable(&self, _: &NextHop) -> bool {
        true
    }
    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }
}

/// Every peer preserves the originated next hop, so routes that require it
/// exactly (`next_hop_required`, a `RareAttrs` field never sent) are accepted.
fn daemon() -> (Arc<RwLock<DaemonState>>, Receivers) {
    let (mut state, mut receivers) =
        make_state_configured(LOCAL_AS, &PEERS.map(|(ip, _, asn)| (ip, asn)), |peer| {
            peer.originated_next_hop_v4 = Preserve;
            peer.originated_next_hop_v6 = Preserve;
        });
    state.set_oracles(AllReachable, AllReachable);
    Arc::make_mut(&mut state.rib).local_ipv6 = Some(LOCAL_V6);
    for (peer, peer_type, asn) in PEERS {
        let mut caps = vec![
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ];
        if peer != EBGP_2 {
            caps.push(Capability::FourByteAsn(asn));
        }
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
    state.flush_pending();
    for receiver in receivers.values_mut() {
        while receiver.try_recv().is_ok() {}
    }
    (Arc::new(RwLock::new(state)), receivers)
}

#[derive(Clone, Default)]
struct Req {
    prefix: &'static str,
    next_hop: &'static str,
    communities: Vec<u32>,
    large: Vec<(u32, u32, u32)>,
    extended: Vec<[u8; 8]>,
    local_pref: Option<u32>,
    med: Option<u32>,
    egp: bool,
    exact: bool,
}

impl Req {
    fn v4(prefix: &'static str) -> Self {
        Self {
            prefix,
            next_hop: "192.0.2.1",
            communities: vec![community(100)],
            ..Self::default()
        }
    }

    fn v6(prefix: &'static str) -> Self {
        Self {
            next_hop: "2001:db8::1",
            ..Self::v4(prefix)
        }
    }

    fn into_proto(self) -> OriginateRouteRequest {
        OriginateRouteRequest {
            prefix: self.prefix.to_owned(),
            next_hop: self.next_hop.to_owned(),
            origin: if self.egp {
                proto::Origin::Egp
            } else {
                proto::Origin::Igp
            } as i32,
            communities: self.communities,
            large_communities: self
                .large
                .into_iter()
                .map(
                    |(global_admin, local_data1, local_data2)| proto::LargeCommunity {
                        global_admin,
                        local_data1,
                        local_data2,
                    },
                )
                .collect(),
            extended_communities: self.extended.into_iter().map(Vec::from).collect(),
            local_pref: self.local_pref,
            med: self.med,
            next_hop_requirement: if self.exact {
                NextHopRequirement::Exact
            } else {
                NextHopRequirement::ExportPolicy
            } as i32,
            expect_daemon_instance_id: None,
        }
    }
}

/// A fixed batch in which some routes have equal attributes and others differ
/// in exactly one field each: every rare attribute, the order of a list, a
/// field that is never sent, and the common attributes stored outside
/// `RareAttrs`.
fn batch() -> Vec<Req> {
    let base = Req::v4;
    vec![
        base("198.51.100.0/24"),
        base("198.51.101.0/24"),
        Req {
            exact: true,
            ..base("198.51.102.0/24")
        },
        Req {
            communities: vec![community(100), community(200)],
            ..base("198.51.103.0/24")
        },
        Req {
            communities: vec![community(200), community(100)],
            ..base("198.51.104.0/24")
        },
        Req {
            large: vec![(65001, 1, 2)],
            ..base("198.51.105.0/24")
        },
        Req {
            extended: vec![[0x00, 0x02, 0xfd, 0xe9, 0, 0, 0, 7]],
            ..base("198.51.106.0/24")
        },
        Req {
            communities: vec![],
            ..base("198.51.107.0/24")
        },
        Req {
            med: Some(50),
            local_pref: Some(200),
            ..base("198.51.108.0/24")
        },
        Req {
            egp: true,
            ..base("198.51.109.0/24")
        },
        Req {
            next_hop: "192.0.2.2",
            ..base("198.51.110.0/24")
        },
        base("198.51.111.0/24"),
        Req::v6("2001:db8:1::/48"),
        Req::v6("2001:db8:2::/48"),
        Req {
            large: vec![(65001, 1, 2)],
            ..Req::v6("2001:db8:3::/48")
        },
    ]
}

/// Every UPDATE each peer was sent since the last call, encoded at the AS
/// number width its session negotiated, one hex line per message.
async fn wire(state: &Arc<RwLock<DaemonState>>, receivers: &mut Receivers, step: &str) -> String {
    let mut state = state.write().await;
    state.flush_pending();
    // Every peer's MinRouteAdvertisementInterval has run out, so what an
    // eBGP peer is owed is sent now (RFC 4271 §9.2.1.1).
    let past = crate::daemon::MraiInstant::now()
        .checked_sub(MRAI + Duration::from_secs(1))
        .expect("monotonic clock far enough from its epoch");
    for (peer, ..) in PEERS {
        state.mrai.backdate_peer(peer, past);
        state.mrai_v6.backdate_peer(peer, past);
    }
    state.flush_mrai_pending();
    let mut out = String::new();
    for (peer, ..) in PEERS {
        let width = if state.four_byte_peers.contains(&peer) {
            AsnWidth::Four
        } else {
            AsnWidth::Two
        };
        let receiver = receivers.get_mut(&peer).unwrap();
        while let Ok(update) = receiver.try_recv() {
            let hex = BgpMessage::Update(update).encode_with(width).iter().fold(
                String::new(),
                |mut s, b| {
                    let _ = write!(s, "{b:02x}");
                    s
                },
            );
            let _ = writeln!(out, "{step} {peer} {hex}");
        }
    }
    out
}

/// Originates the fixed batch, replaces one route with new attributes, and
/// withdraws two, recording every UPDATE sent.
async fn run_script() -> (Arc<RwLock<DaemonState>>, String) {
    let (state, mut receivers) = daemon();
    let service = origination_service(Arc::clone(&state));
    let mut out = String::new();

    service
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: batch().into_iter().map(Req::into_proto).collect(),
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    out += &wire(&state, &mut receivers, "batch").await;

    service
        .originate_route(Request::new(
            Req {
                communities: vec![community(300)],
                ..Req::v4("198.51.101.0/24")
            }
            .into_proto(),
        ))
        .await
        .unwrap();
    out += &wire(&state, &mut receivers, "replace").await;

    service
        .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
            prefixes: vec!["198.51.100.0/24".into(), "2001:db8:1::/48".into()],
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    out += &wire(&state, &mut receivers, "withdraw").await;

    (state, out)
}

/// The UPDATE bytes for a fixed set of originations are those the code sent
/// before originated attributes were interned, apart from the order of the path
/// attributes. Issue #687 changed that to RFC 4271 §5's: the recorded bytes were
/// put in that order by a script of their own, not recorded again, so this also
/// shows that the same routes still share the same UPDATEs.
#[tokio::test]
async fn originated_updates_are_byte_identical_to_before_interning() {
    let (_, sent) = run_script().await;
    let golden = include_str!("testdata/origination_wire.golden");
    assert!(
        sent == golden,
        "UPDATE bytes changed. Sent:\n{sent}\nGolden:\n{golden}"
    );
}

fn rare_v4(state: &DaemonState, prefix: &str) -> Option<Arc<RareAttrs>> {
    let nlri: Nlri<Ipv4Addr> = prefix.parse().unwrap();
    let route = state.rib.loc_rib.best(&nlri).expect("originated");
    route.rare().cloned()
}

fn rare_v6(state: &DaemonState, prefix: &str) -> Option<Arc<RareAttrs>> {
    let nlri: Nlri<Ipv6Addr> = prefix.parse().unwrap();
    state
        .rib
        .loc_rib_v6
        .best(&nlri)
        .expect("originated")
        .rare()
        .cloned()
}

/// Routes whose rare attributes are equal share one allocation, whatever
/// else differs (next hop, MED, LOCAL_PREF, ORIGIN, family); routes whose
/// rare attributes differ in any way, including a field never sent, do not.
#[tokio::test]
async fn equal_originated_attribute_sets_share_one_allocation() {
    let (state, mut receivers) = daemon();
    origination_service(Arc::clone(&state))
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: batch().into_iter().map(Req::into_proto).collect(),
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    let _ = wire(&state, &mut receivers, "batch").await;
    let state = state.read().await;

    let shared = rare_v4(&state, "198.51.100.0/24").expect("a community");
    let same = [
        rare_v4(&state, "198.51.101.0/24"),
        rare_v4(&state, "198.51.108.0/24"),
        rare_v4(&state, "198.51.109.0/24"),
        rare_v4(&state, "198.51.110.0/24"),
        rare_v4(&state, "198.51.111.0/24"),
        rare_v6(&state, "2001:db8:1::/48"),
        rare_v6(&state, "2001:db8:2::/48"),
    ];
    for (i, rare) in same.iter().enumerate() {
        assert!(Arc::ptr_eq(&shared, rare.as_ref().unwrap()), "same[{i}]");
    }
    let differ = [
        rare_v4(&state, "198.51.102.0/24"),
        rare_v4(&state, "198.51.103.0/24"),
        rare_v4(&state, "198.51.104.0/24"),
        rare_v4(&state, "198.51.105.0/24"),
        rare_v4(&state, "198.51.106.0/24"),
    ];
    for (i, rare) in differ.iter().enumerate() {
        let rare = rare.as_ref().unwrap();
        assert!(!Arc::ptr_eq(&shared, rare), "differ[{i}] merged");
        assert_ne!(*shared, **rare, "differ[{i}]");
    }
    assert!(
        rare_v4(&state, "198.51.107.0/24").is_none(),
        "no rare attribute"
    );
    // Same large community, other family: one set.
    assert!(Arc::ptr_eq(
        differ[3].as_ref().unwrap(),
        rare_v6(&state, "2001:db8:3::/48").as_ref().unwrap()
    ));
    // 198.51.100 (and its equals), .102 to .106: six distinct sets.
    assert_eq!(state.originated_attrs.len(), 6);
}

/// Replacing a route's attributes, or withdrawing it, frees a set no route
/// uses any more.
#[tokio::test]
async fn sets_no_route_uses_are_freed() {
    let (state, _receivers) = make_state_configured(LOCAL_AS, &[], |_| {});
    let state = Arc::new(RwLock::new(state));
    let service = origination_service(Arc::clone(&state));
    let originate = |prefix: &'static str, community: u32| {
        service.originate_route(Request::new(
            Req {
                communities: vec![community],
                ..Req::v4(prefix)
            }
            .into_proto(),
        ))
    };
    originate("198.51.100.0/24", 1).await.unwrap();
    originate("198.51.101.0/24", 1).await.unwrap();
    assert_eq!(state.read().await.originated_attrs.len(), 1);

    originate("198.51.100.0/24", 2).await.unwrap();
    assert_eq!(state.read().await.originated_attrs.len(), 2, "1 still used");
    originate("198.51.101.0/24", 2).await.unwrap();
    assert_eq!(state.read().await.originated_attrs.len(), 1, "1 replaced");

    service
        .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
            prefixes: vec!["198.51.100.0/24".into()],
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    assert_eq!(state.read().await.originated_attrs.len(), 1, "2 still used");
    service
        .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
            prefixes: vec!["198.51.101.0/24".into()],
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    assert!(state.read().await.originated_attrs.is_empty());
}

/// Re-originating routes with no rare attribute at all also frees the sets
/// they used, in both families, however many there were.
#[tokio::test]
async fn sets_replaced_by_routes_without_rare_attributes_are_freed() {
    for distinct in [3_u32, 2_000] {
        let (state, _receivers) = make_state_configured(LOCAL_AS, &[], |_| {});
        let state = Arc::new(RwLock::new(state));
        let service = origination_service(Arc::clone(&state));
        let routes = |with_community: bool| -> Vec<OriginateRouteRequest> {
            (0..distinct)
                .flat_map(|i| {
                    let [_, _, b, c] = i.to_be_bytes();
                    let communities = if with_community { vec![i] } else { vec![] };
                    [
                        OriginateRouteRequest {
                            prefix: format!("10.100.{b}.{c}/32"),
                            communities: communities.clone(),
                            ..Req::v4("unused").into_proto()
                        },
                        OriginateRouteRequest {
                            prefix: format!("2001:db8:{b:x}{c:02x}::/48"),
                            communities,
                            ..Req::v6("unused").into_proto()
                        },
                    ]
                })
                .collect()
        };
        service
            .originate_routes(Request::new(OriginateRoutesRequest {
                routes: routes(true),
                expect_daemon_instance_id: None,
            }))
            .await
            .unwrap();
        assert_eq!(state.read().await.originated_attrs.len(), distinct as usize);
        service
            .originate_routes(Request::new(OriginateRoutesRequest {
                routes: routes(false),
                expect_daemon_instance_id: None,
            }))
            .await
            .unwrap();
        let state = state.read().await;
        assert!(
            state.originated_attrs.is_empty(),
            "{distinct} sets: {} left",
            state.originated_attrs.len()
        );
    }
}

/// Churn through many more distinct sets than are ever originated at once,
/// with a peer that is sent every change: the interner stays bounded, and
/// is empty once every route is withdrawn and the peer has been told.
#[tokio::test]
async fn churn_through_distinct_sets_does_not_grow_the_interner() {
    const LIVE: u32 = 3_000;
    const BATCH: u32 = 500;
    const ROUNDS: u32 = 12;
    let (state, mut receivers) = daemon();
    let service = origination_service(Arc::clone(&state));
    let prefix = |i: u32| {
        let [_, _, b, c] = i.to_be_bytes();
        format!("10.{}.{b}.{c}/32", 100 + i / 65_536)
    };
    let mut peak = 0;
    for round in 0..ROUNDS {
        for start in (0..LIVE).step_by(BATCH as usize) {
            let routes = (start..start + BATCH)
                .map(|i| OriginateRouteRequest {
                    prefix: prefix(i),
                    // Distinct in every round and for every route.
                    communities: vec![round << 16 | i],
                    ..Req::v4("unused").into_proto()
                })
                .collect();
            service
                .originate_routes(Request::new(OriginateRoutesRequest {
                    routes,
                    expect_daemon_instance_id: None,
                }))
                .await
                .unwrap();
            let _ = wire(&state, &mut receivers, "originate").await;
            peak = peak.max(state.read().await.originated_attrs.len());
        }
        for start in (0..LIVE).step_by(BATCH as usize) {
            service
                .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
                    prefixes: (start..start + BATCH).map(prefix).collect(),
                    expect_daemon_instance_id: None,
                }))
                .await
                .unwrap();
            let _ = wire(&state, &mut receivers, "withdraw").await;
            peak = peak.max(state.read().await.originated_attrs.len());
        }
    }
    let live = LIVE as usize;
    assert!(peak >= live, "every live route had its own set: {peak}");
    assert!(
        peak < 2 * live + 1024 + BATCH as usize,
        "peak {peak} entries for {live} live sets over {ROUNDS} rounds"
    );
    // Every route is gone from every table; one more batch sweeps the rest.
    service
        .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
            prefixes: (0..LIVE).map(prefix).collect(),
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    let state = state.read().await;
    assert!(
        state.originated_attrs.is_empty(),
        "{} left",
        state.originated_attrs.len()
    );
}

/// Routes in the counted-cost load below.
const SHARED_LOAD: u32 = 10_000;

/// What [`shared_load_costs`] counts: the distinct allocations behind the
/// Loc-RIB's routes, and each peer's Adj-RIB-Out.
#[derive(Debug, PartialEq, Eq)]
struct SharedLoadCosts {
    /// Routes in the Loc-RIB, and in each peer's Adj-RIB-Out (precondition).
    loc_rib: usize,
    adj_rib_out: Vec<usize>,
    /// Distinct `RareAttrs` allocations behind the Loc-RIB's best routes.
    loc_rare: usize,
    /// Distinct `AS_PATH` allocations behind them.
    loc_as_path: usize,
    /// Each peer's Adj-RIB-Out attribute sets.
    out_sets: Vec<usize>,
    /// The distinct `received_at` of the Loc-RIB's routes, in order.
    stamps: Vec<u32>,
}

/// Originates [`SHARED_LOAD`] /32s with one attribute set (one community, one
/// next hop, as the deployment's blocks are) in one `OriginateRoutes`, sends
/// them to every peer, and counts the allocations that hold their attributes.
async fn shared_load_costs() -> SharedLoadCosts {
    let (state, mut receivers) = daemon();
    let routes = (0..SHARED_LOAD)
        .map(|i| OriginateRouteRequest {
            prefix: format!("{}/32", Ipv4Addr::from(0xc612_0000 + i)),
            next_hop: "192.0.2.1".to_owned(),
            communities: vec![community(100)],
            ..OriginateRouteRequest::default()
        })
        .collect();
    origination_service(Arc::clone(&state))
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes,
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    // Until every peer has been sent everything (each read frees room).
    while !wire(&state, &mut receivers, "load").await.is_empty() {}
    let state = state.read().await;
    let distinct = |ptrs: Vec<usize>| {
        ptrs.into_iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
    };
    let best: Vec<RouteRef<'_, Ipv4Addr>> =
        state.rib.loc_rib.best_routes().map(|(_, r)| r).collect();
    SharedLoadCosts {
        loc_rib: best.len(),
        adj_rib_out: PEERS
            .iter()
            .map(|(p, ..)| state.adj_ribs_out[p].len())
            .collect(),
        loc_rare: distinct(
            best.iter()
                .map(|r| r.rare().as_ref().map_or(0, |a| Arc::as_ptr(a) as usize))
                .collect(),
        ),
        loc_as_path: distinct(
            best.iter()
                .map(|r| Arc::as_ptr(r.as_path()) as usize)
                .collect(),
        ),
        out_sets: PEERS
            .iter()
            .map(|(p, ..)| state.adj_ribs_out[p].attribute_sets())
            .collect(),
        stamps: best
            .iter()
            .map(|r| r.received_at())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect(),
    }
}

/// Counted cost (ADR-025): [`SHARED_LOAD`] originated routes with one
/// attribute set hold one `RareAttrs` and one `AS_PATH` in the Loc-RIB, and
/// one attribute set in each peer's Adj-RIB-Out, not one per route. The
/// bound is the design's: ADR-025 interns originated sets by value, the
/// empty `AS_PATH` of an originated route is shared (`RouteBuilder::new`),
/// and an Adj-RIB-Out shares equal sets (its "Shared attribute sets"). At
/// 3M routes, a set per route was 595 MiB (ADR-025's profile).
#[tokio::test]
async fn a_load_with_one_attribute_set_holds_one_allocation_of_it() {
    let costs = shared_load_costs().await;
    eprintln!("{costs:?}");
    assert_eq!(costs.stamps.len(), 1, "one batch, one time");
    assert_eq!(
        costs,
        SharedLoadCosts {
            stamps: costs.stamps.clone(),
            loc_rib: SHARED_LOAD as usize,
            adj_rib_out: vec![SHARED_LOAD as usize; PEERS.len()],
            loc_rare: 1,
            loc_as_path: 1,
            out_sets: vec![1; PEERS.len()],
        }
    );
}

/// Negative control: with originations not interned, every route keeps its
/// own `RareAttrs`, and the Loc-RIB count fails; the Adj-RIB-Out, which
/// shares by value on its own, still holds one set a peer.
#[tokio::test(flavor = "current_thread")]
async fn the_sharing_count_fails_when_originations_are_not_interned() {
    let _mutant = super::mutants::activate(super::mutants::Mutant::OriginationNotInterned);
    let costs = shared_load_costs().await;
    assert_eq!(costs.loc_rib, SHARED_LOAD as usize, "precondition");
    assert_eq!(costs.loc_rare, SHARED_LOAD as usize, "a set a route");
    assert_eq!(costs.loc_as_path, 1);
    assert_eq!(costs.out_sets, vec![1; PEERS.len()]);
}

/// A clock at a second boundary: `1_000` for its first `before` readings,
/// `1_001` after. The batch's routes are stamped on cue across it.
fn clock_crossing_a_second(before: u32) -> crate::grpc::batch_clock::Clock {
    let readings = std::sync::atomic::AtomicU32::new(0);
    Arc::new(move || {
        let n = readings.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n < before { 1_000 } else { 1_001 }
    })
}

/// Regression (#571's flake): a batch whose parsing crosses a second boundary
/// carries one time and holds one attribute set in each Adj-RIB-Out. An
/// `OriginateRoutes` batch is received at one time, so its routes carry one
/// `received_at`; stamped as each was parsed, a batch crossing a second carried
/// two, and its routes kept two sets while the sets included the time (until
/// ADR-113). The clock here crosses the boundary halfway through the batch, so
/// the check does not depend on when it runs.
#[tokio::test(flavor = "current_thread")]
async fn a_batch_that_crosses_a_second_holds_one_attribute_set() {
    let _clock = crate::grpc::batch_clock::set(clock_crossing_a_second(SHARED_LOAD / 2));
    let costs = shared_load_costs().await;
    assert_eq!(costs.adj_rib_out, vec![SHARED_LOAD as usize; PEERS.len()]);
    // Stamped with the batch's time, the clock's first reading.
    assert_eq!(costs.stamps, [1_000]);
    assert_eq!(costs.out_sets, vec![1; PEERS.len()]);
}

/// Negative control: stamped route by route, as before the fix, the same
/// batch across the same boundary carries two times. Its routes still share
/// one set in each Adj-RIB-Out, which does not keep the time (ADR-113).
#[tokio::test(flavor = "current_thread")]
async fn the_crossing_check_fails_when_routes_are_stamped_one_by_one() {
    let _clock = crate::grpc::batch_clock::set(clock_crossing_a_second(SHARED_LOAD / 2));
    let _mutant = super::mutants::activate(super::mutants::Mutant::OriginationStampedPerRoute);
    let costs = shared_load_costs().await;
    assert_eq!(costs.adj_rib_out, vec![SHARED_LOAD as usize; PEERS.len()]);
    assert_eq!(costs.stamps, [1_000, 1_001]);
    assert_eq!(costs.out_sets, vec![1; PEERS.len()]);
}
