//! The Loc-RIB against a reference model of the structure it replaced, driven
//! by a sequence of operations decoded from bytes: for the property test in
//! this crate and the `loc_rib_peer_index` fuzz target (`tools/ironbgp-fuzz`),
//! which run the same [`run`].
//!
//! The model is the Loc-RIB as it was before ADR-105, without its
//! optimisations: per prefix, a map from [`PeerId`] to the peer's candidate,
//! and the winner chosen by [`select_best_among`] over those `(PeerId,
//! route)` pairs, so it keys nothing by index and cannot reuse one. Selection
//! itself is checked against the RFC by the best-path tests; what is checked
//! here is that the Loc-RIB's storage, its peer index included, holds and
//! reports the same thing through every sequence.
//!
//! Operations: a peer announces or replaces a route (attribute variants
//! chosen so that every step of RFC 4271 §9.1.2.2 decides some ties, the
//! peer address included, whose order differs from the order peers are given
//! indices in); withdraws one; loses its session (all its routes withdrawn,
//! as at a peer's removal); its routes are marked stale for Graceful Restart
//! (RFC 4724 §4.2: re-inserted, `Staleness::GrStale`, still candidates) and
//! the stale ones swept; a next hop stops or starts resolving, and every
//! prefix is re-run. After each: the same best route and peer per prefix,
//! the same candidates, the same candidate and win counts per peer, the same
//! prefixes in the same order, and the Loc-RIB's own consistency audit
//! (peer slots against a recount of the candidates naming them).
//!
//! Not a stable API: compiled for tests and for the `model` feature only.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};

use ironbgp_types::{AsPath, Asn, LocalPref, Med, NextHop, Nlri, Origin};

use crate::{
    LocRib, PeerId, Route, RouteBuilder, RouteRef, SharedRoute, Staleness,
    best_path::select_best_among, oracle::NextHopOracle,
};

/// Peers by address. Indices are given in order of first insert, which the
/// operations choose, so index order and address order differ.
const PEERS: [[u8; 4]; 6] = [
    [192, 0, 2, 9],
    [192, 0, 2, 1],
    [198, 51, 100, 7],
    [192, 0, 2, 5],
    [203, 0, 113, 2],
    [192, 0, 2, 3],
];
const PREFIXES: u8 = 8;
const NEXT_HOPS: [Ipv4Addr; 3] = [
    Ipv4Addr::new(192, 0, 2, 101),
    Ipv4Addr::new(192, 0, 2, 102),
    Ipv4Addr::new(192, 0, 2, 103),
];

fn peer(i: u8) -> PeerId {
    PeerId::new(IpAddr::V4(Ipv4Addr::from(
        PEERS[usize::from(i) % PEERS.len()],
    )))
}

fn prefix(i: u8) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::new(198, 18, i % PREFIXES, 0), 24).expect("a /24")
}

/// A route whose attributes are picked by `v`'s bits, from few values so
/// that candidates often tie up to a late step: `LOCAL_PREF`, `AS_PATH` length,
/// MED, next hop, BGP Identifier (sometimes unknown), `ORIGINATOR_ID` (RFC
/// 4456 §9) and age.
fn route(p: u8, v: u8) -> Route<Ipv4Addr> {
    let asns: Vec<Asn> = (0..=u32::from(v & 1))
        .map(|k| Asn::new(64600 + k))
        .collect();
    let mut b = RouteBuilder::new(prefix(p), Origin::Igp, AsPath::from_sequence(asns)).next_hop(
        NextHop::V4(NEXT_HOPS[usize::from(v >> 1) % NEXT_HOPS.len()]),
    );
    if v & 0x08 != 0 {
        b = b.local_pref(LocalPref::new(200));
    }
    if v & 0x10 != 0 {
        b = b.med(Med::new(10));
    }
    match (v >> 5) & 3 {
        0 => {}
        1 => b = b.peer_bgp_id(Ipv4Addr::new(10, 0, 0, 9)),
        2 => b = b.peer_bgp_id(Ipv4Addr::new(10, 0, 0, 1)),
        _ => b = b.originator_id(Ipv4Addr::new(10, 0, 0, 5)),
    }
    let mut route = b.build();
    route.received_at = 1_000 + u32::from(v >> 7);
    route
}

/// Next hops that do not resolve, by bit.
struct Oracle(Cell<u8>);

impl NextHopOracle for Oracle {
    fn is_reachable(&self, nh: &NextHop) -> bool {
        !NEXT_HOPS
            .iter()
            .enumerate()
            .any(|(i, a)| *nh == NextHop::V4(*a) && self.0.get() & (1 << i) != 0)
    }
    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }
}

