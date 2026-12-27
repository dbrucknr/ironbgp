// daemon/overlap_tests.rs — issue #673, ADR-101: steps of `FamilyQueue` that no
// session shows apart from the rest. What they are for is in
// `transient_coverage_tests`, judged from the UPDATEs.

use std::net::Ipv4Addr;
use std::time::Instant;

use ironbgp_rib::growing::SEGMENT_ENTRIES;
use ironbgp_rib::oracle::AlwaysReachable;
use ironbgp_rib::{AdjRibOut, LocRib, Owes, PeerId, RouteBuilder};
use ironbgp_types::{AsPath, NextHop, Nlri, Origin, PeerType};

use super::mutants::{self, Mutant};
use super::outbound_queue::{DirtySet, FamilyQueue, HoldBudget, HoldLimits, WalkMode};
use super::overlap::{
    LOSS_LOOKS, NOTED_MOST, Table, Unsent, WAITING_CHECKS, WaitingTurn, takes_over, turn_trace,
};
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
        self.whole_turn().prefixes
    }

    /// A turn of the withdrawals that wait, as the pump is given it.
    fn whole_turn(&mut self) -> WaitingTurn<Ipv4Addr> {
        let evaluated = &mut self.evaluated;
        let loc_rib = &self.loc_rib;
        let mut evaluate = |nlri: Nlri<Ipv4Addr>,
                            adj: &mut AdjRibOut<Ipv4Addr>,
                            _: &mut super::mrai::MraiTracker<Ipv4Addr>| {
            evaluated.push(nlri);
            let Some(best) = loc_rib.best(&nlri) else {
                adj.withdraw(&nlri);
                return DecisionKind::Withdraw;
            };
            adj.insert(best.to_route());
            match adj.owes(&nlri) {
                Owes::Announcement => DecisionKind::Announce,
                _ => DecisionKind::NoChange,
            }
        };
        let mut mrai = super::mrai::MraiTracker::new();
        let mut table = Table {
            loc_rib,
            evaluate: &mut evaluate,
            mrai: &mut mrai,
        };
        let mut budget = HoldBudget::new(HoldLimits::default());
        self.queue
            .waiting_turn(false, &mut self.adj, &mut table, 100, &mut budget)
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
    let queue = &mut side.queue;
    let index = queue.unsent.index(&queue.walked);
    index.get(n(HALF)).expect("owed").since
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

/// How many withdrawals wait in the tests of the work their turns take: enough
/// that work that grows with their number stands out from any constant.
const MANY: u32 = 20_000;

/// The peer holds `MANY` host routes inside a block that is announced and not
/// yet sent; then they are withdrawn, later, so each waits for the block
/// (ADR-101, rule 1). Returns them, in the order they began to wait.
fn many_waiting() -> (Side, Vec<Nlri<Ipv4Addr>>) {
    let mut side = Side::new();
    let first = u32::from(Ipv4Addr::new(198, 18, 0, 0));
    let hosts: Vec<String> = (0..MANY)
        .map(|i| format!("{}/32", Ipv4Addr::from(first + i)))
        .collect();
    for host in &hosts {
        side.at_peer(host);
    }
    side.step(&["198.18.0.0/15"], &[], false);
    let withdrawn: Vec<&str> = hosts.iter().map(String::as_str).collect();
    side.step(&[], &withdrawn, false);
    let hosts: Vec<Nlri<Ipv4Addr>> = hosts.iter().map(|host| n(host)).collect();
    for host in &hosts {
        side.queue.wait(*host);
    }
    assert_eq!(
        side.queue.waiting.order().len(),
        hosts.len(),
        "precondition: every withdrawal waits"
    );
    (side, hosts)
}

/// The most records of the turns that any one call may look at, whatever the
/// number waiting: what ADR-101 means by bounded work per pump step, for the
/// bookkeeping of whose turn it is.
const MOST_PER_CALL: usize = 4;

/// Codex review of #674: once more than half of the waiting withdrawals had
/// stopped waiting, sent or cancelled, the next one to stop rebuilt the order
/// of the turns from all of them, a pause under the state lock that grew with
/// their number. Each stop now looks at its own record only.
#[test]
fn a_withdrawal_that_stops_waiting_costs_the_same_however_many_wait() {
    let (mut side, hosts) = many_waiting();
    let mut most = 0;
    turn_trace::take();
    for host in &hosts {
        side.queue.remove(host);
        most = most.max(turn_trace::take());
    }
    assert!(side.queue.waiting.is_empty());
    assert!(
        most <= MOST_PER_CALL,
        "one withdrawal that stopped waiting looked at {most} records of {MANY}"
    );
}

/// Codex review of #674: the pump says a waiting turn was served after each
/// UPDATE it sends, and the withdrawal whose turn it was then went to the back
/// once more, found by a search from the front: after the first UPDATE, a walk
/// over every withdrawal that waits. It now goes to the back once a turn, and
/// is found by its ticket.
#[test]
fn a_turn_that_sends_several_updates_moves_its_withdrawal_back_once_cheaply() {
    let (mut side, hosts) = many_waiting();
    turn_trace::take();
    let turn = side.whole_turn();
    let looked = turn_trace::take();
    assert_eq!(
        turn.prefixes,
        [n("198.18.0.0/15")],
        "precondition: the turn sends what they wait for"
    );
    assert!(
        looked <= 2 * WAITING_CHECKS,
        "the turn looked at {looked} records"
    );
    for update in 1..=4 {
        side.queue.waiting_served(false, &turn);
        let looked = turn_trace::take();
        assert!(
            looked <= MOST_PER_CALL,
            "UPDATE {update} of the turn: {looked} records of {MANY} looked at"
        );
        if update > 1 {
            assert_eq!(looked, 0, "UPDATE {update} of the turn moved it back again");
        }
    }
    let order = side.queue.waiting.order();
    assert_eq!(
        order.first(),
        Some(&hosts[1]),
        "the next one's turn is next"
    );
    assert_eq!(order.last(), Some(&hosts[0]), "the one served is last");
    assert_eq!(order.len(), hosts.len());
}

/// Negative controls: with the order of the turns rebuilt from all of them as
/// withdrawals stop waiting, or the withdrawal served found by a search and
/// moved back after every UPDATE, the checks above fail.
#[test]
fn the_turn_cost_checks_fail_with_a_rebuild_or_a_search() {
    for (mutant, check) in [
        (
            Mutant::WaitingRebuiltOnRemoval,
            a_withdrawal_that_stops_waiting_costs_the_same_however_many_wait as fn(),
        ),
        (
            Mutant::WaitingServedSearches,
            a_turn_that_sends_several_updates_moves_its_withdrawal_back_once_cheaply,
        ),
    ] {
        let _on = mutants::activate(mutant);
        let failed = std::panic::catch_unwind(check).is_err();
        assert!(failed, "the check passed with {mutant:?}");
    }
}

/// Codex review of #674: when the last of a burst of waiting withdrawals
/// stopped waiting, the table sized for the burst was freed there, under the
/// state lock, in time that grows with the most that waited. It is now kept
/// aside for the pump to retire off the lock (`take_waiting_spare`), and only
/// once.
fn a_burst_of_waiting_is_kept_for_the_pump_to_free() {
    let (mut side, hosts) = many_waiting();
    for host in &hosts {
        side.queue.remove(host);
    }
    assert!(side.queue.waiting.is_empty());
    let spare = side.queue.waiting.take_spare();
    assert!(
        spare.segments() >= hosts.len().div_ceil(SEGMENT_ENTRIES),
        "the storage of {MANY} waiting withdrawals was freed in place"
    );
    assert!(side.queue.waiting.take_spare().is_empty(), "kept once");
}

#[test]
fn a_burst_of_waiting_is_freed_off_the_lock_not_in_place() {
    a_burst_of_waiting_is_kept_for_the_pump_to_free();
    // Negative control: freed where the last one stops waiting.
    let _on = mutants::activate(Mutant::WaitingDroppedInPlace);
    let failed = std::panic::catch_unwind(a_burst_of_waiting_is_kept_for_the_pump_to_free);
    assert!(
        failed.is_err(),
        "the check passed with the storage dropped in place"
    );
}

// ── What a walk has marked and not yet sent (#706) ──────────────────────────

fn nth(i: usize) -> Nlri<Ipv4Addr> {
    let i = u32::try_from(i).unwrap();
    Nlri::new(Ipv4Addr::from(0x0a00_0000 | (i << 8)), 24).unwrap()
}

/// Notes `count` walked prefixes, owed since `since`, none of them sent.
fn noted(count: usize, since: u64) -> (DirtySet<Ipv4Addr>, Unsent<Ipv4Addr>) {
    let mut walked = DirtySet::default();
    let mut unsent = Unsent::default();
    for i in 0..count {
        walked.mark(nth(i), false);
        let seq = walked.seq_of(&nth(i)).unwrap();
        unsent.note(&walked, nth(i), seq, since);
    }
    (walked, unsent)
}

/// The notes are bounded: past `NOTED_MOST` they are put in the index, and
/// none is lost or changes its time for it.
fn notes_kept_past_the_bound() -> usize {
    let count = 3 * NOTED_MOST;
    let (walked, mut unsent) = noted(count, 7);
    let kept = unsent.noted();
    let index = unsent.index(&walked);
    assert_eq!(index.len(), count, "every noted prefix is in the index");
    for i in [0, NOTED_MOST, count - 1] {
        assert_eq!(index.get(nth(i)).unwrap().since, 7);
    }
    kept
}

#[test]
fn the_notes_of_a_walk_are_bounded() {
    assert!(notes_kept_past_the_bound() <= NOTED_MOST);
    let _on = mutants::activate(Mutant::WalkedNotBounded);
    assert_eq!(
        notes_kept_past_the_bound(),
        3 * NOTED_MOST,
        "negative control"
    );
}

/// Each noted prefix keeps the time it was noted with, though a later note
/// has another; and one that was sent is not put in the index.
#[test]
fn a_note_keeps_its_time_and_goes_with_its_entry() {
    let (mut walked, mut unsent) = noted(2, 5);
    walked.mark(nth(2), false);
    let seq = walked.seq_of(&nth(2)).unwrap();
    unsent.note(&walked, nth(2), seq, 3);
    assert_eq!(unsent.oldest(), Some(3));
    // The first is sent: its note does not count any more.
    walked.remove(&nth(0));
    unsent.left(&walked);
    unsent.sent(nth(0));
    let index = unsent.index(&walked);
    assert!(index.get(nth(0)).is_none(), "sent");
    assert_eq!(index.get(nth(1)).unwrap().since, 5);
    assert_eq!(index.get(nth(2)).unwrap().since, 3);
    assert_eq!(index.len(), 2);
}

/// What `oldest` says from the notes alone: only a note whose entry is still
/// pending counts, as the first always is.
#[test]
fn the_oldest_counts_only_notes_still_pending() {
    let (mut walked, mut unsent) = noted(2, 4);
    assert_eq!(unsent.oldest(), Some(4));
    for i in 0..2 {
        walked.remove(&nth(i));
        unsent.left(&walked);
    }
    assert_eq!(unsent.noted(), 0);
    assert_eq!(unsent.oldest(), None);
}
