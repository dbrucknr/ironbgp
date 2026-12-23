// daemon/mrai_all_paths_tests.rs — issue #180: every send path to a peer with
// an `advertisement_interval` keeps RFC 4271 §9.2.1.1's distance.
//
// RFC 4271 §9.2.1.1: "Two UPDATE messages sent by a BGP speaker to a peer that
// advertise feasible routes and/or withdrawal of unfeasible routes to some
// common set of destinations MUST be separated by at least
// MinRouteAdvertisementIntervalTimer. [...] If new routes are selected
// multiple times while awaiting the expiration of
// MinRouteAdvertisementIntervalTimer, the last route selected SHALL be
// advertised at the end of MinRouteAdvertisementIntervalTimer." No RFC that
// updates RFC 4271 amends the clause (checked for #180). Withdrawals are
// exempt: the recorded deviation of ADR-091 and ADR-101 (RFC 1771's rule),
// which these tests check is kept.
//
// Topology (`last_feasible_tests::established`): eBGP sources A and C, and
// B, the observer, with a 30 s interval. Each case announces a route to B,
// changes it inside the interval by one path, and checks that B is sent the
// change only when the interval ends.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use ironbgp_session::message::{
    Capability, GracefulRestartFamily, MpReachNlri, PathAttribute, Prefix, UpdateMessage,
};
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{AfiSafi, AsPath, Asn, NextHop, Nlri, Origin, PeerType};

use super::DaemonState;
use super::last_feasible_tests::{
    AS_A, AS_B, AS_C, PEER_A, PEER_B, PEER_C, RESOLVABLE_V4, RESOLVABLE_V6, Receivers, drain,
    established, expire_mrai, n4, n6, sent_to,
};
use super::mutants::{Mutant, activate};

fn attributes(path: &[u32]) -> Vec<PathAttribute> {
    vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::from_sequence(
            path.iter().map(|&a| Asn::new(a)).collect(),
        )),
    ]
}

/// `n4()` and `n6()`, by `path`.
fn up(path: &[u32]) -> [UpdateMessage; 2] {
    let mut v4 = attributes(path);
    v4.push(PathAttribute::NextHop(RESOLVABLE_V4));
    let mut v6 = attributes(path);
    v6.push(PathAttribute::MpReachNlri(MpReachNlri {
        afi_safi: AfiSafi::IPV6_UNICAST,
        next_hop: NextHop::V6(RESOLVABLE_V6),
        prefixes: vec![Prefix::V6(n6())],
    }));
    [
        UpdateMessage {
            withdrawn: vec![],
            attributes: v4,
            announced: vec![n4()],
        },
        UpdateMessage {
            withdrawn: vec![],
            attributes: v6,
            announced: vec![],
        },
    ]
}

fn feed(state: &mut DaemonState, peer: Ipv4Addr, msgs: [UpdateMessage; 2]) {
    for msg in msgs {
        assert!(state.on_route_update(IpAddr::V4(peer), msg).is_none());
    }
}

/// Whether each announcement B was sent, of `n4()` then of `n6()`, came by C.
#[derive(Debug, PartialEq, Eq)]
struct Sent {
    v4: Vec<bool>,
    v6: Vec<bool>,
    withdrawn: bool,
}

impl Sent {
    fn none(&self) -> bool {
        self.v4.is_empty() && self.v6.is_empty()
    }

    /// One announcement in each family, by C or not.
    fn each(&self, by_c: bool) -> bool {
        self.v4 == [by_c] && self.v6 == [by_c]
    }
}

