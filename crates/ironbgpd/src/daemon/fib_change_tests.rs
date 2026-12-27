// daemon/fib_change_tests.rs — a kernel routing-table change re-runs selection
// only for the prefixes whose next hops it touched, in bounded holds (#421).
//
// The expected outcomes come from RFC 4271, independently of the code:
//
// - §9.1.2: "If the NEXT_HOP attribute of a BGP route depicts an address that
//   is not resolvable, or if it would become unresolvable if the route was
//   installed in the routing table, the BGP route MUST be excluded from the
//   Phase 2 decision function." / "Unresolvable routes SHALL be removed from
//   the Loc-RIB and the routing table."
// - §9.1.2: "If either the immediate next-hop or the IGP cost to the NEXT_HOP
//   (where the NEXT_HOP is resolved through an IGP route) changes, Phase 2
//   Route Selection MUST be performed again." Nothing else about a next hop
//   asks for it: a change no next hop resolves through re-runs nothing.
// - §9.1.2.1: the route that resolves a next hop is "the longest matching
//   route", and one "recursively resolved (directly or indirectly) through
//   Rte1" does not count.
// - §9.2: "All newly installed routes and all newly unfeasible routes for
//   which there is no replacement route SHALL be advertised to its peers by
//   means of an UPDATE message."
//
// [`ModelKernel`] is the routing table: the longest covering route resolves a
// next hop, a reject route makes it unresolvable, and a route more specific
// than the resolving one that covers its own next hop would resolve through
// itself. It counts the resolvability questions asked per destination, which
// is how a test sees which prefixes were re-run. None of the checks reads the
// Loc-RIB's own bookkeeping.
//
// Negative controls (`super::mutants`): `FibChangeRecomputesAll` (the code
// before #421) fails the checks that count re-runs, `FibChangeRecomputesNothing`
// fails the checks that a route is withdrawn or re-advertised, and
// `FibRecomputeInOneHold` fails the check that one hold is bounded.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

use ironbgp_rib::oracle::{AlwaysReachable, NextHopOracle, ResolutionToken};
use ironbgp_rib::{BestPathChange, RouteBuilder};
use ironbgp_session::message::{PathAttribute, UpdateMessage};
use ironbgp_types::{AsPath, Asn, NextHop, Nlri, Origin, PeerType};

use super::DaemonState;
use super::fib::FIB_RECOMPUTE_PREFIXES;
use super::last_feasible_tests::{AS_A, PEER_A, PEER_B, Receivers, established, expire_mrai};
use super::mutants::{Mutant, activate};
use super::tests::with_recording_fib;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Forward { metric: u32 },
    Reject,
}

const FWD: Kind = Kind::Forward { metric: 10 };

#[derive(Default)]
struct Table {
    routes: Vec<(Ipv4Addr, u8, Kind)>,
    generation: u64,
    asked: HashMap<Ipv4Addr, usize>,
}

/// The routing table next hops resolve against. IPv4 only.
#[derive(Clone, Default)]
struct ModelKernel(Arc<Mutex<Table>>);

fn covers(net: Ipv4Addr, len: u8, addr: Ipv4Addr) -> bool {
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    u32::from(net) & mask == u32::from(addr) & mask
}

fn parse(prefix: &str) -> (Ipv4Addr, u8) {
    let (net, len) = prefix.split_once('/').unwrap();
    (net.parse().unwrap(), len.parse().unwrap())
}

impl ModelKernel {
    fn with(routes: &[(&str, Kind)]) -> Self {
        let k = Self::default();
        for (prefix, kind) in routes {
            k.add(prefix, *kind);
        }
        k
    }

    fn add(&self, prefix: &str, kind: Kind) {
        let (net, len) = parse(prefix);
        let mut t = self.0.lock().unwrap();
        t.routes.push((net, len, kind));
        t.generation += 1;
    }

    fn remove(&self, prefix: &str) {
        let (net, len) = parse(prefix);
        let mut t = self.0.lock().unwrap();
        t.routes.retain(|r| (r.0, r.1) != (net, len));
        t.generation += 1;
    }

