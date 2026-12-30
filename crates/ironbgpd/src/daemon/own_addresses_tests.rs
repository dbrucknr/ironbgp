// daemon/own_addresses_tests.rs — a received route whose NEXT_HOP is one of
// this host's addresses, on the session or not, as they come and go (#318).
//
// The expected outcomes come from RFC 4271:
//
// - §6.3: "a) It MUST NOT be the IP address of the receiving speaker." and, if
//   it is, "the error SHOULD be logged, and the route SHOULD be ignored. In
//   this case, a NOTIFICATION message SHOULD NOT be sent, and the connection
//   SHOULD NOT be closed."
// - §9: the new route "SHALL replace the older route in the Adj-RIB-In, thus
//   implicitly withdrawing the older route from service", so ignoring it does
//   not leave the older one.
// - §9.2: "all newly unfeasible routes for which there is no replacement route
//   SHALL be advertised to its peers by means of an UPDATE message."
// - §5.1.3 forbids *installing* a route with ourselves as the next hop, not
//   originating one: "the BGP speaker SHOULD use the IP address of the
//   interface that the speaker uses" for a route it originates.
//
// RFC 4760 §3 gives MP_REACH_NLRI's next hop the same rules, so every check
// runs in both families.
//
// Negative controls (`super::mutants`): `OnlySessionAddressIsOwn` (the code
// before #318), `OwnAddressChangeIgnored` and `OwnAddressImportInOneHold`.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ironbgp_rib::oracle::NextHopOracle;
use ironbgp_rib::{BestPathChange, RouteBuilder};
use ironbgp_session::message::{Capability, MpReachNlri, PathAttribute, Prefix, UpdateMessage};
use ironbgp_session::transport::TerminationReason;
use ironbgp_sys::fib::{Ipv4Prefix, Ipv6Prefix, OwnAddresses};
use ironbgp_types::{AfiSafi, AsPath, Asn, NextHop, Nlri, Origin, PeerType};

use super::DaemonState;
use super::deferral::SelectionDeferral;
use super::fib::FIB_RECOMPUTE_PREFIXES;
use super::last_feasible_tests::{
    AS_A, AS_C, PEER_A, PEER_B, PEER_C, Receivers, announces_v4, announces_v6, established,
    expire_mrai, n4, n6, sent_to, withdraws_v4, withdraws_v6,
};
use super::mutants::{Mutant, activate};
use super::tests::{RecordingFib, with_recording_fib};

/// Addresses of this host that no session uses.
const OTHER_V4: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 77);
const OTHER_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x77);

/// The addresses assigned to the host, which a test edits.
#[derive(Clone, Default)]
struct Host(Arc<Mutex<bool>>);

impl Host {
    /// Assigns or removes [`OTHER_V4`] and [`OTHER_V6`], and lets the daemon
    /// follow as the event loop does. Returns the number of holds.
    fn assign(&self, state: &mut DaemonState, assigned: bool) -> usize {
        *self.0.lock().unwrap() = assigned;
        state.on_fib_change();
        let mut holds = 1;
        while state.fib_recompute_owed() {
            state.step_fib_recompute();
            holds += 1;
        }
        holds
    }
}

fn daemon() -> (DaemonState, Receivers, Arc<RecordingFib>, Host) {
    let (mut state, rx) = established();
    let fib = with_recording_fib(&mut state);
    let host = Host::default();
    let assigned = host.clone();
    state.read_own_addresses_with(move || {
        if *assigned.0.lock().unwrap() {
            OwnAddresses::new(
                [Ipv4Prefix::new(OTHER_V4, 32).unwrap()],
                [Ipv6Prefix::new(OTHER_V6, 128).unwrap()],
            )
        } else {
            OwnAddresses::default()
        }
    });
    (state, rx, fib, host)
}

