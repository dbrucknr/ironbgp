//! Best-path selection against RFC 4271 §9.1.2.2, through the public API.
//!
//! Two parts:
//!
//! 1. Regression tests for two defects found by the independent audit in
//!    issue #544: MED skipped when the neighboring AS is the local AS
//!    (F1, issue #70), and the local age rule applied to parallel eBGP
//!    sessions from one speaker (F2, issue #73).
//! 2. A property test comparing selection with a reference model of the
//!    decision process, written in this file from the RFC text. The model
//!    reads its own description of each candidate, never a production
//!    helper (`AsPath::path_length`, `AsPath::neighboring_as`,
//!    `Route::effective_router_id` and so on), so a shared mistake would
//!    have to be made twice.
//!
//! Every receipt time is a pinned constant, never the clock.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

use ironbgp_rib::{
    PeerId, Route, RouteBuilder,
    best_path::{select_best, select_best_among, select_best_with_oracle},
    oracle::NextHopOracle,
};
use ironbgp_types::{AsPath, AsPathSegment, Asn, LocalPref, Med, NextHop, Origin, PeerType};
use proptest::prelude::*;

// ── Regression tests ─────────────────────────────────────────────────────────

fn peer(n: u8) -> PeerId {
    PeerId::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, n)))
}

/// A reachable route to 198.51.100.0/24 with ORIGIN IGP, the default
/// `LOCAL_PREF`, the given MED and BGP Identifier `10.0.0.<id>`, received at
/// `age`.
fn route(path: AsPath, kind: PeerType, med: u32, id: u8, age: u32) -> Route<Ipv4Addr> {
    let mut r = RouteBuilder::new("198.51.100.0/24".parse().unwrap(), Origin::Igp, path)
        .peer_type(kind)
        .med(Med::new(med))
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 254)))
        .peer_bgp_id(Ipv4Addr::new(10, 0, 0, id))
        .build();
    r.received_at = age;
    r
}

fn winner(candidates: &[(PeerId, Route<Ipv4Addr>)]) -> PeerId {
    let map: HashMap<_, _> = candidates.iter().cloned().collect();
    let (best, _) = select_best(&map).unwrap();
    // Selection must not depend on the order the candidates are offered in.
    for rotation in 0..candidates.len() {
        let mut order: Vec<_> = candidates.iter().map(|(p, r)| (p, r)).collect();
        order.rotate_left(rotation);
        let (p, _) = select_best_among(order.iter().copied(), &AlwaysCostless).unwrap();
        assert_eq!(p, best, "order-dependent winner at rotation {rotation}");
        order.reverse();
        let (p, _) = select_best_among(order.iter().copied(), &AlwaysCostless).unwrap();
        assert_eq!(
            p, best,
            "order-dependent winner at reversed rotation {rotation}"
        );
    }
    best
}

fn seq(asns: &[u32]) -> AsPathSegment {
    AsPathSegment::Sequence(asns.iter().copied().map(Asn::new).collect())
}

fn cseq(asns: &[u32]) -> AsPathSegment {
    AsPathSegment::ConfedSequence(asns.iter().copied().map(Asn::new).collect())
}

fn path(segments: Vec<AsPathSegment>) -> AsPath {
    AsPath::from_segments(segments)
}

/// Every next hop reachable, no cost known: the same as `select_best`.
struct AlwaysCostless;

impl NextHopOracle for AlwaysCostless {
    fn is_reachable(&self, _: &NextHop) -> bool {
        true
    }
    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }
}

/// RFC 4271 §9.1.2.2 (c): "If the route is learned via IBGP, and the other
/// IBGP speaker either (a) originated the route, or (b) created the route by
/// aggregation and the `AS_PATH` attribute of the aggregate route is either
/// empty or begins with an `AS_SET`, it is the local AS." and "For
/// IBGP-learned routes, the `MULTI_EXIT_DISC` MUST be used in route
/// comparisons that reach this step". Both routes are from the local AS, so
/// the lower MED wins although its BGP Identifier and address are higher.
#[test]
fn empty_ibgp_paths_compare_med_before_identifier() {
    let a = route(AsPath::new(), PeerType::Internal, 200, 1, 100);
    let b = route(AsPath::new(), PeerType::Internal, 10, 2, 100);
    assert_eq!(winner(&[(peer(1), a), (peer(2), b)]), peer(2));
}

