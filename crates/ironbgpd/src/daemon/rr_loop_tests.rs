// daemon/rr_loop_tests.rs — issues #308 and #356: a route-reflection loop must not leave
// the peer's older route installed, and must not hide the UPDATE's withdrawals.
//
// RFC 4456 §8: "A router that recognizes the ORIGINATOR_ID attribute SHOULD
// ignore a route received with its BGP Identifier as the ORIGINATOR_ID." And:
// "If the local CLUSTER_ID is found in the CLUSTER_LIST, the advertisement
// received SHOULD be ignored."
//
// RFC 4271 §3.1 lists three ways a route is "withdrawn from service", among
// them "(b) a replacement route with the same NLRI can be advertised". A looped
// replacement is still a replacement: the peer no longer offers its older
// route, so that route must leave service.
//
// RFC 4271 §9: "If the UPDATE message contains a non-empty WITHDRAWN ROUTES
// field, the previously advertised routes, whose destinations (expressed as IP
// prefixes) are contained in this field, SHALL be removed from the
// Adj-RIB-In." Nothing there depends on the UPDATE's path attributes.
//
// RFC 7606 does not revise the §8 loop rule: §7.9 / §7.10 only discard the
// attributes from external neighbors and treat a wrong length as malformed.
// The daemon ignores a looped route by treating it as withdrawn (RFC 7606 §2:
// "as though all contained routes had been withdrawn just as if they had been
// listed in the WITHDRAWN ROUTES field (or in the MP_UNREACH_NLRI attribute if
// appropriate) ..., thus causing them to be removed from the Adj-RIB-In"), so
// nothing of the looped route is stored.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use ironbgp_rib::BestPathChange;
use ironbgp_session::message::{
    Capability, GracefulRestartFamily, MpReachNlri, MpUnreachNlri, NotificationError,
    PathAttribute, Prefix, UpdateMessage, UpdateMsgError,
};
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{AfiSafi, AsPath, Asn, NextHop, Nlri, Origin, PeerType};
use tokio::sync::mpsc;

use super::DaemonState;
use super::last_feasible_tests::{n4, n6};
use crate::daemon::tests::{make_rr_state, with_recording_fib};

const LOCAL_AS: u32 = 65001;
const CLUSTER_ID: u32 = 99;
const CLIENT: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const CLIENT_ID: Ipv4Addr = Ipv4Addr::new(2, 2, 2, 2);
const CLIENT_2: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 3);
const CLIENT_2_ID: Ipv4Addr = Ipv4Addr::new(3, 3, 3, 3);
const NON_CLIENT: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 4);
const NON_CLIENT_ID: Ipv4Addr = Ipv4Addr::new(4, 4, 4, 4);

const NEXT_HOP_V4: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const NEXT_HOP_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);

type Receivers = HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Family {
    V4,
    /// IPv4 unicast carried in `MP_REACH_NLRI` / `MP_UNREACH_NLRI`.
    V4Mp,
    V6,
}

const FAMILIES: [Family; 3] = [Family::V4, Family::V4Mp, Family::V6];

/// The two RFC 4456 §8 loop conditions.
#[derive(Clone, Copy, Debug)]
enum Loop {
    /// ORIGINATOR_ID is our BGP Identifier.
    OriginatorId,
    /// Our CLUSTER_ID appears in CLUSTER_LIST, not necessarily first.
    ClusterList,
}

const LOOPS: [Loop; 2] = [Loop::OriginatorId, Loop::ClusterList];

impl Loop {
    fn attribute(self, state: &DaemonState) -> PathAttribute {
        match self {
            Self::OriginatorId => PathAttribute::OriginatorId(state.rib.local_bgp_id),
            Self::ClusterList => PathAttribute::ClusterList(vec![7, CLUSTER_ID]),
        }
    }
}

fn caps() -> [Capability; 3] {
    [
        Capability::FourByteAsn(LOCAL_AS),
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ]
}

fn drain(state: &mut DaemonState, rxs: &mut Receivers) {
    state.flush_pending();
    for rx in rxs.values_mut() {
        while rx.try_recv().is_ok() {}
    }
}

