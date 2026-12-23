//! Unit tests of [`MraiTracker`]'s bookkeeping. End-to-end behaviour
//! (what reaches the peer) is in `daemon/mrai_flush_tests.rs`.
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use crate::daemon::MraiInstant as Instant;

use crate::daemon::*;

const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

fn nlri(s: &str) -> Nlri<Ipv4Addr> {
    s.parse().unwrap()
}

fn make_state() -> DaemonState {
    DaemonState::new(
        65001,
        Ipv4Addr::new(1, 0, 0, 1),
        None,
        None,
        None, // confederation_id (RFC 5065 — TODO: thread real value)
        &[],
        HashMap::new(),
        vec![],
    )
}

fn ago(d: Duration) -> Instant {
    Instant::now().checked_sub(d).expect("clock far from epoch")
}

#[test]
fn destination_sent_just_now_is_not_ready() {
    let mut t = MraiTracker::<Ipv4Addr>::new();
    let n = nlri("10.0.0.0/24");
    t.set_last_sent(PEER, n, Instant::now());
    t.defer(PEER, n);
    assert!(t.take_ready(Instant::now()).is_empty());
    assert!(t.has_pending(), "still held back inside the interval");
}

#[test]
fn destination_is_ready_once_interval_elapsed() {
    let mut t = MraiTracker::<Ipv4Addr>::new();
    let n = nlri("10.0.0.0/24");
    t.set_last_sent(PEER, n, ago(MRAI + Duration::from_secs(1)));
    t.defer(PEER, n);
    assert_eq!(t.take_ready(Instant::now()), vec![n]);
    assert!(!t.has_pending());
}

/// §9.2.1.1 is per destination: a recently-sent destination stays held
/// back even when another destination for the same peer is released.
#[test]
fn take_ready_releases_only_elapsed_destinations() {
    let mut t = MraiTracker::<Ipv4Addr>::new();
    let old = nlri("10.0.0.0/24");
    let fresh = nlri("10.0.1.0/24");
    t.set_last_sent(PEER, old, ago(MRAI + Duration::from_secs(1)));
    t.set_last_sent(PEER, fresh, Instant::now());
    t.defer(PEER, old);
    t.defer(PEER, fresh);
    assert_eq!(t.take_ready(Instant::now()), vec![old]);
    assert!(t.has_pending(), "the fresh destination is still held back");
    assert!(t.take_ready(Instant::now()).is_empty());
}

#[test]
fn remove_peer_drops_pending() {
    let mut t = MraiTracker::<Ipv4Addr>::new();
    t.defer(PEER, nlri("10.0.0.0/24"));
    drop(t.remove_peer(PEER));
    assert!(!t.has_pending());
}

#[test]
fn has_mrai_pending_false_when_empty() {
    let state = make_state();
    assert!(!state.has_mrai_pending());
}

#[test]
fn has_mrai_pending_covers_both_families() {
    let mut state = make_state();
    state.mrai.defer(PEER, nlri("10.0.0.0/24"));
    assert!(state.has_mrai_pending());

    let mut state = make_state();
    state.mrai_v6.defer(PEER, "2001:db8::/32".parse().unwrap());
    assert!(state.has_mrai_pending());
}

#[test]
fn flush_mrai_pending_clears_elapsed_pending() {
    let mut state = make_state();
    let n = nlri("10.0.0.0/24");
    state.mrai.defer(PEER, n);
    state
        .mrai
        .set_last_sent(PEER, n, ago(MRAI + Duration::from_secs(1)));

    // No peers are configured, so the re-propagation is a no-op, but the
    // pending set must be drained.
    state.flush_mrai_pending();

    assert!(!state.has_mrai_pending(), "pending cleared after flush");
}

// ── The release index (PR #576 review) ────────────────────────────────────

/// A decision of the given kind, for driving [`MraiTracker::gate`] without
/// an export pipeline.
enum Fake {
    Announce,
    Withdraw,
    NoChange,
}