fn announce(path: &[u32], v4: &[Nlri<Ipv4Addr>], v6: &[Nlri<Ipv6Addr>]) -> UpdateMessage {
    let path = path.iter().copied().map(Asn::new).collect();
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(path)),
            PathAttribute::NextHop(OTHER_V4),
            PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6(OTHER_V6),
                prefixes: v6.iter().copied().map(Prefix::V6).collect(),
            }),
        ],
        announced: v4.to_vec(),
    }
}

/// `n4()` and `n6()` from A, with the addresses under test as next hops.
fn from_a(state: &mut DaemonState) {
    let update = announce(&[AS_A], &[n4()], &[n6()]);
    state.on_route_update(IpAddr::V4(PEER_A), update);
}

/// Whether each family's prefix has a best path.
fn selected(state: &DaemonState) -> [bool; 2] {
    [
        state.rib.loc_rib.best(&n4()).is_some(),
        state.rib.loc_rib_v6.best(&n6()).is_some(),
    ]
}

fn held_from_a(state: &DaemonState) -> [bool; 2] {
    let a = IpAddr::V4(PEER_A);
    [
        state.adj_ribs_in[&a].get_shared(&n4()).is_some(),
        state.adj_ribs_in_v6[&a].get_shared(&n6()).is_some(),
    ]
}

/// What B was sent since the last call: (announced, withdrawn), per family.
fn b_sent(state: &mut DaemonState, rx: &mut Receivers) -> ([bool; 2], [bool; 2]) {
    let msgs = sent_to(state, rx, PEER_B);
    (
        [announces_v4(&msgs), announces_v6(&msgs)],
        [withdraws_v4(&msgs), withdraws_v6(&msgs)],
    )
}

/// What the kernel writer was told since the last call: whether the last
/// change of each family installs a route, `None` without a change.
fn last_written(fib: &RecordingFib) -> [Option<bool>; 2] {
    fn installs<A: ironbgp_types::IpAddress>(c: Option<BestPathChange<A>>) -> Option<bool> {
        match c? {
            BestPathChange::Announced(..) => Some(true),
            BestPathChange::Withdrawn(_) => Some(false),
            BestPathChange::Unchanged => None,
        }
    }
    [
        installs(std::mem::take(&mut *fib.v4.lock().unwrap()).pop()),
        installs(std::mem::take(&mut *fib.v6.lock().unwrap()).pop()),
    ]
}

fn expect<T: Copy + PartialEq + std::fmt::Debug>(
    what: &str,
    got: T,
    want: T,
) -> Result<(), String> {
    if got == want {
        Ok(())
    } else {
        Err(format!("{what}: got {got:?}, want {want:?}"))
    }
}

const NEITHER: [bool; 2] = [false; 2];
const BOTH: [bool; 2] = [true; 2];

fn check_received_is_ignored() -> Result<(), String> {
    let (mut state, mut rx, fib, host) = daemon();
    host.assign(&mut state, true);
    from_a(&mut state);
    expect("selected", selected(&state), NEITHER)?;
    expect("to B", b_sent(&mut state, &mut rx), (NEITHER, NEITHER))?;
    let written = last_written(&fib);
    if written.contains(&Some(true)) {
        return Err(format!("installed: {written:?}"));
    }
    // The route is ignored; the session and the route's place are not.
    expect("in the Adj-RIB-In", held_from_a(&state), BOTH)
}

#[test]
fn a_received_route_through_another_address_of_this_host_is_not_selected() {
    check_received_is_ignored().unwrap();
}

#[test]
fn negative_control_only_the_session_address_is_own() {
    let _on = activate(Mutant::OnlySessionAddressIsOwn);
    assert!(check_received_is_ignored().is_err());
}