/// RFC 5065 §5.3 (1): "If the `AS_PATH` is internal to the local
/// confederation (i.e., there are only `AS_CONFED_*` segments), consider the
/// neighbor AS to be the local AS." Different member ASes, same neighbor AS.
#[test]
fn confed_only_paths_compare_med_before_identifier() {
    let a = route(
        path(vec![cseq(&[64510])]),
        PeerType::ConfedMember,
        200,
        1,
        100,
    );
    let b = route(
        path(vec![cseq(&[64511])]),
        PeerType::ConfedMember,
        10,
        2,
        100,
    );
    assert_eq!(winner(&[(peer(1), a), (peer(2), b)]), peer(2));
}

/// Mixed shapes with the same neighboring AS: an empty iBGP path (the local
/// AS, RFC 4271) and a confederation-only path (the local AS, RFC 5065 §5.3
/// (1)). Both are iBGP for (d) (RFC 5065 §5.3 (4)), and confederation
/// segments do not count towards (a) (§5.3 (3)), so (c) decides.
#[test]
fn empty_and_confed_only_paths_share_the_local_as() {
    let a = route(AsPath::new(), PeerType::Internal, 200, 1, 100);
    let b = route(
        path(vec![cseq(&[64510, 64511])]),
        PeerType::ConfedMember,
        10,
        2,
        100,
    );
    assert_eq!(
        winner(&[(peer(1), a.clone()), (peer(2), b.clone())]),
        peer(2)
    );
    // And the other way round: the MED decides, not the shape.
    let a = route(AsPath::new(), PeerType::Internal, 10, 2, 100);
    let b = route(
        path(vec![cseq(&[64510])]),
        PeerType::ConfedMember,
        200,
        1,
        100,
    );
    assert_eq!(winner(&[(peer(1), b), (peer(2), a)]), peer(2));
}

/// RFC 5065 §5.3 (2): "if the first segment in the path that is not an
/// `AS_CONFED_SEQUENCE` or `AS_CONFED_SET` is an `AS_SEQUENCE`, consider the
/// neighbor AS to be the leftmost `AS_SEQUENCE` AS." A confed-then-sequence
/// path and a plain sequence path with the same leftmost AS share a
/// neighbor (MED compared); with different leftmost ASes they do not.
#[test]
fn confed_then_sequence_paths_use_the_leftmost_sequence_as() {
    // Same neighbor AS 64496: the lower MED wins.
    let a = route(
        path(vec![cseq(&[64510]), seq(&[64496])]),
        PeerType::ConfedMember,
        200,
        1,
        100,
    );
    let b = route(path(vec![seq(&[64496])]), PeerType::Internal, 10, 2, 100);
    assert_eq!(winner(&[(peer(1), a), (peer(2), b)]), peer(2));
    // 64496 against 64497: MED not comparable, the identifier decides.
    let a = route(
        path(vec![cseq(&[64510]), seq(&[64496])]),
        PeerType::ConfedMember,
        200,
        1,
        100,
    );
    let b = route(
        path(vec![cseq(&[64511]), seq(&[64497])]),
        PeerType::ConfedMember,
        10,
        2,
        100,
    );
    assert_eq!(winner(&[(peer(1), a), (peer(2), b)]), peer(1));
}

fn set(asns: &[u32]) -> AsPathSegment {
    AsPathSegment::Set(asns.iter().copied().map(Asn::new).collect())
}

/// RFC 4271 §9.1.2.2 (c), the aggregate case: an iBGP route whose path
/// "begins with an `AS_SET`" is from the local AS. Two such aggregates (one
/// behind confederation segments, which count for nothing at (a)) compare
/// MED.
#[test]
fn aggregates_beginning_with_as_set_share_the_local_as() {
    let a = route(
        path(vec![set(&[64496, 64497])]),
        PeerType::Internal,
        200,
        1,
        100,
    );
    let b = route(
        path(vec![cseq(&[64510]), set(&[64498])]),
        PeerType::ConfedMember,
        10,
        2,
        100,
    );
    assert_eq!(winner(&[(peer(1), a), (peer(2), b)]), peer(2));
}

