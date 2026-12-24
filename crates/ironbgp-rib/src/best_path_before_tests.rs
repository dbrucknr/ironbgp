//! Best-path selection as it was before #522, which built its sets on the
//! heap, kept as the oracle the selection must agree with: the same winner
//! for every set of candidates and every oracle. The allocations themselves
//! are counted in `tests/selection_allocations.rs`.

use std::{
    cmp::Ordering,
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
};

use ironbgp_types::{AsPath, AsPathSegment, Asn, LocalPref, Med, NextHop, Nlri, Origin, PeerType};
use proptest::prelude::*;

use super::{
    Candidate, NeighborAs, neighbor_as, next_hop_resolves, peer_type_rank, prefer_candidates,
    select_best_among,
};
use crate::{PeerId, Route, RouteBuilder, RouteRef, oracle::NextHopOracle};

// ── The selection before #522 ────────────────────────────────────────────────

/// `select_best_among` as it was before #522, unchanged but for the name,
/// the `neighbor` field `Candidate` gained and the age step #73 removed.
fn select_best_among_before<'a, A: ipnetx::interfaces::IpAddress>(
    candidates: impl IntoIterator<Item = (&'a PeerId, RouteRef<'a, A>)>,
    oracle: &dyn NextHopOracle,
) -> Option<(PeerId, RouteRef<'a, A>)> {
    let reachable: Vec<_> = candidates
        .into_iter()
        .filter(|(_, route)| next_hop_resolves(*route, oracle))
        .collect();

    match reachable.as_slice() {
        [] => return None,
        [(peer, route)] => return Some((**peer, *route)),
        _ => {}
    }

    let reachable: Vec<Candidate<'_, A>> = reachable
        .into_iter()
        .map(|(peer, route)| Candidate {
            peer,
            route,
            igp_metric: route.next_hop().and_then(|nh| oracle.igp_metric(&nh)),
            neighbor: neighbor_as(route.as_path()),
        })
        .collect();

    let survivors = contenders_before(&reachable);
    let use_cost = survivors.iter().all(|c| c.igp_metric.is_some());
    let mut groups: HashMap<NeighborAs, Vec<Candidate<'_, A>>> = HashMap::new();
    for c in reachable {
        groups
            .entry(neighbor_as(c.route.as_path()))
            .or_default()
            .push(c);
    }

    let group_winners: Vec<_> = groups
        .into_values()
        .filter_map(|group| {
            group
                .into_iter()
                .max_by(|a, b| prefer_candidates(a, b, use_cost))
        })
        .collect();

    group_winners
        .into_iter()
        .max_by(|a, b| prefer_candidates(a, b, use_cost))
        .map(|c| (*c.peer, c.route))
}

/// `contenders` as it was before #522.
fn contenders_before<'s, 'a, A: ipnetx::interfaces::IpAddress>(
    set: &'s [Candidate<'a, A>],
) -> Vec<&'s Candidate<'a, A>> {
    let mut left: Vec<&Candidate<'a, A>> = set.iter().collect();
    for step in [
        |a: RouteRef<'_, A>, b: RouteRef<'_, A>| {
            a.local_pref()
                .unwrap_or(LocalPref::DEFAULT)
                .cmp(&b.local_pref().unwrap_or(LocalPref::DEFAULT))
        },
        |a: RouteRef<'_, A>, b: RouteRef<'_, A>| {
            b.as_path().path_length().cmp(&a.as_path().path_length())
        },
        |a: RouteRef<'_, A>, b: RouteRef<'_, A>| b.origin().cmp(&a.origin()),
    ] {
        let Some(best) = left
            .iter()
            .max_by(|x, y| step(x.route, y.route))
            .map(|c| c.route)
        else {
            return left;
        };
        left.retain(|c| step(c.route, best) == Ordering::Equal);
    }
    let med = |c: &Candidate<'a, A>| c.route.med().map_or(0, Med::as_u32);
    let snapshot = left.clone();
    left.retain(|m| {
        let nm = neighbor_as(m.route.as_path());
        !snapshot
            .iter()
            .any(|n| neighbor_as(n.route.as_path()) == nm && med(n) < med(m))
    });
    if let Some(best) = left
        .iter()
        .map(|c| peer_type_rank(c.route.peer_type()))
        .max()
    {
        left.retain(|c| peer_type_rank(c.route.peer_type()) == best);
    }
    left
}

// ── Equivalence ──────────────────────────────────────────────────────────────

/// Answers from a table: next hop `192.0.2.n` is unreachable for `n` in
/// `unreachable`, and has IGP cost `costs[n]` (`None`: unknown).
struct Table {
    unreachable: Vec<u8>,
    costs: Vec<Option<u32>>,
}

impl Table {
    fn host(next_hop: &NextHop) -> usize {
        match next_hop {
            NextHop::V4(a) => usize::from(a.octets()[3]),
            _ => 0,
        }
    }
}

impl NextHopOracle for Table {
    fn is_reachable(&self, next_hop: &NextHop) -> bool {
        #[allow(clippy::cast_possible_truncation, reason = "hosts are below 256")]
        let host = Self::host(next_hop) as u8;
        !self.unreachable.contains(&host)
    }

