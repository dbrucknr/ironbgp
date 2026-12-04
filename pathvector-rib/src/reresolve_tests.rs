//! `LocRib::reresolve` and `recompute_owed` (#421): after a change in how next
//! hops resolve, selection runs again for the prefixes it can affect, and only
//! those.
//!
//! The expected outcomes come from RFC 4271, not from the implementation:
//!
//! - §9.1.2: "If the `NEXT_HOP` attribute of a BGP route depicts an address
//!   that is not resolvable, or if it would become unresolvable if the route
//!   was installed in the routing table, the BGP route MUST be excluded from
//!   the Phase 2 decision function." and "Unresolvable routes SHALL be
//!   removed from the Loc-RIB".
//! - §9.1.2: "If either the immediate next-hop or the IGP cost to the
//!   `NEXT_HOP` (where the `NEXT_HOP` is resolved through an IGP route) changes,
//!   Phase 2 Route Selection MUST be performed again."
//! - §9.1.2.1: a route is resolvable if the Routing Table holds a route that
//!   matches its next hop "and is not recursively resolved (directly or
//!   indirectly) through Rte1. If multiple matching routes are available,
//!   only the longest matching route SHOULD be considered."
//!
//! [`Kernel`] models the routing table with exactly those rules: the longest
//! route covering a next hop resolves it, a reject route makes it
//! unresolvable, and a BGP route more specific than that resolving route which
//! covers its own next hop would resolve through itself. It counts the
//! resolvability questions asked per destination, which is how a test sees
//! which prefixes were re-run.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr},
};

use pathvector_types::{AsPath, NextHop, Nlri, Origin};

use crate::{
    BestPathChange, LocRib, PeerId, RouteBuilder,
    mutants::{Mutant, activate},
    oracle::{NextHopOracle, ResolutionToken},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Forward { metric: u32 },
    Reject,
}

/// A routing table next hops resolve against.
struct Kernel {
    routes: RefCell<Vec<(Ipv4Addr, u8, Kind)>>,
    generation: Cell<u64>,
    /// Without a generation: an oracle that cannot say what changed.
    tracked: bool,
    asked: RefCell<BTreeMap<IpAddr, usize>>,
}

fn covers(net: Ipv4Addr, len: u8, addr: Ipv4Addr) -> bool {
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    u32::from(net) & mask == u32::from(addr) & mask
}

impl Kernel {
    fn new(routes: &[(&str, Kind)]) -> Self {
        let kernel = Self {
            routes: RefCell::new(Vec::new()),
            generation: Cell::new(0),
            tracked: true,
            asked: RefCell::new(BTreeMap::new()),
        };
        for (prefix, kind) in routes {
            kernel.add(prefix, *kind);
        }
        kernel
    }

    fn untracked(routes: &[(&str, Kind)]) -> Self {
        Self {
            tracked: false,
            ..Self::new(routes)
        }
    }

    fn parse(prefix: &str) -> (Ipv4Addr, u8) {
        let (net, len) = prefix.split_once('/').unwrap();
        (net.parse().unwrap(), len.parse().unwrap())
    }

    fn add(&self, prefix: &str, kind: Kind) {
        let (net, len) = Self::parse(prefix);
        self.routes.borrow_mut().push((net, len, kind));
        self.generation.set(self.generation.get() + 1);
    }

    fn remove(&self, prefix: &str) {
        let (net, len) = Self::parse(prefix);
        self.routes
            .borrow_mut()
            .retain(|r| (r.0, r.1) != (net, len));
        self.generation.set(self.generation.get() + 1);
    }

    /// The longest route covering `addr`.
    fn matching(&self, addr: Ipv4Addr) -> Option<(Ipv4Addr, u8, Kind)> {
        self.routes
            .borrow()
            .iter()
            .filter(|(net, len, _)| covers(*net, *len, addr))
            .max_by_key(|(_, len, _)| *len)
            .copied()
    }

    fn v4(next_hop: &NextHop) -> Ipv4Addr {
        match next_hop {
            NextHop::V4(a) => *a,
            _ => panic!("IPv4 only"),
        }
    }

    fn asked(&self, destination: &str) -> usize {
        let nlri: Nlri<Ipv4Addr> = destination.parse().unwrap();
        let dest = IpAddr::V4(nlri.prefix().ip());
        self.asked.borrow().get(&dest).copied().unwrap_or(0)
    }

    fn asked_total(&self) -> usize {
        self.asked.borrow().values().sum()
    }

    fn forget_asked(&self) {
        self.asked.borrow_mut().clear();
    }
}

impl NextHopOracle for Kernel {
    fn is_reachable(&self, next_hop: &NextHop) -> bool {
        matches!(
            self.matching(Self::v4(next_hop)),
            Some((_, _, Kind::Forward { .. }))
        )
    }