/// "Begins with an `AS_SET`" holds when a sequence follows the set: the
/// aggregate is from the local AS, not from the AS of the later sequence,
/// so its MED is not compared with a route from that AS (same length 2).
#[test]
fn set_then_sequence_is_from_the_local_as() {
    let a = route(
        path(vec![set(&[64496]), seq(&[64497])]),
        PeerType::Internal,
        10,
        2,
        100,
    );
    let b = route(
        path(vec![seq(&[64497, 64498])]),
        PeerType::Internal,
        200,
        1,
        100,
    );
    assert_eq!(winner(&[(peer(1), b), (peer(2), a)]), peer(1));
}

/// The negative half of the local-AS rule: a route whose path begins with
/// an `AS_SEQUENCE` came from that AS, not the local one, so its MED is not
/// compared with that of a local-AS route of the same length, here an
/// aggregate beginning with an `AS_SET`. The route with the higher MED wins
/// on the BGP Identifier.
///
/// An empty or confederation-only path (length 0) never meets a path with
/// an `AS_SEQUENCE` (length at least 1) at (c): (a) has already removed the
/// longer one. And a path that begins with the local AS itself is an AS
/// loop, excluded before selection (RFC 4271 §9.1.2).
#[test]
fn local_as_routes_do_not_compare_med_with_another_neighbor_as() {
    for remote in [
        path(vec![seq(&[64496])]),
        path(vec![cseq(&[64510]), seq(&[64496])]),
    ] {
        let a = route(remote, PeerType::Internal, 200, 1, 100);
        let b = route(path(vec![set(&[64496])]), PeerType::Internal, 10, 2, 100);
        assert_eq!(winner(&[(peer(1), a), (peer(2), b)]), peer(1));
    }
}

/// A locally originated route with an empty path is from the local AS as
/// well, so (c) compares it with an iBGP-originated one before the
/// local-origin preference, which this crate ranks with (d).
#[test]
fn locally_originated_empty_path_compares_med_with_ibgp_empty_path() {
    let local = route(AsPath::new(), PeerType::Local, 200, 1, 100);
    let ibgp = route(AsPath::new(), PeerType::Internal, 10, 2, 100);
    assert_eq!(winner(&[(peer(1), local), (peer(2), ibgp)]), peer(2));
}

/// The neighbor-AS rule also decides which routes reach (e), the step that
/// is skipped for the whole set when one of them has no cost. Here B, with
/// no cost, must be removed at (c) by A and C (empty and
/// confederation-only paths, all from the local AS); then every remaining
/// route has a cost, and C's lower cost wins. Without the rule, B stays,
/// the cost step is skipped, and A wins on its lower BGP Identifier.
#[test]
fn med_elimination_of_a_costless_route_keeps_the_cost_step() {
    struct Costs;
    impl NextHopOracle for Costs {
        fn is_reachable(&self, _: &NextHop) -> bool {
            true
        }
        fn igp_metric(&self, next_hop: &NextHop) -> Option<u32> {
            match next_hop {
                NextHop::V4(a) if a.octets()[3] == 1 => Some(10),
                NextHop::V4(a) if a.octets()[3] == 3 => Some(1),
                _ => None,
            }
        }
    }
    let with_nh = |mut r: Route<Ipv4Addr>, nh: u8| {
        r.next_hop = Some(NextHop::V4(Ipv4Addr::new(203, 0, 113, nh)));
        r
    };
    let a = with_nh(route(AsPath::new(), PeerType::Internal, 0, 1, 100), 1);
    let b = with_nh(route(AsPath::new(), PeerType::Internal, 5, 2, 100), 2);
    let c = with_nh(
        route(
            path(vec![cseq(&[64510])]),
            PeerType::ConfedMember,
            0,
            3,
            100,
        ),
        3,
    );
    let map = HashMap::from([(peer(1), a), (peer(2), b), (peer(3), c)]);
    assert_eq!(select_best_with_oracle(&map, &Costs).unwrap().0, peer(3));
}

