// daemon/deferred_selection_tests.rs — the restarting speaker defers route
// selection, not only advertisement (RFC 4724 §4.1, #546, ADR-089).
//
// The expected outcomes come from RFC 4724 §4.1, independently of the code:
//
// - "Once the session between the Restarting Speaker and the Receiving
//   Speaker is re-established, the Restarting Speaker will receive and process
//   BGP messages from its peers. However, it MUST defer route selection for an
//   address family until it either (a) receives the End-of-RIB marker from all
//   its peers (excluding the ones with the "Restart State" bit set in the
//   received capability and excluding the ones that do not advertise the
//   graceful restart capability) or (b) the Selection_Deferral_Timer referred
//   to below has expired. It is noted that prior to route selection, the
//   speaker has no routes to advertise to its peers and no routes to update
//   the forwarding state."
// - "After the BGP speaker performs route selection, the forwarding state of
//   the speaker MUST be updated [...]. The Adj-RIB-Out can then be advertised
//   to its peers. Once the initial update is complete for an address family
//   [...], the End-of-RIB marker MUST be sent."
//
// So, while a family is deferred, a received route is in the peer's
// Adj-RIB-In and nowhere else: not selected into the Loc-RIB, not given to
// the FIB, not sent to any peer. At release the family is selected from the
// Adj-RIBs-In as they are then, the FIB is programmed and the peers are sent
// the table and End-of-RIB. RFC 8538 changes the Receiving Speaker's rules
// (§4.1 of RFC 8538), not this.
//
// The checks read the Loc-RIB only through `best`, the FIB through a
// recording port, and the peers through what they are sent.
//
// Negative controls (`super::mutants`): `SelectionNotDeferred` (selection
// runs as routes arrive, the code before #546) and `ForwardingNotHeld` (the
// FIB is programmed while deferred) each fail the release check;
// `SelectionInOneHold` fails the bounded-hold check.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Instant;

use ironbgp_rib::{BestPathChange, PeerId};
use ironbgp_session::message::{
    Capability, GracefulRestartFamily, MpReachNlri, MpUnreachNlri, PathAttribute, Prefix,
    UpdateMessage,
};
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{AfiSafi, AsPath, Asn, NextHop, Nlri, Origin, PeerType};
use proptest::prelude::*;
use tokio::sync::mpsc;

use super::DaemonState;
use super::deferral::{PENDING_SLACK, Phase, SELECTION_STEP_PREFIXES, SelectionDeferral};
use super::mutants::{Mutant, activate};
use super::tests::{RecordingFib, make_state, with_recording_fib};

const LOCAL_AS: u32 = 64496;
/// Graceful Restart peers: their End-of-RIBs release the gate.
const PEER_A: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
const AS_A: u32 = 64497;
const PEER_C: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 4);
const AS_C: u32 = 64499;
/// Not Graceful Restart capable: outside the wait-set, and the observer of
/// what is advertised.
const PEER_B: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 3);
const AS_B: u32 = 64498;
const NEXT_HOP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const NEXT_HOP_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);

type Receivers = HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>;

fn ip(peer: Ipv4Addr) -> IpAddr {
    IpAddr::V4(peer)
}

fn p4(s: &str) -> Nlri<Ipv4Addr> {
    s.parse().unwrap()
}

fn p6(s: &str) -> Nlri<Ipv6Addr> {
    s.parse().unwrap()
}

fn gr_caps() -> Vec<Capability> {
    vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        Capability::GracefulRestart {
            restart_flags: 0,
            restart_time: 120,
            families: [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST]
                .into_iter()
                .map(|afi_safi| GracefulRestartFamily {
                    afi_safi,
                    forwarding_preserved: true,
                })
                .collect(),
        },
    ]
}

fn plain_caps() -> Vec<Capability> {
    vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ]
}

fn establish(state: &mut DaemonState, peer: Ipv4Addr, asn: u32, caps: &[Capability]) {
    state.on_established(ip(peer), peer, PeerType::External, asn, 90, caps, None);
}

/// A and C (Graceful Restart) and B (not) configured and established, a
/// recording FIB, and IPv4 and IPv6 selection deferred, as after a restart
/// with `selection_deferral_time = 120`.
fn restarted() -> (DaemonState, Receivers, Arc<RecordingFib>) {
    let (mut state, rx) = make_state(
        LOCAL_AS,
        &[(ip(PEER_A), AS_A), (ip(PEER_B), AS_B), (ip(PEER_C), AS_C)],
    );
    Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::ff".parse().unwrap());
    let fib = with_recording_fib(&mut state);
    state.selection_deferral = SelectionDeferral::new(Instant::now(), 120);
    establish(&mut state, PEER_A, AS_A, &gr_caps());
    establish(&mut state, PEER_C, AS_C, &gr_caps());
    establish(&mut state, PEER_B, AS_B, &plain_caps());
    (state, rx, fib)
}

