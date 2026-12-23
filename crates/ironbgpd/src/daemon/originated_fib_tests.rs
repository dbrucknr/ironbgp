// daemon/originated_fib_tests.rs — originated routes and the kernel (#323).
//
// An originated route is not installed in either family (ADR-XXX), and the
// learned route it displaces leaves the kernel. From RFC 4271:
//
// - §3.2: "Whether a specific BGP route should be installed in the Routing
//   Table [...] is a local policy decision".
// - §9.1.2: "care must be taken to ensure that existing routes to the same
//   destination that are now considered invalid are removed from the Routing
//   Table."
//
// Each scenario runs in both families at once and compares what the writer was
// told with the same expectation for both. Negative control:
// `Mutant::Ipv4OriginationSkipsFib`, the code before #323.
//
// `installed_then_originated` is also driven against a real kernel, by
// `fib::kernel_tests::an_originated_route_removes_what_it_displaces`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ironbgp_rib::oracle::NextHopOracle;
use ironbgp_rib::{BestPathChange, Route, RouteBuilder};
use ironbgp_session::message::{MpReachNlri, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AfiSafi, AsPath, Asn, IpAddress, NextHop, Nlri, Origin, PeerType};

use super::DaemonState;
use super::last_feasible_tests::{AS_A, PEER_A, established, n4, n6};
use super::mutants::{Mutant, activate};
use super::tests::{RecordingFib, with_recording_fib};

const LEARNED_V4: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const LEARNED_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
/// The next hops the routes are originated with.
const ORIGINATED_V4: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 99);
const ORIGINATED_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0xffff, 0, 0, 0, 0, 0x99);

/// Every next hop resolves, except the originated ones until it is set.
struct Oracle(Arc<AtomicBool>);

impl NextHopOracle for Oracle {
    fn is_reachable(&self, next_hop: &NextHop) -> bool {
        self.0.load(Ordering::SeqCst)
            || ![NextHop::V4(ORIGINATED_V4), NextHop::V6(ORIGINATED_V6)].contains(next_hop)
    }

    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }
}

/// `n4()` and `n6()` from peer A.
fn learned(v4: Ipv4Addr, v6: Ipv6Addr) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(AS_A)])),
            PathAttribute::NextHop(v4),
            PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6(v6),
                prefixes: vec![Prefix::V6(n6())],
            }),
        ],
        announced: vec![n4()],
    }
}

fn local<A: IpAddress>(nlri: Nlri<A>, next_hop: NextHop) -> Route<A> {
    RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
        .next_hop(next_hop)
        .peer_type(PeerType::Local)
        .build()
}

/// Originates `n4()` and `n6()`, each by the single call and in a batch after
/// a prefix that displaces nothing.
fn originate(state: &mut DaemonState, batch: bool) {
    let (v4, v6) = (NextHop::V4(ORIGINATED_V4), NextHop::V6(ORIGINATED_V6));
    if batch {
        let other = "172.16.0.0/12".parse().unwrap();
        state.originate_routes(vec![local(other, v4), local(n4(), v4)]);
        let other = "2001:db8:2::/48".parse().unwrap();
        state.originate_routes_v6(vec![local(other, v6), local(n6(), v6)]);
    } else {
        state.originate_route(local(n4(), v4));
        state.originate_route_v6(local(n6(), v6));
    }
}

/// What the writer was told of the two prefixes since the last call, per
/// family: the next hop to install, or `None` to remove.
fn told(fib: &RecordingFib) -> [Vec<Option<NextHop>>; 2] {
    fn of<A: IpAddress>(changes: Vec<BestPathChange<A>>, nlri: Nlri<A>) -> Vec<Option<NextHop>> {
        changes
            .into_iter()
            .filter_map(|change| match change {
                BestPathChange::Announced(n, route) if n == nlri => Some(route.next_hop),
                BestPathChange::Withdrawn(n) if n == nlri => Some(None),
                _ => None,
            })
            .collect()
    }
    [
        of(std::mem::take(&mut *fib.v4.lock().unwrap()), n4()),
        of(std::mem::take(&mut *fib.v6.lock().unwrap()), n6()),
    ]
}