fn to_b(state: &mut DaemonState, rx: &mut Receivers) -> Sent {
    let msgs = sent_to(state, rx, PEER_B);
    let by_c = |attrs: &[PathAttribute]| {
        attrs
            .iter()
            .any(|a| matches!(a, PathAttribute::AsPath(p) if p.contains(Asn::new(AS_C))))
    };
    let v6_announces = |m: &UpdateMessage| {
        m.attributes.iter().any(|a| {
            matches!(a, PathAttribute::MpReachNlri(r) if r.prefixes.contains(&Prefix::V6(n6())))
        })
    };
    Sent {
        v4: msgs
            .iter()
            .filter(|m| m.announced.contains(&n4()))
            .map(|m| by_c(&m.attributes))
            .collect(),
        v6: msgs
            .iter()
            .filter(|m| v6_announces(m))
            .map(|m| by_c(&m.attributes))
            .collect(),
        withdrawn: msgs.iter().any(|m| m.withdrawn.contains(&n4())),
    }
}

/// Peers A, B and C up; B with a 30 s interval.
fn limited() -> (DaemonState, Receivers) {
    let (mut state, rx) = established();
    state.set_advertisement_interval(IpAddr::V4(PEER_B), 30);
    (state, rx)
}

/// Checks that `change` sends B nothing, and that C's route goes to B when
/// the interval ends.
fn held_until_the_end(
    state: &mut DaemonState,
    rx: &mut Receivers,
    change: impl FnOnce(&mut DaemonState),
) -> Result<(), String> {
    held_until_the_end_resending(state, rx, change, false)
}

/// [`held_until_the_end`], where `change` may send B again, once in each
/// family, the route it holds (`resends`).
fn held_until_the_end_resending(
    state: &mut DaemonState,
    rx: &mut Receivers,
    change: impl FnOnce(&mut DaemonState),
    resends: bool,
) -> Result<(), String> {
    change(state);
    let during = to_b(state, rx);
    if during.v4.contains(&true) || during.v6.contains(&true) {
        return Err(format!("sent inside the interval: {during:?}"));
    }
    if !(during.none() || resends && during.each(false)) {
        return Err(format!("sent the route B holds again: {during:?}"));
    }
    expire_mrai(state);
    let after = to_b(state, rx);
    if !after.each(true) {
        return Err(format!("at the end of the interval: {after:?}"));
    }
    Ok(())
}

/// Control: a replacement caused by an UPDATE is held for the interval, and
/// sent, as the last route selected, when it ends.
#[test]
fn control_a_replacement_by_an_update_is_held() {
    let (mut state, mut rx) = limited();
    feed(&mut state, PEER_A, up(&[AS_A]));
    assert!(to_b(&mut state, &mut rx).each(false));
    feed(&mut state, PEER_C, up(&[AS_C]));
    held_until_the_end(&mut state, &mut rx, |state| {
        feed(state, PEER_A, up(&[AS_A, 65100, 65101]));
    })
    .unwrap();
}

/// A replacement caused by a session loss waits for the interval.
fn after_a_session_loss() -> Result<(), String> {
    let (mut state, mut rx) = limited();
    feed(&mut state, PEER_A, up(&[AS_A]));
    feed(&mut state, PEER_C, up(&[AS_C, 65300]));
    if !to_b(&mut state, &mut rx).each(false) {
        return Err("A's route first".into());
    }
    held_until_the_end(&mut state, &mut rx, |state| {
        state.on_terminated(IpAddr::V4(PEER_A), TerminationReason::Unclean, true);
    })
}

#[test]
fn a_replacement_after_a_session_loss_waits_for_the_interval() {
    after_a_session_loss().unwrap();
}

/// The table dump starts the interval: a replacement right after it waits.
fn after_the_table_dump() -> Result<(), String> {
    let (mut state, mut rx) = limited();
    state.on_terminated(IpAddr::V4(PEER_B), TerminationReason::Unclean, true);
    feed(&mut state, PEER_A, up(&[AS_A]));
    feed(&mut state, PEER_C, up(&[AS_C, 65300]));
    drain(&mut state, &mut rx);
    state.set_advertisement_interval(IpAddr::V4(PEER_B), 30);
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    state.on_established(
        IpAddr::V4(PEER_B),
        PEER_B,
        PeerType::External,
        AS_B,
        90,
        &caps,
        None,
    );
    let dump = to_b(&mut state, &mut rx);
    if !dump.each(false) {
        return Err(format!("the dump: {dump:?}"));
    }
    held_until_the_end(&mut state, &mut rx, |state| {
        feed(state, PEER_A, up(&[AS_A, 65100, 65101]));
    })
}