fn check_address_added_and_removed() -> Result<(), String> {
    let (mut state, mut rx, fib, host) = daemon();
    from_a(&mut state);
    expect("setup: to B", b_sent(&mut state, &mut rx), (BOTH, NEITHER))?;
    expect("setup: kernel", last_written(&fib), [Some(true); 2])?;

    host.assign(&mut state, true);
    expect("added: selected", selected(&state), NEITHER)?;
    expect("added: kernel", last_written(&fib), [Some(false); 2])?;
    expect("added: to B", b_sent(&mut state, &mut rx), (NEITHER, BOTH))?;
    expect("added: Adj-RIB-In", held_from_a(&state), BOTH)?;
    // Soft reconfiguration reaches the same verdict.
    state.reevaluate_all_import_policies();
    expect("reconfigured: selected", selected(&state), NEITHER)?;

    host.assign(&mut state, false);
    expect("removed: selected", selected(&state), BOTH)?;
    expect("removed: kernel", last_written(&fib), [Some(true); 2])?;
    expire_mrai(&mut state);
    expect(
        "removed: to B",
        b_sent(&mut state, &mut rx),
        (BOTH, NEITHER),
    )
}

#[test]
fn an_address_added_and_removed_withdraws_and_restores_the_routes_through_it() {
    check_address_added_and_removed().unwrap();
}

#[test]
fn negative_control_a_change_of_addresses_is_ignored() {
    let _on = activate(Mutant::OwnAddressChangeIgnored);
    assert!(check_address_added_and_removed().is_err());
}

/// A `WatchRoutes` subscriber follows the Loc-RIB in both families: without
/// an event it would show the route as it was, or never show it again.
#[test]
fn route_watchers_are_told_of_a_change_of_addresses_in_both_families() {
    let (mut state, _rx, _fib, host) = daemon();
    from_a(&mut state);
    let events = state.route_watchers.subscribe_synced(&state.rib);
    let mut told = |assigned| {
        host.assign(&mut state, assigned);
        let mut told: Vec<_> = events
            .drain(&state.rib)
            .into_iter()
            .map(|e| match (e.route, e.withdrawn_prefix) {
                (Some(route), None) => (route.prefix, true),
                (None, Some(prefix)) => (prefix, false),
                other => panic!("a route or a withdrawn prefix, not {other:?}"),
            })
            .collect();
        told.sort();
        told
    };
    let both = |selected| {
        let mut both = vec![(n4().to_string(), selected), (n6().to_string(), selected)];
        both.sort();
        both
    };
    assert_eq!(told(true), both(false), "added");
    assert_eq!(told(false), both(true), "removed");
}

/// §9.1.2: selection runs again without the ignored route, so another peer's
/// takes over, and nothing is withdrawn.
#[test]
fn another_peers_route_takes_over_when_the_next_hop_becomes_this_host() {
    let (mut state, _rx, fib, host) = daemon();
    let mut longer = announce(&[AS_C, 65100], &[n4()], &[n6()]);
    longer.attributes[2] = PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 4));
    if let PathAttribute::MpReachNlri(mp) = &mut longer.attributes[3] {
        mp.next_hop = NextHop::V6("2001:db8::4".parse().unwrap());
    }
    state.on_route_update(IpAddr::V4(PEER_C), longer);
    from_a(&mut state);
    let best = |s: &DaemonState| {
        [
            s.rib.loc_rib.best(&n4()).unwrap().next_hop().unwrap(),
            s.rib.loc_rib_v6.best(&n6()).unwrap().next_hop().unwrap(),
        ]
    };
    assert_eq!(best(&state), [NextHop::V4(OTHER_V4), NextHop::V6(OTHER_V6)]);

    host.assign(&mut state, true);
    assert_eq!(
        best(&state),
        [
            NextHop::V4(Ipv4Addr::new(192, 0, 2, 4)),
            NextHop::V6("2001:db8::4".parse().unwrap())
        ]
    );
    assert_eq!(last_written(&fib), [Some(true); 2]);
}