    fn igp_metric(&self, next_hop: &NextHop) -> Option<u32> {
        self.costs.get(Self::host(next_hop)).copied().flatten()
    }
}

/// One candidate's attributes, from small ranges so that ties are common.
#[derive(Debug, Clone)]
struct Shape {
    local_pref: u32,
    path: Vec<u32>,
    confed_first: bool,
    origin: u8,
    med: Option<u32>,
    peer_type: u8,
    bgp_id: Option<u8>,
    next_hop: u8,
    received_at: u32,
}

fn shape() -> impl Strategy<Value = Shape> {
    (
        (
            99..=100u32,
            prop::collection::vec(64496..=64499u32, 0..=3),
            any::<bool>(),
        ),
        (0..=2u8, prop::option::of(0..=2u32), 0..=3u8),
        (prop::option::of(1..=3u8), 1..=6u8, 0..=2u32),
    )
        .prop_map(
            |(
                (local_pref, path, confed_first),
                (origin, med, peer_type),
                (bgp_id, next_hop, received_at),
            )| {
                Shape {
                    local_pref,
                    path,
                    confed_first,
                    origin,
                    med,
                    peer_type,
                    bgp_id,
                    next_hop,
                    received_at,
                }
            },
        )
}

fn route(s: &Shape) -> Route<Ipv4Addr> {
    let mut segments = Vec::new();
    if s.confed_first {
        segments.push(AsPathSegment::ConfedSequence(vec![Asn::new(64510)]));
    }
    if !s.path.is_empty() {
        segments.push(AsPathSegment::Sequence(
            s.path.iter().copied().map(Asn::new).collect(),
        ));
    }
    let origin = match s.origin {
        0 => Origin::Igp,
        1 => Origin::Egp,
        _ => Origin::Incomplete,
    };
    let peer_type = match s.peer_type {
        0 => PeerType::External,
        1 => PeerType::Internal,
        2 => PeerType::ConfedMember,
        _ => PeerType::Local,
    };
    let nlri: Nlri<Ipv4Addr> = "203.0.113.0/24".parse().unwrap();
    let mut b = RouteBuilder::new(nlri, origin, AsPath::from_segments(segments))
        .local_pref(LocalPref::new(s.local_pref))
        .peer_type(peer_type)
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, s.next_hop)));
    if let Some(m) = s.med {
        b = b.med(Med::new(m));
    }
    if let Some(id) = s.bgp_id {
        b = b.peer_bgp_id(Ipv4Addr::new(198, 51, 100, id));
    }
    let mut route = b.build();
    route.received_at = s.received_at;
    route
}

fn peer(i: usize) -> PeerId {
    PeerId::new(IpAddr::V4(Ipv4Addr::new(
        192,
        0,
        2,
        100 + u8::try_from(i).unwrap(),
    )))
}

/// Candidates tied on every step before (c), from two neighboring ASes, with
/// MEDs and later tie-breakers free: the sets where grouping by neighboring
/// AS decides the winner (a MED cycle: A beats B on MED, B beats C and C
/// beats A on later steps). The broad shapes above rarely tie that far.
fn tied_shape() -> impl Strategy<Value = Shape> {
    (
        64496..=64497u32,
        prop::option::of(0..=2u32),
        prop::option::of(1..=2u8),
        1..=3u8,
        0..=1u32,
    )
        .prop_map(|(first, med, bgp_id, next_hop, received_at)| Shape {
            local_pref: 100,
            path: vec![first],
            confed_first: false,
            origin: 0,
            med,
            peer_type: 0,
            bgp_id,
            next_hop,
            received_at,
        })
}

fn agree(shapes: &[Shape], oracle: &Table) -> Result<(), TestCaseError> {
    let routes: Vec<(PeerId, Route<Ipv4Addr>)> = shapes
        .iter()
        .enumerate()
        .map(|(i, s)| (peer(i), route(s)))
        .collect();
    let pairs = || routes.iter().map(|(p, r)| (p, r.view()));
    let now = select_best_among(pairs(), oracle).map(|(p, _)| p);
    let before = select_best_among_before(pairs(), oracle).map(|(p, _)| p);
    prop_assert_eq!(now, before);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    /// Sets tied up to (c), where the grouping decides: the same winner as
    /// before.
    #[test]
    fn selection_groups_by_neighboring_as_as_before(
        shapes in prop::collection::vec(tied_shape(), 2..=12),
        costs in prop::collection::vec(prop::option::of(0..=1u32), 4),
    ) {
        agree(&shapes, &Table { unreachable: vec![], costs })?;
    }

    /// Every set of up to twenty candidates, past the inline size, under
    /// every reachability and cost table: the same winner as before.
    #[test]
    fn selection_picks_what_it_picked_before(
        shapes in prop::collection::vec(shape(), 0..=20),
        unreachable in prop::collection::vec(1..=6u8, 0..=2),
        costs in prop::collection::vec(prop::option::of(0..=2u32), 7),
    ) {
        agree(&shapes, &Table { unreachable, costs })?;
    }
}