impl crate::outbound::OutboundDecision for Fake {
    type Addr = Ipv4Addr;
    fn no_change(_: Nlri<Ipv4Addr>) -> Self {
        Fake::NoChange
    }
    fn withdraw(_: Nlri<Ipv4Addr>) -> Self {
        Fake::Withdraw
    }
    fn prefix(&self) -> Nlri<Ipv4Addr> {
        unreachable!("the gate does not ask for it")
    }
    fn kind(&self) -> crate::outbound::DecisionKind {
        match self {
            Fake::Announce => crate::outbound::DecisionKind::Announce,
            Fake::Withdraw => crate::outbound::DecisionKind::Withdraw,
            Fake::NoChange => crate::outbound::DecisionKind::NoChange,
        }
    }
    fn nlri(&self) -> Option<Nlri<Ipv4Addr>> {
        None
    }
}

/// What propagating `d` for `n` does to the Adj-RIB-Out, and the route an
/// announcement replaced there: the gate holds back only a change to a route
/// the peer has.
fn propagate(
    rib: &mut AdjRibOut<Ipv4Addr>,
    n: Nlri<Ipv4Addr>,
    d: Fake,
) -> (Fake, Option<ironbgp_rib::Route<Ipv4Addr>>) {
    use ironbgp_types::{AsPath, Origin};
    let replaced = rib.get(&n);
    match d {
        Fake::Announce => {
            let _ =
                rib.insert(ironbgp_rib::RouteBuilder::new(n, Origin::Igp, AsPath::new()).build());
            (d, replaced)
        }
        Fake::Withdraw => {
            let _ = rib.withdraw(&n);
            (d, None)
        }
        Fake::NoChange => (d, None),
    }
}

/// The gate's decision for `n` at `at`, and, for an announcement it passes,
/// its UPDATE handed to the session at the same moment (`sent`): the stamp is
/// taken there, not by the gate.
fn gate(
    t: &mut MraiTracker<Ipv4Addr>,
    rib: &mut AdjRibOut<Ipv4Addr>,
    n: Nlri<Ipv4Addr>,
    at: Instant,
    d: Fake,
) -> bool {
    let decided = t.gate(PEER, MRAI, n, at, rib, |rib| propagate(rib, n, d));
    if matches!(decided, Fake::Announce) {
        t.sent(PEER, MRAI, n, at);
    }
    !matches!(decided, Fake::NoChange)
}

fn nth(i: u32) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::from(0x0a00_0000 + (i << 8)), 24).unwrap()
}

/// Holds with staggered ends, each released at its own end: every release
/// looks only at what is due. A release that rescanned every waiting hold
/// would look at N + (N − 1) + … + 1 destinations, quadratic in the holds,
/// under the daemon's write lock (the review's finding); the bound here is N.
#[test]
fn each_release_looks_only_at_the_holds_that_are_due() {
    const N: u32 = 2_000;
    let mut t = MraiTracker::<Ipv4Addr>::new();
    let mut rib = AdjRibOut::new(PeerId::new(PEER), PeerType::External);
    let base = Instant::now();
    let ms = Duration::from_millis;
    for i in 0..N {
        let at = base + ms(u64::from(i));
        assert!(
            gate(&mut t, &mut rib, nth(i), at, Fake::Announce),
            "first announcement goes"
        );
        assert!(
            !gate(&mut t, &mut rib, nth(i), at, Fake::Announce),
            "the change is held"
        );
    }
    assert_eq!(t.held(), u64::from(N));
    for i in 0..N {
        let end = base + ms(u64::from(i)) + MRAI;
        assert_eq!(t.next_release(), Some(end), "hold {i}");
        assert_eq!(t.take_ready(end), vec![nth(i)], "hold {i}");
    }
    assert!(!t.has_pending());
    assert_eq!(t.visited(), u64::from(N), "one look per hold");
}

/// A hold cancelled by a withdrawal takes its index entry with it: the loop
/// has nothing to wake for, and its end releases nothing.
#[test]
fn a_cancelled_hold_releases_nothing_and_leaves_no_entry() {
    let mut t = MraiTracker::<Ipv4Addr>::new();
    let mut rib = AdjRibOut::new(PeerId::new(PEER), PeerType::External);
    let n = nth(1);
    let t0 = Instant::now();
    assert!(gate(&mut t, &mut rib, n, t0, Fake::Announce));
    assert!(!gate(
        &mut t,
        &mut rib,
        n,
        t0 + Duration::from_secs(1),
        Fake::Announce
    ));
    assert!(gate(
        &mut t,
        &mut rib,
        n,
        t0 + Duration::from_secs(2),
        Fake::Withdraw
    ));
    assert!(!t.has_pending());
    assert_eq!((t.release_entries(), t.next_release()), (0, None));
    assert!(t.take_ready(t0 + MRAI).is_empty());
}

