// daemon/originated_fib_tests.rs — originated routes and the kernel (#323).
//
// An originated route is not installed in either family, and the kernel route
// this daemon added for the learned route it displaces is removed: ADR-109,
// this project's policy. RFC 4271 §3.2 leaves it one: "Whether a specific BGP
// route should be installed in the Routing Table [...] is a local policy
// decision".
//
// A displacement is counted and logged: see `displaced.rs`.
//
// Each scenario runs in both families at once and compares what the writer was
// told with the same expectation for both. Negative control:
// `Mutant::Ipv4OriginationSkipsFib`, the code before #323.
//
// `LearnedThenOriginated` is also driven against a real kernel, by
// `fib::kernel_tests::an_originated_route_removes_what_it_displaces`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ironbgp_rib::oracle::NextHopOracle;
use ironbgp_rib::{BestPathChange, PeerId, Route, RouteBuilder};
use ironbgp_session::message::{MpReachNlri, MpUnreachNlri, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AfiSafi, AsPath, Asn, IpAddress, NextHop, Nlri, Origin, PeerType};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};

use super::DaemonState;
use super::displaced::Displacements;
use super::family_gate::SUMMARY_INTERVAL;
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

/// Prefixes nobody announces, so that originating them displaces nothing.
fn other4() -> Nlri<Ipv4Addr> {
    "172.16.0.0/12".parse().unwrap()
}
fn other6() -> Nlri<Ipv6Addr> {
    "2001:db8:2::/48".parse().unwrap()
}

/// Originates `n4()` and `n6()`, each by the single call, or in a batch after
/// a prefix that displaces nothing.
fn originate(state: &mut DaemonState, batch: bool) {
    let (v4, v6) = (NextHop::V4(ORIGINATED_V4), NextHop::V6(ORIGINATED_V6));
    if batch {
        state.originate_routes(vec![local(other4(), v4), local(n4(), v4)]);
        state.originate_routes_v6(vec![local(other6(), v6), local(n6(), v6)]);
    } else {
        state.originate_route(local(n4(), v4));
        state.originate_route_v6(local(n6(), v6));
    }
}

/// An operation the writer was told: a prefix, and the next hop to install it
/// with, or `None` to remove it.
type Told = (String, Option<NextHop>);

/// Every operation the writer was told since the last call, whatever its
/// prefix, per family and in order.
fn told(fib: &RecordingFib) -> [Vec<Told>; 2] {
    fn of<A: IpAddress>(changes: &mut Vec<BestPathChange<A>>) -> Vec<Told> {
        std::mem::take(changes)
            .into_iter()
            .filter_map(|change| match change {
                BestPathChange::Announced(n, route) => {
                    assert!(route.next_hop.is_some(), "{n} has a next hop");
                    Some((n.to_string(), route.next_hop))
                }
                BestPathChange::Withdrawn(n) => Some((n.to_string(), None)),
                BestPathChange::Unchanged => None,
            })
            .collect()
    }
    assert_eq!(*fib.blackhole_v4.lock().unwrap(), []);
    assert_eq!(*fib.blackhole_v6.lock().unwrap(), []);
    [
        of(&mut fib.v4.lock().unwrap()),
        of(&mut fib.v6.lock().unwrap()),
    ]
}

/// The learned route of each family is installed, and nothing else done.
fn install_learned() -> [Vec<Told>; 2] {
    [
        vec![(n4().to_string(), Some(NextHop::V4(LEARNED_V4)))],
        vec![(n6().to_string(), Some(NextHop::V6(LEARNED_V6)))],
    ]
}

/// The learned route of each family is removed, and nothing else done.
fn remove_learned() -> [Vec<Told>; 2] {
    [
        vec![(n4().to_string(), None)],
        vec![(n6().to_string(), None)],
    ]
}

/// A daemon that has installed both learned routes. The originated next hops
/// resolve once the flag is set.
fn with_learned() -> (DaemonState, Arc<RecordingFib>, Arc<AtomicBool>) {
    let (mut state, _receivers) = established();
    let resolves = Arc::new(AtomicBool::new(true));
    state.set_oracles(Oracle(resolves.clone()), Oracle(resolves.clone()));
    let fib = with_recording_fib(&mut state);
    state.on_route_update(IpAddr::V4(PEER_A), learned(LEARNED_V4, LEARNED_V6));
    assert_eq!(told(&fib), install_learned());
    (state, fib, resolves)
}