/// Only installing an originated route is ruled out, and the writer does that
/// (`crate::fib`): it stays selected and advertised.
#[test]
fn an_originated_route_with_an_address_of_this_host_stays_advertised() {
    let (mut state, mut rx, _fib, host) = daemon();
    let path = || AsPath::from_sequence(vec![]);
    let v4 = RouteBuilder::new(n4(), Origin::Igp, path()).next_hop(NextHop::V4(OTHER_V4));
    let v6 = RouteBuilder::new(n6(), Origin::Igp, path()).next_hop(NextHop::V6(OTHER_V6));
    state.originate_route(v4.build());
    host.assign(&mut state, true);
    state.originate_route_v6(v6.build());
    assert_eq!(b_sent(&mut state, &mut rx), (BOTH, NEITHER));
    host.assign(&mut state, false);
    host.assign(&mut state, true);
    assert_eq!(selected(&state), BOTH);
    assert_eq!(b_sent(&mut state, &mut rx), (NEITHER, NEITHER));
}

/// More routes than one hold imports, with changes between holds: each hold is
/// bounded, and a route withdrawn, or a peer lost, before its turn is not
/// brought back.
fn check_bounded_holds() -> Result<(), String> {
    let (mut state, _rx, _fib, host) = daemon();
    let n = 2 * FIB_RECOMPUTE_PREFIXES + 5;
    let prefixes: Vec<Nlri<Ipv4Addr>> = (0..u32::try_from(n).unwrap())
        .map(|i| {
            let addr = Ipv4Addr::from(u32::from(Ipv4Addr::new(198, 18, 0, 0)) + i);
            format!("{addr}/32").parse().unwrap()
        })
        .collect();
    host.assign(&mut state, true);
    for chunk in prefixes.chunks(500) {
        state.on_route_update(IpAddr::V4(PEER_A), announce(&[AS_A], chunk, &[]));
    }
    state.on_route_update(IpAddr::V4(PEER_C), announce(&[AS_C], &[], &[n6()]));
    expect("none selected", state.rib.loc_rib.best_len(), 0)?;

    *host.0.lock().unwrap() = false;
    state.on_fib_change();
    if state.rib.loc_rib.best_len() == 0 {
        until_it_imports(&mut state);
    }
    let mut before = state.rib.loc_rib.best_len();
    if before == 0 || before > FIB_RECOMPUTE_PREFIXES || !state.fib_recompute_owed() {
        return Err(format!("the first hold imported {before} of {n}"));
    }
    // The last prefix is withdrawn and C goes away before the walk ends.
    let last = prefixes[n - 1];
    state.on_route_update(
        IpAddr::V4(PEER_A),
        UpdateMessage {
            withdrawn: vec![last],
            attributes: vec![],
            announced: vec![],
        },
    );
    state.on_terminated(IpAddr::V4(PEER_C), TerminationReason::Unclean, false);
    state.remove_peer(IpAddr::V4(PEER_C));
    while state.fib_recompute_owed() {
        state.step_fib_recompute();
        let now = state.rib.loc_rib.best_len();
        if now - before > FIB_RECOMPUTE_PREFIXES {
            return Err(format!("a hold imported {}", now - before));
        }
        before = now;
    }
    expect("selected at the end", before, n - 1)?;
    expect("withdrawn", state.rib.loc_rib.best(&last).is_some(), false)?;
    expect("C's route", selected(&state)[1], false)
}

#[test]
fn a_change_touching_many_routes_is_followed_in_bounded_holds() {
    check_bounded_holds().unwrap();
}

#[test]
fn negative_control_every_route_is_imported_in_one_hold() {
    let _on = activate(Mutant::OwnAddressImportInOneHold);
    assert!(check_bounded_holds().is_err());
}

/// RFC 4724 §4.1: selection is deferred after a restart. A change of addresses
/// does not select early, and the selection that follows uses the addresses of
/// its time.
#[test]
fn a_change_while_selection_is_deferred_selects_nothing_early() {
    let (mut state, _rx, fib, host) = daemon();
    host.assign(&mut state, true);
    state.selection_deferral = SelectionDeferral::new(Instant::now(), 120);
    from_a(&mut state);
    host.assign(&mut state, false);
    assert_eq!(selected(&state), NEITHER, "still deferred");
    assert_eq!(last_written(&fib), [None; 2]);

    // Ours again, and then released: selected with the addresses of now.
    host.assign(&mut state, true);
    release(&mut state);
    assert_eq!(selected(&state), NEITHER, "released while it is ours");
    host.assign(&mut state, false);
    assert_eq!(selected(&state), BOTH);
}