/// Cancelled and held again inside a new interval: the old entry's time
/// comes first and must not release the new hold early, nor lose it.
#[test]
fn a_hold_made_again_is_released_at_its_own_end() {
    let mut t = MraiTracker::<Ipv4Addr>::new();
    let mut rib = AdjRibOut::new(PeerId::new(PEER), PeerType::External);
    let n = nth(2);
    let t0 = Instant::now();
    let s = Duration::from_secs;
    assert!(gate(&mut t, &mut rib, n, t0, Fake::Announce));
    assert!(
        !gate(&mut t, &mut rib, n, t0 + s(1), Fake::Announce),
        "held to 30 s"
    );
    assert!(gate(&mut t, &mut rib, n, t0 + s(2), Fake::Withdraw));
    assert!(
        gate(&mut t, &mut rib, n, t0 + s(3), Fake::Announce),
        "after a withdrawal"
    );
    assert!(
        !gate(&mut t, &mut rib, n, t0 + s(4), Fake::Announce),
        "held to 33 s"
    );
    assert!(t.take_ready(t0 + MRAI).is_empty(), "not at the old end");
    assert!(t.is_pending(PEER, &n));
    assert_eq!(t.next_release(), Some(t0 + s(3) + MRAI));
    assert_eq!(t.take_ready(t0 + s(3) + MRAI), vec![n]);
    assert_eq!((t.release_entries(), t.next_release()), (0, None));
}

/// Withdraw, announce again and change, `cycles` times inside one interval:
/// each cycle cancels the hold and makes a new one, with a later end. Returns
/// the index entries and the holds after the cycles, after the cancelled
/// holds' ends have passed, and after the live hold's release.
fn cycle_one_destination(cycles: u64) -> [(usize, usize); 3] {
    let mut t = MraiTracker::<Ipv4Addr>::new();
    let mut rib = AdjRibOut::new(PeerId::new(PEER), PeerType::External);
    let n = nth(3);
    let t0 = Instant::now();
    let ms = Duration::from_millis;
    assert!(gate(&mut t, &mut rib, n, t0, Fake::Announce));
    let mut last = t0;
    for i in 1..=cycles {
        last = t0 + ms(i * 10);
        assert!(gate(&mut t, &mut rib, n, last, Fake::Withdraw));
        assert!(
            gate(&mut t, &mut rib, n, last, Fake::Announce),
            "after a withdrawal"
        );
        assert!(!gate(&mut t, &mut rib, n, last, Fake::Announce), "held");
    }
    let counts = |t: &MraiTracker<Ipv4Addr>| (t.release_entries(), t.pending_count());
    let after_cycles = counts(&t);
    assert!(
        t.take_ready(last + MRAI - ms(1)).is_empty(),
        "nothing due yet"
    );
    let after_old_ends = counts(&t);
    assert_eq!(
        t.take_ready(last + MRAI),
        vec![n],
        "the live hold, at its end"
    );
    [after_cycles, after_old_ends, counts(&t)]
}

/// The index keeps one entry for a destination cancelled and held again over
/// and over, the live hold's, not one per cycle (PR #576 review: 1,000
/// cycles left 1,000 entries, and moving each to the live hold's end at its
/// own time kept them all).
#[test]
fn a_destination_held_again_and_again_keeps_one_index_entry() {
    for cycles in [1, 10, 1_000] {
        assert_eq!(
            cycle_one_destination(cycles),
            [(1, 1), (1, 1), (0, 0)],
            "{cycles} cycles"
        );
    }
}

