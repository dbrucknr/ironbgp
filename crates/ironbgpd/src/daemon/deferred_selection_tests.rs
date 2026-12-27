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
// `SelectionInOneHold` fails the bounded-hold check; `EmptyFamilyChargesStep`
// (an empty family's scan spends the step budget, the code before #570) fails
// the IPv6 progress check and the model.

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

/// A prefix learned and originated while selection is deferred: the kernel was
/// never asked for the learned route, so the originated one displaces nothing
/// from it when it is selected at release (#323).
#[test]
fn an_origination_during_deferral_displaces_nothing_from_the_kernel() {
    use ironbgp_rib::RouteBuilder;
    let (mut state, _rx, _fib) = restarted();
    state.on_route_update(ip(PEER_A), announce(AS_A, "10.1.0.0/16", 1));
    state.on_route_update(ip(PEER_A), announce_v6(AS_A, "2001:db8:1::/48"));
    let (counted, logged) = super::originated_fib_tests::reported(|| {
        state.originate_route(
            RouteBuilder::new(p4("10.1.0.0/16"), Origin::Igp, AsPath::new())
                .next_hop(NextHop::V4(NEXT_HOP))
                .peer_type(PeerType::Local)
                .build(),
        );
        state.originate_route_v6(
            RouteBuilder::new(p6("2001:db8:1::/48"), Origin::Igp, AsPath::new())
                .next_hop(NextHop::V6(NEXT_HOP_V6))
                .peer_type(PeerType::Local)
                .build(),
        );
        release_by_timer(&mut state);
        finish(&mut state);
    });
    for best in [
        state.rib.loc_rib.best_peer(&p4("10.1.0.0/16")),
        state.rib.loc_rib_v6.best_peer(&p6("2001:db8:1::/48")),
    ] {
        assert_eq!(best, Some(PeerId::from(super::LOCAL_ORIGIN_PEER)));
    }
    assert_eq!((counted, logged), ([0, 0], vec![]));
}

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
    state.on_terminated(ip(PEER_A), TerminationReason::OperatorStop(None), false);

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
    state.on_terminated(ip(PEER_B), TerminationReason::OperatorStop(None), false);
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

// ── A step's budget is spent on selection, not on an empty family (#570) ────

/// One IPv6 route received while deferred, then released by the timer with a
/// step budget of `budget`: the route is selected within 17 holds (the
/// release's own and 16 more). A step selects at most `budget` pending
/// prefixes, at least one, so one prefix needs one hold at any budget of at
/// least one ("A size may affect performance, never correctness",
/// ENGINEERING_PRINCIPLES.md). IPv4 has nothing pending.
fn check_ipv6_selected_at_budget(budget: usize) -> Result<(), String> {
    let (mut state, _, _) = restarted();
    state.selection_deferral.set_step_prefixes(budget);
    state.on_route_update(ip(PEER_A), announce_v6(AS_A, "2001:db8:77::/48"));
    state.force_release_selection_deferral();
    for _ in 0..16 {
        if state.selection_owed() {
            state.step_selection();
        }
    }
    if state.selection_owed() {
        return Err(format!(
            "budget {budget}: one IPv6 prefix never selected in 17 steps"
        ));
    }
    if state.rib.loc_rib_v6.best(&p6("2001:db8:77::/48")).is_none() {
        return Err(format!("budget {budget}: the IPv6 route is not selected"));
    }
    Ok(())
}

/// The issue's case: a budget of one prefix, IPv4 empty.
#[test]
fn ipv6_selection_progresses_at_a_budget_of_one_with_ipv4_empty() {
    check_ipv6_selected_at_budget(1).unwrap();
}

/// The same check at budget two and at the production budget, which passed
/// before the fix too: the defect is the budget of one, not IPv6.
#[test]
fn ipv6_selection_progresses_at_budget_two_and_the_default() {
    for budget in [2, SELECTION_STEP_PREFIXES] {
        check_ipv6_selected_at_budget(budget).unwrap();
    }
}