#[test]
fn a_replacement_right_after_the_table_dump_waits_for_the_interval() {
    after_the_table_dump().unwrap();
}

/// Graceful Restart: A's routes are kept stale (RFC 4724 §4.2); A comes back
/// and sends End-of-RIB without them, so they are removed, and C's route
/// replaces them. That replacement waits for the interval of A's.
fn after_stale_routes_are_removed() -> Result<(), String> {
    let (mut state, mut rx) = limited();
    let gr = Capability::GracefulRestart {
        restart_flags: 0,
        restart_time: 120,
        families: [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST]
            .into_iter()
            .map(|afi_safi| GracefulRestartFamily {
                afi_safi,
                forwarding_preserved: true,
            })
            .collect(),
    };
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        gr,
    ];
    let establish_a = |state: &mut DaemonState| {
        state.on_established(
            IpAddr::V4(PEER_A),
            PEER_A,
            PeerType::External,
            AS_A,
            90,
            &caps,
            None,
        );
    };
    // A has no Graceful Restart yet: nothing is kept.
    state.on_terminated(IpAddr::V4(PEER_A), TerminationReason::Unclean, true);
    establish_a(&mut state);
    drain(&mut state, &mut rx);
    feed(&mut state, PEER_A, up(&[AS_A]));
    feed(&mut state, PEER_C, up(&[AS_C, 65300]));
    if !to_b(&mut state, &mut rx).each(false) {
        return Err("A's route first".into());
    }
    state.on_terminated(IpAddr::V4(PEER_A), TerminationReason::Unclean, true);
    let kept = to_b(&mut state, &mut rx);
    if !kept.none() || kept.withdrawn {
        return Err(format!("A's stale route was not kept: {kept:?}"));
    }
    establish_a(&mut state);
    held_until_the_end(&mut state, &mut rx, |state| {
        // End-of-RIB in each family, and nothing else.
        let eor_v6 = UpdateMessage {
            withdrawn: vec![],
            attributes: vec![PathAttribute::MpUnreachNlri(
                ironbgp_session::message::MpUnreachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    prefixes: vec![],
                },
            )],
            announced: vec![],
        };
        let eor_v4 = UpdateMessage {
            withdrawn: vec![],
            attributes: vec![],
            announced: vec![],
        };
        feed(state, PEER_A, [eor_v4, eor_v6]);
    })
}

#[test]
fn a_replacement_after_stale_routes_are_removed_waits_for_the_interval() {
    after_stale_routes_are_removed().unwrap();
}

/// A change MRAI holds, and then a walk that visits the prefix: the walk
/// sends nothing new, and the change goes when the interval ends. `walk`
/// asks for the walk.
fn a_held_change_survives(
    walk: impl FnOnce(&mut DaemonState),
    resends: bool,
) -> Result<(), String> {
    let (mut state, mut rx) = limited();
    feed(&mut state, PEER_A, up(&[AS_A]));
    if !to_b(&mut state, &mut rx).each(false) {
        return Err("A's route first".into());
    }
    // As long as A's, C's route loses the tie; A's longer path then makes it
    // the best: a change MRAI holds.
    feed(&mut state, PEER_C, up(&[AS_C]));
    feed(&mut state, PEER_A, up(&[AS_A, 65100, 65101]));
    let held = to_b(&mut state, &mut rx);
    if !held.none() {
        return Err(format!("the change was not held, the premise: {held:?}"));
    }
    held_until_the_end_resending(&mut state, &mut rx, walk, resends)
}

/// RFC 2918 §4 asks for the Adj-RIB-Out again, not for a change early: a
/// ROUTE-REFRESH re-sends the route the peer holds ("the Adj-RIB-Out" being
/// what the peer was sent), and the held change waits.
#[test]
fn a_route_refresh_does_not_send_a_held_change() {
    a_held_change_survives(refresh, true).unwrap();
}