/// Learned routes for `n4()` and `n6()` reach a FIB port with these next hops;
/// the same prefixes are then originated, and withdrawn again. The caller
/// looks at the kernel in between.
#[cfg(target_os = "linux")] // where a kernel is there to drive
pub(crate) struct LearnedThenOriginated {
    state: DaemonState,
    next_hops: (Ipv4Addr, Ipv6Addr),
}

#[cfg(target_os = "linux")]
impl LearnedThenOriginated {
    pub(crate) fn new(
        fib: Arc<dyn crate::fib::ApplyFibChange>,
        next_hops: (Ipv4Addr, Ipv6Addr),
    ) -> Self {
        let (mut state, _receivers) = established();
        state.fib_manager = Some(fib);
        state.on_route_update(IpAddr::V4(PEER_A), learned(next_hops.0, next_hops.1));
        Self { state, next_hops }
    }

    pub(crate) fn originate(&mut self) {
        let (v4, v6) = self.next_hops;
        self.state.originate_route(local(n4(), NextHop::V4(v4)));
        self.state.originate_route_v6(local(n6(), NextHop::V6(v6)));
    }

    pub(crate) fn withdraw(&mut self) {
        self.state.withdraw_originated_route(n4());
        self.state.withdraw_originated_route_v6(n6());
    }

    /// The peer withdraws its routes.
    pub(crate) fn peer_withdraws(&mut self) {
        self.state.on_route_update(IpAddr::V4(PEER_A), withdrawn());
    }
}

fn displaced(batch: bool) -> [Vec<Told>; 2] {
    let (mut state, fib, _) = with_learned();
    originate(&mut state, batch);
    told(&fib)
}

#[test]
fn an_originated_route_removes_the_learned_one_it_displaces() {
    // The batch's other prefix is told as a removal: there is none of ours to
    // remove, and nothing is installed for it.
    let batched = || {
        let [mut v4, mut v6] = remove_learned();
        v4.insert(0, (other4().to_string(), None));
        v6.insert(0, (other6().to_string(), None));
        [v4, v6]
    };
    assert_eq!(displaced(false), remove_learned());
    assert_eq!(displaced(true), batched());
    let _on = activate(Mutant::Ipv4OriginationSkipsFib);
    let control = |[_, v6]: [Vec<Told>; 2]| [vec![], v6];
    assert_eq!(displaced(false), control(remove_learned()));
    assert_eq!(displaced(true), control(batched()));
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
    assert_eq!(told(&fib), remove_learned());
    change(&mut state, false);
    assert_eq!(told(&fib), install_learned());
    change(&mut state, true);
    assert_eq!(told(&fib), remove_learned());

    state.withdraw_originated_route(n4());
    state.withdraw_originated_route_v6(n6());
    assert_eq!(told(&fib), install_learned());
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
        assert!(
            family.iter().all(|(_, next_hop)| next_hop.is_none()),
            "{family:?}"
        );
    }
    assert!(state.rib.loc_rib.best(&n4()).is_some(), "it is selected");
    assert!(state.rib.loc_rib_v6.best(&n6()).is_some());
}

// ── What a displacement tells the operator ───────────────────────────────────

const REQUESTED: &str = "ironbgpd_bgp_fib_displacement_removals_requested_total";
const FAILURES: &str = "ironbgpd_bgp_fib_write_failures_total";

/// Runs `f`, and returns the displacements it counted per family, and the
/// `(prefix, peer)` of each line it logged about one.
pub(super) fn reported(f: impl FnOnce()) -> ([u64; 2], Vec<(String, String)>) {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let (lines, _guard) = crate::log_capture::capture("warn".into());
    metrics::with_local_recorder(&recorder, f);
    let mut counted = [0, 0];
    for (key, _, _, value) in snapshotter.snapshot().into_vec() {
        let key = key.key();
        assert_ne!(key.name(), FAILURES, "a displacement is not a failure");
        if key.name() == REQUESTED {
            let DebugValue::Counter(n) = value else {
                panic!("{value:?}")
            };
            let afi = key.labels().find(|l| l.key() == "afi").unwrap().value();
            counted[usize::from(afi == "ipv6")] += n;
        }
    }
    let logged = lines
        .lines()
        .iter()
        .filter(|l| l.message.contains("displaced"))
        .map(|l| {
            let field = |name| l.field(name).unwrap_or_default().to_owned();
            (field("prefix"), field("peer"))
        })
        .collect();
    (counted, logged)
}

