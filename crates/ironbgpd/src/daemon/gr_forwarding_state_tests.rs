// daemon/gr_forwarding_state_tests.rs — issue #215: which stale routes survive
// the re-establishment of a Graceful Restart peer's session.
//
// RFC 4724 §4.2: "Once the session is re-established, if the "Forwarding State"
// bit for a specific address family is not set in the newly received Graceful
// Restart Capability, or if a specific address family is not included in the
// newly received Graceful Restart Capability, or if the Graceful Restart
// Capability is not received in the re-established session at all, then the
// Receiving Speaker MUST immediately remove all the stale routes from the peer
// that it is retaining for that address family."
//
// RFC 4724 §4.2: "Once the End-of-RIB marker for an address family is received
// from the peer, it MUST immediately remove any routes from the peer that are
// still marked as stale for that address family."
//
// RFC 8538 §4 leaves the first rule in force after a NOTIFICATION-triggered
// restart: "If the Forwarding State bit is not set, then, according to the
// procedures in Section 4.2 of [RFC4724], the relevant routes will be flushed".
//
// Each scenario: peer A, advertising Graceful Restart for both families,
// announces a unicast route and an authorized BLACKHOLE request (RFC 7999) in
// each. A's session is lost and comes back with the capabilities under test.
// A refreshes nothing, so every route it holds afterwards is stale.

use std::sync::Arc;

use ironbgp_rib::{BestPathChange, PeerId, Staleness};
use ironbgp_session::message::{
    Capability, CeaseError, GracefulRestartFamily, MpReachNlri, NotificationError,
    NotificationMessage, PathAttribute, Prefix, UpdateMessage,
};
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{AfiSafi, AsPath, Asn, Community, NextHop, Origin, PeerType};

use super::gr_local::LocalRestartBits;
use super::issue_81_82_tests::support::{
    a, b, bh4, bh6, drop_a, eor_v4, eor_v6, established_gr, p4, p6, v4_update, v6_update,
};
use super::last_feasible_tests::{
    AS_A, AS_B, LOCAL_AS, PEER_A, PEER_B, PEER_C, RESOLVABLE_V4, RESOLVABLE_V6, Receivers, sent_to,
};
use super::{DaemonState, build_local_capabilities};
use crate::blackhole::BlackholeScope;
use crate::config::StaleRouteTime;
use crate::daemon::tests::RecordingFib;

const ROUTE_V4: &str = "10.0.0.0/8";
const ROUTE_V6: &str = "2001:db8:1::/48";
const HOLE_V4: &str = "192.0.2.77/32";
const HOLE_V6: &str = "2001:db8:ffff::77/128";

/// How the newly received capability describes one address family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Listed {
    Absent,
    FClear,
    FSet,
}

const EVERY_LISTING: [Listed; 3] = [Listed::Absent, Listed::FClear, Listed::FSet];

/// A Graceful Restart capability with the given `<AFI, SAFI, F>` entries.
fn gr(restart_time: u16, entries: &[(AfiSafi, bool)]) -> Capability {
    Capability::GracefulRestart {
        restart_flags: 0,
        restart_time,
        families: entries
            .iter()
            .map(|&(afi_safi, forwarding_preserved)| GracefulRestartFamily {
                afi_safi,
                forwarding_preserved,
            })
            .collect(),
    }
}

/// The capability that lists IPv4 and IPv6 unicast as given.
fn listing(v4: Listed, v6: Listed) -> Capability {
    let entries: Vec<(AfiSafi, bool)> = [(AfiSafi::IPV4_UNICAST, v4), (AfiSafi::IPV6_UNICAST, v6)]
        .into_iter()
        .filter(|&(_, listed)| listed != Listed::Absent)
        .map(|(afi_safi, listed)| (afi_safi, listed == Listed::FSet))
        .collect();
    gr(120, &entries)
}