/// RFC 4271 §9.1.2.2: "The criteria MUST be applied in the order
/// specified", (f) then (g). RFC 5004 §3, the standard form of an age-like
/// stability rule: "the algorithm SHOULD NOT be applied when both paths are
/// from peers with an identical BGP identifier (i.e., there exist parallel
/// BGP sessions between two BGP speakers)". Parallel sessions with one
/// speaker: the lower peer address wins, not the older route.
#[test]
fn parallel_ebgp_sessions_compare_address_despite_age() {
    let p = || path(vec![seq(&[64500])]);
    let a = route(p(), PeerType::External, 0, 1, 200);
    let b = route(p(), PeerType::External, 0, 1, 100);
    assert_eq!(winner(&[(peer(1), a), (peer(2), b)]), peer(1));
}

/// Control for the test above: with different BGP Identifiers the local age
/// rule still applies, and the older route wins over a lower identifier and
/// address. The rule is a documented local deviation (see `select_best`).
#[test]
fn distinct_identifiers_keep_the_local_age_rule() {
    let p = || path(vec![seq(&[64500])]);
    let a = route(p(), PeerType::External, 0, 1, 200);
    let b = route(p(), PeerType::External, 0, 2, 100);
    assert_eq!(winner(&[(peer(1), a), (peer(2), b)]), peer(2));
}

/// Skipping the age step only for the pair with equal identifiers is
/// cyclic: A (id 1, oldest, address 3) beats C (id 2) on age, C beats B
/// (id 1, newest, address 1) on age, and B beats A on address. The step is
/// decided for the whole set instead: two of the routes are from one
/// speaker, so it is skipped for all of them, and (f) then (g) choose B, in
/// every order.
#[test]
fn shared_identifier_skips_the_age_step_for_the_whole_set() {
    let p = || path(vec![seq(&[64500])]);
    let a = route(p(), PeerType::External, 0, 1, 100);
    let b = route(p(), PeerType::External, 0, 1, 300);
    let c = route(p(), PeerType::External, 0, 2, 200);
    assert_eq!(winner(&[(peer(3), a), (peer(1), b), (peer(2), c)]), peer(1));
}

/// The age step is decided by the routes still under consideration after
/// (e): a parallel-session route removed by its higher cost does not
/// switch it off for the rest. A (id 1, cost 1, newer) and C (id 2, cost 1,
/// older) remain, with different identifiers, so C wins on age. If B
/// (id 1, cost 9) still counted, the age step would be skipped and A would
/// win on its identifier.
#[test]
fn route_removed_at_cost_step_does_not_skip_the_age_step() {
    struct Costs;
    impl NextHopOracle for Costs {
        fn is_reachable(&self, _: &NextHop) -> bool {
            true
        }
        fn igp_metric(&self, next_hop: &NextHop) -> Option<u32> {
            match next_hop {
                NextHop::V4(a) if a.octets()[3] == 2 => Some(9),
                _ => Some(1),
            }
        }
    }
    let with_nh = |mut r: Route<Ipv4Addr>, nh: u8| {
        r.next_hop = Some(NextHop::V4(Ipv4Addr::new(203, 0, 113, nh)));
        r
    };
    let p = || path(vec![seq(&[64500])]);
    let a = with_nh(route(p(), PeerType::External, 0, 1, 300), 1);
    let b = with_nh(route(p(), PeerType::External, 0, 1, 100), 2);
    let c = with_nh(route(p(), PeerType::External, 0, 2, 200), 3);
    let map = HashMap::from([(peer(1), a), (peer(2), b), (peer(3), c)]);
    assert_eq!(select_best_with_oracle(&map, &Costs).unwrap().0, peer(3));
}

// ── Reference model ──────────────────────────────────────────────────────────

/// One `AS_PATH` segment, as the model sees it.
#[derive(Debug, Clone)]
enum Seg {
    Sequence(Vec<u32>),
    Set(Vec<u32>),
    ConfedSequence(Vec<u32>),
    ConfedSet(Vec<u32>),
}