/// A reflector with two clients and one non-client, all Established.
fn rr_setup() -> (DaemonState, Receivers) {
    let (mut state, mut rxs) =
        make_rr_state(LOCAL_AS, CLUSTER_ID, &[CLIENT, CLIENT_2], &[NON_CLIENT]);
    Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::ff".parse().unwrap());
    for (ip, id) in [
        (CLIENT, CLIENT_ID),
        (CLIENT_2, CLIENT_2_ID),
        (NON_CLIENT, NON_CLIENT_ID),
    ] {
        state.on_established(
            IpAddr::V4(ip),
            id,
            PeerType::Internal,
            LOCAL_AS,
            90,
            &caps(),
            None,
        );
    }
    drain(&mut state, &mut rxs);
    (state, rxs)
}

fn n4b() -> Nlri<Ipv4Addr> {
    "198.51.100.0/24".parse().unwrap()
}

fn n6b() -> Nlri<Ipv6Addr> {
    "2001:db8:2::/48".parse().unwrap()
}

fn base_attributes(extra: &[PathAttribute]) -> Vec<PathAttribute> {
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65100)])),
        PathAttribute::LocalPref(100),
    ];
    attributes.extend_from_slice(extra);
    attributes
}

/// An UPDATE in `family`'s fields that withdraws the main prefix if
/// `withdraw`, and announces a prefix if `announce`: the second prefix when it
/// also withdraws, the main one otherwise. Without `announce`, `extra` is the
/// whole attribute list.
fn update(
    family: Family,
    extra: &[PathAttribute],
    withdraw: bool,
    announce: bool,
) -> UpdateMessage {
    let (w4, a4, w6, a6) = if withdraw {
        (n4(), n4b(), n6(), n6b())
    } else {
        (n4(), n4(), n6(), n6())
    };
    let mut attributes = if announce {
        base_attributes(extra)
    } else {
        extra.to_vec()
    };
    let mut withdrawn = vec![];
    let mut announced = vec![];
    match family {
        Family::V4 => {
            if withdraw {
                withdrawn.push(w4);
            }
            if announce {
                attributes.push(PathAttribute::NextHop(NEXT_HOP_V4));
                announced.push(a4);
            }
        }
        Family::V4Mp => {
            if withdraw {
                attributes.push(PathAttribute::MpUnreachNlri(MpUnreachNlri {
                    afi_safi: AfiSafi::IPV4_UNICAST,
                    prefixes: vec![Prefix::V4(w4)],
                }));
            }
            if announce {
                attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
                    afi_safi: AfiSafi::IPV4_UNICAST,
                    next_hop: NextHop::V4(NEXT_HOP_V4),
                    prefixes: vec![Prefix::V4(a4)],
                }));
            }
        }
        Family::V6 => {
            if withdraw {
                attributes.push(PathAttribute::MpUnreachNlri(MpUnreachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    prefixes: vec![Prefix::V6(w6)],
                }));
            }
            if announce {
                attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    next_hop: NextHop::V6(NEXT_HOP_V6),
                    prefixes: vec![Prefix::V6(a6)],
                }));
            }
        }
    }
    UpdateMessage {
        withdrawn,
        attributes,
        announced,
    }
}

/// Announces the main prefix in `family` with `extra` attributes.
fn announce(family: Family, extra: &[PathAttribute]) -> UpdateMessage {
    update(family, extra, false, true)
}

fn names(msg: &UpdateMessage, family: Family, withdrawn: bool) -> bool {
    match (family, withdrawn) {
        (Family::V4 | Family::V4Mp, false) => msg.announced.contains(&n4()),
        (Family::V4 | Family::V4Mp, true) => msg.withdrawn.contains(&n4()),
        (Family::V6, false) => msg.attributes.iter().any(|a| {
            matches!(a, PathAttribute::MpReachNlri(mp) if mp.prefixes.contains(&Prefix::V6(n6())))
        }),
        (Family::V6, true) => msg.attributes.iter().any(|a| {
            matches!(a, PathAttribute::MpUnreachNlri(mp) if mp.prefixes.contains(&Prefix::V6(n6())))
        }),
    }
}