/// A, B and C established; A's two routes per family announced and installed.
fn announced() -> (DaemonState, Receivers, Arc<RecordingFib>) {
    let (mut state, receivers, fib) = established_gr();
    let scope = BlackholeScope::new(["192.0.2.0/24", "2001:db8:ffff::/48"]).unwrap();
    state.set_blackhole_scope(a(), Some(&scope));
    state.on_route_update(a(), v4_update(ROUTE_V4, &[]));
    state.on_route_update(a(), v6_update(ROUTE_V6, &[]));
    state.on_route_update(a(), v4_update(HOLE_V4, &[Community::BLACKHOLE]));
    state.on_route_update(a(), v6_update(HOLE_V6, &[Community::BLACKHOLE]));
    assert_eq!(bh4(&fib), vec![(p4(HOLE_V4), true)], "precondition");
    assert_eq!(bh6(&fib), vec![(p6(HOLE_V6), true)], "precondition");
    (state, receivers, fib)
}

/// Re-establishes A with both Multiprotocol capabilities and `gr_caps`.
fn reestablish(state: &mut DaemonState, gr_caps: &[Capability]) {
    let both = [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST];
    reestablish_with(state, &both, gr_caps);
}

/// Re-establishes A with a Multiprotocol capability for each of `mp`, and
/// `gr_caps`.
fn reestablish_with(state: &mut DaemonState, mp: &[AfiSafi], gr_caps: &[Capability]) {
    let mut caps: Vec<Capability> = mp.iter().copied().map(Capability::MultiProtocol).collect();
    caps.extend_from_slice(gr_caps);
    state.on_established(a(), PEER_A, PeerType::External, AS_A, 90, &caps, None);
}

fn withdraws_v4(msgs: &[UpdateMessage], prefix: &str) -> bool {
    msgs.iter().any(|m| m.withdrawn.contains(&p4(prefix)))
}

fn withdraws_v6(msgs: &[UpdateMessage], prefix: &str) -> bool {
    let prefix = Prefix::V6(p6(prefix));
    msgs.iter()
        .flat_map(|m| &m.attributes)
        .any(|a| matches!(a, PathAttribute::MpUnreachNlri(u) if u.prefixes.contains(&prefix)))
}

/// A's IPv4 stale routes are gone from the Adj-RIB-In, Loc-RIB, FIB, blackhole
/// book and the other peers.
fn assert_removed_v4(state: &DaemonState, fib: &RecordingFib, to_b: &[UpdateMessage], ctx: &str) {
    let adj = &state.adj_ribs_in[&a()];
    assert!(adj.get(&p4(ROUTE_V4)).is_none(), "{ctx}: v4 Adj-RIB-In");
    assert!(
        adj.get(&p4(HOLE_V4)).is_none(),
        "{ctx}: v4 blackhole request"
    );
    assert!(
        state.rib.loc_rib.best(&p4(ROUTE_V4)).is_none(),
        "{ctx}: v4 Loc-RIB"
    );
    assert!(
        fib.v4
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, BestPathChange::Withdrawn(n) if *n == p4(ROUTE_V4))),
        "{ctx}: v4 FIB"
    );
    assert_eq!(
        bh4(fib).last(),
        Some(&(p4(HOLE_V4), false)),
        "{ctx}: v4 null route"
    );
    assert!(withdraws_v4(to_b, ROUTE_V4), "{ctx}: v4 peers: {to_b:?}");
    assert!(
        !state.gr.stale_nlri.contains_key(&a()),
        "{ctx}: v4 stale bookkeeping"
    );
}

/// IPv6 counterpart of [`assert_removed_v4`].
fn assert_removed_v6(state: &DaemonState, fib: &RecordingFib, to_b: &[UpdateMessage], ctx: &str) {
    let adj = &state.adj_ribs_in_v6[&a()];
    assert!(adj.get(&p6(ROUTE_V6)).is_none(), "{ctx}: v6 Adj-RIB-In");
    assert!(
        adj.get(&p6(HOLE_V6)).is_none(),
        "{ctx}: v6 blackhole request"
    );
    assert!(
        state.rib.loc_rib_v6.best(&p6(ROUTE_V6)).is_none(),
        "{ctx}: v6 Loc-RIB"
    );
    assert!(
        fib.v6
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, BestPathChange::Withdrawn(n) if *n == p6(ROUTE_V6))),
        "{ctx}: v6 FIB"
    );
    assert_eq!(
        bh6(fib).last(),
        Some(&(p6(HOLE_V6), false)),
        "{ctx}: v6 null route"
    );
    assert!(withdraws_v6(to_b, ROUTE_V6), "{ctx}: v6 peers: {to_b:?}");
    assert!(
        !state.gr.stale_nlri_v6.contains_key(&a()),
        "{ctx}: v6 stale bookkeeping"
    );
}