    fn matching(&self, addr: Ipv4Addr) -> Option<(Ipv4Addr, u8, Kind)> {
        self.0
            .lock()
            .unwrap()
            .routes
            .iter()
            .filter(|(net, len, _)| covers(*net, *len, addr))
            .max_by_key(|(_, len, _)| *len)
            .copied()
    }

    /// How many times selection asked whether a route through `next_hop`
    /// resolves, an originated one or a learned one.
    fn asked(&self, next_hop: Ipv4Addr) -> usize {
        let table = self.0.lock().unwrap();
        table.asked.get(&next_hop).copied().unwrap_or(0)
    }

    fn count(&self, next_hop: Ipv4Addr) {
        *self.0.lock().unwrap().asked.entry(next_hop).or_default() += 1;
    }

    fn asked_total(&self) -> usize {
        self.0.lock().unwrap().asked.values().sum()
    }

    fn forget_asked(&self) {
        self.0.lock().unwrap().asked.clear();
    }
}

fn v4(next_hop: &NextHop) -> Ipv4Addr {
    match next_hop {
        NextHop::V4(a) => *a,
        other => panic!("IPv4 only: {other:?}"),
    }
}

impl NextHopOracle for ModelKernel {
    fn is_reachable(&self, next_hop: &NextHop) -> bool {
        self.count(v4(next_hop));
        matches!(
            self.matching(v4(next_hop)),
            Some((_, _, Kind::Forward { .. }))
        )
    }

    fn is_resolvable_for(&self, next_hop: &NextHop, destination: IpAddr, prefix_len: u8) -> bool {
        let addr = v4(next_hop);
        self.count(addr);
        let Some((_, matched, Kind::Forward { .. })) = self.matching(addr) else {
            return false;
        };
        let IpAddr::V4(dest) = destination else {
            panic!("IPv4 only")
        };
        !(covers(dest, prefix_len, addr) && prefix_len > matched)
    }

    fn igp_metric(&self, next_hop: &NextHop) -> Option<u32> {
        match self.matching(v4(next_hop)) {
            Some((_, _, Kind::Forward { metric })) => Some(metric),
            _ => None,
        }
    }

    fn generation(&self) -> Option<u64> {
        Some(self.0.lock().unwrap().generation)
    }

    fn resolution_token(&self, next_hop: &NextHop) -> Option<ResolutionToken> {
        Some(ResolutionToken::new(self.matching(v4(next_hop))))
    }
}

/// Resolved by 10.0.0.0/8.
const X: Ipv4Addr = Ipv4Addr::new(10, 1, 1, 1);
/// Resolved by 172.16.0.0/12.
const Y: Ipv4Addr = Ipv4Addr::new(172, 16, 1, 1);

fn base_kernel() -> ModelKernel {
    ModelKernel::with(&[("10.0.0.0/8", FWD), ("172.16.0.0/12", FWD)])
}

/// The `i`th /32 of `base`.
fn host(base: [u8; 2], i: u32) -> Nlri<Ipv4Addr> {
    let base = u32::from(Ipv4Addr::new(base[0], base[1], 0, 0));
    Nlri::new(Ipv4Addr::from(base + i), 32).unwrap()
}

fn originated(nlri: Nlri<Ipv4Addr>, next_hop: Ipv4Addr) -> ironbgp_rib::Route<Ipv4Addr> {
    RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(next_hop))
        .peer_type(PeerType::Local)
        .build()
}

/// Peers A, B and C established, `kernel` as the IPv4 oracle, and `n`
/// originated /32s through X (198.18.0.0/16) and `n` through Y (198.19.0.0/16),
/// all sent.
fn deployment(kernel: &ModelKernel, n: u32) -> (DaemonState, Receivers) {
    let (mut state, mut rx) = established();
    state.set_oracles(kernel.clone(), AlwaysReachable);
    let mut routes: Vec<_> = (0..n).map(|i| originated(host([198, 18], i), X)).collect();
    routes.extend((0..n).map(|i| originated(host([198, 19], i), Y)));
    state.originate_routes(routes);
    let _ = sent(&mut state, &mut rx);
    kernel.forget_asked();
    (state, rx)
}

