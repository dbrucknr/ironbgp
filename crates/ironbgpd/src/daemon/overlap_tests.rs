// daemon/overlap_tests.rs — issue #673, ADR-101: steps of `FamilyQueue` that no
// session shows apart from the rest. What they are for is in
// `transient_coverage_tests`, judged from the UPDATEs.

use std::net::Ipv4Addr;
use std::time::Instant;

use ironbgp_rib::oracle::AlwaysReachable;
use ironbgp_rib::{AdjRibOut, LocRib, Owes, PeerId, RouteBuilder};
use ironbgp_types::{AsPath, NextHop, Nlri, Origin, PeerType};

use super::mutants::{self, Mutant};
use super::outbound_queue::{FamilyQueue, HoldBudget, HoldLimits, WalkMode};
use super::overlap::{LOSS_LOOKS, Table, takes_over};
use crate::outbound::{DecisionKind, PrefixDecision};

type Route = ironbgp_rib::Route<Ipv4Addr>;

fn n(prefix: &str) -> Nlri<Ipv4Addr> {
    prefix.parse().unwrap()
}

fn route(prefix: &str) -> Route {
    RouteBuilder::new(n(prefix), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .peer_type(PeerType::Local)
        .build()
}

/// One session's IPv4 side, and a table whose every route may be sent.
struct Side {
    queue: FamilyQueue<Ipv4Addr>,
    adj: AdjRibOut<Ipv4Addr>,
    loc_rib: LocRib<Ipv4Addr>,
    /// The prefixes that were evaluated, in order.
    evaluated: Vec<Nlri<Ipv4Addr>>,
}

impl Side {
    fn new() -> Self {
        let peer = PeerId::new(Ipv4Addr::new(192, 0, 2, 10).into());
        Self {
            queue: FamilyQueue::default(),
            adj: AdjRibOut::new(peer, PeerType::Internal),
            loc_rib: LocRib::new(),
            evaluated: vec![],
        }
    }

    fn in_table(&mut self, prefix: &str) {
        let local = PeerId::new(Ipv4Addr::UNSPECIFIED.into());
        self.loc_rib.insert(local, route(prefix), &AlwaysReachable);
    }

    /// The peer has been sent `prefix`.
    fn at_peer(&mut self, prefix: &str) {
        self.adj.insert(route(prefix));
        self.adj.sent(&n(prefix));
    }

    /// One step of changes, as the pump applies them.
    fn step(&mut self, announced: &[&str], withdrawn: &[&str], withdrawals_first: bool) {
        let mut decisions = vec![];
        for prefix in announced {
            self.adj.insert(route(prefix));
            decisions.push(PrefixDecision::Announce(route(prefix)));
        }
        let at = if withdrawals_first {
            0
        } else {
            decisions.len()
        };
        for prefix in withdrawn {
            self.adj.withdraw(&n(prefix));
            decisions.insert(at, PrefixDecision::Withdraw(n(prefix)));
        }
        self.queue
            .apply(&self.adj, &self.loc_rib, &decisions, Instant::now());
    }

    /// A turn of the withdrawals that wait: what it would send.
    fn turn(&mut self) -> Vec<Nlri<Ipv4Addr>> {
        let evaluated = &mut self.evaluated;
        let loc_rib = &self.loc_rib;
        let mut evaluate = |nlri: Nlri<Ipv4Addr>, adj: &mut AdjRibOut<Ipv4Addr>| {
            evaluated.push(nlri);
            let Some(best) = loc_rib.best(&nlri) else {
                adj.withdraw(&nlri);
                return DecisionKind::Withdraw;
            };
            adj.insert(best.clone());
            match adj.owes(&nlri) {
                Owes::Announcement => DecisionKind::Announce,
                _ => DecisionKind::NoChange,
            }
        };
        let mut table = Table {
            loc_rib,
            evaluate: &mut evaluate,
        };
        let mut budget = HoldBudget::new(HoldLimits::default());
        self.queue
            .waiting_turn(&mut self.adj, &mut table, 100, &mut budget)
            .prefixes
    }
}

const BLOCK: &str = "198.51.100.0/24";
const HALF: &str = "198.51.100.0/25";

/// The peer holds the block. It was withdrawn, and then export policy changed,
/// and the table has the block: so the peer is to keep it. The walk that the
/// change began has yet to say so.
fn an_old_withdrawal() -> Vec<Nlri<Ipv4Addr>> {
    let mut side = Side::new();
    side.at_peer(BLOCK);
    side.in_table(BLOCK);
    side.step(&[], &[BLOCK], false);
    let end = side.loc_rib.last_best_prefix();
    side.queue.request_walk(WalkMode::Reevaluate, end);
    side.queue.wait(n(BLOCK));
    side.turn()
}

#[test]
fn a_withdrawal_older_than_the_policy_is_evaluated_again() {
    assert_eq!(an_old_withdrawal(), []);
    let _on = mutants::activate(Mutant::OldWithdrawalNotRenewed);
    assert_eq!(an_old_withdrawal(), [n(BLOCK)], "negative control");
}

/// The walk has yet to reach a half of the withdrawn block, and the half is too
/// large for an UPDATE, so that it leaves the Adj-RIB-Out again when its turn
/// comes. What the withdrawal's next turn would send.
fn after_a_route_too_large() -> Vec<Nlri<Ipv4Addr>> {
    let mut side = Side::new();
    side.at_peer(BLOCK);
    side.in_table(HALF);
    let end = side.loc_rib.last_best_prefix();
    side.queue.request_walk(WalkMode::Refresh, end);
    side.step(&[], &[BLOCK], false);
    side.queue.wait(n(BLOCK));
    assert_eq!(side.turn(), [n(HALF)]);
    side.adj.withdraw(&n(HALF));
    side.queue.too_large(&side.adj, &side.loc_rib, n(HALF));
    let next = side.turn();
    if next == [n(BLOCK)] {
        assert_eq!(side.evaluated, [n(HALF)], "looked at once");
    }
    next
}

#[test]
fn a_withdrawal_looks_once_at_a_route_to_come() {
    assert_eq!(after_a_route_too_large(), [n(BLOCK)]);
    let _on = mutants::activate(Mutant::WithdrawalLooksAgain);
    assert_eq!(after_a_route_too_large(), [n(HALF)], "negative control");
}

/// One step withdraws the unsent block and announces a half, and names the
/// withdrawal first. Since when the half is then unsent: 1, as the block was.
fn replaced_in_one_step() -> u64 {
    let mut side = Side::new();
    side.step(&[BLOCK], &[], false);
    side.step(&[HALF], &[BLOCK], true);
    side.queue.unsent.get(n(HALF)).expect("owed").since
}

#[test]
fn a_replacement_in_the_same_step_inherits_whatever_the_order() {
    assert_eq!(replaced_in_one_step(), 1);
    let _on = mutants::activate(Mutant::InheritedMidStep);
    assert_eq!(replaced_in_one_step(), 2, "negative control");
}

/// A loss looks at a bounded number of routes to see whether a walk has yet to
/// send one that takes over. Past that it takes it that there is one.
#[test]
fn a_loss_gives_up_looking_on_the_safe_side() {
    let host = |i: usize| format!("198.51.100.{i}/32");
    for (held, others, expected) in [
        (LOSS_LOOKS, 0, false),
        (LOSS_LOOKS, 1, true),
        (LOSS_LOOKS + 1, 0, true),
        (0, 0, false),
        (0, 1, true),
    ] {
        let mut side = Side::new();
        for i in 0..held + others {
            side.in_table(&host(i));
            if i < held {
                side.at_peer(&host(i));
            }
        }
        assert_eq!(
            takes_over(&side.adj, &side.loc_rib, n(BLOCK), None),
            expected,
            "{held} held, {others} not"
        );
    }
    // And one around it, however many there are inside.
    let mut side = Side::new();
    side.in_table("198.51.0.0/16");
    assert!(takes_over(&side.adj, &side.loc_rib, n(BLOCK), None));
}
