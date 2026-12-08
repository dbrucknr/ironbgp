//! The Loc-RIB at size: RFC 4271 §9 through segment splits and flaps (#107).
//!
//! The Loc-RIB's tables grow a segment at a time (ADR-071), and a session's
//! teardown withdraws the prefixes its Adj-RIB-In names before it falls back
//! to a scan (`withdraw_peer_from`). Neither may change what the decision
//! process selects. The oracle is a model of the RIBs built from the steps
//! alone: each peer's Adj-RIB-In is what its UPDATEs left (RFC 4271 §3.1: an
//! announcement replaces the peer's route, a withdrawal removes it, and the
//! end of the session removes them all), and for each prefix the Loc-RIB
//! holds the route of the highest degree of preference among them (§9.1.2).
//! Every route here has a `LOCAL_PREF` different from the other peers' routes
//! for its prefix, so the degree of preference alone decides (§9.1.2.1) and
//! the model needs none of the tie-breaks.
//!
//! The table is several segments large, so segments split while sessions
//! flap, and a flap's list of the peer's prefixes is at times cut short, as
//! a list that missed some would be: the scan must still find the rest.

use std::collections::HashMap;
use std::net::Ipv4Addr;

use pathvector_types::{AsPath, LocalPref, Nlri, Origin};

use crate::growing::SEGMENT_ENTRIES;
use crate::mutants::{Mutant, activate};
use crate::oracle::AlwaysReachable;
use crate::{BestPathChange, LocRib, PeerId, Route, RouteBuilder};

/// A deterministic generator, so a failure names its seed and step.
struct XorShift(u64);

impl XorShift {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Prefix `i` of a run: a /32 in 10.0.0.0/8.
fn prefix(i: u64) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::from(0x0a00_0000 + u32::try_from(i).unwrap()), 32).unwrap()
}

const PEERS: u8 = 4;

fn peer(i: u8) -> PeerId {
    PeerId::from(Ipv4Addr::new(10, 255, 0, i + 1))
}

/// Eight segments' worth of prefixes. The prefixes a step may use grow with
/// the run, from a few to all of them, so the table grows, and its segments
/// split, all through it, flaps and all.
const PREFIXES: u64 = 8 * SEGMENT_ENTRIES as u64;
const STEPS: usize = 120_000;

/// The selected `LOCAL_PREF` of `nlri` in the model: the highest any peer's
/// Adj-RIB-In holds for it.
fn model_best(adj_in: &[HashMap<Nlri<Ipv4Addr>, u32>], nlri: Nlri<Ipv4Addr>) -> Option<u32> {
    adj_in.iter().filter_map(|t| t.get(&nlri)).max().copied()
}

/// One run; `Err` names the seed, the step and what differed.
fn run(seed: u64) -> Result<(), String> {
    let oracle = AlwaysReachable;
    let mut rng = XorShift(seed | 1);
    let mut rib: LocRib<Ipv4Addr> = LocRib::new();
    // The model: each peer's Adj-RIB-In, prefix -> LOCAL_PREF.
    let mut adj_in: Vec<HashMap<Nlri<Ipv4Addr>, u32>> = vec![HashMap::new(); usize::from(PEERS)];
    // What the change stream says the Loc-RIB holds.
    let mut replayed: HashMap<Nlri<Ipv4Addr>, Route<Ipv4Addr>> = HashMap::new();
    for step in 0..STEPS {
        let at = |what: String| format!("seed {seed} step {step}: {what}");
        let space = (PREFIXES * (step as u64 + 1) / STEPS as u64).max(16);
        let p = u8::try_from(rng.below(u64::from(PEERS))).unwrap();
        let held = &mut adj_in[usize::from(p)];
        let changes = match rng.below(1_000) {
            // An announcement; LOCAL_PREF `10 k + p` differs between peers.
            0..800 => {
                let nlri = prefix(rng.below(space));
                let lp = 100 + 10 * u32::try_from(rng.below(50)).unwrap() + u32::from(p);
                held.insert(nlri, lp);
                let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
                    .local_pref(LocalPref::new(lp))
                    .build();
                vec![rib.insert(peer(p), route, &oracle)]
            }
            // A withdrawal, of a prefix the peer may not have sent.
            800..990 => {
                let nlri = prefix(rng.below(space));
                held.remove(&nlri);
                vec![rib.withdraw(&peer(p), &nlri, &oracle)]
            }
            // The session ends: the prefixes its Adj-RIB-In names, in any
            // order, and at times only some of them. Peer 0's never does, so
            // the table keeps growing while the others' flap.
            _ if p == 0 => vec![],
            _ => {
                let mut named: Vec<_> = held.drain().map(|(n, _)| n).collect();
                if rng.below(2) == 0 {
                    let keep = rng.below(named.len() as u64 + 1);
                    named.truncate(usize::try_from(keep).unwrap());
                }
                rib.withdraw_peer_from(&peer(p), named, &oracle)
            }
        };
        for change in changes {
            match change {
                BestPathChange::Announced(nlri, route) => {
                    replayed.insert(nlri, route);
                }
                BestPathChange::Withdrawn(nlri) => {
                    if replayed.remove(&nlri).is_none() {
                        return Err(at(format!("withdrew {nlri}, never announced")));
                    }
                }
                BestPathChange::Unchanged => {}
            }
        }
        // A few prefixes at every step; all of them now and then, and last.
        let all = step % 4_000 == 0 || step + 1 == STEPS;
        let check: Vec<u64> = if all {
            (0..PREFIXES).collect()
        } else {
            (0..8).map(|_| rng.below(PREFIXES)).collect()
        };
        for i in check {
            let nlri = prefix(i);
            let expected = model_best(&adj_in, nlri).map(LocalPref::new);
            let lp = |r: Option<&Route<Ipv4Addr>>| r.and_then(|r| r.local_pref);
            let selected = lp(rib.best(&nlri));
            if selected != expected {
                return Err(at(format!(
                    "{nlri}: selected {selected:?}, model {expected:?}"
                )));
            }
            let streamed = lp(replayed.get(&nlri));
            if streamed != expected {
                return Err(at(format!(
                    "{nlri}: streamed {streamed:?}, model {expected:?}"
                )));
            }
        }
        if all {
            for (i, table) in adj_in.iter().enumerate() {
                let p = peer(u8::try_from(i).unwrap());
                let count = rib.candidate_count(&p);
                if count != table.len() {
                    return Err(at(format!(
                        "{p}: {count} candidates, model {}",
                        table.len()
                    )));
                }
            }
            if !rib.best_win_counts_consistent() {
                return Err(at("win or candidate counts differ from a recount".into()));
            }
        }
    }
    Ok(())
}

/// RFC 4271 §9.1.2 at a size of several segments, with sessions ending at
/// any step (#107, ADR-071).
#[test]
fn the_decision_process_agrees_with_a_model_through_splits_and_flaps() {
    for seed in [1, 2, 3] {
        run(seed).unwrap();
    }
}

/// Negative control: a teardown that trusts its list of prefixes leaves those
/// a cut-short list missed, and the model sees it.
#[test]
fn the_model_catches_a_teardown_that_trusts_its_list() {
    let _m = activate(Mutant::WithdrawPeerTrustsLikely);
    assert!(run(1).is_err());
}

/// Negative control: a split that leaves the directory naming the old segment
/// loses entries, and the model sees it: the runs reach the splits.
#[test]
fn the_model_catches_a_split_that_loses_entries() {
    let _m = activate(Mutant::SplitLeavesDirectory);
    let outcome = std::panic::catch_unwind(|| run(1));
    assert!(!matches!(outcome, Ok(Ok(()))));
}