const INSTALL_LEARNED: [Option<NextHop>; 2] =
    [Some(NextHop::V4(LEARNED_V4)), Some(NextHop::V6(LEARNED_V6))];

/// A daemon that has installed both learned routes. The originated next hops
/// resolve once the flag is set.
fn with_learned() -> (DaemonState, Arc<RecordingFib>, Arc<AtomicBool>) {
    let (mut state, _receivers) = established();
    let resolves = Arc::new(AtomicBool::new(true));
    state.set_oracles(Oracle(resolves.clone()), Oracle(resolves.clone()));
    let fib = with_recording_fib(&mut state);
    state.on_route_update(IpAddr::V4(PEER_A), learned(LEARNED_V4, LEARNED_V6));
    assert_eq!(told(&fib), INSTALL_LEARNED.map(|nh| vec![nh]));
    (state, fib, resolves)
}

/// Learned routes for `n4()` and `n6()` reach `fib` with these next hops; the
/// caller sees them installed, calls the returned function, and the same
/// prefixes are originated.
#[cfg(target_os = "linux")] // where a kernel is there to drive
pub(crate) fn installed_then_originated(
    fib: Arc<dyn crate::fib::ApplyFibChange>,
    (v4, v6): (Ipv4Addr, Ipv6Addr),
) -> impl FnOnce() {
    let (mut state, _receivers) = established();
    state.fib_manager = Some(fib);
    state.on_route_update(IpAddr::V4(PEER_A), learned(v4, v6));
    move || {
        state.originate_route(local(n4(), NextHop::V4(v4)));
        state.originate_route_v6(local(n6(), NextHop::V6(v6)));
    }
}

fn displaced(batch: bool) -> [Vec<Option<NextHop>>; 2] {
    let (mut state, fib, _) = with_learned();
    originate(&mut state, batch);
    told(&fib)
}

#[test]
fn an_originated_route_removes_the_learned_one_it_displaces() {
    for batch in [false, true] {
        assert_eq!(displaced(batch), [vec![None], vec![None]], "batch {batch}");
    }
    let _on = activate(Mutant::Ipv4OriginationSkipsFib);
    for batch in [false, true] {
        assert_eq!(displaced(batch), [vec![], vec![None]], "the control");
    }
}

/// The originated route wins only once its next hop resolves, loses again when
/// it stops resolving, and is withdrawn while it wins.
#[test]
fn the_kernel_follows_an_originated_route_whose_next_hop_comes_and_goes() {
    let (mut state, fib, resolves) = with_learned();
    resolves.store(false, Ordering::SeqCst);
    originate(&mut state, false);
    assert_eq!(told(&fib), [vec![], vec![]], "the learned routes still win");

    let change = |state: &mut DaemonState, to: bool| {
        resolves.store(to, Ordering::SeqCst);
        state.on_fib_change();
        while state.fib_recompute_owed() {
            state.step_fib_recompute();
        }
    };
    change(&mut state, true);
    assert_eq!(told(&fib), [vec![None], vec![None]]);
    change(&mut state, false);
    assert_eq!(told(&fib), INSTALL_LEARNED.map(|nh| vec![nh]));
    change(&mut state, true);
    assert_eq!(told(&fib), [vec![None], vec![None]]);

    state.withdraw_originated_route(n4());
    state.withdraw_originated_route_v6(n6());
    assert_eq!(told(&fib), INSTALL_LEARNED.map(|nh| vec![nh]));
}

/// With nothing learned, an originated route is never installed: not when it
/// is originated, nor by a later change of the routing table, which used to
/// install an IPv4 one.
#[test]
fn an_originated_route_alone_is_never_installed() {
    let (mut state, _receivers) = established();
    let resolves = Arc::new(AtomicBool::new(false));
    state.set_oracles(Oracle(resolves.clone()), Oracle(resolves.clone()));
    let fib = with_recording_fib(&mut state);
    originate(&mut state, false);
    for to in [true, false, true] {
        resolves.store(to, Ordering::SeqCst);
        state.on_fib_change();
    }
    for family in told(&fib) {
        assert!(family.iter().all(Option::is_none), "{family:?}");
    }
    assert!(state.rib.loc_rib.best(&n4()).is_some(), "it is selected");
    assert!(state.rib.loc_rib_v6.best(&n6()).is_some());
}