/// A's IPv4 stale routes are still installed, still marked stale, and awaiting
/// End-of-RIB.
fn assert_kept_v4(state: &DaemonState, fib: &RecordingFib, to_b: &[UpdateMessage], ctx: &str) {
    for prefix in [ROUTE_V4, HOLE_V4] {
        assert_eq!(
            state.adj_ribs_in[&a()]
                .get(&p4(prefix))
                .map(ironbgp_rib::RouteRef::staleness),
            Some(Staleness::GrStale),
            "{ctx}: v4 Adj-RIB-In {prefix}"
        );
        assert!(
            state.gr.stale_nlri[&a()].contains(&p4(prefix)),
            "{ctx}: v4 stale bookkeeping {prefix}"
        );
    }
    assert!(
        state.rib.loc_rib.best(&p4(ROUTE_V4)).is_some(),
        "{ctx}: v4 Loc-RIB"
    );
    assert_eq!(bh4(fib), vec![(p4(HOLE_V4), true)], "{ctx}: v4 null route");
    assert!(!withdraws_v4(to_b, ROUTE_V4), "{ctx}: v4 peers: {to_b:?}");
}

/// IPv6 counterpart of [`assert_kept_v4`].
fn assert_kept_v6(state: &DaemonState, fib: &RecordingFib, to_b: &[UpdateMessage], ctx: &str) {
    for prefix in [ROUTE_V6, HOLE_V6] {
        assert_eq!(
            state.adj_ribs_in_v6[&a()]
                .get(&p6(prefix))
                .map(ironbgp_rib::RouteRef::staleness),
            Some(Staleness::GrStale),
            "{ctx}: v6 Adj-RIB-In {prefix}"
        );
        assert!(
            state.gr.stale_nlri_v6[&a()].contains(&p6(prefix)),
            "{ctx}: v6 stale bookkeeping {prefix}"
        );
    }
    assert!(
        state.rib.loc_rib_v6.best(&p6(ROUTE_V6)).is_some(),
        "{ctx}: v6 Loc-RIB"
    );
    assert_eq!(bh6(fib), vec![(p6(HOLE_V6), true)], "{ctx}: v6 null route");
    assert!(!withdraws_v6(to_b, ROUTE_V6), "{ctx}: v6 peers: {to_b:?}");
}

/// Loses A, brings it back with `gr_caps`, and checks each family against the
/// expectation (`true`: retained until End-of-RIB; `false`: removed at once).
/// A retained family is then followed to its End-of-RIB.
fn check(gr_caps: &[Capability], keep_v4: bool, keep_v6: bool, ctx: &str) {
    let both = [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST];
    check_with(&both, gr_caps, keep_v4, keep_v6, ctx);
}

/// [`check`], with a Multiprotocol capability for each of `mp` only.
fn check_with(mp: &[AfiSafi], gr_caps: &[Capability], keep_v4: bool, keep_v6: bool, ctx: &str) {
    let (mut state, mut receivers, fib) = announced();
    drop_a(&mut state);
    sent_to(&mut state, &mut receivers, PEER_B);

    reestablish_with(&mut state, mp, gr_caps);

    let to_b = sent_to(&mut state, &mut receivers, PEER_B);
    if keep_v4 {
        assert_kept_v4(&state, &fib, &to_b, ctx);
    } else {
        assert_removed_v4(&state, &fib, &to_b, ctx);
    }
    if keep_v6 {
        assert_kept_v6(&state, &fib, &to_b, ctx);
    } else {
        assert_removed_v6(&state, &fib, &to_b, ctx);
    }

    if keep_v4 {
        state.on_route_update(a(), eor_v4());
        let to_b = sent_to(&mut state, &mut receivers, PEER_B);
        assert_removed_v4(&state, &fib, &to_b, &format!("{ctx}, after EoR"));
    }
    if keep_v6 {
        state.on_route_update(a(), eor_v6());
        let to_b = sent_to(&mut state, &mut receivers, PEER_B);
        assert_removed_v6(&state, &fib, &to_b, &format!("{ctx}, after EoR"));
    }
}