/// Negative control: charging the budget before looking for an IPv4 prefix
/// (the code before #570) starves IPv6 at a budget of one.
#[test]
fn negative_control_an_empty_ipv4_scan_spending_the_step_fails_the_ipv6_check() {
    let _on = activate(Mutant::EmptyFamilyChargesStep);
    let err = check_ipv6_selected_at_budget(1).unwrap_err();
    assert!(err.contains("never selected in 17 steps"), "{err}");
    // The mutant changes nothing the default budget can see.
    check_ipv6_selected_at_budget(SELECTION_STEP_PREFIXES).unwrap();
}

/// Both families pending at a budget of one: each hold selects exactly one
/// prefix, IPv4's first (prefix order, IPv4 first, ADR-089), and the release
/// takes as many holds as there are prefixes.
#[test]
fn both_families_are_selected_one_prefix_per_hold_at_a_budget_of_one() {
    let (mut state, _, _) = restarted();
    state.selection_deferral.set_step_prefixes(1);
    for p in ["198.51.100.0/24", "203.0.113.0/24"] {
        state.on_route_update(ip(PEER_A), announce(AS_A, p, 1));
    }
    for p in ["2001:db8:1::/48", "2001:db8:2::/48"] {
        state.on_route_update(ip(PEER_A), announce_v6(AS_A, p));
    }
    state.force_release_selection_deferral();
    let mut holds = 1;
    let mut seen = vec![state.selection_deferral.pending_len()];
    while state.selection_owed() {
        assert!(holds < 8, "no progress: {seen:?}");
        state.step_selection();
        holds += 1;
        seen.push(state.selection_deferral.pending_len());
    }
    // Pending after each hold: one prefix fewer each time, IPv4 first.
    assert_eq!(seen, vec![(1, 2), (0, 2), (0, 1), (0, 0)], "{seen:?}");
    assert_eq!(state.selection_deferral.v4_phase(), Phase::Released);
    assert_eq!(state.selection_deferral.v6_phase(), Phase::Released);
}

// ── Model: interleavings of both families' updates, End-of-RIBs, peer loss ──
// ── and the timer, at small step budgets ─────────────────────────────────────

/// An address family of the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fam {
    V4,
    V6,
}

const FAMS: [Fam; 2] = [Fam::V4, Fam::V6];

impl Fam {
    fn i(self) -> usize {
        match self {
            Fam::V4 => 0,
            Fam::V6 => 1,
        }
    }
}