fn refresh(state: &mut DaemonState) {
    state.on_route_refresh(IpAddr::V4(PEER_B), AfiSafi::IPV4_UNICAST);
    state.on_route_refresh(IpAddr::V4(PEER_B), AfiSafi::IPV6_UNICAST);
}

/// An export re-evaluation (new VRPs, an export policy change) does not send
/// a held change either.
#[test]
fn an_export_reevaluation_does_not_send_a_held_change() {
    a_held_change_survives(DaemonState::reevaluate_all_exports, false).unwrap();
}

/// A withdrawal is never held, whatever path makes it (the recorded
/// deviation): the source's session ends with no other route.
#[test]
fn a_withdrawal_after_a_session_loss_is_not_held() {
    let (mut state, mut rx) = limited();
    feed(&mut state, PEER_A, up(&[AS_A]));
    assert!(to_b(&mut state, &mut rx).each(false));
    state.on_terminated(IpAddr::V4(PEER_A), TerminationReason::Unclean, true);
    assert!(to_b(&mut state, &mut rx).withdrawn);
}

/// One case: `Err` says what it saw.
type Case = fn() -> Result<(), String>;

/// Negative control: with only the route-change paths gated, as before #180
/// (`MraiTracker::decide` passing everything through, and stamps taken at the
/// decision), every case fails where it checks the interval; the control
/// case, on the gated path, still passes.
#[test]
fn each_case_fails_with_only_changes_gated() {
    let _on = activate(Mutant::MraiOnChangesOnly);
    let cases: [(&str, Case); 5] = [
        ("session loss", after_a_session_loss),
        ("table dump", after_the_table_dump),
        ("stale routes removed", after_stale_routes_are_removed),
        ("refresh", || a_held_change_survives(refresh, true)),
        ("re-evaluation", || {
            a_held_change_survives(DaemonState::reevaluate_all_exports, false)
        }),
    ];
    for (name, case) in cases {
        let got = case();
        assert!(
            got.as_ref()
                .is_err_and(|e| e.contains("inside the interval")),
            "{name}: {got:?}"
        );
    }
}

// ── The interval starts at the send (Codex review of #180) ───────────────────
//
// §9.2.1.1 separates "two UPDATE messages sent". A decision can wait in the
// session's queue long after it is made, when the queue is full; its interval
// starts when its UPDATE is handed to the session, not at the decision. These
// scenarios stall B's queue: more UPDATEs than it takes are decided, part is
// read, the clock moves on by `stall` (B's stamps are moved back by it), and
// the rest is sent. Every prefix then changes. Oracle: a change to a prefix
// whose last announcement went less than 30 s ago is held; one whose
// announcement went `stall` ago may go if `stall` is past 30 s.

/// Prefixes per family: distinct attributes each, so one UPDATE each, more
/// than B's queue takes (64) in the two families together.
const STALLED: u16 = 60;

fn stalled_v4(i: u16) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::new(203, 0, 113, u8::try_from(i).unwrap()), 32).unwrap()
}

fn stalled_v6(i: u16) -> Nlri<Ipv6Addr> {
    Nlri::new(Ipv6Addr::new(0x2001, 0xdb8, 0x100 + i, 0, 0, 0, 0, 0), 48).unwrap()
}

/// A's route for every stalled prefix in both families, `version` long.
fn stalled_table(state: &mut DaemonState, version: u32) {
    for i in 0..STALLED {
        let mut path = vec![AS_A];
        path.extend((0..=version).map(|_| 64512 + u32::from(i)));
        let mut v4 = attributes(&path);
        v4.push(PathAttribute::NextHop(RESOLVABLE_V4));
        let mut v6 = attributes(&path);
        v6.push(PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            next_hop: NextHop::V6(RESOLVABLE_V6),
            prefixes: vec![Prefix::V6(stalled_v6(i))],
        }));
        feed(
            state,
            PEER_A,
            [
                UpdateMessage {
                    withdrawn: vec![],
                    attributes: v4,
                    announced: vec![stalled_v4(i)],
                },
                UpdateMessage {
                    withdrawn: vec![],
                    attributes: v6,
                    announced: vec![],
                },
            ],
        );
    }
}