/// The Selection_Deferral_Timer expires, as the event loop does it.
fn release(state: &mut DaemonState) {
    state.force_release_selection_deferral();
    while state.selection_owed() {
        state.step_selection();
    }
}

// ── A walk over a table larger than one step ─────────────────────────────────

/// The next hops of the walk's tests: two that may be ours, and one that never
/// is.
const X: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 70);
const Y: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 71);
const Z: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 72);

/// The addresses assigned, any set of them.
#[derive(Clone, Default)]
struct Assigned(Arc<Mutex<BTreeSet<Ipv4Addr>>>);

impl Assigned {
    /// Changes the addresses and tells the daemon, which does one hold's work.
    fn set(&self, state: &mut DaemonState, addresses: &[Ipv4Addr]) {
        *self.0.lock().unwrap() = addresses.iter().copied().collect();
        state.on_fib_change();
    }
}

fn walked_daemon() -> (DaemonState, Assigned) {
    let (mut state, _rx) = established();
    let assigned = Assigned::default();
    let read = assigned.clone();
    state.read_own_addresses_with(move || {
        let v4 = read.0.lock().unwrap().clone();
        OwnAddresses::new(v4.iter().map(|a| Ipv4Prefix::new(*a, 32).unwrap()), [])
    });
    (state, assigned)
}

fn host_route(i: usize) -> Nlri<Ipv4Addr> {
    let base = u32::from(Ipv4Addr::new(198, 18, 0, 0));
    let addr = Ipv4Addr::from(base + u32::try_from(i).unwrap());
    Nlri::new(addr, 32).unwrap()
}

fn send(state: &mut DaemonState, prefixes: &[Nlri<Ipv4Addr>], next_hop: Ipv4Addr) {
    for chunk in prefixes.chunks(500) {
        let mut update = announce(&[AS_A], chunk, &[]);
        update.attributes.truncate(2);
        update.attributes.push(PathAttribute::NextHop(next_hop));
        state.on_route_update(IpAddr::V4(PEER_A), update);
    }
}

fn withdraw(state: &mut DaemonState, prefixes: &[Nlri<Ipv4Addr>]) {
    let update = UpdateMessage {
        withdrawn: prefixes.to_vec(),
        attributes: vec![],
        announced: vec![],
    };
    state.on_route_update(IpAddr::V4(PEER_A), update);
}

fn finish(state: &mut DaemonState) -> usize {
    let mut holds = 0;
    while state.fib_recompute_owed() {
        state.step_fib_recompute();
        holds += 1;
    }
    holds
}

/// Steps until the walk has imported some routes: on a stalled machine a hold
/// may spend its time on reading alone.
fn until_it_imports(state: &mut DaemonState) {
    let before = state.rib.loc_rib.best_len();
    while state.rib.loc_rib.best_len().abs_diff(before) < 8 && state.fib_recompute_owed() {
        state.step_fib_recompute();
    }
}

const N: usize = 3 * FIB_RECOMPUTE_PREFIXES;

/// No route is through the address that changed: a hold still reads no more
/// than a step's worth, so N routes take at least three.
fn check_bounded_scan() -> Result<(), String> {
    let (mut state, assigned) = walked_daemon();
    let all: Vec<_> = (0..N).map(host_route).collect();
    send(&mut state, &all, Z);
    assigned.set(&mut state, &[X]);
    // The walk's holds alone: the change also has selection run again.
    let mut holds = 1;
    while state.own_addresses.owes_import() {
        state.step_own_address_import(Instant::now());
        holds += 1;
    }
    finish(&mut state);
    expect("selected", state.rib.loc_rib.best_len(), N)?;
    if holds < N / FIB_RECOMPUTE_PREFIXES {
        return Err(format!("{N} routes read in {holds} holds"));
    }
    Ok(())
}