    fn is_resolvable_for(&self, next_hop: &NextHop, destination: IpAddr, prefix_len: u8) -> bool {
        *self.asked.borrow_mut().entry(destination).or_default() += 1;
        let addr = Self::v4(next_hop);
        let Some((_, matched, Kind::Forward { .. })) = self.matching(addr) else {
            return false;
        };
        let IpAddr::V4(dest) = destination else {
            panic!("IPv4 only")
        };
        // Installed, the route would be the longest match for its own next
        // hop: it would resolve through itself.
        !(covers(dest, prefix_len, addr) && prefix_len > matched)
    }

    fn igp_metric(&self, next_hop: &NextHop) -> Option<u32> {
        match self.matching(Self::v4(next_hop)) {
            Some((_, _, Kind::Forward { metric })) => Some(metric),
            _ => None,
        }
    }

    fn generation(&self) -> Option<u64> {
        self.tracked.then(|| self.generation.get())
    }

    fn resolution_token(&self, next_hop: &NextHop) -> Option<ResolutionToken> {
        self.tracked
            .then(|| ResolutionToken::new(self.matching(Self::v4(next_hop))))
    }
}

const X: &str = "10.1.1.1";
const Y: &str = "172.16.1.1";
const FWD: Kind = Kind::Forward { metric: 10 };

fn peer(n: u8) -> PeerId {
    PeerId::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, n)))
}

fn nlri(s: &str) -> Nlri<Ipv4Addr> {
    s.parse().unwrap()
}

fn insert(rib: &mut LocRib<Ipv4Addr>, from: u8, prefix: &str, next_hop: &str, k: &Kernel) {
    let route = RouteBuilder::new(nlri(prefix), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V4(next_hop.parse().unwrap()))
        .build();
    let _ = rib.insert(peer(from), route, k);
}

/// 198.18.i.0/24 through X and 198.19.i.0/24 through Y, for i < n.
fn two_groups(k: &Kernel, n: u8) -> LocRib<Ipv4Addr> {
    let mut rib = LocRib::new();
    for i in 0..n {
        insert(&mut rib, 1, &format!("198.18.{i}.0/24"), X, k);
        insert(&mut rib, 1, &format!("198.19.{i}.0/24"), Y, k);
    }
    rib
}

/// The change has been seen: everything owed is run.
fn settle(rib: &mut LocRib<Ipv4Addr>, k: &Kernel) -> Vec<BestPathChange<Ipv4Addr>> {
    rib.reresolve(k);
    rib.recompute_owed(k, &mut || true)
}

fn withdrawn(changes: &[BestPathChange<Ipv4Addr>]) -> Vec<Nlri<Ipv4Addr>> {
    let mut out: Vec<_> = changes
        .iter()
        .filter_map(|c| match c {
            BestPathChange::Withdrawn(n) => Some(*n),
            _ => None,
        })
        .collect();
    out.sort();
    out
}

fn announced(changes: &[BestPathChange<Ipv4Addr>]) -> Vec<Nlri<Ipv4Addr>> {
    let mut out: Vec<_> = changes
        .iter()
        .filter_map(|c| match c {
            BestPathChange::Announced(n, _) => Some(*n),
            _ => None,
        })
        .collect();
    out.sort();
    out
}

fn group(base: &str, n: u8) -> Vec<Nlri<Ipv4Addr>> {
    let mut out: Vec<_> = (0..n).map(|i| nlri(&format!("{base}.{i}.0/24"))).collect();
    out.sort();
    out
}

#[test]
fn a_change_to_one_next_hops_resolution_reruns_only_its_dependents() {
    let k = Kernel::new(&[("10.0.0.0/8", FWD), ("172.16.0.0/12", FWD)]);
    let mut rib = two_groups(&k, 20);
    k.forget_asked();

    // X now resolves through a more specific route, at another cost.
    k.add("10.1.0.0/16", Kind::Forward { metric: 5 });
    let changes = settle(&mut rib, &k);

    assert!(changes.is_empty(), "both groups stay selected: {changes:?}");
    for i in 0..20 {
        assert_eq!(k.asked(&format!("198.18.{i}.0/24")), 1, "X's dependent {i}");
        assert_eq!(k.asked(&format!("198.19.{i}.0/24")), 0, "Y's dependent {i}");
    }
    assert!(!rib.owes_recompute());
}

