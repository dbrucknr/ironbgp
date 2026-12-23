// daemon/watch_families_tests.rs — a `WatchRoutes` subscriber hears of every
// change of the Loc-RIB, in IPv6 as in IPv4 (#169).
//
// The service's contract (`WatchRoutes` in the proto): after the snapshot, an
// event for each later change, `ANNOUNCED` with the best route or `WITHDRAWN`
// with the prefix. So each change below is made to one prefix of each family
// at once, and the subscriber must be told the same of both. The IPv4 half
// is the control: it was right before #169.
//
// Session loss and Graceful Restart are in `session_loss_tests`.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ironbgp_policy::DefaultAction;
use ironbgp_rib::oracle::NextHopOracle;
use ironbgp_session::message::{MpReachNlri, MpUnreachNlri, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AfiSafi, AsPath, Asn, NextHop, Origin};

use super::DaemonState;
use super::last_feasible_tests::{
    AS_A, AS_C, PEER_A, PEER_C, RESOLVABLE_V4, RESOLVABLE_V6, established, n4, n6,
};

const A: IpAddr = IpAddr::V4(PEER_A);
const C: IpAddr = IpAddr::V4(PEER_C);

/// `n4()` and `n6()` in one UPDATE.
fn announce(path: &[u32]) -> UpdateMessage {
    let path = path.iter().copied().map(Asn::new).collect();
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(path)),
            PathAttribute::NextHop(RESOLVABLE_V4),
            PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6(RESOLVABLE_V6),
                prefixes: vec![Prefix::V6(n6())],
            }),
        ],
        announced: vec![n4()],
    }
}

fn withdraw() -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![n4()],
        attributes: vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            prefixes: vec![Prefix::V6(n6())],
        })],
        announced: vec![],
    }
}

/// What a subscriber who had the table as it was is told of `change`: each
/// prefix with the peer its best route is now from, or `None` if withdrawn.
fn told(
    state: &mut DaemonState,
    change: impl FnOnce(&mut DaemonState),
) -> Vec<(String, Option<String>)> {
    let events = state.route_watchers.subscribe_synced(&state.rib);
    change(state);
    let mut told: Vec<_> = events
        .drain(&state.rib)
        .into_iter()
        .map(|e| match (e.route, e.withdrawn_prefix) {
            (Some(route), None) => (route.prefix, Some(route.peer_address)),
            (None, Some(prefix)) => (prefix, None),
            other => panic!("a route or a withdrawn prefix, not {other:?}"),
        })
        .collect();
    told.sort();
    told
}

/// The same of both families' prefixes.
fn both(best_from: Option<IpAddr>) -> Vec<(String, Option<String>)> {
    let from = best_from.map(|peer| peer.to_string());
    let mut both = vec![(n4().to_string(), from.clone()), (n6().to_string(), from)];
    both.sort();
    both
}

fn receive(state: &mut DaemonState, peer: IpAddr, update: UpdateMessage) {
    assert!(state.on_route_update(peer, update).is_none());
}

#[test]
fn an_update_that_announces_replaces_or_withdraws_is_reported_in_both_families() {
    let (mut state, _rx) = established();
    let new = told(&mut state, |s| receive(s, C, announce(&[AS_C, 65100])));
    assert_eq!(new, both(Some(C)), "announced");
    let better = told(&mut state, |s| receive(s, A, announce(&[AS_A])));
    assert_eq!(better, both(Some(A)), "replaced by a better route");
    let back = told(&mut state, |s| receive(s, A, withdraw()));
    assert_eq!(back, both(Some(C)), "withdrawn, another peer's left");
    let gone = told(&mut state, |s| receive(s, C, withdraw()));
    assert_eq!(gone, both(None), "withdrawn, none left");
}

#[test]
fn an_import_policy_change_is_reported_in_both_families() {
    let (mut state, _rx) = established();
    receive(&mut state, A, announce(&[AS_A]));
    let rejected = told(&mut state, |s| {
        s.set_import_default(A, DefaultAction::Reject);
    });
    assert_eq!(rejected, both(None), "rejected");
    let accepted = told(&mut state, |s| {
        s.set_import_default(A, DefaultAction::Accept);
    });
    assert_eq!(accepted, both(Some(A)), "accepted");
}

struct Toggle(Arc<AtomicBool>);

impl NextHopOracle for Toggle {
    fn is_reachable(&self, _: &NextHop) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }
}

/// RFC 4271 §9.1.2: a route whose `NEXT_HOP` is not resolvable is excluded,
/// so a next hop that goes and comes back changes the Loc-RIB.
#[test]
fn a_next_hop_lost_and_regained_is_reported_in_both_families() {
    let (mut state, _rx) = established();
    let up = Arc::new(AtomicBool::new(true));
    state.set_oracles(Toggle(Arc::clone(&up)), Toggle(Arc::clone(&up)));
    receive(&mut state, A, announce(&[AS_A]));
    for (resolves, expected) in [(false, both(None)), (true, both(Some(A)))] {
        let told = told(&mut state, |s| {
            up.store(resolves, Ordering::Relaxed);
            s.on_fib_change();
            while s.fib_recompute_owed() {
                s.step_fib_recompute();
            }
        });
        assert_eq!(told, expected, "next hop resolves: {resolves}");
    }
}