/// Everything the decision process reads from one candidate.
#[derive(Debug, Clone)]
struct Spec {
    /// Last octet of the peer address, 192.0.2.`addr`; distinct per set.
    addr: u8,
    kind: PeerType,
    path: Vec<Seg>,
    local_pref: Option<u32>,
    origin: Origin,
    med: Option<u32>,
    /// Index into the oracle's next-hop table; `None` carries no `NEXT_HOP`.
    next_hop: Option<usize>,
    received_at: u32,
    /// Last octet of the peer's BGP Identifier, 10.255.0.`id`.
    bgp_id: Option<u8>,
    /// Last octet of `ORIGINATOR_ID`, 10.255.0.`id`, if carried.
    originator_id: Option<u8>,
    cluster_len: usize,
}

/// Per next hop 203.0.113.`i + 1`: whether it is reachable, and its IGP
/// cost if one is known.
type NextHops = Vec<(bool, Option<u32>)>;

/// The neighboring AS for (c): `None` is the local AS.
fn model_neighbor_as(path: &[Seg]) -> Option<u32> {
    // RFC 5065 §5.3: skip the confederation segments; (2) if the first
    // other segment is an AS_SEQUENCE, its leftmost AS; (1) if there is
    // none, the local AS. RFC 4271 §9.1.2.2 (c): an empty path, or an
    // aggregate that "begins with an AS_SET", is from the local AS.
    match path
        .iter()
        .find(|s| !matches!(s, Seg::ConfedSequence(_) | Seg::ConfedSet(_)))
    {
        Some(Seg::Sequence(asns)) => Some(asns[0]),
        _ => None,
    }
}

/// (a): "when counting this number, an `AS_SET` counts as 1, no matter how
/// many ASes are in the set"; RFC 5065 §5.3 (3): confederation segments
/// "SHOULD NOT be counted".
fn model_path_length(path: &[Seg]) -> usize {
    path.iter()
        .map(|s| match s {
            Seg::Sequence(a) => a.len(),
            Seg::Set(_) => 1,
            Seg::ConfedSequence(_) | Seg::ConfedSet(_) => 0,
        })
        .sum()
}

fn origin_number(o: Origin) -> u8 {
    // RFC 4271 §4.3: IGP 0, EGP 1, INCOMPLETE 2.
    match o {
        Origin::Igp => 0,
        Origin::Egp => 1,
        Origin::Incomplete => 2,
    }
}

/// Keeps the candidates with the smallest `key`.
fn keep_min<K: Ord>(set: &mut Vec<&Spec>, key: impl Fn(&Spec) -> K) {
    if let Some(best) = set.iter().map(|s| key(s)).min() {
        set.retain(|s| key(s) == best);
    }
}