/// An IPv4 announcement from the peer with AS `asn`, with an AS_PATH of
/// `len` hops (`asn` repeated): the shorter path wins (RFC 4271
/// §9.1.2.2 (a)).
fn announce(asn: u32, prefix: &str, len: usize) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(asn); len])),
            PathAttribute::NextHop(NEXT_HOP),
        ],
        announced: vec![p4(prefix)],
    }
}

fn withdraw(prefix: &str) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![p4(prefix)],
        attributes: vec![],
        announced: vec![],
    }
}

fn announce_v6(asn: u32, prefix: &str) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(asn)])),
            PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6(NEXT_HOP_V6),
                prefixes: vec![Prefix::V6(p6(prefix))],
            }),
        ],
        announced: vec![],
    }
}

/// RFC 4724 §2: the IPv4 End-of-RIB marker.
fn eor_v4() -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![],
        announced: vec![],
    }
}

/// RFC 4724 §2: the IPv6 unicast End-of-RIB marker.
fn eor_v6() -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            prefixes: vec![],
        })],
        announced: vec![],
    }
}

fn is_eor_v4(m: &UpdateMessage) -> bool {
    m.withdrawn.is_empty() && m.attributes.is_empty() && m.announced.is_empty()
}

fn sent(state: &mut DaemonState, rx: &mut Receivers, peer: Ipv4Addr) -> Vec<UpdateMessage> {
    state.flush_pending();
    let rx = rx.get_mut(&ip(peer)).unwrap();
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

/// The IPv4 forwarding table the recorded FIB calls leave: prefix → the
/// first AS of the installed route's path.
fn fib_table(fib: &RecordingFib) -> BTreeMap<Nlri<Ipv4Addr>, Option<u32>> {
    let mut table = BTreeMap::new();
    for change in fib.v4_changes() {
        match change {
            BestPathChange::Announced(n, route) => {
                table.insert(n, route.as_path.neighboring_as().map(Asn::as_u32));
            }
            BestPathChange::Withdrawn(n) => {
                table.remove(&n);
            }
            BestPathChange::Unchanged => {}
        }
    }
    table
}

/// What `peer` holds of ours, from the UPDATEs it was sent: prefix → the
/// length of the AS_PATH it was sent with. And whether an End-of-RIB came.
fn advertised(msgs: &[UpdateMessage], table: &mut BTreeMap<Nlri<Ipv4Addr>, usize>) -> bool {
    let mut eor = false;
    for m in msgs {
        if is_eor_v4(m) {
            eor = true;
        }
        for n in &m.withdrawn {
            table.remove(n);
        }
        let len = m.attributes.iter().find_map(|a| match a {
            PathAttribute::AsPath(p) => Some(p.path_length()),
            _ => None,
        });
        for n in &m.announced {
            table.insert(*n, len.unwrap_or(0));
        }
    }
    eor
}

/// The peer `state` selected for `prefix`, if any.
fn selected(state: &DaemonState, prefix: &str) -> Option<IpAddr> {
    state.rib.loc_rib.best_peer(&p4(prefix)).map(PeerId::ip)
}

/// Runs the selection a release owes to the end, as the event loop does.
fn finish(state: &mut DaemonState) -> usize {
    let mut holds = 0;
    while state.selection_owed() {
        state.step_selection();
        holds += 1;
    }
    holds
}

// ── Release at End-of-RIB and at the timer ──────────────────────────────────

/// The issue's case. A route that arrives before End-of-RIB leaves the
/// Loc-RIB, the FIB and the peers as they were; at release all three take it.
fn check_route_waits_for_release(release: impl Fn(&mut DaemonState)) -> Result<(), String> {
    let (mut state, mut rx, fib) = restarted();
    let _ = sent(&mut state, &mut rx, PEER_B);

    state.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.0/24", 1));
    state.on_route_update(ip(PEER_C), eor_v4());

    if state.adj_ribs_in[&ip(PEER_A)]
        .get(&p4("198.51.100.0/24"))
        .is_none()
    {
        return Err("the route is not in A's Adj-RIB-In".into());
    }
    if let Some(peer) = selected(&state, "198.51.100.0/24") {
        return Err(format!("selected {peer} before release"));
    }
    if !fib.v4_changes().is_empty() {
        return Err(format!(
            "FIB programmed before release: {:?}",
            fib.v4_changes()
        ));
    }
    let to_b = sent(&mut state, &mut rx, PEER_B);
    if !to_b.is_empty() {
        return Err(format!(
            "B was sent {} UPDATE(s) before release",
            to_b.len()
        ));
    }

    release(&mut state);
    finish(&mut state);

    if selected(&state, "198.51.100.0/24") != Some(ip(PEER_A)) {
        return Err("A's route is not selected after release".into());
    }
    let table = fib_table(&fib);
    if table.get(&p4("198.51.100.0/24")) != Some(&Some(AS_A)) {
        return Err(format!("FIB after release: {table:?}"));
    }
    // The route, then the IPv4 End-of-RIB (RFC 4724 §4.1: "Once the initial
    // update is complete [...] the End-of-RIB marker MUST be sent").
    let to_b = sent(&mut state, &mut rx, PEER_B);
    let route_at = to_b
        .iter()
        .position(|m| m.announced.contains(&p4("198.51.100.0/24")));
    let eor_at = to_b.iter().position(is_eor_v4);
    if !matches!((route_at, eor_at), (Some(r), Some(e)) if r < e) {
        return Err(format!("B after release: {to_b:?}"));
    }
    if state.selection_deferral.v4_phase() != Phase::Released {
        return Err("IPv4 not released".into());
    }
    Ok(())
}

fn release_by_end_of_rib(state: &mut DaemonState) {
    state.on_route_update(ip(PEER_A), eor_v4());
}

fn release_by_timer(state: &mut DaemonState) {
    // What the Selection_Deferral_Timer's arm in the event loop calls.
    state.force_release_selection_deferral();
}

#[test]
fn a_route_before_end_of_rib_waits_for_it_in_the_loc_rib_fib_and_export() {
    check_route_waits_for_release(release_by_end_of_rib).unwrap();
}

#[test]
fn a_route_before_end_of_rib_waits_for_the_timer_when_no_end_of_rib_comes() {
    check_route_waits_for_release(release_by_timer).unwrap();
}

#[test]
fn negative_control_selection_as_routes_arrive_fails_the_release_check() {
    let _on = activate(Mutant::SelectionNotDeferred);
    let err = check_route_waits_for_release(release_by_end_of_rib).unwrap_err();
    assert!(err.contains("before release"), "{err}");
}

#[test]
fn negative_control_forwarding_while_deferred_fails_the_release_check() {
    // Selection still deferred, the FIB gate off: only an origination's or a
    // selection's FIB change could leak, so drive a withdrawal of an
    // originated route, which programs the FIB at once.
    let _on = activate(Mutant::ForwardingNotHeld);
    let err = check_originated_route_waits_for_release().unwrap_err();
    assert!(err.contains("FIB"), "{err}");
}

/// End-of-RIB from one Graceful Restart peer is not enough while another has
/// sent none: the gate waits for "all its peers" (RFC 4724 §4.1 (a)).
#[test]
fn end_of_rib_from_one_of_two_restart_peers_selects_nothing() {
    let (mut state, mut rx, fib) = restarted();
    let _ = sent(&mut state, &mut rx, PEER_B);
    state.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.0/24", 1));
    state.on_route_update(ip(PEER_A), eor_v4());

    assert_eq!(state.selection_deferral.v4_phase(), Phase::Deferred);
    assert_eq!(selected(&state, "198.51.100.0/24"), None);
    assert!(fib.v4_changes().is_empty());
    assert!(sent(&mut state, &mut rx, PEER_B).is_empty());

    state.on_route_update(ip(PEER_C), eor_v4());
    finish(&mut state);
    assert_eq!(selected(&state, "198.51.100.0/24"), Some(ip(PEER_A)));
}

/// Two candidates are compared once, at release: the FIB is given the
/// winner only, never the route the first End-of-RIB'd peer would have
/// installed alone.
#[test]
fn competing_routes_are_selected_once_and_programmed_once() {
    let (mut state, _rx, fib) = restarted();
    state.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.0/24", 3));
    state.on_route_update(ip(PEER_A), eor_v4());
    state.on_route_update(ip(PEER_C), announce(AS_C, "198.51.100.0/24", 1));
    state.on_route_update(ip(PEER_C), eor_v4());
    finish(&mut state);

    assert_eq!(selected(&state, "198.51.100.0/24"), Some(ip(PEER_C)));
    let changes = fib.v4_changes();
    assert_eq!(
        changes.len(),
        1,
        "one FIB change for the prefix: {changes:?}"
    );
    assert!(matches!(&changes[0], BestPathChange::Announced(n, r)
        if *n == p4("198.51.100.0/24") && r.as_path.neighboring_as() == Some(Asn::new(AS_C))));
}

/// IPv6 is deferred and released on its own End-of-RIB, as IPv4 is.
#[test]
fn an_ipv6_route_waits_for_the_ipv6_end_of_rib() {
    let (mut state, _rx, fib) = restarted();
    state.on_route_update(ip(PEER_A), announce_v6(AS_A, "2001:db8:1::/48"));
    state.on_route_update(ip(PEER_A), eor_v4());
    state.on_route_update(ip(PEER_C), eor_v4());
    state.on_route_update(ip(PEER_C), eor_v6());
    finish(&mut state);

    assert_eq!(state.selection_deferral.v4_phase(), Phase::Released);
    assert_eq!(state.selection_deferral.v6_phase(), Phase::Deferred);
    assert!(state.rib.loc_rib_v6.best(&p6("2001:db8:1::/48")).is_none());
    assert!(fib.v6.lock().unwrap().is_empty());

    state.on_route_update(ip(PEER_A), eor_v6());
    finish(&mut state);
    assert_eq!(
        state.rib.loc_rib_v6.best_peer(&p6("2001:db8:1::/48")),
        Some(PeerId::from(ip(PEER_A)))
    );
    assert!(matches!(fib.v6.lock().unwrap().as_slice(),
        [BestPathChange::Announced(n, _)] if *n == p6("2001:db8:1::/48")));
}

// ── Locally originated routes ───────────────────────────────────────────────

/// A locally originated route enters the Loc-RIB at once (it is this
/// speaker's own route, and the management API reports it), but neither the
/// FIB nor any peer hears of it before release (RFC 4724 §4.1: "no routes to
/// advertise to its peers and no routes to update the forwarding state").
fn check_originated_route_waits_for_release() -> Result<(), String> {
    let (mut state, mut rx, fib) = restarted();
    let _ = sent(&mut state, &mut rx, PEER_B);
    let local = |prefix: &str| {
        ironbgp_rib::RouteBuilder::new(p4(prefix), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(NEXT_HOP))
            .peer_type(PeerType::Local)
            .build()
    };
    state.originate_route(local("203.0.113.0/24"));
    state.originate_route(local("203.0.113.128/25"));
    state.withdraw_originated_route(p4("203.0.113.128/25"));

    if state.rib.loc_rib.best(&p4("203.0.113.0/24")).is_none() {
        return Err("the originated route is not in the Loc-RIB".into());
    }
    if !fib.v4_changes().is_empty() {
        return Err(format!(
            "FIB programmed before release: {:?}",
            fib.v4_changes()
        ));
    }
    if !sent(&mut state, &mut rx, PEER_B).is_empty() {
        return Err("B was sent the originated route before release".into());
    }
    state.force_release_selection_deferral();
    finish(&mut state);
    let mut held = BTreeMap::new();
    let eor = advertised(&sent(&mut state, &mut rx, PEER_B), &mut held);
    if !eor || held.keys().copied().collect::<Vec<_>>() != vec![p4("203.0.113.0/24")] {
        return Err(format!("B after release: {held:?}"));
    }
    if fib
        .v4_changes()
        .iter()
        .any(|c| matches!(c, BestPathChange::Withdrawn(n) if *n == p4("203.0.113.128/25")))
    {
        return Err("FIB told to remove a route it was never given".into());
    }
    Ok(())
}

#[test]
fn an_originated_route_is_in_the_loc_rib_but_not_forwarded_or_sent_before_release() {
    check_originated_route_waits_for_release().unwrap();
}

// ── Failure paths ───────────────────────────────────────────────────────────

/// A withdrawal during deferral: the route is gone from the Adj-RIB-In, so
/// selection never sees it and the FIB is never given it.
#[test]
fn a_route_withdrawn_during_deferral_never_reaches_the_fib() {
    let (mut state, mut rx, fib) = restarted();
    let _ = sent(&mut state, &mut rx, PEER_B);
    state.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.0/24", 1));
    state.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.128/25", 1));
    state.on_route_update(ip(PEER_A), withdraw("198.51.100.0/24"));
    state.on_route_update(ip(PEER_A), eor_v4());
    state.on_route_update(ip(PEER_C), eor_v4());
    finish(&mut state);

    assert_eq!(selected(&state, "198.51.100.0/24"), None);
    assert_eq!(selected(&state, "198.51.100.128/25"), Some(ip(PEER_A)));
    let touched: Vec<Nlri<Ipv4Addr>> = fib
        .v4_changes()
        .iter()
        .filter_map(|c| match c {
            BestPathChange::Announced(n, _) | BestPathChange::Withdrawn(n) => Some(*n),
            BestPathChange::Unchanged => None,
        })
        .collect();
    assert_eq!(touched, vec![p4("198.51.100.128/25")]);
    let mut held = BTreeMap::new();
    assert!(advertised(&sent(&mut state, &mut rx, PEER_B), &mut held));
    assert_eq!(
        held.keys().copied().collect::<Vec<_>>(),
        vec![p4("198.51.100.128/25")]
    );
}

/// The peer goes away cleanly before its End-of-RIB: its routes leave its
/// Adj-RIB-In, it is no longer an established member of the wait-set, and as
/// a configured peer it holds the gate until the timer. Its routes are never
/// selected or programmed.
#[test]
fn a_peer_lost_before_end_of_rib_leaves_nothing_behind_at_the_timer() {
    let (mut state, mut rx, fib) = restarted();
    let _ = sent(&mut state, &mut rx, PEER_B);
    state.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.0/24", 1));
    state.on_route_update(ip(PEER_C), eor_v4());
    state.on_terminated(ip(PEER_A), TerminationReason::OperatorStop, false);

    assert_eq!(state.selection_deferral.v4_phase(), Phase::Deferred);
    state.force_release_selection_deferral();
    finish(&mut state);

    assert_eq!(selected(&state, "198.51.100.0/24"), None);
    assert!(fib.v4_changes().is_empty(), "{:?}", fib.v4_changes());
    let mut held = BTreeMap::new();
    assert!(advertised(&sent(&mut state, &mut rx, PEER_B), &mut held));
    assert!(held.is_empty(), "{held:?}");
}

/// The peer's session fails during deferral and it restarts itself (RFC 4724
/// §4.2 on our side: its routes are retained, stale). It re-sends one of its
/// two routes and its End-of-RIB: the End-of-RIB removes the stale one, which
/// was never selected, never forwarded and never advertised.
#[test]
fn a_peer_that_restarts_during_deferral_has_only_its_refreshed_routes_selected() {
    let (mut state, mut rx, fib) = restarted();
    let _ = sent(&mut state, &mut rx, PEER_B);
    state.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.0/24", 1));
    state.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.128/25", 1));
    state.on_terminated(ip(PEER_A), TerminationReason::Unclean, false);
    assert!(
        state.adj_ribs_in[&ip(PEER_A)]
            .get(&p4("198.51.100.0/24"))
            .is_some(),
        "precondition: A's routes are retained"
    );
    establish(&mut state, PEER_A, AS_A, &gr_caps());
    state.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.128/25", 1));
    state.on_route_update(ip(PEER_C), eor_v4());
    assert_eq!(state.selection_deferral.v4_phase(), Phase::Deferred);
    state.on_route_update(ip(PEER_A), eor_v4());
    finish(&mut state);

    assert_eq!(selected(&state, "198.51.100.0/24"), None);
    assert_eq!(selected(&state, "198.51.100.128/25"), Some(ip(PEER_A)));
    assert_eq!(
        fib_table(&fib).into_keys().collect::<Vec<_>>(),
        vec![p4("198.51.100.128/25")]
    );
    assert!(
        !fib.v4_changes().iter().any(|c| matches!(c,
            BestPathChange::Announced(n, _) | BestPathChange::Withdrawn(n)
            if *n == p4("198.51.100.0/24"))),
        "the stale route reached the FIB: {:?}",
        fib.v4_changes()
    );
    let mut held = BTreeMap::new();
    assert!(advertised(&sent(&mut state, &mut rx, PEER_B), &mut held));
    assert_eq!(
        held.keys().copied().collect::<Vec<_>>(),
        vec![p4("198.51.100.128/25")]
    );
}

/// This daemon restarts a second time before it has selected anything: the
/// second process finds the forwarding state the first one found, because
/// the first changed none of it. (The FIB port outlives both, as the kernel
/// does.)
#[test]
fn a_second_restart_before_release_finds_the_forwarding_state_untouched() {
    let (mut first, _rx, fib) = restarted();
    first.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.0/24", 1));
    first.on_route_update(ip(PEER_C), eor_v4());
    first.on_route_update(ip(PEER_A), withdraw("198.51.100.0/24"));
    first.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.128/25", 1));
    drop(first);
    assert!(fib.v4_changes().is_empty(), "{:?}", fib.v4_changes());

    let (mut second, _rx2) = make_state(LOCAL_AS, &[(ip(PEER_A), AS_A)]);
    second.fib_manager = Some(Arc::clone(&fib) as _);
    second.selection_deferral = SelectionDeferral::new(Instant::now(), 120);
    establish(&mut second, PEER_A, AS_A, &gr_caps());
    second.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.0/24", 2));
    assert!(fib.v4_changes().is_empty(), "{:?}", fib.v4_changes());
    second.on_route_update(ip(PEER_A), eor_v4());
    finish(&mut second);
    assert_eq!(
        fib_table(&fib).into_iter().collect::<Vec<_>>(),
        vec![(p4("198.51.100.0/24"), Some(AS_A))]
    );
}

/// An import-policy change during deferral (soft reconfiguration, RFC 4271
/// §9.1.1 re-run) must not select the peer's routes early: they stay
/// pending, and are judged by the policy in force at release.
#[test]
fn soft_reconfiguration_during_deferral_selects_nothing() {
    let (mut state, _rx, fib) = restarted();
    state.on_route_update(ip(PEER_A), announce(AS_A, "198.51.100.0/24", 1));
    state.set_import_default(ip(PEER_A), ironbgp_policy::DefaultAction::Accept);
    assert_eq!(selected(&state, "198.51.100.0/24"), None);
    assert!(fib.v4_changes().is_empty());

    state.set_import_default(ip(PEER_A), ironbgp_policy::DefaultAction::Reject);
    state.on_route_update(ip(PEER_A), eor_v4());
    state.on_route_update(ip(PEER_C), eor_v4());
    finish(&mut state);
    assert_eq!(selected(&state, "198.51.100.0/24"), None);
    assert!(fib.v4_changes().is_empty());
}

// ── The release pass is bounded ─────────────────────────────────────────────

fn many(n: u32) -> Vec<Nlri<Ipv4Addr>> {
    (0..n)
        .map(|i| {
            let [_, b, c, _] = (0x0A00_0000_u32 + (i << 8)).to_be_bytes();
            Nlri::new(Ipv4Addr::new(10, b, c, 0), 24).unwrap()
        })
        .collect()
}

/// A full table's selection is spread over holds of at most
/// `SELECTION_STEP_PREFIXES` prefixes: the state lock is let go between them.
/// Advertisement waits for the last; nothing is selected twice.
fn check_bounded_release() -> Result<(), String> {
    let (mut state, mut rx, fib) = restarted();
    let _ = sent(&mut state, &mut rx, PEER_B);
    let n = u32::try_from(3 * SELECTION_STEP_PREFIXES).unwrap() + 5;
    let prefixes = many(n);
    for chunk in prefixes.chunks(500) {
        let msg = UpdateMessage {
            withdrawn: vec![],
            attributes: announce(AS_A, "10.0.0.0/24", 1).attributes,
            announced: chunk.to_vec(),
        };
        state.on_route_update(ip(PEER_A), msg);
    }
    if state.selection_deferral.pending_len().0 != n as usize {
        return Err(format!(
            "{:?} pending",
            state.selection_deferral.pending_len()
        ));
    }
    state.on_route_update(ip(PEER_A), eor_v4());
    state.on_route_update(ip(PEER_C), eor_v4());
    let mut holds = 1;
    let mut programmed = fib.v4_changes().len();
    if programmed > SELECTION_STEP_PREFIXES {
        return Err(format!("the first hold programmed {programmed}"));
    }
    while state.selection_owed() {
        if !sent(&mut state, &mut rx, PEER_B).is_empty() {
            return Err("B was sent UPDATEs before the selection ended".into());
        }
        state.step_selection();
        holds += 1;
        let now = fib.v4_changes().len();
        if now - programmed > SELECTION_STEP_PREFIXES {
            return Err(format!("a hold programmed {}", now - programmed));
        }
        programmed = now;
    }
    if holds < 4 {
        return Err(format!("{holds} holds"));
    }
    if programmed != n as usize || state.rib.loc_rib.best_len() != n as usize {
        return Err(format!(
            "{programmed} programmed, {} selected, of {n}",
            state.rib.loc_rib.best_len()
        ));
    }
    Ok(())
}

#[test]
fn a_full_table_release_is_selected_in_bounded_holds() {
    check_bounded_release().unwrap();
}

#[test]
fn negative_control_the_bounded_release_check_fails_when_it_all_runs_in_one_hold() {
    let _on = activate(Mutant::SelectionInOneHold);
    let err = check_bounded_release().unwrap_err();
    assert!(err.contains("first hold programmed"), "{err}");
}

// ── The pending set stays within what is held ────────────────────────────────

/// UPDATEs from `peer` naming `prefixes` 500 at a time, announced or withdrawn.
fn in_chunks(
    state: &mut DaemonState,
    peer: Ipv4Addr,
    asn: u32,
    prefixes: &[Nlri<Ipv4Addr>],
    withdraw: bool,
) {
    for chunk in prefixes.chunks(500) {
        let msg = if withdraw {
            UpdateMessage {
                withdrawn: chunk.to_vec(),
                attributes: vec![],
                announced: vec![],
            }
        } else {
            UpdateMessage {
                withdrawn: vec![],
                attributes: announce(asn, "10.0.0.0/24", 1).attributes,
                announced: chunk.to_vec(),
            }
        };
        state.on_route_update(ip(peer), msg);
    }
}

fn pending_v4(state: &DaemonState) -> usize {
    state.selection_deferral.pending_len().0
}

/// Codex review of #562: the pending set must be bounded by the routes held
/// (each Adj-RIB-In bounded by `max_prefixes`), not by every prefix a peer
/// has ever named. Withdrawals of routes never announced, routes announced
/// and withdrawn, and the routes of a peer that went, leave nothing pending
/// once the next UPDATE comes (beyond `2 × held + PENDING_SLACK` for the
/// last); and what is left is what release has to select.
fn check_pending_stays_within_what_is_held() -> Result<(), String> {
    let (mut state, mut rx, fib) = restarted();
    let _ = sent(&mut state, &mut rx, PEER_B);
    let n = u32::try_from(PENDING_SLACK).unwrap() + 2000;
    let prefixes = many(n);

    // Withdrawals of routes B never announced.
    in_chunks(&mut state, PEER_B, AS_B, &prefixes, true);
    if pending_v4(&state) != 0 {
        return Err(format!(
            "{} pending after bare withdrawals",
            pending_v4(&state)
        ));
    }
    // Announced, then withdrawn.
    in_chunks(&mut state, PEER_B, AS_B, &prefixes, false);
    if pending_v4(&state) != n as usize {
        return Err(format!(
            "{} pending after {n} announcements",
            pending_v4(&state)
        ));
    }
    in_chunks(&mut state, PEER_B, AS_B, &prefixes, true);
    if pending_v4(&state) != 0 {
        return Err(format!(
            "{} pending after their withdrawal",
            pending_v4(&state)
        ));
    }
    // Announced, then the peer goes (B is not Graceful Restart capable, so
    // nothing is retained). The next UPDATE that adds a pending prefix finds
    // more pending than `2 × held + PENDING_SLACK`, and sweeps.
    in_chunks(&mut state, PEER_B, AS_B, &prefixes, false);
    state.on_terminated(ip(PEER_B), TerminationReason::OperatorStop, false);
    state.on_route_update(ip(PEER_C), announce(AS_C, "198.51.100.0/24", 1));
    if pending_v4(&state) != 1 {
        return Err(format!("{} pending after B went", pending_v4(&state)));
    }

    // B, configured but not established, keeps the wait-set open: the timer
    // releases.
    release_by_timer(&mut state);
    finish(&mut state);
    let table = fib_table(&fib);
    let expected = BTreeMap::from([(p4("198.51.100.0/24"), Some(AS_C))]);
    if table != expected {
        return Err(format!("FIB after release: {table:?}"));
    }
    Ok(())
}

#[test]
fn the_pending_set_stays_within_the_routes_held() {
    check_pending_stays_within_what_is_held().unwrap();
}

#[test]
fn negative_control_the_pending_check_fails_when_nothing_is_pruned() {
    let _on = activate(Mutant::PendingNotPruned);
    let err = check_pending_stays_within_what_is_held().unwrap_err();
    assert!(err.contains("pending after bare withdrawals"), "{err}");
}

#[test]
fn negative_control_the_pending_check_fails_without_the_sweep() {
    let _on = activate(Mutant::PendingNotSwept);
    let err = check_pending_stays_within_what_is_held().unwrap_err();
    assert!(err.contains("pending after B went"), "{err}");
}

/// The event loop's selection arm takes the release to the end by itself.
#[tokio::test]
async fn the_event_loop_finishes_a_release_larger_than_one_hold() {
    use std::sync::Mutex;
    use tokio::sync::RwLock;

    let (mut state, mut rx, _fib) = restarted();
    let _ = sent(&mut state, &mut rx, PEER_B);
    let n = u32::try_from(2 * SELECTION_STEP_PREFIXES).unwrap() + 3;
    for chunk in many(n).chunks(500) {
        state.on_route_update(
            ip(PEER_A),
            UpdateMessage {
                withdrawn: vec![],
                attributes: announce(AS_A, "10.0.0.0/24", 1).attributes,
                announced: chunk.to_vec(),
            },
        );
    }
    state.force_release_selection_deferral();
    assert!(state.selection_owed(), "precondition: more than one hold");

    let state = Arc::new(RwLock::new(state));
    let (event_tx, event_rx) = mpsc::channel(8);
    let handle = tokio::spawn(super::event_loop::run_event_loop(
        event_rx,
        Arc::clone(&state),
        Arc::new(Mutex::new(HashMap::new())),
        None,
    ));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        {
            let s = state.read().await;
            if !s.selection_owed() {
                assert_eq!(s.rib.loc_rib.best_len(), n as usize);
                assert_eq!(s.selection_deferral.v4_phase(), Phase::Released);
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the release did not finish"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    drop(event_tx);
    let _ = handle.await;
}

// ── Model: interleavings of updates, End-of-RIBs and the timer ──────────────

/// One step of the model.
#[derive(Debug, Clone)]
enum Event {
    /// A GR peer (0 = A, 1 = C) announces prefix `p` with path variant `v`.
    Announce {
        peer: usize,
        p: usize,
        v: usize,
    },
    Withdraw {
        peer: usize,
        p: usize,
    },
    EndOfRib {
        peer: usize,
    },
    /// The peer's session ends cleanly; it re-establishes before its next
    /// event.
    Drop {
        peer: usize,
    },
    Timer,
    /// One bounded step of a release, as the event loop takes.
    Step,
}

const MODEL_PREFIXES: usize = 6;

fn model_prefix(p: usize) -> String {
    format!("198.51.100.{}/32", p * 8)
}

/// Every (peer, variant) has its own AS_PATH length, so there is never a tie:
/// the winner is the shortest path (RFC 4271 §9.1.2.2 (a)).
fn path_len(peer: usize, v: usize) -> usize {
    1 + v * 2 + peer
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        6 => (0..2usize, 0..MODEL_PREFIXES, 0..3usize)
            .prop_map(|(peer, p, v)| Event::Announce { peer, p, v }),
        2 => (0..2usize, 0..MODEL_PREFIXES).prop_map(|(peer, p)| Event::Withdraw { peer, p }),
        2 => (0..2usize).prop_map(|peer| Event::EndOfRib { peer }),
        1 => (0..2usize).prop_map(|peer| Event::Drop { peer }),
        1 => Just(Event::Timer),
        3 => Just(Event::Step),
    ]
}

/// Runs `events` against the daemon and checks it against the model:
///
/// - while IPv4 is deferred, nothing is selected from any peer, nothing is
///   programmed and nothing is sent to B;
/// - at the end, the Loc-RIB, the FIB and what B holds all equal selection
///   over the model's Adj-RIBs-In.
fn check_model(events: &[Event], step: usize) -> Result<(), String> {
    let (mut state, mut rx, fib) = restarted();
    state.selection_deferral.set_step_prefixes(step);
    let _ = sent(&mut state, &mut rx, PEER_B);
    let peers = [(PEER_A, AS_A), (PEER_C, AS_C)];
    let mut up = [true, true];
    // The model's Adj-RIBs-In: (peer, prefix) → path length.
    let mut adj: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    let mut held_by_b = BTreeMap::new();

    for (i, e) in events.iter().enumerate() {
        let peer = match e {
            Event::Announce { peer, .. }
            | Event::Withdraw { peer, .. }
            | Event::EndOfRib { peer }
            | Event::Drop { peer } => Some(*peer),
            Event::Timer | Event::Step => None,
        };
        if let Some(k) = peer
            && !up[k]
            && !matches!(e, Event::Drop { .. })
        {
            establish(&mut state, peers[k].0, peers[k].1, &gr_caps());
            up[k] = true;
        }
        match *e {
            Event::Announce { peer, p, v } => {
                let len = path_len(peer, v);
                state.on_route_update(
                    ip(peers[peer].0),
                    announce(peers[peer].1, &model_prefix(p), len),
                );
                adj.insert((peer, p), len);
            }
            Event::Withdraw { peer, p } => {
                state.on_route_update(ip(peers[peer].0), withdraw(&model_prefix(p)));
                adj.remove(&(peer, p));
            }
            Event::EndOfRib { peer } => {
                state.on_route_update(ip(peers[peer].0), eor_v4());
            }
            Event::Drop { peer } => {
                if up[peer] {
                    state.on_terminated(ip(peers[peer].0), TerminationReason::OperatorStop, false);
                    up[peer] = false;
                    adj.retain(|(k, _), _| *k != peer);
                }
            }
            Event::Timer => state.force_release_selection_deferral(),
            Event::Step => state.step_selection(),
        }
        let to_b = sent(&mut state, &mut rx, PEER_B);
        if state.selection_deferral.v4_phase() == Phase::Deferred {
            if !fib.v4_changes().is_empty() {
                return Err(format!("event {i}: FIB programmed while deferred"));
            }
            if !to_b.is_empty() {
                return Err(format!("event {i}: B sent UPDATEs while deferred"));
            }
            for p in 0..MODEL_PREFIXES {
                if let Some(peer) = selected(&state, &model_prefix(p)) {
                    return Err(format!("event {i}: {peer} selected while deferred"));
                }
            }
        }
        let _ = advertised(&to_b, &mut held_by_b);
    }
    state.force_release_selection_deferral();
    finish(&mut state);
    let _ = advertised(&sent(&mut state, &mut rx, PEER_B), &mut held_by_b);
    // RFC 4271 §9.2.1.1: a change within B's MRAI is sent when it ends.
    let past = Instant::now()
        .checked_sub(crate::daemon::MRAI + std::time::Duration::from_secs(1))
        .expect("monotonic clock far enough from its epoch");
    state.mrai.backdate_peer(ip(PEER_B), past);
    state.flush_mrai_pending();
    let _ = advertised(&sent(&mut state, &mut rx, PEER_B), &mut held_by_b);

    // Selection over the final Adj-RIBs-In: the shortest path per prefix.
    let mut expected: BTreeMap<Nlri<Ipv4Addr>, (usize, usize)> = BTreeMap::new();
    for (&(peer, p), &len) in &adj {
        let n = p4(&model_prefix(p));
        if expected.get(&n).is_none_or(|&(_, best)| len < best) {
            expected.insert(n, (peer, len));
        }
    }
    for p in 0..MODEL_PREFIXES {
        let n = p4(&model_prefix(p));
        let want = expected.get(&n).map(|&(peer, _)| ip(peers[peer].0));
        let got = selected(&state, &model_prefix(p));
        if got != want {
            return Err(format!("{n}: selected {got:?}, model {want:?}"));
        }
    }
    let want_fib: BTreeMap<_, _> = expected
        .iter()
        .map(|(n, &(peer, _))| (*n, Some(peers[peer].1)))
        .collect();
    let got_fib = fib_table(&fib);
    if got_fib != want_fib {
        return Err(format!("FIB {got_fib:?}, model {want_fib:?}"));
    }
    // B is sent our path: our AS prepended to the winner's.
    let want_b: BTreeMap<_, _> = expected
        .iter()
        .map(|(n, &(_, len))| (*n, len + 1))
        .collect();
    if held_by_b != want_b {
        return Err(format!("B holds {held_by_b:?}, model {want_b:?}"));
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn deferred_selection_matches_the_model(
        events in proptest::collection::vec(event(), 0..40),
        step in 1..4usize,
    ) {
        if let Err(e) = check_model(&events, step) {
            prop_assert!(false, "{}", e);
        }
    }
}

/// The model fails the code before #546, on a short sequence: a route, then
/// the check while deferred.
#[test]
fn negative_control_the_model_fails_when_selection_is_not_deferred() {
    let _on = activate(Mutant::SelectionNotDeferred);
    let events = [Event::Announce {
        peer: 0,
        p: 0,
        v: 0,
    }];
    let err = check_model(&events, 1).unwrap_err();
    assert!(err.contains("while deferred"), "{err}");
}