/// The §4.2 sentence's third case: "the Graceful Restart Capability is not
/// received in the re-established session at all".
#[test]
fn capability_not_received_removes_both_families() {
    check(&[], false, false, "no capability");
}

/// Every way the newly received capability can describe the two families. A
/// family survives only if it is included and its F bit is set; each family is
/// judged on its own.
#[test]
fn each_family_is_kept_only_when_listed_with_the_f_bit_set() {
    for v4 in EVERY_LISTING {
        for v6 in EVERY_LISTING {
            check(
                &[listing(v4, v6)],
                v4 == Listed::FSet,
                v6 == Listed::FSet,
                &format!("v4={v4:?} v6={v6:?}"),
            );
        }
    }
}

/// RFC 4724 §3: "the receiver of the advertisement MUST ignore all but the
/// last instance of the Graceful Restart Capability."
#[test]
fn only_the_last_capability_instance_decides() {
    let set = listing(Listed::FSet, Listed::FSet);
    let clear = listing(Listed::FClear, Listed::FClear);
    let empty = gr(0, &[]);
    check(&[set.clone(), clear.clone()], false, false, "set, clear");
    check(&[clear, set.clone()], true, true, "clear, set");
    check(&[set.clone(), empty.clone()], false, false, "set, empty");
    check(&[empty, set], true, true, "empty, set");
}

/// RFC 4724 gives no rule for one `<AFI, SAFI>` appearing twice in one
/// capability. This speaker treats forwarding state as preserved only if every
/// entry for the family says so, whatever their order.
#[test]
fn conflicting_entries_for_one_family_remove_its_routes() {
    let v4 = AfiSafi::IPV4_UNICAST;
    let v6 = AfiSafi::IPV6_UNICAST;
    for (first, second) in [(true, false), (false, true), (false, false)] {
        check(
            &[gr(120, &[(v4, first), (v4, second), (v6, true)])],
            false,
            true,
            &format!("v4 entries {first}, {second}"),
        );
        check(
            &[gr(120, &[(v6, first), (v4, true), (v6, second)])],
            true,
            false,
            &format!("v6 entries {first}, {second}"),
        );
    }
    check(
        &[gr(120, &[(v4, true), (v4, true), (v6, true), (v6, true)])],
        true,
        true,
        "agreeing duplicates",
    );
}

/// Issue #315 (ADR-110): a new OPEN that lists both families in Graceful
/// Restart with F set, but not both as Multiprotocol. The families the session
/// negotiated follow from RFC 4760 §8 and RFC 5492 §3 ("If either peer has not
/// advertised it, the capability cannot be used"), and ADR-055 for an OPEN with
/// no Multiprotocol capability. In the others the peer can neither replace a
/// stale route nor send the End-of-RIB that §4.2 ends the retention with, so
/// their stale routes go at once.
#[test]
fn a_family_the_new_session_did_not_negotiate_is_removed() {
    let f_set = [listing(Listed::FSet, Listed::FSet)];
    let v4 = AfiSafi::IPV4_UNICAST;
    let v6 = AfiSafi::IPV6_UNICAST;
    check_with(&[v4], &f_set, true, false, "MP IPv4 only");
    check_with(&[v6], &f_set, false, true, "MP IPv6 only");
    check_with(&[], &f_set, true, false, "no MP: a base BGP-4 speaker");
    check_with(
        &[AfiSafi::IPV6_MULTICAST],
        &f_set,
        false,
        false,
        "MP for neither",
    );
    // Being negotiated is not enough: the F bit still decides.
    check_with(
        &[v4, v6],
        &[listing(Listed::FClear, Listed::FClear)],
        false,
        false,
        "MP for both, F clear",
    );
}