/// One step of the model.
#[derive(Debug, Clone)]
enum Event {
    /// A GR peer (0 = A, 1 = C) announces prefix `p` of `fam` with path
    /// variant `v`.
    Announce {
        fam: Fam,
        peer: usize,
        p: usize,
        v: usize,
    },
    /// One UPDATE that announces prefix `p` in both families: IPv4 in its
    /// NLRI field, IPv6 in `MP_REACH_NLRI` (RFC 4760 §3).
    AnnounceBoth {
        peer: usize,
        p: usize,
        v: usize,
    },
    Withdraw {
        fam: Fam,
        peer: usize,
        p: usize,
    },
    EndOfRib {
        fam: Fam,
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

/// Which families the routes of a generated sequence use. End-of-RIBs come
/// for both families whatever the mix, so a family with no routes is still
/// deferred and released.
#[derive(Debug, Clone, Copy)]
enum Mix {
    Both,
    OnlyV4,
    OnlyV6,
}

impl Mix {
    fn apply(self, e: Event) -> Event {
        let only = match self {
            Mix::Both => return e,
            Mix::OnlyV4 => Fam::V4,
            Mix::OnlyV6 => Fam::V6,
        };
        match e {
            Event::Announce { peer, p, v, .. } | Event::AnnounceBoth { peer, p, v } => {
                Event::Announce {
                    fam: only,
                    peer,
                    p,
                    v,
                }
            }
            Event::Withdraw { peer, p, .. } => Event::Withdraw { fam: only, peer, p },
            other => other,
        }
    }
}

const MODEL_PREFIXES: usize = 6;

fn model_prefix(p: usize) -> String {
    format!("198.51.100.{}/32", p * 8)
}

fn model_prefix_v6(p: usize) -> String {
    format!("2001:db8:{:x}::/48", p + 1)
}

/// Every (peer, variant) has its own AS_PATH length, so there is never a tie:
/// the winner is the shortest path (RFC 4271 §9.1.2.2 (a)).
fn path_len(peer: usize, v: usize) -> usize {
    1 + v * 2 + peer
}

fn fam() -> impl Strategy<Value = Fam> {
    prop_oneof![Just(Fam::V4), Just(Fam::V6)]
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        5 => (fam(), 0..2usize, 0..MODEL_PREFIXES, 0..3usize)
            .prop_map(|(fam, peer, p, v)| Event::Announce { fam, peer, p, v }),
        1 => (0..2usize, 0..MODEL_PREFIXES, 0..3usize)
            .prop_map(|(peer, p, v)| Event::AnnounceBoth { peer, p, v }),
        2 => (fam(), 0..2usize, 0..MODEL_PREFIXES)
            .prop_map(|(fam, peer, p)| Event::Withdraw { fam, peer, p }),
        3 => (fam(), 0..2usize).prop_map(|(fam, peer)| Event::EndOfRib { fam, peer }),
        1 => (0..2usize).prop_map(|peer| Event::Drop { peer }),
        1 => Just(Event::Timer),
        3 => Just(Event::Step),
    ]
}

fn mix() -> impl Strategy<Value = Mix> {
    prop_oneof![Just(Mix::Both), Just(Mix::OnlyV4), Just(Mix::OnlyV6)]
}

fn announce_v6_len(asn: u32, prefix: &str, len: usize) -> UpdateMessage {
    let mut msg = announce_v6(asn, prefix);
    msg.attributes[1] = PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(asn); len]));
    msg
}

fn withdraw_v6(prefix: &str) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            prefixes: vec![Prefix::V6(p6(prefix))],
        })],
        announced: vec![],
    }
}

fn announce_both(asn: u32, p: usize, len: usize) -> UpdateMessage {
    let mut msg = announce(asn, &model_prefix(p), len);
    msg.attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
        afi_safi: AfiSafi::IPV6_UNICAST,
        next_hop: NextHop::V6(NEXT_HOP_V6),
        prefixes: vec![Prefix::V6(p6(&model_prefix_v6(p)))],
    }));
    msg
}

/// What B holds of ours in each family, from the UPDATEs it was sent:
/// prefix → the length of the AS_PATH it was sent with; and how many
/// End-of-RIBs it has had for each family.
#[derive(Default)]
struct HeldByB {
    v4: BTreeMap<usize, usize>,
    v6: BTreeMap<usize, usize>,
    eors: [usize; 2],
}

/// The model's index of a prefix, for both families.
fn index_v4(n: &Nlri<Ipv4Addr>) -> usize {
    (0..MODEL_PREFIXES)
        .find(|&p| p4(&model_prefix(p)) == *n)
        .unwrap_or(usize::MAX)
}

fn index_v6(n: &Nlri<Ipv6Addr>) -> usize {
    (0..MODEL_PREFIXES)
        .find(|&p| p6(&model_prefix_v6(p)) == *n)
        .unwrap_or(usize::MAX)
}