/// Negative control: with cancelled holds left in the index, the entries
/// grow with the cycles while one destination is held.
#[test]
fn control_a_leaking_index_is_caught() {
    let _on = crate::daemon::mutants::activate(crate::daemon::mutants::Mutant::MraiIndexLeaks);
    for cycles in [10_u64, 1_000] {
        let [after_cycles, ..] = cycle_one_destination(cycles);
        assert_eq!(
            after_cycles,
            (usize::try_from(cycles).unwrap(), 1),
            "{cycles} cycles"
        );
    }
}

/// One thing that happens to the tracker in [`the_index_never_outgrows_the_holds`].
#[derive(Debug, Clone, Copy)]
enum Event {
    /// A route to destination `n` is selected for peer `p`.
    Announce(u32, usize),
    /// Destination `n` is withdrawn toward peer `p`.
    Withdraw(u32, usize),
    /// The route peer `p` was to be sent for `n` does not fit an UPDATE.
    TooLarge(u32, usize),
    /// An UPDATE announcing `n` is handed to peer `p`'s session, if its
    /// Adj-RIB-Out has a route for it.
    Sent(u32, usize),
    /// The event loop releases what is due.
    Release,
    /// Peer `p` goes away.
    RemovePeer(usize),
}

fn event() -> impl proptest::strategy::Strategy<Value = Event> {
    use proptest::prelude::*;
    prop_oneof![
        4 => (0..4_u32, 0..2_usize).prop_map(|(n, p)| Event::Announce(n, p)),
        2 => (0..4_u32, 0..2_usize).prop_map(|(n, p)| Event::Withdraw(n, p)),
        1 => (0..4_u32, 0..2_usize).prop_map(|(n, p)| Event::TooLarge(n, p)),
        3 => (0..4_u32, 0..2_usize).prop_map(|(n, p)| Event::Sent(n, p)),
        2 => Just(Event::Release),
        1 => (0..2_usize).prop_map(Event::RemovePeer),
    ]
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

    /// After any sequence of announcements, withdrawals, releases and peers
    /// going away, at any spacing inside and across the interval, the index
    /// has exactly one entry per held destination: never more (the leak), and
    /// never fewer (a hold that would never be released). Once every
    /// interval has run out, a release empties both.
    #[test]
    fn the_index_never_outgrows_the_holds(
        steps in proptest::collection::vec((0..12_000_u64, event()), 1..200),
    ) {
        const PEERS: [IpAddr; 2] = [PEER, IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3))];
        let mut t = MraiTracker::<Ipv4Addr>::new();
        let mut ribs: Vec<_> = PEERS
            .iter()
            .map(|p| AdjRibOut::new(PeerId::new(*p), PeerType::External))
            .collect();
        let intervals = [MRAI, Duration::from_secs(5)];
        let mut now = Instant::now();
        for (gap, event) in steps {
            now += Duration::from_millis(gap);
            match event {
                Event::Announce(n, p) => {
                    let _ = t.gate(PEERS[p], intervals[p], nth(n), now, &mut ribs[p], |rib| propagate(rib, nth(n), Fake::Announce));
                }
                Event::Withdraw(n, p) => {
                    let _ = t.gate(PEERS[p], intervals[p], nth(n), now, &mut ribs[p], |rib| propagate(rib, nth(n), Fake::Withdraw));
                }
                Event::Release => {
                    let _ = t.take_ready(now);
                }
                Event::Sent(n, p) => {
                    if ribs[p].contains(&nth(n)) {
                        t.sent(PEERS[p], intervals[p], nth(n), now);
                    }
                }
                Event::TooLarge(n, p) => {
                    let _ = ribs[p].withdraw(&nth(n));
                    t.end_hold(PEERS[p], &nth(n), now);
                }
                Event::RemovePeer(p) => {
                    drop(t.remove_peer(PEERS[p]));
                    ribs[p] = AdjRibOut::new(PeerId::new(PEERS[p]), PeerType::External);
                }
            }
            proptest::prop_assert_eq!(t.release_entries(), t.pending_count(), "after {:?}", event);
            proptest::prop_assert_eq!(t.next_release().is_some(), t.pending_count() > 0);
        }
        let _ = t.take_ready(now + MRAI);
        proptest::prop_assert_eq!((t.release_entries(), t.pending_count()), (0, 0));
    }
}