/// The premise of the rule above: an End-of-RIB for a family the session did
/// not negotiate is discarded (ADR-057), so it could never have ended the
/// retention.
/// A later session that negotiates the family again starts from nothing and
/// learns the route afresh.
#[test]
fn a_family_negotiated_again_later_is_learned_afresh() {
    let (mut state, mut receivers, _fib) = announced();
    drop_a(&mut state);
    let f_set = [listing(Listed::FSet, Listed::FSet)];
    reestablish_with(&mut state, &[AfiSafi::IPV4_UNICAST], &f_set);
    // Out of its family, so ignored: nothing comes back by it.
    state.on_route_update(a(), v6_update(ROUTE_V6, &[]));
    state.on_route_update(a(), eor_v6());
    assert!(state.adj_ribs_in_v6[&a()].is_empty());
    assert!(!state.rib.eor_received_v6.contains(&a()));

    drop_a(&mut state);
    reestablish(&mut state, &f_set);
    assert!(state.adj_ribs_in_v6[&a()].is_empty());
    sent_to(&mut state, &mut receivers, PEER_B);
    state.on_route_update(a(), v6_update(ROUTE_V6, &[]));
    let route = state.adj_ribs_in_v6[&a()].get(&p6(ROUTE_V6)).unwrap();
    assert_eq!(route.staleness(), Staleness::Fresh);
    assert!(state.rib.loc_rib_v6.best(&p6(ROUTE_V6)).is_some());
}

/// Where the routes would be kept longest: no stale timer (`stale_route_time =
/// 0`, RFC 8538 §4.1's "option to disable the timer"), and the N bit exchanged,
/// so that a session lost again by a NOTIFICATION does not remove what is
/// stale already. They still go when the session comes back without the family.
#[test]
fn a_family_not_negotiated_is_removed_with_the_timer_disabled_and_the_n_bit() {
    let (mut state, mut receivers, fib) = announced();
    state.config_capabilities =
        build_local_capabilities(LOCAL_AS, 120, LocalRestartBits::RE_ESTABLISHING, None);
    state.set_stale_route_time(a(), StaleRouteTime::from(0));
    let mut n_bit = listing(Listed::FSet, Listed::FSet);
    if let Capability::GracefulRestart { restart_flags, .. } = &mut n_bit {
        *restart_flags = 0x04;
    }
    let lose = |state: &mut DaemonState| {
        let cease = NotificationMessage {
            error: NotificationError::Cease(CeaseError::AdministrativeReset),
            data: vec![],
        };
        state.on_terminated(a(), TerminationReason::Notification(cease), false);
    };
    drop_a(&mut state);
    reestablish(&mut state, std::slice::from_ref(&n_bit));
    lose(&mut state);
    reestablish(&mut state, std::slice::from_ref(&n_bit));
    lose(&mut state);
    sent_to(&mut state, &mut receivers, PEER_B);
    for prefix in [ROUTE_V6, HOLE_V6] {
        let route = state.adj_ribs_in_v6[&a()].get(&p6(prefix));
        let staleness = route.map(ironbgp_rib::RouteRef::staleness);
        assert_eq!(
            staleness,
            Some(Staleness::GrStale),
            "precondition: {prefix}"
        );
    }
    assert_eq!(state.gr.next_stale_deadline(), None, "precondition");

    reestablish_with(&mut state, &[AfiSafi::IPV4_UNICAST], &[n_bit]);

    let to_b = sent_to(&mut state, &mut receivers, PEER_B);
    assert_kept_v4(&state, &fib, &to_b, "negotiated");
    assert_removed_v6(&state, &fib, &to_b, "not negotiated");
}