#[derive(Debug, Clone, Copy)]
enum Op {
    Announce { peer: u8, prefix: u8, variant: u8 },
    Withdraw { peer: u8, prefix: u8 },
    Lose { peer: u8 },
    MarkStale { peer: u8 },
    SweepStale { peer: u8 },
    Unresolve { next_hops: u8 },
}

fn decode(data: &[u8]) -> Vec<Op> {
    data.chunks(3)
        .map(|c| {
            let (a, b, v) = (
                c[0],
                c.get(1).copied().unwrap_or(0),
                c.get(2).copied().unwrap_or(0),
            );
            let peer = b % 6;
            let prefix = b / 6 % PREFIXES;
            match a % 16 {
                0..=6 => Op::Announce {
                    peer,
                    prefix,
                    variant: v,
                },
                7..=9 => Op::Withdraw { peer, prefix },
                10 | 11 => Op::Lose { peer },
                12 => Op::MarkStale { peer },
                13 => Op::SweepStale { peer },
                _ => Op::Unresolve { next_hops: v & 7 },
            }
        })
        .collect()
}

/// The structure before ADR-105: candidates keyed by peer address.
#[derive(Default)]
struct Model {
    prefixes: BTreeMap<Nlri<Ipv4Addr>, BTreeMap<PeerId, SharedRoute<Ipv4Addr>>>,
}

impl Model {
    fn best(
        &self,
        nlri: Nlri<Ipv4Addr>,
        oracle: &Oracle,
    ) -> Option<(PeerId, RouteRef<'_, Ipv4Addr>)> {
        let c = self.prefixes.get(&nlri)?;
        select_best_among(c.iter().map(|(p, r)| (p, r.view())), oracle)
    }

    fn of(&self, peer: PeerId) -> Vec<Nlri<Ipv4Addr>> {
        self.prefixes
            .iter()
            .filter(|(_, c)| c.contains_key(&peer))
            .map(|(n, _)| *n)
            .collect()
    }
}

/// Runs the operations `data` encodes on a [`LocRib`] and on the model, and
/// panics at the first difference.
///
/// # Panics
///
/// When the Loc-RIB and the model differ, or the Loc-RIB's audit fails.
pub fn run(data: &[u8]) {
    let oracle = Oracle(Cell::new(0));
    let mut rib: LocRib<Ipv4Addr> = LocRib::new();
    let mut model = Model::default();
    for (step, op) in decode(data).into_iter().enumerate() {
        match op {
            Op::Announce {
                peer: p,
                prefix: n,
                variant,
            } => {
                let r = SharedRoute::from(route(n, variant));
                rib.insert(peer(p), r.clone(), &oracle);
                model
                    .prefixes
                    .entry(prefix(n))
                    .or_default()
                    .insert(peer(p), r);
            }
            Op::Withdraw { peer: p, prefix: n } => {
                rib.withdraw(&peer(p), &prefix(n), &oracle);
                withdraw(&mut model, peer(p), prefix(n));
            }
            Op::Lose { peer: p } => {
                let held = model.of(peer(p));
                rib.withdraw_peer_from(&peer(p), held.iter().copied().take(1), &oracle);
                for n in held {
                    withdraw(&mut model, peer(p), n);
                }
            }
            Op::MarkStale { peer: p } => {
                for n in model.of(peer(p)) {
                    let c = model.prefixes.get_mut(&n).expect("held");
                    let mut r = c[&peer(p)].view().to_route();
                    r.staleness = Staleness::GrStale;
                    let r = SharedRoute::from(r);
                    c.insert(peer(p), r.clone());
                    rib.insert(peer(p), r, &oracle);
                }
            }
            Op::SweepStale { peer: p } => {
                for n in model.of(peer(p)) {
                    if model.prefixes[&n][&peer(p)].view().staleness() == Staleness::GrStale {
                        rib.withdraw(&peer(p), &n, &oracle);
                        withdraw(&mut model, peer(p), n);
                    }
                }
            }
            Op::Unresolve { next_hops } => {
                oracle.0.set(next_hops);
                rib.recompute_all(&oracle);
            }
        }
        compare(&rib, &model, &oracle, step, op);
    }
}

fn withdraw(model: &mut Model, peer: PeerId, nlri: Nlri<Ipv4Addr>) {
    if let Some(c) = model.prefixes.get_mut(&nlri) {
        c.remove(&peer);
        if c.is_empty() {
            model.prefixes.remove(&nlri);
        }
    }
}