/// The stalled prefixes `msgs` announce, by name.
fn announced(msgs: &[UpdateMessage]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for m in msgs {
        out.extend(m.announced.iter().map(ToString::to_string));
        for a in &m.attributes {
            if let PathAttribute::MpReachNlri(r) = a {
                out.extend(r.prefixes.iter().map(|p| match p {
                    Prefix::V6(n) => n.to_string(),
                    Prefix::V4(n) => n.to_string(),
                }));
            }
        }
    }
    let ours: BTreeSet<String> = (0..STALLED)
        .flat_map(|i| [stalled_v4(i).to_string(), stalled_v6(i).to_string()])
        .collect();
    out.retain(|p| ours.contains(p));
    out
}

fn read_b(rx: &mut Receivers) -> Vec<UpdateMessage> {
    let rx = rx.get_mut(&IpAddr::V4(PEER_B)).unwrap();
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn backdate_b(state: &mut DaemonState, by: Duration) {
    let past = crate::daemon::MraiInstant::now()
        .checked_sub(by)
        .expect("monotonic clock far enough from its epoch");
    state.mrai.backdate_peer(IpAddr::V4(PEER_B), past);
    state.mrai_v6.backdate_peer(IpAddr::V4(PEER_B), past);
}

/// How the first versions are decided toward B: by the table dump's walk,
/// or by a change from A (the incremental path).
#[derive(Debug, Clone, Copy)]
enum Decided {
    ByTheDump,
    ByAChange,
}

/// The stall, then a change of every prefix (module comment above). `Err`
/// names a change sent inside its interval.
fn stalled(decided: Decided, stall: Duration) -> Result<(), String> {
    let (mut state, mut rx) = limited();
    match decided {
        Decided::ByTheDump => {
            state.on_terminated(IpAddr::V4(PEER_B), TerminationReason::Unclean, true);
            stalled_table(&mut state, 0);
            drain(&mut state, &mut rx);
            let caps = [
                Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
                Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            ];
            state.on_established(
                IpAddr::V4(PEER_B),
                PEER_B,
                PeerType::External,
                AS_B,
                90,
                &caps,
                None,
            );
        }
        Decided::ByAChange => {
            // B holds version 0 of everything, sent long ago.
            stalled_table(&mut state, 0);
            drain(&mut state, &mut rx);
            backdate_b(&mut state, Duration::from_secs(31));
            stalled_table(&mut state, 1);
        }
    }
    // Decided; as much sent as B's queue takes.
    state.flush_pending();
    let early = announced(&read_b(&mut rx));
    backdate_b(&mut state, stall);
    let mut late = BTreeSet::new();
    for _ in 0..4 {
        // What the event loop does once B's queue has room again.
        for request in state.room.take() {
            state.on_room(request.peer, request.generation);
        }
        late.extend(announced(&read_b(&mut rx)));
    }
    if late.is_empty() || early.len() + late.len() != 2 * usize::from(STALLED) {
        return Err(format!(
            "premise: {} early, {} late",
            early.len(),
            late.len()
        ));
    }
    stalled_table(&mut state, 2);
    let changed = announced(&sent_to(&mut state, &mut rx, PEER_B));
    let inside: Vec<_> = changed.intersection(&late).collect();
    let early_held = early.difference(&changed).count();
    if !inside.is_empty() {
        return Err(format!(
            "{decided:?}, stalled {stall:?}: {} changes sent inside the interval \
             of an announcement sent just before, e.g. {}",
            inside.len(),
            inside[0]
        ));
    }
    // Sent `stall` ago: free to go past 30 s, held inside it.
    let early_go = stall > Duration::from_secs(30);
    if early_go != (early_held == 0) {
        return Err(format!(
            "{decided:?}, stalled {stall:?}: {early_held} of {} sent before the stall held",
            early.len()
        ));
    }
    Ok(())
}

#[test]
fn a_dump_stalled_past_the_interval_starts_it_at_the_send() {
    stalled(Decided::ByTheDump, Duration::from_secs(31)).unwrap();
}

#[test]
fn changes_stalled_past_the_interval_start_it_at_the_send() {
    stalled(Decided::ByAChange, Duration::from_secs(31)).unwrap();
}

/// Control: a stall of 1 s, inside the interval, holds every change however
/// the stamp is taken.
#[test]
fn control_a_short_stall_holds_every_change() {
    for decided in [Decided::ByTheDump, Decided::ByAChange] {
        stalled(decided, Duration::from_secs(1)).unwrap();
        let _on = activate(Mutant::MraiStampsAtDecision);
        stalled(decided, Duration::from_secs(1)).unwrap();
    }
}

/// Negative control: the stamp taken at the decision, as before. The prefixes
/// decided before the stall and sent after it are taken to have gone at the
/// decision, and their changes are sent at once.
#[test]
fn control_a_stamp_at_the_decision_is_caught() {
    let _on = activate(Mutant::MraiStampsAtDecision);
    for decided in [Decided::ByTheDump, Decided::ByAChange] {
        let got = stalled(decided, Duration::from_secs(31));
        assert!(
            got.as_ref()
                .is_err_and(|e| e.contains("inside the interval")),
            "{decided:?}: {got:?}"
        );
    }
}

// ── A ROUTE-REFRESH does not postpone a held change ──────────────────────────
//
// §9.2.1.1: "the last route selected SHALL be advertised at the end of
// MinRouteAdvertisementIntervalTimer." The interval that holds a change is the
// one running when it was held. A ROUTE-REFRESH re-sends the route B holds
// (RFC 2918 §4), as often as B asks: were each re-send to start the interval
// again, a B that asks more often than its interval would never get the change.

/// A's route goes to B at 0 s; at 5 s it changes, and is held. B asks for a
/// ROUTE-REFRESH every 10 s, at 10, 20 s and so on. Expected: the old route
/// again at 10 and 20 s, the change at 30 s and not before, then the change
/// again at each refresh. The change's own UPDATE starts the next interval:
/// one made at 35 s goes at 60 s.
async fn refreshes_during_a_hold() -> Result<(), String> {
    let (mut state, mut rx) = limited();
    let start = tokio::time::Instant::now();
    feed(&mut state, PEER_A, up(&[AS_A]));
    feed(&mut state, PEER_C, up(&[AS_C, 65300]));
    if !to_b(&mut state, &mut rx).each(false) {
        return Err("A's route first".into());
    }
    for second in 1..=60_u64 {
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(start.elapsed(), Duration::from_secs(second));
        match second {
            // C's route becomes the best: the change.
            5 => feed(&mut state, PEER_A, up(&[AS_A, 65100, 65101])),
            // And A's again.
            35 => feed(&mut state, PEER_A, up(&[AS_A])),
            _ => {}
        }
        // The event loop's release of what is due.
        state.flush_mrai_pending();
        let released = to_b(&mut state, &mut rx);
        let expected = match second {
            30 => released.each(true),
            60 => released.each(false),
            _ => released.none(),
        };
        if !expected {
            return Err(format!("released at {second} s: {released:?}"));
        }
        if second % 10 == 0 {
            refresh(&mut state);
            let resent = to_b(&mut state, &mut rx);
            // What B holds: C's route from 30 s to 60 s.
            if !resent.each((30..60).contains(&second)) {
                return Err(format!("refresh at {second} s: {resent:?}"));
            }
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn refreshes_do_not_postpone_a_held_change() {
    refreshes_during_a_hold().await.unwrap();
}

/// Negative control: a repeat that starts the interval again postpones the
/// change past its end.
#[tokio::test(start_paused = true)]
async fn control_a_repeat_that_restarts_the_interval_is_caught() {
    let _on = activate(Mutant::MraiResendRestartsInterval);
    let why = refreshes_during_a_hold().await.expect_err("caught");
    assert!(why.starts_with("released at 30 s: Sent { v4: []"), "{why}");
}
