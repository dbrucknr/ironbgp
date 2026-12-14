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
    const NO_CHANGE: Self = Fake::NoChange;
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

fn gate(
    t: &mut MraiTracker<Ipv4Addr>,
    rib: &mut AdjRibOut<Ipv4Addr>,
    n: Nlri<Ipv4Addr>,
    at: Instant,
    d: Fake,
) -> bool {
    !matches!(
        t.gate(PEER, MRAI, n, at, rib, |_| (d, None)),
        Fake::NoChange
    )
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

/// A hold cancelled by a withdrawal leaves its index entry until its time,
/// which then releases nothing and frees it; nothing is left behind.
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
    assert_eq!(
        t.next_release(),
        Some(t0 + MRAI),
        "the stale entry wakes once"
    );
    assert!(t.take_ready(t0 + MRAI).is_empty());
    assert_eq!((t.release_entries(), t.next_release()), (0, None));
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