/// Everything sent to B since the last call, as (announced, withdrawn).
fn sent(
    state: &mut DaemonState,
    rx: &mut Receivers,
) -> (BTreeSet<Nlri<Ipv4Addr>>, BTreeSet<Nlri<Ipv4Addr>>) {
    let mut announced = BTreeSet::new();
    let mut withdrawn = BTreeSet::new();
    loop {
        state.flush_pending();
        state.pump_all();
        let mut got = false;
        for (peer, r) in rx.iter_mut() {
            while let Ok(msg) = r.try_recv() {
                got = true;
                if *peer == IpAddr::V4(PEER_B) {
                    announced.extend(msg.announced.iter().copied());
                    withdrawn.extend(msg.withdrawn.iter().copied());
                }
            }
        }
        if !got && !state.has_outbound_work() {
            return (announced, withdrawn);
        }
    }
}

/// A kernel change, then every owed re-run, as the event loop does it.
fn kernel_change(state: &mut DaemonState) -> usize {
    state.on_fib_change();
    let mut holds = 1;
    while state.fib_recompute_owed() {
        state.step_fib_recompute();
        holds += 1;
    }
    holds
}

fn hosts(base: [u8; 2], n: u32) -> BTreeSet<Nlri<Ipv4Addr>> {
    (0..n).map(|i| host(base, i)).collect()
}

// ── A block that covers its own next hop ─────────────────────────────────────

/// RFC 4271 §9.1.2.1 excludes routes "that would become unresolvable if they
/// were installed in the Routing Table". An originated route is never installed
/// (ADR-109), so a block may cover its own next hop: it is selected and sent.
/// It still needs a next hop that resolves.
#[test]
fn an_originated_block_covering_its_next_hop_is_advertised() {
    let block: Nlri<Ipv4Addr> = "192.0.2.0/24".parse().unwrap();
    let discard = Ipv4Addr::new(192, 0, 2, 1);
    let kernel = ModelKernel::with(&[("0.0.0.0/0", FWD)]);
    let (mut state, mut rx) = established();
    state.set_oracles(kernel.clone(), AlwaysReachable);

    state.originate_route(originated(block, discard));
    assert!(state.rib.loc_rib.best(&block).is_some(), "it is selected");
    assert_eq!(
        sent(&mut state, &mut rx),
        (BTreeSet::from([block]), BTreeSet::new())
    );

    kernel.remove("0.0.0.0/0");
    kernel_change(&mut state);
    expire_mrai(&mut state);
    assert_eq!(
        sent(&mut state, &mut rx),
        (BTreeSet::new(), BTreeSet::from([block])),
        "nothing reaches the next hop any more"
    );
}

// ── Work done ────────────────────────────────────────────────────────────────

/// X starts resolving through a more specific route at another cost: every
/// route through X is run again, once, and no route through Y is.
fn check_one_next_hop_reruns_its_dependents() -> Result<(), String> {
    let kernel = base_kernel();
    let (mut state, mut rx) = deployment(&kernel, 50);

    kernel.add("10.1.0.0/16", Kind::Forward { metric: 5 });
    kernel_change(&mut state);

    let (x, y) = (kernel.asked(X), kernel.asked(Y));
    if (x, y) != (50, 0) {
        return Err(format!(
            "run {x} times through X, {y} through Y; want 50, one per route, and 0"
        ));
    }
    let (announced, withdrawn) = sent(&mut state, &mut rx);
    if !announced.is_empty() || !withdrawn.is_empty() {
        return Err(format!(
            "nothing changed, yet B was sent {announced:?} / {withdrawn:?}"
        ));
    }
    Ok(())
}