/// The decision process of RFC 4271 §9.1.2 and §9.1.2.2, by elimination as
/// the RFC describes it, with this crate's documented local rules marked.
/// Returns the winning peer address octet.
fn model_select(specs: &[Spec], next_hops: &NextHops) -> Option<u8> {
    // §9.1.2: a route whose NEXT_HOP is not resolvable is excluded. A route
    // with no NEXT_HOP is not checked (the crate's caller contract).
    let mut set: Vec<&Spec> = specs
        .iter()
        .filter(|s| s.next_hop.is_none_or(|i| next_hops[i].0))
        .collect();

    // §9.1.1/§9.1.2: the highest degree of preference, LOCAL_PREF here,
    // missing taken as 100 (local rule: the conventional default).
    keep_min(&mut set, |s| std::cmp::Reverse(s.local_pref.unwrap_or(100)));
    // (a) fewest ASes.
    keep_min(&mut set, |s| model_path_length(&s.path));
    // (b) lowest ORIGIN.
    keep_min(&mut set, |s| origin_number(s.origin));
    // (c) for m, n still under consideration: if neighborAS(m) ==
    // neighborAS(n) and MED(n) < MED(m), remove m. A missing MED is 0.
    let med = |s: &Spec| s.med.unwrap_or(0);
    let before = set.clone();
    set.retain(|m| {
        !before
            .iter()
            .any(|n| model_neighbor_as(&n.path) == model_neighbor_as(&m.path) && med(n) < med(m))
    });
    // Local rule: a locally originated route first. Then (d): "If at least
    // one of the candidate routes was received via EBGP, remove from
    // consideration all routes that were received via IBGP", confederation
    // members counting as internal (RFC 5065 §5.3 (4)).
    let rank = |s: &Spec| match s.kind {
        PeerType::Local => 0,
        PeerType::External => 1,
        PeerType::Internal | PeerType::ConfedMember => 2,
    };
    keep_min(&mut set, rank);
    // (e) lowest interior cost; "If the NEXT_HOP hop for a route is
    // reachable, but no cost can be determined, then this step should be
    // skipped". A route with no NEXT_HOP has no cost either.
    let cost = |s: &Spec| s.next_hop.and_then(|i| next_hops[i].1);
    if set.iter().all(|s| cost(s).is_some()) {
        keep_min(&mut set, cost);
    }
    // Local rule, a documented deviation (issue #73): among eBGP routes the
    // oldest wins, unless two of the routes still under consideration come
    // from peers with the same BGP Identifier (RFC 5004 §3: "SHOULD NOT be
    // applied when both paths are from peers with an identical BGP
    // identifier"); then the step is skipped for all of them.
    let all_external = set.iter().all(|s| s.kind == PeerType::External);
    let ids: Vec<u8> = set.iter().filter_map(|s| s.bgp_id).collect();
    let shared = (0..ids.len()).any(|i| ids[i + 1..].contains(&ids[i]));
    if all_external && !shared {
        keep_min(&mut set, |s| s.received_at);
    }
    // (f) lowest BGP Identifier; RFC 4456 §9: "If a route carries the
    // ORIGINATOR_ID attribute, then in Step f) the ORIGINATOR_ID SHOULD be
    // treated as the BGP Identifier". Local rule: an unknown identifier
    // ranks after every known one.
    keep_min(&mut set, |s| match s.originator_id.or(s.bgp_id) {
        Some(id) => (0, id),
        None => (1, 0),
    });
    // RFC 4456 §9, between (f) and (g): the shorter CLUSTER_LIST.
    keep_min(&mut set, |s| s.cluster_len);
    // (g) the lowest peer address.
    keep_min(&mut set, |s| s.addr);
    assert!(set.len() <= 1, "the model must end with at most one route");
    set.first().map(|s| s.addr)
}

// ── Building the routes ──────────────────────────────────────────────────────

fn build(spec: &Spec) -> (PeerId, Route<Ipv4Addr>) {
    let to_asns = |v: &[u32]| v.iter().copied().map(Asn::new).collect::<Vec<_>>();
    let segments = spec
        .path
        .iter()
        .map(|s| match s {
            Seg::Sequence(a) => AsPathSegment::Sequence(to_asns(a)),
            Seg::Set(a) => AsPathSegment::Set(to_asns(a)),
            Seg::ConfedSequence(a) => AsPathSegment::ConfedSequence(to_asns(a)),
            Seg::ConfedSet(a) => AsPathSegment::ConfedSet(to_asns(a)),
        })
        .collect();
    let mut b = RouteBuilder::new(
        "198.51.100.0/24".parse().unwrap(),
        spec.origin,
        AsPath::from_segments(segments),
    )
    .peer_type(spec.kind);
    if let Some(lp) = spec.local_pref {
        b = b.local_pref(LocalPref::new(lp));
    }
    if let Some(m) = spec.med {
        b = b.med(Med::new(m));
    }
    if let Some(i) = spec.next_hop {
        b = b.next_hop(next_hop(i));
    }
    if let Some(id) = spec.bgp_id {
        b = b.peer_bgp_id(Ipv4Addr::new(10, 255, 0, id));
    }
    if let Some(id) = spec.originator_id {
        b = b.originator_id(Ipv4Addr::new(10, 255, 0, id));
    }
    if spec.cluster_len > 0 {
        b = b.cluster_list((1..=u32::try_from(spec.cluster_len).unwrap()).collect());
    }
    let mut route = b.build();
    route.received_at = spec.received_at;
    (peer(spec.addr), route)
}

fn next_hop(i: usize) -> NextHop {
    NextHop::V4(Ipv4Addr::new(203, 0, 113, u8::try_from(i + 1).unwrap()))
}