fn nothing() -> ([u64; 2], Vec<(String, String)>) {
    ([0, 0], vec![])
}

fn one_each() -> ([u64; 2], Vec<(String, String)>) {
    let peer = PEER_A.to_string();
    let lines = vec![(n4().to_string(), peer.clone()), (n6().to_string(), peer)];
    ([1, 1], lines)
}

fn follow(state: &mut DaemonState, resolves: &AtomicBool, to: bool) {
    resolves.store(to, Ordering::SeqCst);
    state.on_fib_change();
    while state.fib_recompute_owed() {
        state.step_fib_recompute();
    }
}

/// `n4()` and `n6()` withdrawn by peer A.
fn withdrawn() -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![n4()],
        attributes: vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            prefixes: vec![Prefix::V6(n6())],
        })],
        announced: vec![],
    }
}

/// One count and one line per family, by the single call and in a batch whose
/// other prefix displaces nothing. Originating again displaces nothing more.
#[test]
fn a_displaced_learned_route_is_counted_and_logged_with_its_peer() {
    for batch in [false, true] {
        let (mut state, _fib, _) = with_learned();
        assert_eq!(
            reported(|| originate(&mut state, batch)),
            one_each(),
            "batch {batch}"
        );
        assert_eq!(reported(|| originate(&mut state, batch)), nothing());
    }
}

/// The originated route is selected only later, when its next hop resolves,
/// and each time it is selected again it displaces the learned one again. The
/// count follows; the log does not repeat itself.
#[test]
fn a_displacement_by_a_later_selection_is_counted() {
    let (mut state, _fib, resolves) = with_learned();
    resolves.store(false, Ordering::SeqCst);
    assert_eq!(reported(|| originate(&mut state, false)), nothing());
    assert_eq!(reported(|| follow(&mut state, &resolves, true)), one_each());
    assert_eq!(reported(|| follow(&mut state, &resolves, false)), nothing());
    let again = reported(|| follow(&mut state, &resolves, true));
    assert_eq!(again, ([1, 1], vec![]), "counted, and quiet");
}

/// Nothing is displaced: by an origination of a prefix nobody announces, when
/// the peer withdraws its route itself, or without a FIB.
#[test]
fn what_displaces_nothing_is_not_counted() {
    let (mut state, _fib, _) = with_learned();
    let (v4, v6) = (NextHop::V4(ORIGINATED_V4), NextHop::V6(ORIGINATED_V6));
    let alone = reported(|| {
        state.originate_route(local(other4(), v4));
        state.originate_route_v6(local(other6(), v6));
    });
    assert_eq!(alone, nothing());

    // The learned routes win until their peer withdraws them.
    let (mut state, _fib, resolves) = with_learned();
    resolves.store(false, Ordering::SeqCst);
    originate(&mut state, false);
    resolves.store(true, Ordering::SeqCst);
    assert_eq!(state.displacements.v4.len(), 1, "precondition: still asked");
    let left = reported(|| {
        state.on_route_update(IpAddr::V4(PEER_A), withdrawn());
    });
    assert_eq!(left, nothing());
    assert!(state.rib.loc_rib.best(&n4()).is_some(), "originated now");
    assert!(state.rib.loc_rib_v6.best(&n6()).is_some());

    let (mut state, _fib, _) = with_learned();
    state.fib_manager = None;
    assert_eq!(reported(|| originate(&mut state, false)), nothing());
    assert_eq!(
        state.rib.loc_rib.best(&n4()).unwrap().peer_type(),
        PeerType::Local,
        "selected all the same"
    );
    assert_eq!(state.displacements.v4.len(), 0, "nothing kept, no FIB");
    assert_eq!(state.displacements.v6.len(), 0);
}