#[test]
fn a_change_no_next_hop_resolves_through_reruns_nothing() {
    let k = Kernel::new(&[("10.0.0.0/8", FWD), ("172.16.0.0/12", FWD)]);
    let mut rib = two_groups(&k, 20);
    k.forget_asked();

    k.add("192.168.0.0/16", FWD);
    k.remove("192.168.0.0/16");
    k.add("203.0.113.0/24", Kind::Reject);
    let changes = settle(&mut rib, &k);

    assert!(changes.is_empty());
    assert_eq!(k.asked_total(), 0);
    assert_eq!(rib.best_len(), 40);
}

#[test]
fn a_more_specific_reject_route_withdraws_only_the_routes_it_captures() {
    let k = Kernel::new(&[("10.0.0.0/8", FWD), ("172.16.0.0/12", FWD)]);
    let mut rib = two_groups(&k, 20);

    k.add("10.1.1.0/24", Kind::Reject);
    let changes = settle(&mut rib, &k);

    assert_eq!(withdrawn(&changes), group("198.18", 20));
    assert!(announced(&changes).is_empty());
    assert_eq!(rib.best_len(), 20);
    assert!(rib.best(&nlri("198.19.3.0/24")).is_some());
}

#[test]
fn removing_the_covering_route_withdraws_and_restoring_it_reannounces() {
    let k = Kernel::new(&[("10.0.0.0/8", FWD), ("172.16.0.0/12", FWD)]);
    let mut rib = two_groups(&k, 20);

    k.remove("10.0.0.0/8");
    let changes = settle(&mut rib, &k);
    assert_eq!(withdrawn(&changes), group("198.18", 20));
    assert!(announced(&changes).is_empty());

    k.add("10.0.0.0/8", FWD);
    let changes = settle(&mut rib, &k);
    assert_eq!(announced(&changes), group("198.18", 20));
    assert!(withdrawn(&changes).is_empty());
    assert_eq!(rib.best_len(), 40);
}

/// §9.1.2.1: 10.1.1.0/25 through 10.1.1.1 resolves through itself while
/// 10.0.0.0/8 is the longest match for 10.1.1.1, and not once a /26 is.
#[test]
fn a_new_more_specific_route_decides_whether_a_route_resolves_through_itself() {
    let k = Kernel::new(&[("10.0.0.0/8", FWD)]);
    let mut rib = LocRib::new();
    insert(&mut rib, 1, "10.1.1.0/25", X, &k);
    insert(&mut rib, 1, "198.18.0.0/24", X, &k);
    assert!(
        rib.best(&nlri("10.1.1.0/25")).is_none(),
        "resolves through itself"
    );
    assert!(rib.best(&nlri("198.18.0.0/24")).is_some());

    k.add("10.1.1.0/26", FWD);
    let changes = settle(&mut rib, &k);
    assert_eq!(announced(&changes), vec![nlri("10.1.1.0/25")]);
    assert!(withdrawn(&changes).is_empty());

    k.remove("10.1.1.0/26");
    let changes = settle(&mut rib, &k);
    assert_eq!(withdrawn(&changes), vec![nlri("10.1.1.0/25")]);
    assert!(rib.best(&nlri("198.18.0.0/24")).is_some());
}

/// A route selected between a change and the `reresolve` that follows it, when
/// the change is undone before then: the next hop's token is as it was, but
/// the route was selected against the table in between.
fn check_change_undone_before_reresolve() -> Result<(), String> {
    let k = Kernel::new(&[("10.0.0.0/8", FWD)]);
    let mut rib = LocRib::new();
    insert(&mut rib, 1, "198.18.0.0/24", X, &k);
    let _ = settle(&mut rib, &k);

    k.remove("10.0.0.0/8");
    insert(&mut rib, 1, "198.18.1.0/24", X, &k);
    if rib.best(&nlri("198.18.1.0/24")).is_some() {
        return Err("selected while X was unresolvable".into());
    }
    k.add("10.0.0.0/8", FWD);
    let changes = settle(&mut rib, &k);
    if announced(&changes) != vec![nlri("198.18.1.0/24")] {
        return Err(format!("expected 198.18.1.0/24 announced, got {changes:?}"));
    }
    Ok(())
}

#[test]
fn a_route_selected_while_a_change_was_undone_is_run_again() {
    check_change_undone_before_reresolve().unwrap();
}

#[test]
fn negative_control_the_undone_change_check_fails_without_dirty_marking() {
    let _on = activate(Mutant::NoDirtyMarking);
    assert!(check_change_undone_before_reresolve().is_err());
}