struct TableOracle(NextHops);

impl TableOracle {
    fn entry(&self, nh: &NextHop) -> (bool, Option<u32>) {
        match nh {
            NextHop::V4(a) => self.0[usize::from(a.octets()[3]) - 1],
            _ => unreachable!("the model only builds IPv4 next hops"),
        }
    }
}

impl NextHopOracle for TableOracle {
    fn is_reachable(&self, nh: &NextHop) -> bool {
        self.entry(nh).0
    }
    fn igp_metric(&self, nh: &NextHop) -> Option<u32> {
        self.entry(nh).1
    }
}

// ── Generators ───────────────────────────────────────────────────────────────

const NEXT_HOPS: usize = 4;

/// ASNs drawn from small pools so that neighboring ASes coincide often.
fn arb_asns() -> impl Strategy<Value = Vec<u32>> {
    prop_oneof![
        3 => prop::collection::vec(64496u32..=64498, 1..=1),
        1 => prop::collection::vec(64496u32..=64498, 2..=2),
    ]
}

fn arb_confed_asns() -> impl Strategy<Value = Vec<u32>> {
    prop::collection::vec(64510u32..=64511, 1..=2)
}

/// Confederation segments, as they lead a path inside a confederation.
fn arb_confed_prefix() -> impl Strategy<Value = Vec<Seg>> {
    prop::collection::vec(
        prop_oneof![
            arb_confed_asns().prop_map(Seg::ConfedSequence),
            arb_confed_asns().prop_map(Seg::ConfedSet),
        ],
        0..=2,
    )
}

/// Ordinary segments; the first may be an `AS_SET` (an aggregate). Mostly
/// short, so that (a) often ties.
fn arb_tail() -> impl Strategy<Value = Vec<Seg>> {
    let segment = || {
        prop_oneof![
            3 => arb_asns().prop_map(Seg::Sequence),
            1 => arb_asns().prop_map(Seg::Set),
        ]
    };
    prop_oneof![
        3 => prop::collection::vec(segment(), 0..=1),
        1 => prop::collection::vec(segment(), 2..=2),
    ]
}

/// A well-formed path for a route of `kind`. An eBGP peer prepends its own
/// AS as an `AS_SEQUENCE` (RFC 4271 §5.1.2) and strips confederation
/// segments when leaving one (RFC 5065 §5.3/§6), so its path begins with a
/// sequence. Routes from inside the AS or confederation may be empty,
/// confederation-only, or begin with a set. No path holds the local AS,
/// which would be an AS loop excluded before selection.
fn arb_path(kind: PeerType) -> BoxedStrategy<Vec<Seg>> {
    match kind {
        PeerType::External => (arb_asns(), arb_tail())
            .prop_map(|(first, rest)| {
                let mut p = vec![Seg::Sequence(first)];
                p.extend(rest);
                p
            })
            .boxed(),
        PeerType::Local => arb_tail().boxed(),
        PeerType::Internal | PeerType::ConfedMember => (arb_confed_prefix(), arb_tail())
            .prop_map(|(mut p, rest)| {
                p.extend(rest);
                p
            })
            .boxed(),
    }
}

fn arb_origin() -> impl Strategy<Value = Origin> {
    prop_oneof![
        Just(Origin::Igp),
        Just(Origin::Egp),
        Just(Origin::Incomplete)
    ]
}

fn arb_kind() -> impl Strategy<Value = PeerType> {
    prop_oneof![
        Just(PeerType::Internal),
        Just(PeerType::ConfedMember),
        Just(PeerType::External),
        Just(PeerType::Local),
    ]
}