fn sent_to(state: &mut DaemonState, rxs: &mut Receivers, peer: Ipv4Addr) -> Vec<UpdateMessage> {
    state.flush_pending();
    let rx = rxs.get_mut(&IpAddr::V4(peer)).unwrap();
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn in_adj_rib_in(state: &DaemonState, source: Ipv4Addr, family: Family) -> bool {
    let source = IpAddr::V4(source);
    match family {
        Family::V4 | Family::V4Mp => state.adj_ribs_in[&source].get(&n4()).is_some(),
        Family::V6 => state.adj_ribs_in_v6[&source].get(&n6()).is_some(),
    }
}

/// The BGP Identifier of the peer whose route is the Loc-RIB best for the main
/// prefix.
fn best_source(state: &DaemonState, family: Family) -> Option<Ipv4Addr> {
    match family {
        Family::V4 | Family::V4Mp => state
            .rib
            .loc_rib
            .best(&n4())
            .map(|r| r.peer_bgp_id().unwrap()),
        Family::V6 => state
            .rib
            .loc_rib_v6
            .best(&n6())
            .map(|r| r.peer_bgp_id().unwrap()),
    }
}

/// The FIB changes recorded for `family`, as (prefix is the main one,
/// `true` for an install).
fn fib_changes(fib: &crate::daemon::tests::RecordingFib, family: Family) -> Vec<(bool, bool)> {
    match family {
        Family::V4 | Family::V4Mp => fib
            .v4_changes()
            .into_iter()
            .map(|c| match c {
                BestPathChange::Announced(nlri, _) => (nlri == n4(), true),
                BestPathChange::Withdrawn(nlri) => (nlri == n4(), false),
                BestPathChange::Unchanged => unreachable!("not recorded"),
            })
            .collect(),
        Family::V6 => fib
            .v6
            .lock()
            .unwrap()
            .iter()
            .map(|c| match c {
                BestPathChange::Announced(nlri, _) => (*nlri == n6(), true),
                BestPathChange::Withdrawn(nlri) => (*nlri == n6(), false),
                BestPathChange::Unchanged => unreachable!("not recorded"),
            })
            .collect(),
    }
}

fn clear_fib(fib: &crate::daemon::tests::RecordingFib) {
    fib.v4.lock().unwrap().clear();
    fib.v6.lock().unwrap().clear();
}

// ── The looped replacement of the sole best route ───────────────────────────

/// CLIENT's route is the only one, so it is selected, installed and reflected.
/// CLIENT's looped replacement leaves it nothing usable (RFC 4271 §3.1 (b);
/// RFC 4456 §8), so the prefix leaves the Adj-RIB-In, the Loc-RIB and the
/// FIB, and every peer that was sent it gets a withdrawal (RFC 4271 §9.2:
/// "newly unfeasible routes for which there is no replacement route SHALL be
/// advertised"). No NOTIFICATION: RFC 4456 §8 says ignore, not reset.
#[test]
fn looped_replacement_of_the_sole_best_route_withdraws_it() {
    for family in FAMILIES {
        for kind in LOOPS {
            let (mut state, mut rxs) = rr_setup();
            let fib = with_recording_fib(&mut state);
            state.on_route_update(IpAddr::V4(CLIENT), announce(family, &[]));
            for observer in [CLIENT_2, NON_CLIENT] {
                let to = sent_to(&mut state, &mut rxs, observer);
                assert!(to.iter().any(|m| names(m, family, false)), "{family:?}");
            }
            clear_fib(&fib);

            let looped = announce(family, &[kind.attribute(&state)]);
            let notification = state.on_route_update(IpAddr::V4(CLIENT), looped);

            let case = format!("{family:?} {kind:?}");
            assert!(notification.is_none(), "{case}: {notification:?}");
            assert!(!in_adj_rib_in(&state, CLIENT, family), "{case}: Adj-RIB-In");
            assert_eq!(best_source(&state, family), None, "{case}: Loc-RIB");
            assert_eq!(
                fib_changes(&fib, family),
                vec![(true, false)],
                "{case}: FIB"
            );
            for observer in [CLIENT_2, NON_CLIENT] {
                let to = sent_to(&mut state, &mut rxs, observer);
                assert!(
                    to.iter().any(|m| names(m, family, true))
                        && !to.iter().any(|m| names(m, family, false)),
                    "{case}: {observer} must get only a withdrawal, got {to:?}"
                );
            }
        }
    }
}

// ── Another peer's route takes over ─────────────────────────────────────────

/// CLIENT and CLIENT_2 both announce; CLIENT wins on BGP Identifier (RFC 4271
/// §9.1.2.2 (f)). CLIENT's looped replacement removes its route, so Phase 2
/// selects CLIENT_2's (§9.1.2), the FIB installs it, and NON_CLIENT is sent the
/// replacement, never a withdrawal (§9.2: there is a replacement route).
#[test]
fn looped_replacement_lets_another_peers_route_take_over() {
    for family in FAMILIES {
        for kind in LOOPS {
            let (mut state, mut rxs) = rr_setup();
            let fib = with_recording_fib(&mut state);
            state.on_route_update(IpAddr::V4(CLIENT), announce(family, &[]));
            state.on_route_update(IpAddr::V4(CLIENT_2), announce(family, &[]));
            assert_eq!(best_source(&state, family), Some(CLIENT_ID));
            drain(&mut state, &mut rxs);
            clear_fib(&fib);

            let looped = announce(family, &[kind.attribute(&state)]);
            let notification = state.on_route_update(IpAddr::V4(CLIENT), looped);

            let case = format!("{family:?} {kind:?}");
            assert!(notification.is_none(), "{case}: {notification:?}");
            assert!(!in_adj_rib_in(&state, CLIENT, family), "{case}: Adj-RIB-In");
            assert_eq!(
                best_source(&state, family),
                Some(CLIENT_2_ID),
                "{case}: Loc-RIB"
            );
            assert_eq!(fib_changes(&fib, family), vec![(true, true)], "{case}: FIB");
            let to = sent_to(&mut state, &mut rxs, NON_CLIENT);
            assert!(
                to.iter().any(|m| names(m, family, false))
                    && !to.iter().any(|m| names(m, family, true)),
                "{case}: NON_CLIENT must get the replacement only, got {to:?}"
            );
            let reflected = to.iter().find(|m| names(m, family, false)).unwrap();
            assert!(
                reflected
                    .attributes
                    .contains(&PathAttribute::OriginatorId(CLIENT_2_ID)),
                "{case}: RFC 4456 §8: ORIGINATOR_ID is the new route's originator"
            );
        }
    }
}

// ── No earlier route ────────────────────────────────────────────────────────

/// A looped announcement with nothing to replace changes nothing and sends
/// nothing (RFC 4456 §8: "SHOULD be ignored").
#[test]
fn looped_announcement_without_an_earlier_route_changes_nothing() {
    for family in FAMILIES {
        for kind in LOOPS {
            let (mut state, mut rxs) = rr_setup();
            let fib = with_recording_fib(&mut state);

            let looped = announce(family, &[kind.attribute(&state)]);
            let notification = state.on_route_update(IpAddr::V4(CLIENT), looped);

            let case = format!("{family:?} {kind:?}");
            assert!(notification.is_none(), "{case}: {notification:?}");
            assert!(!in_adj_rib_in(&state, CLIENT, family), "{case}");
            assert_eq!(best_source(&state, family), None, "{case}");
            assert!(fib_changes(&fib, family).is_empty(), "{case}");
            for observer in [CLIENT_2, NON_CLIENT] {
                let to = sent_to(&mut state, &mut rxs, observer);
                assert!(to.is_empty(), "{case}: {observer} got {to:?}");
            }
        }
    }
}

// ── Withdrawals in a looped UPDATE ──────────────────────────────────────────

/// RFC 4271 §9: withdrawn routes "SHALL be removed from the Adj-RIB-In",
/// whatever the UPDATE's attributes. CLIENT withdraws the main prefix and, in
/// the same looped UPDATE, announces a second one: the withdrawal is applied
/// and propagated, the looped announcement is not installed.
#[test]
fn withdrawal_in_a_looped_update_is_applied() {
    for family in FAMILIES {
        for kind in LOOPS {
            let (mut state, mut rxs) = rr_setup();
            state.on_route_update(IpAddr::V4(CLIENT), announce(family, &[]));
            drain(&mut state, &mut rxs);

            let looped = update(family, &[kind.attribute(&state)], true, true);
            let notification = state.on_route_update(IpAddr::V4(CLIENT), looped);

            let case = format!("{family:?} {kind:?}");
            assert!(notification.is_none(), "{case}: {notification:?}");
            assert!(!in_adj_rib_in(&state, CLIENT, family), "{case}: withdrawn");
            assert_eq!(best_source(&state, family), None, "{case}");
            let second_installed = match family {
                Family::V4 | Family::V4Mp => {
                    state.adj_ribs_in[&IpAddr::V4(CLIENT)].get(&n4b()).is_some()
                        || state.rib.loc_rib.best(&n4b()).is_some()
                }
                Family::V6 => {
                    state.adj_ribs_in_v6[&IpAddr::V4(CLIENT)]
                        .get(&n6b())
                        .is_some()
                        || state.rib.loc_rib_v6.best(&n6b()).is_some()
                }
            };
            assert!(
                !second_installed,
                "{case}: RFC 4456 §8: looped route ignored"
            );
            let to = sent_to(&mut state, &mut rxs, CLIENT_2);
            assert!(
                to.iter().any(|m| names(m, family, true)),
                "{case}: CLIENT_2 must get the withdrawal, got {to:?}"
            );
        }
    }
}

/// An UPDATE that only withdraws, but carries looped reflection attributes
/// (with ORIGIN and AS_PATH, so it is well formed), announces no route for
/// RFC 4456 §8 to ignore. Its withdrawal is applied (RFC 4271 §9).
#[test]
fn withdraw_only_update_with_looped_attributes_is_applied() {
    for family in FAMILIES {
        for kind in LOOPS {
            let (mut state, mut rxs) = rr_setup();
            state.on_route_update(IpAddr::V4(CLIENT), announce(family, &[]));
            drain(&mut state, &mut rxs);

            let attrs = base_attributes(&[kind.attribute(&state)]);
            let withdraw_only = update(family, &attrs, true, false);
            let notification = state.on_route_update(IpAddr::V4(CLIENT), withdraw_only);

            let case = format!("{family:?} {kind:?}");
            assert!(notification.is_none(), "{case}: {notification:?}");
            assert!(!in_adj_rib_in(&state, CLIENT, family), "{case}");
            assert_eq!(best_source(&state, family), None, "{case}");
            let to = sent_to(&mut state, &mut rxs, CLIENT_2);
            assert!(to.iter().any(|m| names(m, family, true)), "{case}: {to:?}");
        }
    }
}

/// RFC 7606 §5.2: an UPDATE that "does contain path attributes other than
/// MP_UNREACH_NLRI and doesn't encode any reachable NLRI" and has an attribute
/// error (here a missing ORIGIN, §3(d)) is a session reset. The loop check
/// must not hide that: with no route announced there is nothing for it to
/// ignore.
#[test]
fn looped_attributes_without_nlri_or_origin_still_reset_the_session() {
    for family in FAMILIES {
        for kind in LOOPS {
            let (mut state, _rxs) = rr_setup();
            let withdraw_only = update(family, &[kind.attribute(&state)], true, false);

            let notification = state
                .on_route_update(IpAddr::V4(CLIENT), withdraw_only)
                .unwrap_or_else(|| panic!("{family:?} {kind:?}: reset expected"));

            assert_eq!(
                notification.error,
                NotificationError::UpdateMessage(UpdateMsgError::MissingWellKnownAttribute)
            );
            assert_eq!(notification.data, vec![1], "ORIGIN type code");
        }
    }
}

/// A later eligible announcement from the same peer is installed as usual:
/// the loop left no state behind.
#[test]
fn eligible_announcement_after_a_looped_one_is_installed() {
    for family in FAMILIES {
        for kind in LOOPS {
            let (mut state, mut rxs) = rr_setup();
            state.on_route_update(IpAddr::V4(CLIENT), announce(family, &[]));
            let looped = announce(family, &[kind.attribute(&state)]);
            state.on_route_update(IpAddr::V4(CLIENT), looped);
            drain(&mut state, &mut rxs);

            state.on_route_update(IpAddr::V4(CLIENT), announce(family, &[]));

            let case = format!("{family:?} {kind:?}");
            assert!(in_adj_rib_in(&state, CLIENT, family), "{case}");
            assert_eq!(best_source(&state, family), Some(CLIENT_ID), "{case}");
            let to = sent_to(&mut state, &mut rxs, CLIENT_2);
            assert!(to.iter().any(|m| names(m, family, false)), "{case}: {to:?}");
        }
    }
}

// ── A speaker with no clients (issue #356) ──────────────────────────────────
//
// §8 gives the two checks to different routers. ORIGINATOR_ID: "A router that
// recognizes the ORIGINATOR_ID attribute SHOULD ignore a route received with
// its BGP Identifier as the ORIGINATOR_ID", so any internal speaker, a
// reflector's client included. CLUSTER_LIST: "Using this attribute an RR can
// identify if the routing information has looped back to the same cluster", so
// a reflector only.

/// A plain iBGP speaker: internal sessions to `CLIENT` and `CLIENT_2` (here
/// two reflectors that serve it), and no client of its own. `cluster_id` is
/// set, to show that the setting alone makes no reflector.
fn plain_setup(peer_type: PeerType, remote_as: u32) -> (DaemonState, Receivers) {
    let (mut state, mut rxs) = make_rr_state(LOCAL_AS, CLUSTER_ID, &[], &[CLIENT, CLIENT_2]);
    assert!(state.rib.rr_clients.is_empty(), "premise: not a reflector");
    Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::ff".parse().unwrap());
    let caps = [
        Capability::FourByteAsn(remote_as),
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    for (ip, id) in [(CLIENT, CLIENT_ID), (CLIENT_2, CLIENT_2_ID)] {
        state.on_established(IpAddr::V4(ip), id, peer_type, remote_as, 90, &caps, None);
    }
    drain(&mut state, &mut rxs);
    (state, rxs)
}

/// Our own route comes back from a reflector. It is never stored or selected,
/// and it still replaces the reflector's older route for the prefix (RFC 4271
/// §3.1 (b)): the other reflector's route takes over, or, with no other, the
/// prefix leaves the FIB. §8 says ignore, so no NOTIFICATION.
#[test]
fn a_speaker_without_clients_ignores_a_route_it_originated() {
    for family in FAMILIES {
        for other_reflector in [false, true] {
            let case = format!("{family:?} other_reflector={other_reflector}");
            let (mut state, _rxs) = plain_setup(PeerType::Internal, LOCAL_AS);
            let fib = with_recording_fib(&mut state);
            state.on_route_update(IpAddr::V4(CLIENT), announce(family, &[]));
            if other_reflector {
                state.on_route_update(IpAddr::V4(CLIENT_2), announce(family, &[]));
            }
            assert_eq!(best_source(&state, family), Some(CLIENT_ID), "{case}");
            clear_fib(&fib);

            let looped = announce(family, &[Loop::OriginatorId.attribute(&state)]);
            let notification = state.on_route_update(IpAddr::V4(CLIENT), looped);

            assert!(notification.is_none(), "{case}: {notification:?}");
            assert!(!in_adj_rib_in(&state, CLIENT, family), "{case}: Adj-RIB-In");
            assert_eq!(
                best_source(&state, family),
                other_reflector.then_some(CLIENT_2_ID),
                "{case}: Loc-RIB"
            );
            assert_eq!(
                fib_changes(&fib, family),
                vec![(true, other_reflector)],
                "{case}: FIB"
            );
        }
    }
}

/// RFC 4271 §9: the withdrawals of a looped UPDATE stand on their own.
#[test]
fn a_speaker_without_clients_applies_the_withdrawal_in_a_looped_update() {
    for family in FAMILIES {
        let (mut state, _rxs) = plain_setup(PeerType::Internal, LOCAL_AS);
        let fib = with_recording_fib(&mut state);
        state.on_route_update(IpAddr::V4(CLIENT), announce(family, &[]));
        clear_fib(&fib);

        // Withdraws the main prefix, announces the second one.
        let looped = update(family, &[Loop::OriginatorId.attribute(&state)], true, true);
        let notification = state.on_route_update(IpAddr::V4(CLIENT), looped);

        assert!(notification.is_none(), "{family:?}: {notification:?}");
        assert_eq!(best_source(&state, family), None, "{family:?}");
        // The main prefix is removed, and the second is never installed.
        assert_eq!(fib_changes(&fib, family), vec![(true, false)], "{family:?}");
    }
}

/// Reflected routes that did not start here are what a client's sessions
/// carry: another router's ORIGINATOR_ID is no loop, and neither is a
/// CLUSTER_LIST naming our configured CLUSTER_ID or our BGP Identifier (the
/// default CLUSTER_ID, §7), because a speaker that reflects nothing is not
/// "an RR" and is in no cluster of its own.
#[test]
fn a_speaker_without_clients_keeps_every_other_reflected_route() {
    for family in FAMILIES {
        let (mut state, _rxs) = plain_setup(PeerType::Internal, LOCAL_AS);
        let default_cluster_id = u32::from(state.rib.local_bgp_id);
        let reflected = announce(
            family,
            &[
                PathAttribute::OriginatorId(NON_CLIENT_ID),
                PathAttribute::ClusterList(vec![7, CLUSTER_ID, default_cluster_id]),
            ],
        );

        let notification = state.on_route_update(IpAddr::V4(CLIENT), reflected);

        assert!(notification.is_none(), "{family:?}: {notification:?}");
        assert!(in_adj_rib_in(&state, CLIENT, family), "{family:?}");
        assert_eq!(best_source(&state, family), Some(CLIENT_ID), "{family:?}");
    }
}

/// RFC 7606 §7.9: "if the ORIGINATOR_ID attribute is received from an external
/// neighbor, it SHALL be discarded using the approach of "attribute discard"",
/// so the route itself stays: an external peer cannot make us ignore a route by
/// adding our BGP Identifier to it.
#[test]
fn our_originator_id_from_an_external_peer_is_no_loop() {
    const NEIGHBOR_AS: u32 = 65100; // the first AS in `base_attributes`
    for family in FAMILIES {
        let (mut state, _rxs) = plain_setup(PeerType::External, NEIGHBOR_AS);
        let route = announce(family, &[Loop::OriginatorId.attribute(&state)]);

        let notification = state.on_route_update(IpAddr::V4(CLIENT), route);

        assert!(notification.is_none(), "{family:?}: {notification:?}");
        assert_eq!(best_source(&state, family), Some(CLIENT_ID), "{family:?}");
    }
}

// ── Graceful Restart: a looped refresh of a stale route ─────────────────────

/// CLIENT's capabilities with RFC 4724 §3 Graceful Restart for both unicast
/// families, Forwarding State set, so its routes are kept until End-of-RIB.
fn gr_caps() -> Vec<Capability> {
    let mut caps = caps().to_vec();
    caps.push(Capability::GracefulRestart {
        restart_flags: 0,
        restart_time: 120,
        families: vec![
            GracefulRestartFamily {
                afi_safi: AfiSafi::IPV4_UNICAST,
                forwarding_preserved: true,
            },
            GracefulRestartFamily {
                afi_safi: AfiSafi::IPV6_UNICAST,
                forwarding_preserved: true,
            },
        ],
    });
    caps
}

/// RFC 4724 §2: "For the IPv4 unicast address family, the End-of-RIB marker
/// is an UPDATE message with the minimum length [BGP-4]. For any other
/// address family, it is an UPDATE message that contains only the
/// MP_UNREACH_NLRI attribute [BGP-MP] with no withdrawn routes for that
/// <AFI, SAFI>." IPv4 unicast carried in MP_REACH_NLRI is still IPv4 unicast,
/// so its marker is the minimum-length UPDATE.
fn end_of_rib(family: Family) -> UpdateMessage {
    let attributes = match family {
        Family::V4 | Family::V4Mp => vec![],
        Family::V6 => vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            prefixes: vec![],
        })],
    };
    UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced: vec![],
    }
}