#[test]
fn a_kernel_change_to_one_next_hop_reruns_only_the_routes_through_it() {
    check_one_next_hop_reruns_its_dependents().unwrap();
}

#[test]
fn negative_control_the_dependents_check_fails_when_every_route_is_rerun() {
    let _on = activate(Mutant::FibChangeRecomputesAll);
    assert!(check_one_next_hop_reruns_its_dependents().is_err());
}

/// Routes come and go in the kernel table, none of them under X or Y.
fn check_unrelated_change_touches_nothing() -> Result<(), String> {
    let kernel = base_kernel();
    let (mut state, mut rx) = deployment(&kernel, 50);
    let before: Vec<_> = state
        .rib
        .loc_rib
        .best_routes()
        .map(|(n, r)| (n, r.to_route()))
        .collect();

    kernel.add("192.168.0.0/16", FWD);
    kernel_change(&mut state);
    kernel.add("203.0.113.0/24", Kind::Reject);
    kernel.remove("192.168.0.0/16");
    kernel_change(&mut state);

    if kernel.asked_total() != 0 {
        return Err(format!("{} routes run again", kernel.asked_total()));
    }
    let after: Vec<_> = state
        .rib
        .loc_rib
        .best_routes()
        .map(|(n, r)| (n, r.to_route()))
        .collect();
    if before != after {
        return Err("the Loc-RIB changed".into());
    }
    let (announced, withdrawn) = sent(&mut state, &mut rx);
    if !announced.is_empty() || !withdrawn.is_empty() {
        return Err(format!("B was sent {announced:?} / {withdrawn:?}"));
    }
    Ok(())
}

#[test]
fn an_unrelated_kernel_change_leaves_the_loc_rib_untouched() {
    check_unrelated_change_touches_nothing().unwrap();
}

#[test]
fn negative_control_the_untouched_check_fails_when_every_route_is_rerun() {
    let _on = activate(Mutant::FibChangeRecomputesAll);
    assert!(check_unrelated_change_touches_nothing().is_err());
}

// ── Outcomes ─────────────────────────────────────────────────────────────────

fn announce_from_a(state: &mut DaemonState, prefixes: &[&str], next_hop: Ipv4Addr) {
    state.on_route_update(
        IpAddr::V4(PEER_A),
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(AS_A)])),
                PathAttribute::NextHop(next_hop),
            ],
            announced: prefixes.iter().map(|p| p.parse().unwrap()).collect(),
        },
    );
}

fn fib_withdrawn(changes: &[BestPathChange<Ipv4Addr>]) -> BTreeSet<Nlri<Ipv4Addr>> {
    changes
        .iter()
        .filter_map(|c| match c {
            BestPathChange::Withdrawn(n) => Some(*n),
            _ => None,
        })
        .collect()
}

/// A reject route more specific than 10.0.0.0/8 covers X: the route through
/// X is withdrawn from B and from the kernel; the one through Y stays.
fn check_more_specific_reject() -> Result<(), String> {
    let kernel = base_kernel();
    let (mut state, mut rx) = established();
    state.set_oracles(kernel.clone(), AlwaysReachable);
    let fib = with_recording_fib(&mut state);
    announce_from_a(&mut state, &["203.0.113.0/24"], X);
    announce_from_a(&mut state, &["198.51.100.0/24"], Y);
    let (announced, _) = sent(&mut state, &mut rx);
    if announced.len() != 2 {
        return Err(format!("setup: B was sent {announced:?}"));
    }
    fib.v4.lock().unwrap().clear();

    kernel.add("10.1.1.0/24", Kind::Reject);
    kernel_change(&mut state);

    let want: BTreeSet<Nlri<Ipv4Addr>> = ["203.0.113.0/24".parse().unwrap()].into();
    let (announced, withdrawn) = sent(&mut state, &mut rx);
    if withdrawn != want || !announced.is_empty() {
        return Err(format!(
            "B: announced {announced:?}, withdrawn {withdrawn:?}"
        ));
    }
    let fib_changes = fib.v4_changes();
    if fib_withdrawn(&fib_changes) != want || fib_changes.len() != 1 {
        return Err(format!("kernel: {fib_changes:?}"));
    }
    Ok(())
}