/// Two changes to X; the second comes when half of X's dependents have been
/// run for the first.
fn check_change_during_walk() -> Result<(), String> {
    let k = Kernel::new(&[("10.0.0.0/8", FWD)]);
    let mut rib = LocRib::new();
    for i in 0..10 {
        insert(&mut rib, 1, &format!("198.18.{i}.0/24"), X, &k);
    }
    k.add("10.1.0.0/16", Kind::Forward { metric: 5 });
    rib.reresolve(&k);
    let mut budget = 5;
    let first = rib.recompute_owed(&k, &mut || {
        budget -= 1;
        budget >= 0
    });
    if !first.is_empty() || !rib.owes_recompute() {
        return Err(format!("first change: {first:?}"));
    }
    k.add("10.1.1.0/24", Kind::Reject);
    let changes = settle(&mut rib, &k);
    if withdrawn(&changes) != group("198.18", 10) {
        return Err(format!("expected all ten withdrawn, got {changes:?}"));
    }
    Ok(())
}

#[test]
fn a_change_during_a_walk_runs_the_walk_again_from_the_start() {
    check_change_during_walk().unwrap();
}

#[test]
fn negative_control_the_walk_restart_check_fails_when_the_cursor_is_kept() {
    let _on = activate(Mutant::ChangeDuringWalkKeepsCursor);
    assert!(check_change_during_walk().is_err());
}

#[test]
fn an_oracle_that_cannot_tell_what_changed_reruns_every_prefix_with_a_next_hop() {
    let k = Kernel::untracked(&[("10.0.0.0/8", FWD), ("172.16.0.0/12", FWD)]);
    let mut rib = two_groups(&k, 5);
    let no_next_hop = RouteBuilder::new(nlri("203.0.113.0/24"), Origin::Igp, AsPath::new()).build();
    let _ = rib.insert(peer(1), no_next_hop, &k);
    k.forget_asked();

    k.add("192.168.0.0/16", FWD);
    let _ = settle(&mut rib, &k);
    assert_eq!(k.asked_total(), 10, "every route with a next hop, once");
}

#[test]
fn a_replaced_or_withdrawn_route_no_longer_depends_on_its_old_next_hop() {
    let k = Kernel::new(&[("10.0.0.0/8", FWD), ("172.16.0.0/12", FWD)]);
    let mut rib = LocRib::new();
    insert(&mut rib, 1, "198.18.0.0/24", X, &k);
    insert(&mut rib, 1, "198.18.0.0/24", Y, &k);
    let x = NextHop::V4(X.parse().unwrap());
    let y = NextHop::V4(Y.parse().unwrap());
    assert_eq!((rib.dependents_of(&x), rib.dependents_of(&y)), (0, 1));

    k.add("10.1.1.0/24", Kind::Reject);
    assert!(settle(&mut rib, &k).is_empty());
    assert_eq!(
        rib.best_len(),
        1,
        "X's change does not touch a route through Y"
    );

    k.add("172.16.1.0/24", Kind::Reject);
    assert_eq!(
        withdrawn(&settle(&mut rib, &k)),
        vec![nlri("198.18.0.0/24")]
    );

    let _ = rib.withdraw(&peer(1), &nlri("198.18.0.0/24"), &k);
    assert_eq!(rib.dependents_of(&y), 0);
    k.forget_asked();
    k.remove("172.16.1.0/24");
    assert!(settle(&mut rib, &k).is_empty());
    assert_eq!(k.asked_total(), 0);
}

#[test]
fn two_candidates_through_one_next_hop_keep_the_prefix_dependent_until_both_go() {
    let k = Kernel::new(&[("10.0.0.0/8", FWD)]);
    let mut rib = LocRib::new();
    insert(&mut rib, 1, "198.18.0.0/24", X, &k);
    insert(&mut rib, 2, "198.18.0.0/24", X, &k);
    let x = NextHop::V4(X.parse().unwrap());
    let _ = rib.withdraw(&peer(1), &nlri("198.18.0.0/24"), &k);
    assert_eq!(rib.dependents_of(&x), 1);

    k.remove("10.0.0.0/8");
    assert_eq!(
        withdrawn(&settle(&mut rib, &k)),
        vec![nlri("198.18.0.0/24")]
    );
}

#[test]
fn owed_work_is_run_a_prefix_at_a_time_and_resumes() {
    let k = Kernel::new(&[("10.0.0.0/8", FWD)]);
    let mut rib = LocRib::new();
    for i in 0..50 {
        insert(&mut rib, 1, &format!("198.18.{i}.0/24"), X, &k);
    }
    k.remove("10.0.0.0/8");
    rib.reresolve(&k);
    let mut all = Vec::new();
    let mut steps = 0;
    while rib.owes_recompute() {
        let mut budget = 7;
        let step = rib.recompute_owed(&k, &mut || {
            budget -= 1;
            budget >= 0
        });
        assert!(step.len() <= 7);
        all.extend(step);
        steps += 1;
    }
    assert_eq!(steps, 8);
    assert_eq!(withdrawn(&all), group("198.18", 50));
}