/// RFC 4724 §3 ties the F bit to its own `<AFI, SAFI>`: an F bit set for
/// multicast says nothing about unicast routes.
#[test]
fn another_safis_f_bit_does_not_preserve_unicast_routes() {
    let multicast = [
        (AfiSafi::IPV4_MULTICAST, true),
        (AfiSafi::IPV6_MULTICAST, true),
    ];
    check(&[gr(120, &multicast)], false, false, "multicast only");
}

/// §4.2 names three conditions for removal and a zero Restart Time is none of
/// them: the families listed with the F bit set stay until End-of-RIB.
#[test]
fn zero_restart_time_does_not_by_itself_remove_preserved_routes() {
    let caps = gr(
        0,
        &[(AfiSafi::IPV4_UNICAST, true), (AfiSafi::IPV6_UNICAST, true)],
    );
    check(&[caps], true, true, "restart time 0, F set");
}

/// RFC 8538 §4: the same rule applies when a NOTIFICATION opened the restart.
#[test]
fn f_bit_clear_removes_routes_retained_after_a_notification() {
    let (mut state, mut receivers, fib) = announced();
    state.config_capabilities =
        build_local_capabilities(LOCAL_AS, 120, LocalRestartBits::RE_ESTABLISHING, None);
    state.on_terminated(a(), TerminationReason::OperatorStop(None), false);
    let n_bit = |preserved| Capability::GracefulRestart {
        restart_flags: 0x04,
        restart_time: 120,
        families: [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST]
            .into_iter()
            .map(|afi_safi| GracefulRestartFamily {
                afi_safi,
                forwarding_preserved: preserved,
            })
            .collect(),
    };
    reestablish(&mut state, &[n_bit(true)]);
    state.on_route_update(a(), v4_update(ROUTE_V4, &[]));
    state.on_route_update(a(), v6_update(ROUTE_V6, &[]));
    state.on_route_update(a(), v4_update(HOLE_V4, &[Community::BLACKHOLE]));
    state.on_route_update(a(), v6_update(HOLE_V6, &[Community::BLACKHOLE]));
    state.on_terminated(
        a(),
        TerminationReason::Notification(NotificationMessage {
            error: NotificationError::Cease(CeaseError::AdministrativeReset),
            data: vec![],
        }),
        false,
    );
    assert!(state.gr.deadlines.contains_key(&a()), "precondition");
    sent_to(&mut state, &mut receivers, PEER_B);

    reestablish(&mut state, &[n_bit(false)]);

    let to_b = sent_to(&mut state, &mut receivers, PEER_B);
    assert_removed_v4(&state, &fib, &to_b, "after NOTIFICATION");
    assert_removed_v6(&state, &fib, &to_b, "after NOTIFICATION");
}

/// B's announcement of the prefixes A holds, with a longer AS_PATH so that A's
/// routes, stale or not, are preferred.
fn announce_alternatives_from_b(state: &mut DaemonState) {
    let path = PathAttribute::AsPath(AsPath::from_sequence(vec![
        Asn::new(AS_B),
        Asn::new(64_900),
    ]));
    state.on_route_update(
        b(),
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                path.clone(),
                PathAttribute::NextHop(RESOLVABLE_V4),
            ],
            announced: vec![p4(ROUTE_V4)],
        },
    );
    state.on_route_update(
        b(),
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                path,
                PathAttribute::MpReachNlri(MpReachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    next_hop: NextHop::V6(RESOLVABLE_V6),
                    prefixes: vec![Prefix::V6(p6(ROUTE_V6))],
                }),
            ],
            announced: vec![],
        },
    );
}