#[test]
fn a_more_specific_reject_route_withdraws_the_route_through_it_from_peers_and_kernel() {
    check_more_specific_reject().unwrap();
}

#[test]
fn negative_control_the_reject_check_fails_when_nothing_is_rerun() {
    let _on = activate(Mutant::FibChangeRecomputesNothing);
    assert!(check_more_specific_reject().is_err());
}

/// §9.1.2.1: 10.1.1.0/25 through 10.1.1.1 would be the longest match for its
/// own next hop while 10.0.0.0/8 resolves it, so it is excluded; a kernel
/// 10.1.1.0/26 resolves the next hop more specifically, and the route is
/// selected and sent; without the /26 it is excluded again.
fn check_more_specific_route_ends_self_resolution() -> Result<(), String> {
    let kernel = base_kernel();
    let (mut state, mut rx) = established();
    state.set_oracles(kernel.clone(), AlwaysReachable);
    let route: Nlri<Ipv4Addr> = "10.1.1.0/25".parse().unwrap();
    announce_from_a(&mut state, &["10.1.1.0/25"], X);
    if state.rib.loc_rib.best(&route).is_some() {
        return Err("selected while it resolves through itself".into());
    }
    let _ = sent(&mut state, &mut rx);

    kernel.add("10.1.1.0/26", FWD);
    kernel_change(&mut state);
    expire_mrai(&mut state);
    let (announced, _) = sent(&mut state, &mut rx);
    if announced != [route].into() {
        return Err(format!("with the /26: B was sent {announced:?}"));
    }

    kernel.remove("10.1.1.0/26");
    kernel_change(&mut state);
    let (_, withdrawn) = sent(&mut state, &mut rx);
    if withdrawn != [route].into() {
        return Err(format!(
            "without the /26: B was sent withdrawals {withdrawn:?}"
        ));
    }
    Ok(())
}

#[test]
fn a_more_specific_kernel_route_decides_whether_a_route_resolves_through_itself() {
    check_more_specific_route_ends_self_resolution().unwrap();
}

#[test]
fn negative_control_the_self_resolution_check_fails_when_nothing_is_rerun() {
    let _on = activate(Mutant::FibChangeRecomputesNothing);
    assert!(check_more_specific_route_ends_self_resolution().is_err());
}

/// The route covering X goes: every route through X is withdrawn from B, and
/// none through Y. It comes back: they are sent again.
fn check_covering_route_removed_and_restored() -> Result<(), String> {
    let kernel = base_kernel();
    let (mut state, mut rx) = deployment(&kernel, 50);

    kernel.remove("10.0.0.0/8");
    kernel_change(&mut state);
    let (announced, withdrawn) = sent(&mut state, &mut rx);
    if withdrawn != hosts([198, 18], 50) || !announced.is_empty() {
        return Err(format!(
            "removed: announced {announced:?}, withdrawn {withdrawn:?}"
        ));
    }
    if state.rib.loc_rib.best_len() != 50 {
        return Err(format!(
            "{} best routes, want 50",
            state.rib.loc_rib.best_len()
        ));
    }

    kernel.add("10.0.0.0/8", FWD);
    kernel_change(&mut state);
    expire_mrai(&mut state);
    let (announced, withdrawn) = sent(&mut state, &mut rx);
    if announced != hosts([198, 18], 50) || !withdrawn.is_empty() {
        return Err(format!(
            "restored: announced {announced:?}, withdrawn {withdrawn:?}"
        ));
    }
    Ok(())
}

#[test]
fn removing_the_covering_route_withdraws_the_routes_and_restoring_it_resends_them() {
    check_covering_route_removed_and_restored().unwrap();
}

#[test]
fn negative_control_the_covering_route_check_fails_when_nothing_is_rerun() {
    let _on = activate(Mutant::FibChangeRecomputesNothing);
    assert!(check_covering_route_removed_and_restored().is_err());
}