/// CLIENT's session drops uncleanly and comes back with Forwarding State set,
/// so its route is retained and marked stale, awaiting End-of-RIB (RFC 4724
/// §4.2: "MUST retain the routes ... and MUST mark them as stale"). CLIENT's
/// first UPDATE for the prefix is looped.
///
/// RFC 4724 §4.2: "The Receiving Speaker MUST replace the stale routes by the
/// routing updates received from the peer." The looped UPDATE is such a
/// replacement (RFC 4271 §3.1 (b)), and RFC 4456 §8 says to ignore the looped
/// route, so the stale route leaves service at once, as outside GR: out of the
/// Adj-RIB-In, the Loc-RIB and the FIB, withdrawn from the other peers.
///
/// §4.2 then has End-of-RIB "immediately remove any routes from the peer that
/// are still marked as stale for that address family". None is left, so the
/// marker changes nothing: no FIB change and no UPDATE to any peer. (RFC 8538
/// §4.1 amends §4.2's consecutive-restart and stale-timer sentences, not these
/// two.)
#[test]
fn looped_refresh_of_a_stale_route_withdraws_it_and_end_of_rib_changes_nothing() {
    for family in FAMILIES {
        for kind in LOOPS {
            let case = format!("{family:?} {kind:?}");
            let (mut state, mut rxs) = rr_setup();
            let fib = with_recording_fib(&mut state);
            let client = IpAddr::V4(CLIENT);
            state.on_established(
                client,
                CLIENT_ID,
                PeerType::Internal,
                LOCAL_AS,
                90,
                &gr_caps(),
                None,
            );
            state.on_route_update(client, announce(family, &[]));
            state.on_terminated(client, TerminationReason::Unclean, false);
            assert!(in_adj_rib_in(&state, CLIENT, family), "{case}: retained");
            assert_eq!(best_source(&state, family), Some(CLIENT_ID), "{case}");
            state.on_established(
                client,
                CLIENT_ID,
                PeerType::Internal,
                LOCAL_AS,
                90,
                &gr_caps(),
                None,
            );
            let awaiting_end_of_rib = match family {
                Family::V4 | Family::V4Mp => state
                    .gr
                    .stale_nlri
                    .get(&client)
                    .is_some_and(|s| s.contains(&n4())),
                Family::V6 => state
                    .gr
                    .stale_nlri_v6
                    .get(&client)
                    .is_some_and(|s| s.contains(&n6())),
            };
            assert!(awaiting_end_of_rib, "{case}: stale, awaiting End-of-RIB");
            drain(&mut state, &mut rxs);
            clear_fib(&fib);

            let looped = announce(family, &[kind.attribute(&state)]);
            let notification = state.on_route_update(client, looped);

            assert!(notification.is_none(), "{case}: {notification:?}");
            assert!(!in_adj_rib_in(&state, CLIENT, family), "{case}: Adj-RIB-In");
            assert_eq!(best_source(&state, family), None, "{case}: Loc-RIB");
            assert_eq!(
                fib_changes(&fib, family),
                vec![(true, false)],
                "{case}: FIB"
            );
            for observer in [CLIENT_2, NON_CLIENT] {
                let to = sent_to(&mut state, &mut rxs, observer);
                assert!(
                    to.iter().any(|m| names(m, family, true))
                        && !to.iter().any(|m| names(m, family, false)),
                    "{case}: {observer} must get only a withdrawal, got {to:?}"
                );
            }
            drain(&mut state, &mut rxs);
            clear_fib(&fib);

            let notification = state.on_route_update(client, end_of_rib(family));

            assert!(notification.is_none(), "{case}: {notification:?}");
            assert!(fib.v4_changes().is_empty(), "{case}: End-of-RIB, FIB v4");
            assert!(
                fib.v6.lock().unwrap().is_empty(),
                "{case}: End-of-RIB, FIB v6"
            );
            for peer in [CLIENT, CLIENT_2, NON_CLIENT] {
                let to = sent_to(&mut state, &mut rxs, peer);
                assert!(to.is_empty(), "{case}: End-of-RIB sent {peer} {to:?}");
            }
            assert!(!in_adj_rib_in(&state, CLIENT, family), "{case}");
            assert_eq!(best_source(&state, family), None, "{case}");
        }
    }
}