#[test]
fn a_change_touching_no_route_is_followed_in_bounded_holds() {
    check_bounded_scan().unwrap();
}

#[test]
fn negative_control_every_route_is_read_in_one_hold() {
    let _on = activate(Mutant::OwnAddressScanInOneHold);
    assert!(check_bounded_scan().is_err());
}

/// Every route is through X, which becomes ours; part of the way through, it is
/// no longer. The routes already ignored are selected again.
fn check_changed_back_during_the_walk() -> Result<(), String> {
    let (mut state, assigned) = walked_daemon();
    let all: Vec<_> = (0..N).map(host_route).collect();
    send(&mut state, &all, X);
    assigned.set(&mut state, &[X]);
    until_it_imports(&mut state);
    let left = state.rib.loc_rib.best_len();
    if left == N || left == 0 {
        return Err(format!("setup: {left} of {N} left after one hold"));
    }
    assigned.set(&mut state, &[]);
    finish(&mut state);
    expect("selected", state.rib.loc_rib.best_len(), N)
}

#[test]
fn an_address_that_changes_back_during_the_walk_leaves_no_old_verdict() {
    check_changed_back_during_the_walk().unwrap();
}

#[test]
fn negative_control_the_walk_is_not_restarted() {
    let _on = activate(Mutant::OwnAddressWalkNotRestarted);
    assert!(check_changed_back_during_the_walk().is_err());
}

/// X becomes ours; part of the way through, Y does too. The routes through X
/// that the walk had not reached are ignored in the end as well.
fn check_another_change_during_the_walk() -> Result<(), String> {
    let (mut state, assigned) = walked_daemon();
    let all: Vec<_> = (0..N).map(host_route).collect();
    send(&mut state, &all, X);
    assigned.set(&mut state, &[X]);
    assigned.set(&mut state, &[X, Y]);
    finish(&mut state);
    expect("selected", state.rib.loc_rib.best_len(), 0)
}

#[test]
fn another_change_during_the_walk_does_not_forget_the_first() {
    check_another_change_during_the_walk().unwrap();
}

#[test]
fn negative_control_the_first_change_is_forgotten() {
    let _on = activate(Mutant::OwnAddressWalkForgetsFirstChange);
    assert!(check_another_change_during_the_walk().is_err());
}

/// Routes the walk has passed, and routes it has not reached, are replaced,
/// withdrawn and announced between its steps.
#[test]
fn routes_changed_behind_and_ahead_of_the_walk_are_judged_as_they_are() {
    let (mut state, assigned) = walked_daemon();
    let all: Vec<_> = (0..N).map(host_route).collect();
    send(&mut state, &all, X);
    assigned.set(&mut state, &[X]);
    until_it_imports(&mut state);
    // Where the walk is shows in the Loc-RIB: it has ignored what it passed.
    let (ahead, behind): (Vec<_>, Vec<_>) = all
        .iter()
        .partition(|n| state.rib.loc_rib.best(n).is_some());
    assert!(ahead.len() > 10 && behind.len() > 7 && state.fib_recompute_owed());
    let new: Vec<_> = (N..N + 5_000).map(host_route).collect();
    let mut want = BTreeSet::new();
    for side in [&behind, &ahead] {
        send(&mut state, &side[0..3], Z);
        want.extend(side[0..3].iter().copied());
        withdraw(&mut state, &side[3..6]);
        // Withdrawn and back, through us and not.
        withdraw(&mut state, &side[6..8]);
        send(&mut state, &side[6..7], X);
        send(&mut state, &side[7..8], Z);
        want.insert(side[7]);
    }
    // Enough new ones to split the table's segments.
    send(&mut state, &new[..2_500], Z);
    send(&mut state, &new[2_500..], X);
    want.extend(new[..2_500].iter().copied());
    finish(&mut state);
    assert_eq!(best(&state), want);
}