// ── Bounded holds ────────────────────────────────────────────────────────────

/// More routes through X than one hold re-runs. The covering route goes: the
/// first hold re-runs at most one step's worth; a block through Y made
/// between holds is sent before the walk ends, an unblock of a route through
/// X not yet reached is sent as a withdrawal, and every route through X is
/// withdrawn in the end.
fn check_bounded_holds() -> Result<(), String> {
    let n = u32::try_from(3 * FIB_RECOMPUTE_PREFIXES).unwrap() + 5;
    let kernel = base_kernel();
    let (mut state, mut rx) = deployment(&kernel, n);

    kernel.remove("10.0.0.0/8");
    state.on_fib_change();
    let first = kernel.asked_total();
    if first > FIB_RECOMPUTE_PREFIXES || !state.fib_recompute_owed() {
        return Err(format!(
            "the first hold ran {first} routes; at most {FIB_RECOMPUTE_PREFIXES}"
        ));
    }

    let block = host([198, 20], 0);
    state.originate_route(originated(block, Y));
    let unblocked = host([198, 18], n - 1);
    state.withdraw_originated_route(unblocked);
    expire_mrai(&mut state);
    let (announced, mut withdrawn) = sent(&mut state, &mut rx);
    if !announced.contains(&block) || !state.fib_recompute_owed() {
        return Err("the block waited for the walk".into());
    }

    let mut holds = 1;
    while state.fib_recompute_owed() {
        kernel.forget_asked();
        state.step_fib_recompute();
        if kernel.asked_total() > FIB_RECOMPUTE_PREFIXES {
            return Err(format!("a hold ran {} routes", kernel.asked_total()));
        }
        holds += 1;
        let (_, w) = sent(&mut state, &mut rx);
        withdrawn.extend(w);
    }
    if holds < 4 {
        return Err(format!("{holds} holds"));
    }
    if withdrawn != hosts([198, 18], n) {
        return Err(format!(
            "{} of {n} routes through X withdrawn",
            withdrawn.len()
        ));
    }
    if state.rib.loc_rib.best_len() != n as usize + 1 {
        return Err(format!("{} best routes", state.rib.loc_rib.best_len()));
    }
    Ok(())
}

#[test]
fn a_recompute_larger_than_one_hold_is_split_and_blocks_go_between() {
    check_bounded_holds().unwrap();
}

#[test]
fn negative_control_the_bounded_hold_check_fails_when_it_all_runs_in_one_hold() {
    let _on = activate(Mutant::FibRecomputeInOneHold);
    assert!(check_bounded_holds().is_err());
}

/// The event loop runs the owed steps without another kernel change.
#[tokio::test]
async fn the_event_loop_finishes_a_recompute_larger_than_one_hold() {
    use tokio::sync::{RwLock, mpsc, watch};

    let n = u32::try_from(2 * FIB_RECOMPUTE_PREFIXES).unwrap() + 3;
    let kernel = base_kernel();
    let (state, mut rx) = deployment(&kernel, n);
    let stop_senders = Arc::new(Mutex::new(HashMap::new()));
    let state = Arc::new(RwLock::new(state));
    let (event_tx, event_rx) = mpsc::channel(8);
    let (fib_tx, fib_rx) = watch::channel(());
    let handle = tokio::spawn(super::event_loop::run_event_loop(
        event_rx,
        Arc::clone(&state),
        stop_senders,
        Some(fib_rx),
    ));

    kernel.remove("10.0.0.0/8");
    fib_tx.send(()).unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        {
            let s = state.read().await;
            if s.rib.loc_rib.best_len() == n as usize && !s.fib_recompute_owed() {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the recompute did not finish"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let (_, withdrawn) = sent(&mut *state.write().await, &mut rx);
    assert_eq!(withdrawn, hosts([198, 18], n));
    drop(event_tx);
    let _ = handle.await;
}