/// The learned route's own next hop is lost in the same change that makes the
/// originated one's resolve: the learned route is not selectable, so its
/// removal is not the originated route's doing.
#[test]
fn a_learned_route_that_became_unresolvable_is_not_displaced() {
    /// Resolves the learned next hops until the flag is set, and the
    /// originated ones from then on.
    struct Swap(Arc<AtomicBool>);
    impl NextHopOracle for Swap {
        fn is_reachable(&self, next_hop: &NextHop) -> bool {
            let originated =
                [NextHop::V4(ORIGINATED_V4), NextHop::V6(ORIGINATED_V6)].contains(next_hop);
            originated == self.0.load(Ordering::SeqCst)
        }
        fn igp_metric(&self, _: &NextHop) -> Option<u32> {
            None
        }
    }
    let (mut state, fib, _) = with_learned();
    let swapped = Arc::new(AtomicBool::new(false));
    state.set_oracles(Swap(swapped.clone()), Swap(swapped.clone()));
    originate(&mut state, false);
    assert_eq!(told(&fib), [vec![], vec![]], "the learned routes still win");
    assert_eq!(reported(|| follow(&mut state, &swapped, true)), nothing());
    assert_eq!(told(&fib), remove_learned());
}

/// The record of what was asked for holds originated prefixes only, and lets
/// go of one when it is withdrawn.
#[test]
fn what_was_asked_for_is_kept_for_originated_prefixes_only() {
    let (mut state, _fib, resolves) = with_learned();
    let kept = |state: &DaemonState| [state.displacements.v4.len(), state.displacements.v6.len()];
    assert_eq!(kept(&state), [0, 0]);
    resolves.store(false, Ordering::SeqCst);
    originate(&mut state, false);
    assert_eq!(kept(&state), [1, 1], "originated, and the learned one wins");
    state.withdraw_originated_route(n4());
    state.withdraw_originated_route_v6(n6());
    assert_eq!(kept(&state), [0, 0]);
}

/// A thousand displacements are all counted, and logged in one line a family.
#[test]
fn displacements_are_logged_in_a_bounded_number_of_lines() {
    let (mut state, _receivers) = established();
    let resolves = Arc::new(AtomicBool::new(true));
    state.set_oracles(Oracle(resolves.clone()), Oracle(resolves));
    let _fib = with_recording_fib(&mut state);
    let nlris: Vec<Nlri<Ipv4Addr>> = (0..1000_u32)
        .map(|i| Nlri::new(Ipv4Addr::from(0x0a00_0000 + (i << 8)), 24).unwrap())
        .collect();
    let mut update = learned(LEARNED_V4, LEARNED_V6);
    update.announced.clone_from(&nlris);
    state.on_route_update(IpAddr::V4(PEER_A), update);
    let next_hop = NextHop::V4(ORIGINATED_V4);
    let (counted, logged) = reported(|| {
        state.originate_routes(nlris.iter().map(|n| local(*n, next_hop)).collect());
    });
    assert_eq!(counted, [1000, 0]);
    assert_eq!(logged, [(nlris[0].to_string(), PEER_A.to_string())]);
}

/// After the first line a peer and family get one line per interval, with the
/// number of prefixes since the last one, so no displacement goes unreported.
#[test]
fn later_displacements_are_summarised_with_their_number() {
    let nlri = |i: u32| Nlri::new(Ipv4Addr::from(0x0a00_0000 + (i << 8)), 24).unwrap();
    let peer = PeerId::from(IpAddr::V4(PEER_A));
    let start = Instant::now();
    let mut displacements = Displacements::default();
    let (lines, _guard) = crate::log_capture::capture("warn".into());
    let mut report = |i, after| {
        displacements.report(AfiSafi::IPV4_UNICAST, &[(nlri(i), peer)], start + after);
    };
    report(0, Duration::ZERO);
    report(1, SUMMARY_INTERVAL / 2);
    report(2, SUMMARY_INTERVAL);
    // The next interval starts at the summary.
    report(3, SUMMARY_INTERVAL + SUMMARY_INTERVAL / 2);

    let lines = lines.lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    let field = |name| lines[1].field(name).unwrap_or_default();
    assert_eq!(field("prefixes"), "2");
    assert_eq!(field("last_prefix"), nlri(2).to_string());
    assert_eq!(field("peer"), PEER_A.to_string());
}