fn best(state: &DaemonState) -> BTreeSet<Nlri<Ipv4Addr>> {
    state.rib.loc_rib.best_routes().map(|(n, _)| n).collect()
}

/// Any order of address changes, UPDATEs, session restarts and steps: once
/// nothing is owed, the routes selected are those A advertises whose next hop
/// is not ours (§6.3 (a)). The model is A's latest advertisements and the
/// addresses, nothing else.
#[test]
fn any_order_of_changes_ends_with_the_verdict_of_the_current_addresses() {
    for seed in 1..=6_u64 {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut below = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            usize::try_from(x % 1_000_003).unwrap() % n
        };
        let (mut state, assigned) = walked_daemon();
        let mut model: BTreeMap<Nlri<Ipv4Addr>, Ipv4Addr> = BTreeMap::new();
        let mut ours: Vec<Ipv4Addr> = vec![];
        for next_hop in [X, Y, Z] {
            let from = model.len();
            let some: Vec<_> = (from..from + 3_000).map(host_route).collect();
            send(&mut state, &some, next_hop);
            model.extend(some.into_iter().map(|n| (n, next_hop)));
        }
        let mut changes_during_a_walk = 0;
        for _ in 0..120 {
            let at = below(12_000);
            let some: Vec<_> = (at..at + 1 + below(400)).map(host_route).collect();
            match below(12) {
                0..=2 => {
                    changes_during_a_walk += usize::from(state.fib_recompute_owed());
                    ours = [X, Y].into_iter().filter(|_| below(2) == 0).collect();
                    assigned.set(&mut state, &ours);
                }
                3..=5 => {
                    let next_hop = [X, Y, Z][below(3)];
                    send(&mut state, &some, next_hop);
                    model.extend(some.into_iter().map(|n| (n, next_hop)));
                }
                6 => {
                    withdraw(&mut state, &some);
                    model.retain(|n, _| !some.contains(n));
                }
                7 if below(6) == 0 => {
                    let a = IpAddr::V4(PEER_A);
                    state.on_terminated(a, TerminationReason::Unclean, false);
                    let caps = [Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)];
                    state.on_established(a, PEER_A, PeerType::External, AS_A, 90, &caps, None);
                    model.clear();
                    let some: Vec<_> = (0..5_000).map(host_route).collect();
                    send(&mut state, &some, X);
                    model.extend(some.into_iter().map(|n| (n, X)));
                }
                _ => state.step_fib_recompute(),
            }
        }
        finish(&mut state);
        let want: BTreeSet<_> = model
            .iter()
            .filter(|(_, next_hop)| !ours.contains(next_hop))
            .map(|(n, _)| *n)
            .collect();
        assert!(best(&state) == want, "seed {seed}");
        assert!(changes_during_a_walk > 3, "seed {seed}: too tame");
    }
}

/// Selection has work of its own when an address comes with its subnet's
/// route; it does not wait for the end of the walk.
#[test]
fn selection_and_the_walk_take_turns() {
    let (mut state, assigned) = walked_daemon();
    let all: Vec<_> = (0..N).map(host_route).collect();
    send(&mut state, &all, Z);
    assigned.set(&mut state, &[X]);
    assert!(state.fib_recompute_owed());
    // The next hop stops resolving: every route is owed a selection.
    state.set_oracles(Unreachable, Unreachable);
    state.on_fib_change();
    state.step_fib_recompute();
    let left = state.rib.loc_rib.best_len();
    assert!(state.own_addresses.owes_import(), "the walk is not done");
    assert!(left < N, "selection has not had a turn");
    finish(&mut state);
    assert_eq!(state.rib.loc_rib.best_len(), 0);
}

struct Unreachable;

impl NextHopOracle for Unreachable {
    fn is_reachable(&self, _: &NextHop) -> bool {
        false
    }

    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }
}