fn compare(rib: &LocRib<Ipv4Addr>, model: &Model, oracle: &Oracle, step: usize, op: Op) {
    let at = || format!("step {step}, {op:?}");
    if let Err(e) = rib.consistency() {
        panic!("{}: audit: {e}", at());
    }
    let mut order = Vec::new();
    for i in 0..PREFIXES {
        let n = prefix(i);
        let want = model.best(n, oracle);
        if want.is_some() {
            order.push(n);
        }
        assert_eq!(
            rib.best_peer(&n),
            want.map(|(p, _)| p),
            "{}: best peer of {n}",
            at()
        );
        assert_eq!(rib.best(&n), want.map(|(_, r)| r), "{}: best of {n}", at());
        let held: Option<BTreeMap<PeerId, RouteRef<'_, Ipv4Addr>>> =
            rib.candidates(&n).map(|c| c.into_iter().collect());
        let wanted: Option<BTreeMap<PeerId, RouteRef<'_, Ipv4Addr>>> = model
            .prefixes
            .get(&n)
            .map(|c| c.iter().map(|(p, r)| (*p, r.view())).collect());
        assert_eq!(held, wanted, "{}: candidates of {n}", at());
        for p in 0..6 {
            let want = wanted.as_ref().and_then(|c| c.get(&peer(p)).copied());
            assert_eq!(
                rib.candidate_of(&n, peer(p)),
                want,
                "{}: {}'s candidate",
                at(),
                peer(p)
            );
        }
    }
    assert_eq!(
        rib.best_prefixes_after(None).collect::<Vec<_>>(),
        order,
        "{}: order",
        at()
    );
    let mut in_use = 0;
    for p in 0..6 {
        let held = model.of(peer(p)).len();
        assert_eq!(
            rib.candidate_count(&peer(p)),
            held,
            "{}: count of {}",
            at(),
            peer(p)
        );
        let wins = (0..PREFIXES)
            .filter(|&i| model.best(prefix(i), oracle).map(|(w, _)| w) == Some(peer(p)))
            .count();
        assert_eq!(
            rib.best_win_count(&peer(p)),
            wins,
            "{}: wins of {}",
            at(),
            peer(p)
        );
        in_use += usize::from(held > 0);
    }
    let (used, allocated) = rib.peer_slots();
    assert_eq!(used, in_use, "{}: slots in use", at());
    assert!(
        allocated <= PEERS.len(),
        "{}: {allocated} slots for 6 peers",
        at()
    );
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::run;

    proptest! {
        #![proptest_config(ProptestConfig { cases: 2048, ..ProptestConfig::default() })]

        #[test]
        fn the_loc_rib_matches_the_structure_it_replaced(
            data in proptest::collection::vec(any::<u8>(), 0..300)
        ) {
            run(&data);
        }
    }

    /// The reuse sequence, spelled out: peer 0 (192.0.2.9) takes slot 0 and
    /// peer 1 (192.0.2.1) slot 1; peer 0's session is lost, freeing slot 0;
    /// peer 2 (198.51.100.7) is given slot 0 and announces another prefix;
    /// peer 1 then withdraws, and peer 2 must be the only candidate left.
    #[test]
    fn a_reused_slot_never_names_its_old_peer() {
        let op = |a: u8, peer: u8, prefix: u8, v: u8| [a, prefix * 6 + peer, v];
        let seq: Vec<u8> = [
            op(0, 0, 0, 0),  // announce: peer 0, prefix 0
            op(0, 1, 0, 0),  // announce: peer 1, prefix 0
            op(10, 0, 0, 0), // lose peer 0
            op(0, 2, 1, 0),  // announce: peer 2, prefix 1 (slot 0 again)
            op(0, 2, 0, 0),  // announce: peer 2, prefix 0
            op(7, 1, 0, 0),  // withdraw: peer 1, prefix 0
        ]
        .concat();
        run(&seq);
    }
}

/// Negative controls: the model comparison fails for a Loc-RIB that frees a
/// peer slot still named by a candidate, and for one whose tie-breaking
/// follows peer index order instead of peer address.
#[cfg(test)]
mod controls {
    use crate::mutants::{Mutant, activate};

    use super::run;

    /// Deterministic byte strings: a xorshift stream, so the controls need
    /// no proptest shrinking to fail.
    fn inputs() -> impl Iterator<Item = Vec<u8>> {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        (0..400).map(move |_| {
            (0..240)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x.to_le_bytes()[0]
                })
                .collect()
        })
    }

    fn caught(mutant: Mutant) -> bool {
        inputs().any(|data| {
            let _guard = activate(mutant);
            std::panic::catch_unwind(|| run(&data)).is_err()
        })
    }

    #[test]
    fn the_inputs_pass_without_a_mutant() {
        for data in inputs() {
            run(&data);
        }
    }

    #[test]
    fn the_model_catches_a_slot_freed_while_held() {
        assert!(caught(Mutant::PeerSlotFreedWhileHeld));
    }

    #[test]
    fn the_model_catches_ties_broken_by_index() {
        assert!(caught(Mutant::SelectionComparesIndices));
    }
}