/// Applies `msgs` to `held`, returning the families they touched (a route or
/// an End-of-RIB).
fn advertised_both(msgs: &[UpdateMessage], held: &mut HeldByB) -> Vec<Fam> {
    let mut touched = Vec::new();
    for m in msgs {
        let len = m.attributes.iter().find_map(|a| match a {
            PathAttribute::AsPath(p) => Some(p.path_length()),
            _ => None,
        });
        if is_eor_v4(m) {
            held.eors[0] += 1;
            touched.push(Fam::V4);
        }
        if !m.withdrawn.is_empty() || !m.announced.is_empty() {
            touched.push(Fam::V4);
        }
        for n in &m.withdrawn {
            held.v4.remove(&index_v4(n));
        }
        for n in &m.announced {
            held.v4.insert(index_v4(n), len.unwrap_or(0));
        }
        for a in &m.attributes {
            match a {
                PathAttribute::MpReachNlri(r) if r.afi_safi == AfiSafi::IPV6_UNICAST => {
                    touched.push(Fam::V6);
                    for pfx in &r.prefixes {
                        if let Prefix::V6(n) = pfx {
                            held.v6.insert(index_v6(n), len.unwrap_or(0));
                        }
                    }
                }
                PathAttribute::MpUnreachNlri(u) if u.afi_safi == AfiSafi::IPV6_UNICAST => {
                    touched.push(Fam::V6);
                    if u.prefixes.is_empty() && m.attributes.len() == 1 {
                        held.eors[1] += 1;
                    }
                    for pfx in &u.prefixes {
                        if let Prefix::V6(n) = pfx {
                            held.v6.remove(&index_v6(n));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    touched
}

/// The model's prefixes of `fam` the FIB holds: index → the first AS of the
/// installed route's path.
fn fib_model_table(fib: &RecordingFib, fam: Fam) -> BTreeMap<usize, Option<u32>> {
    let mut table = BTreeMap::new();
    match fam {
        Fam::V4 => {
            for (n, asn) in fib_table(fib) {
                table.insert(index_v4(&n), asn);
            }
        }
        Fam::V6 => {
            for change in fib.v6.lock().unwrap().iter() {
                match change {
                    BestPathChange::Announced(n, route) => {
                        table.insert(index_v6(n), route.as_path.neighboring_as().map(Asn::as_u32));
                    }
                    BestPathChange::Withdrawn(n) => {
                        table.remove(&index_v6(n));
                    }
                    BestPathChange::Unchanged => {}
                }
            }
        }
    }
    table
}

fn fib_len(fib: &RecordingFib, fam: Fam) -> usize {
    match fam {
        Fam::V4 => fib.v4.lock().unwrap().len(),
        Fam::V6 => fib.v6.lock().unwrap().len(),
    }
}

fn phase(state: &DaemonState, fam: Fam) -> Phase {
    match fam {
        Fam::V4 => state.selection_deferral.v4_phase(),
        Fam::V6 => state.selection_deferral.v6_phase(),
    }
}

/// The peer `state` selected for the model's prefix `p` of `fam`, if any.
fn selected_in(state: &DaemonState, fam: Fam, p: usize) -> Option<IpAddr> {
    match fam {
        Fam::V4 => selected(state, &model_prefix(p)),
        Fam::V6 => state
            .rib
            .loc_rib_v6
            .best_peer(&p6(&model_prefix_v6(p)))
            .map(PeerId::ip),
    }
}

/// The model of RFC 4724 §4.1 for the two GR peers A and C (B is not GR
/// capable, so it is outside the wait-set, but configured and established).
/// Derived from the clause, not from the daemon:
///
/// - a family is released by the timer, or once every configured GR peer is
///   established and has sent that family's End-of-RIB in its current
///   session (a configured peer that is not established blocks; a new
///   session's End-of-RIB is owed again, RFC 4724 §2);
/// - release is one way, and each family's is its own;
/// - while a family is deferred, nothing of it is selected, programmed or
///   sent to B;
/// - once released, a family's pending prefixes are selected a bounded step
///   at a time: a step selects at most `step` prefixes and, as long as any
///   is pending, at least one. So once released, a family is fully selected,
///   and B sent its table and End-of-RIB, within `ceil(touched / step) + 1`
///   steps, where `touched` counts the prefixes of both families any UPDATE
///   named while they were deferred (an upper bound on what can be pending);
/// - B is sent nothing of a family before its selection ends, then its table
///   and one End-of-RIB;
/// - at the end, the Loc-RIB, the FIB and B's table of each family equal
///   selection over the model's Adj-RIBs-In: the shortest path per prefix.
struct Model {
    up: [bool; 2],
    /// `eor[peer][fam]`: the End-of-RIB of this session.
    eor: [[bool; 2]; 2],
    released: [bool; 2],
    /// Steps since each family's release, while the daemon still owes it.
    steps_since_release: [usize; 2],
    /// (fam, prefix) named by an UPDATE while that family was deferred.
    touched: std::collections::BTreeSet<(Fam, usize)>,
    /// The model's Adj-RIBs-In: (fam, peer, prefix) → path length.
    adj: BTreeMap<(Fam, usize, usize), usize>,
}

impl Model {
    fn new() -> Self {
        Self {
            up: [true, true],
            eor: [[false; 2]; 2],
            released: [false; 2],
            steps_since_release: [0; 2],
            touched: std::collections::BTreeSet::new(),
            adj: BTreeMap::new(),
        }
    }

    fn gate(&mut self) {
        for fam in FAMS {
            if self.up.iter().all(|&u| u) && self.eor.iter().all(|e| e[fam.i()]) {
                self.released[fam.i()] = true;
            }
        }
    }

    fn named(&mut self, fam: Fam, p: usize) {
        if !self.released[fam.i()] {
            self.touched.insert((fam, p));
        }
    }

    fn step_bound(&self, step: usize) -> usize {
        self.touched.len().div_ceil(step) + 1
    }

    /// Selection over the Adj-RIBs-In for `fam`: prefix → (peer, length).
    fn expected(&self, fam: Fam) -> BTreeMap<usize, (usize, usize)> {
        let mut expected: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
        for (&(f, peer, p), &len) in &self.adj {
            if f == fam && expected.get(&p).is_none_or(|&(_, best)| len < best) {
                expected.insert(p, (peer, len));
            }
        }
        expected
    }
}

/// Runs `events` against the daemon with a step budget of `step`, and checks
/// it against [`Model`].
#[allow(clippy::too_many_lines)]
fn check_model(events: &[Event], step: usize) -> Result<(), String> {
    let (mut state, mut rx, fib) = restarted();
    state.selection_deferral.set_step_prefixes(step);
    let _ = sent(&mut state, &mut rx, PEER_B);
    let peers = [(PEER_A, AS_A), (PEER_C, AS_C)];
    let mut model = Model::new();
    let mut held_by_b = HeldByB::default();

    for (i, e) in events.iter().enumerate() {
        let peer = match e {
            Event::Announce { peer, .. }
            | Event::AnnounceBoth { peer, .. }
            | Event::Withdraw { peer, .. }
            | Event::EndOfRib { peer, .. }
            | Event::Drop { peer } => Some(*peer),
            Event::Timer | Event::Step => None,
        };
        if let Some(k) = peer
            && !model.up[k]
            && !matches!(e, Event::Drop { .. })
        {
            establish(&mut state, peers[k].0, peers[k].1, &gr_caps());
            model.up[k] = true;
        }
        match *e {
            Event::Announce { fam, peer, p, v } => {
                let len = path_len(peer, v);
                let (addr, asn) = peers[peer];
                let msg = match fam {
                    Fam::V4 => announce(asn, &model_prefix(p), len),
                    Fam::V6 => announce_v6_len(asn, &model_prefix_v6(p), len),
                };
                state.on_route_update(ip(addr), msg);
                model.adj.insert((fam, peer, p), len);
                model.named(fam, p);
            }
            Event::AnnounceBoth { peer, p, v } => {
                let len = path_len(peer, v);
                let (addr, asn) = peers[peer];
                state.on_route_update(ip(addr), announce_both(asn, p, len));
                for fam in FAMS {
                    model.adj.insert((fam, peer, p), len);
                    model.named(fam, p);
                }
            }
            Event::Withdraw { fam, peer, p } => {
                let msg = match fam {
                    Fam::V4 => withdraw(&model_prefix(p)),
                    Fam::V6 => withdraw_v6(&model_prefix_v6(p)),
                };
                state.on_route_update(ip(peers[peer].0), msg);
                model.adj.remove(&(fam, peer, p));
                model.named(fam, p);
            }
            Event::EndOfRib { fam, peer } => {
                let msg = match fam {
                    Fam::V4 => eor_v4(),
                    Fam::V6 => eor_v6(),
                };
                state.on_route_update(ip(peers[peer].0), msg);
                model.eor[peer][fam.i()] = true;
                model.gate();
            }
            Event::Drop { peer } => {
                if model.up[peer] {
                    state.on_terminated(
                        ip(peers[peer].0),
                        TerminationReason::OperatorStop(None),
                        false,
                    );
                    model.up[peer] = false;
                    model.eor[peer] = [false; 2];
                    model.adj.retain(|&(_, k, _), _| k != peer);
                }
            }
            Event::Timer => {
                state.force_release_selection_deferral();
                model.released = [true; 2];
            }
            Event::Step => {
                state.step_selection();
                for fam in FAMS {
                    if model.released[fam.i()] {
                        model.steps_since_release[fam.i()] += 1;
                    }
                }
            }
        }
        let to_b = sent(&mut state, &mut rx, PEER_B);
        let touched_b = advertised_both(&to_b, &mut held_by_b);
        for fam in FAMS {
            let got = phase(&state, fam);
            if (got == Phase::Deferred) == model.released[fam.i()] {
                return Err(format!(
                    "event {i}: {fam:?} is {got:?}, model released = {}",
                    model.released[fam.i()]
                ));
            }
            if got != Phase::Released && touched_b.contains(&fam) {
                return Err(format!(
                    "event {i}: B sent {fam:?} UPDATEs while {got:?}: {to_b:?}"
                ));
            }
            if held_by_b.eors[fam.i()] > 1 {
                return Err(format!("event {i}: B sent {fam:?} End-of-RIB twice"));
            }
            if got == Phase::Released && held_by_b.eors[fam.i()] != 1 {
                return Err(format!("event {i}: {fam:?} released, B has no End-of-RIB"));
            }
            if !model.released[fam.i()] {
                if fib_len(&fib, fam) != 0 {
                    return Err(format!("event {i}: {fam:?} FIB programmed while deferred"));
                }
                for p in 0..MODEL_PREFIXES {
                    if let Some(peer) = selected_in(&state, fam, p) {
                        return Err(format!(
                            "event {i}: {fam:?} {p}: {peer} selected while deferred"
                        ));
                    }
                }
            } else if got == Phase::Selecting
                && model.steps_since_release[fam.i()] > model.step_bound(step)
            {
                return Err(format!(
                    "event {i}: {fam:?} selection did not finish in {} steps at budget \
                     {step} ({} prefixes named while deferred)",
                    model.steps_since_release[fam.i()],
                    model.touched.len()
                ));
            }
        }
    }

    state.force_release_selection_deferral();
    let bound = model.step_bound(step);
    let mut holds = 0;
    while state.selection_owed() {
        if holds == bound {
            let (v4, v6) = state.selection_deferral.pending_len();
            return Err(format!(
                "selection did not finish in {bound} steps at budget {step} \
                 ({} prefixes named while deferred; {v4} IPv4 and {v6} IPv6 still pending, \
                 IPv4 {:?}, IPv6 {:?})",
                model.touched.len(),
                phase(&state, Fam::V4),
                phase(&state, Fam::V6),
            ));
        }
        state.step_selection();
        holds += 1;
    }
    let _ = advertised_both(&sent(&mut state, &mut rx, PEER_B), &mut held_by_b);
    // RFC 4271 §9.2.1.1: a change within B's MRAI is sent when it ends.
    let past = crate::daemon::MraiInstant::now()
        .checked_sub(crate::daemon::MRAI + std::time::Duration::from_secs(1))
        .expect("monotonic clock far enough from its epoch");
    state.mrai.backdate_peer(ip(PEER_B), past);
    state.mrai_v6.backdate_peer(ip(PEER_B), past);
    state.flush_mrai_pending();
    let _ = advertised_both(&sent(&mut state, &mut rx, PEER_B), &mut held_by_b);

    for fam in FAMS {
        let expected = model.expected(fam);
        for p in 0..MODEL_PREFIXES {
            let want = expected.get(&p).map(|&(peer, _)| ip(peers[peer].0));
            let got = selected_in(&state, fam, p);
            if got != want {
                return Err(format!("{fam:?} {p}: selected {got:?}, model {want:?}"));
            }
        }
        let want_fib: BTreeMap<_, _> = expected
            .iter()
            .map(|(&p, &(peer, _))| (p, Some(peers[peer].1)))
            .collect();
        let got_fib = fib_model_table(&fib, fam);
        if got_fib != want_fib {
            return Err(format!("{fam:?} FIB {got_fib:?}, model {want_fib:?}"));
        }
        // B is sent our path: our AS prepended to the winner's.
        let want_b: BTreeMap<_, _> = expected
            .iter()
            .map(|(&p, &(_, len))| (p, len + 1))
            .collect();
        let got_b = match fam {
            Fam::V4 => &held_by_b.v4,
            Fam::V6 => &held_by_b.v6,
        };
        if *got_b != want_b {
            return Err(format!("{fam:?}: B holds {got_b:?}, model {want_b:?}"));
        }
        if held_by_b.eors[fam.i()] != 1 {
            return Err(format!(
                "{fam:?}: B was sent {} End-of-RIBs",
                held_by_b.eors[fam.i()]
            ));
        }
    }
    Ok(())
}

fn model_events() -> impl Strategy<Value = Vec<Event>> {
    (mix(), proptest::collection::vec(event(), 0..48))
        .prop_map(|(mix, events)| events.into_iter().map(|e| mix.apply(e)).collect())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn deferred_selection_matches_the_model(
        events in model_events(),
        step in 1..5usize,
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
    for fam in FAMS {
        let events = [Event::Announce {
            fam,
            peer: 0,
            p: 0,
            v: 0,
        }];
        let err = check_model(&events, 1).unwrap_err();
        assert!(err.contains("while deferred"), "{fam:?}: {err}");
    }
}

/// The model fails the code before #570 on the issue's case: an IPv6 route,
/// IPv4 empty, released by the timer at a budget of one.
#[test]
fn negative_control_the_model_fails_when_an_empty_family_spends_the_step() {
    let on = activate(Mutant::EmptyFamilyChargesStep);
    let events = [
        Event::Announce {
            fam: Fam::V6,
            peer: 0,
            p: 0,
            v: 0,
        },
        Event::Timer,
    ];
    let err = check_model(&events, 1).unwrap_err();
    assert!(err.contains("did not finish"), "{err}");
    // Without the mutant the same sequence passes.
    drop(on);
    check_model(&events, 1).unwrap();
}

/// The randomized model, not only a hand-written sequence, finds the code
/// before #570: a fixed-seed run of the property test against the mutant
/// must fail.
#[test]
fn negative_control_the_randomized_model_finds_an_empty_family_spending_the_step() {
    use proptest::test_runner::{Config, TestRunner};

    let _on = activate(Mutant::EmptyFamilyChargesStep);
    let mut runner = TestRunner::new_with_rng(
        Config {
            cases: 256,
            failure_persistence: None,
            ..Config::default()
        },
        proptest::test_runner::TestRng::deterministic_rng(
            proptest::test_runner::RngAlgorithm::ChaCha,
        ),
    );
    let result = runner.run(&(model_events(), 1..5usize), |(events, step)| {
        check_model(&events, step).map_err(proptest::test_runner::TestCaseError::fail)
    });
    match result {
        Err(proptest::test_runner::TestError::Fail(reason, (events, step))) => {
            eprintln!("the model found the mutant: {reason}\n{events:?} at budget {step}");
            assert!(
                reason.message().contains("did not finish"),
                "{reason}: {events:?} at {step}"
            );
        }
        other => panic!("the model did not find the mutant: {other:?}"),
    }
}