/// Removal happens at once, so the alternative takes over in the Loc-RIB and
/// FIB, the other peers learn it, and the returning peer's initial table
/// already carries it.
#[test]
fn removal_promotes_the_alternative_before_the_initial_table_is_sent() {
    let (mut state, mut receivers, fib) = announced();
    announce_alternatives_from_b(&mut state);
    drop_a(&mut state);
    for peer in [PEER_A, PEER_B, PEER_C] {
        sent_to(&mut state, &mut receivers, peer);
    }

    reestablish(&mut state, &[]);

    let from_b = Some(PeerId::from(b()));
    assert_eq!(
        state.rib.loc_rib.best_peer(&p4(ROUTE_V4)),
        from_b,
        "Loc-RIB v4"
    );
    assert_eq!(
        state.rib.loc_rib_v6.best_peer(&p6(ROUTE_V6)),
        from_b,
        "Loc-RIB v6"
    );
    // B's AS_PATH is the longer one, so a FIB announcement carrying it is B's.
    assert!(
        matches!(
            fib.v4.lock().unwrap().last(),
            Some(BestPathChange::Announced(n, r)) if *n == p4(ROUTE_V4) && r.as_path.path_length() == 2
        ),
        "FIB v4"
    );
    assert!(
        matches!(
            fib.v6.lock().unwrap().last(),
            Some(BestPathChange::Announced(n, r)) if *n == p6(ROUTE_V6) && r.as_path.path_length() == 2
        ),
        "FIB v6"
    );
    for peer in [PEER_A, PEER_C] {
        let sent = sent_to(&mut state, &mut receivers, peer);
        assert!(
            sent.iter().any(|m| m.announced.contains(&p4(ROUTE_V4))),
            "v4 to {peer}: {sent:?}"
        );
        assert!(
            sent.iter().flat_map(|m| &m.attributes).any(|attr| matches!(
                attr,
                PathAttribute::MpReachNlri(r) if r.prefixes.contains(&Prefix::V6(p6(ROUTE_V6)))
            )),
            "v6 to {peer}: {sent:?}"
        );
    }
}

/// The same rule through `run_event_loop` and a real session over loopback TCP:
/// the peer drops the connection and comes back with a new OPEN.
mod real_session {
    use std::net::{IpAddr, Ipv4Addr};

    use ironbgp_session::message::Capability;
    use ironbgp_types::{AfiSafi, Nlri};

    use super::super::session_restart_tests::{Daemon, PeerConn, announce, wait_for};
    use super::gr;

    const PEER_AS: u32 = 65002;
    const PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    async fn connect(daemon: &Daemon, f_bit: bool) -> PeerConn {
        let (stream, _) = daemon.listener.accept().await.unwrap();
        let capabilities = vec![
            Capability::FourByteAsn(PEER_AS),
            gr(120, &[(AfiSafi::IPV4_UNICAST, f_bit)]),
        ];
        PeerConn::handshake_with(stream, capabilities).await
    }

    /// Announces a route, drops the connection, reconnects with the F bit as
    /// given and, without any End-of-RIB, reports whether the route is held.
    async fn route_held_after_restart(f_bit: bool) -> bool {
        let daemon = Daemon::start(None, None).await;
        let prefix: Nlri<Ipv4Addr> = "192.0.2.0/24".parse().unwrap();
        let installed = async || {
            daemon
                .state
                .read()
                .await
                .rib
                .loc_rib
                .best(&prefix)
                .is_some()
        };

        let mut first = connect(&daemon, true).await;
        daemon.wait_until_registered().await;
        first.send(announce(&[[192, 0, 2, 0]])).await;
        wait_for("the route to be installed", installed).await;

        drop(first);
        daemon.wait_until_unregistered().await;
        assert!(installed().await, "retained through the restart window");

        let _second = connect(&daemon, f_bit).await;
        // Registration and the stale-route verdict happen under one write lock.
        daemon.wait_until_registered().await;
        let state = daemon.state.read().await;
        let in_adj_rib_in = state.adj_ribs_in[&PEER].get(&prefix).is_some();
        let in_loc_rib = state.rib.loc_rib.best(&prefix).is_some();
        assert_eq!(in_adj_rib_in, in_loc_rib);
        in_loc_rib
    }

    #[tokio::test]
    async fn reconnecting_with_the_f_bit_clear_removes_the_route() {
        assert!(!route_held_after_restart(false).await);
    }

    #[tokio::test]
    async fn reconnecting_with_the_f_bit_set_keeps_the_route() {
        assert!(route_held_after_restart(true).await);
    }
}