/// One candidate of `kind` (any kind if `None`), with its address filled
/// in later. Ranges are narrow so that every step is reached and ties are
/// common.
fn arb_spec(kind: Option<PeerType>) -> impl Strategy<Value = Spec> {
    let kind = match kind {
        Some(k) => Just(k).boxed(),
        None => arb_kind().boxed(),
    };
    kind.prop_flat_map(|kind| {
        (
            arb_path(kind),
            prop::option::weighted(0.5, 99u32..=101),
            arb_origin(),
            prop::option::of(0u32..=2),
            prop::option::weighted(0.9, 0..NEXT_HOPS),
            0u32..=2,
            (
                prop::option::weighted(0.9, 1u8..=3),
                prop::option::weighted(0.15, 1u8..=3),
                prop_oneof![4 => Just(0usize), 1 => 1usize..=2],
            ),
        )
            .prop_map(
                move |(
                    path,
                    local_pref,
                    origin,
                    med,
                    next_hop,
                    received_at,
                    (bgp_id, originator_id, cluster_len),
                )| Spec {
                    addr: 0,
                    kind,
                    path,
                    local_pref,
                    origin,
                    med,
                    next_hop,
                    received_at,
                    bgp_id,
                    originator_id,
                    cluster_len,
                },
            )
    })
}

/// How much of each candidate a set copies from its first, so that the
/// later steps are reached often.
#[derive(Debug, Clone, Copy)]
enum Tie {
    /// Nothing: independent candidates.
    None,
    /// `LOCAL_PREF` and ORIGIN.
    Preference,
    /// Also the peer type and the whole `AS_PATH`: every route ties through
    /// (d) except on MED.
    Path,
}

/// 1–6 candidates with distinct, shuffled peer addresses, and the oracle's
/// next-hop table. Half the sets are of one peer type, and most share some
/// attributes ([`Tie`]), so that the steps after (d) are reached often.
fn arb_set() -> impl Strategy<Value = (Vec<Spec>, NextHops)> {
    (
        prop::option::of(arb_kind()),
        prop_oneof![Just(Tie::None), Just(Tie::Preference), Just(Tie::Path)],
    )
        .prop_flat_map(|(kind, tie)| {
            (
                prop::collection::vec(arb_spec(kind), 1..=6),
                Just((1u8..=8).collect::<Vec<_>>()).prop_shuffle(),
                prop::collection::vec(
                    (
                        prop::bool::weighted(0.9),
                        prop::option::weighted(0.8, 0u32..=2),
                    ),
                    NEXT_HOPS,
                ),
            )
                .prop_map(move |(mut specs, addrs, hops)| {
                    for (s, a) in specs.iter_mut().zip(addrs) {
                        s.addr = a;
                    }
                    let first = specs[0].clone();
                    for s in &mut specs[1..] {
                        if matches!(tie, Tie::Preference | Tie::Path) {
                            s.local_pref = first.local_pref;
                            s.origin = first.origin;
                        }
                        if matches!(tie, Tie::Path) {
                            s.kind = first.kind;
                            s.path.clone_from(&first.path);
                        }
                    }
                    (specs, hops)
                })
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8192))]

    /// `select_best` (every next hop reachable, no cost) chooses the
    /// model's route.
    #[test]
    fn select_best_matches_the_rfc_model((specs, _) in arb_set()) {
        let all_reachable: NextHops = vec![(true, None); NEXT_HOPS];
        let expected = model_select(&specs, &all_reachable).map(peer);
        let map: HashMap<_, _> = specs.iter().map(build).collect();
        prop_assert_eq!(select_best(&map).map(|(p, _)| p), expected, "{:#?}", specs);
    }

    /// With an oracle (step 1's exclusion and (e)'s cost, set-level), in
    /// the map's order and in two other offered orders, selection chooses
    /// the model's route.
    #[test]
    fn select_best_with_oracle_matches_the_rfc_model((specs, hops) in arb_set()) {
        let expected = model_select(&specs, &hops).map(peer);
        let oracle = TableOracle(hops.clone());
        let routes: Vec<_> = specs.iter().map(build).collect();
        let map: HashMap<_, _> = routes.iter().cloned().collect();
        prop_assert_eq!(
            select_best_with_oracle(&map, &oracle).map(|(p, _)| p),
            expected,
            "{:#?} {:?}", specs, hops
        );
        let forward = select_best_among(routes.iter().map(|(p, r)| (p, r)), &oracle);
        prop_assert_eq!(forward.map(|(p, _)| p), expected);
        let backward = select_best_among(routes.iter().rev().map(|(p, r)| (p, r)), &oracle);
        prop_assert_eq!(backward.map(|(p, _)| p), expected);
    }
}
