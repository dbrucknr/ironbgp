//! The Loc-RIB's peer index through the daemon (ADR-105): a removed peer's
//! slot is given to a peer that announces later, and the tie-breakers that
//! read peer identity read the peer's, not its slot's.
//!
//! Expected results are from RFC 4271 §9.1.2.2: of otherwise equal routes,
//! (f) the one from the peer with the lowest BGP Identifier wins, then (g)
//! the one from the lowest peer address. The peers are chosen so that the
//! order they are given slots in (first to announce, first) is the reverse
//! of both orders.

use std::net::{IpAddr, Ipv4Addr};

use ironbgp_rib::PeerId;
use ironbgp_session::message::{PathAttribute, UpdateMessage};
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{AsPath, AsPathSegment, Asn, Nlri, Origin, PeerType};

use super::DaemonState;
use super::last_feasible_tests::FixedOracle;

const LOCAL_AS: u32 = 64512;
/// Peer address, AS. Slots are given in the order peers announce: A first.
const A: (Ipv4Addr, u32) = (Ipv4Addr::new(192, 0, 2, 9), 64601);
const B: (Ipv4Addr, u32) = (Ipv4Addr::new(192, 0, 2, 1), 64602);
const C: (Ipv4Addr, u32) = (Ipv4Addr::new(192, 0, 2, 5), 64603);

fn prefix() -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::new(198, 51, 100, 0), 24).unwrap()
}

/// The same route from every peer bar the neighbouring AS: one AS long,
/// IGP origin, no MED, so (a) to (e) tie (MED is compared only between
/// routes from one neighbouring AS, and these are eBGP).
fn announce(peer: (Ipv4Addr, u32)) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_segments(vec![AsPathSegment::Sequence(vec![
                Asn::new(peer.1),
            ])])),
            PathAttribute::NextHop(peer.0),
        ],
        announced: vec![prefix()],
    }
}

fn withdraw() -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![prefix()],
        attributes: vec![],
        announced: vec![],
    }
}

/// A daemon with A, B and C configured and established; `bgp_id` gives
/// each peer's BGP Identifier.
fn daemon(bgp_id: impl Fn(Ipv4Addr) -> Ipv4Addr) -> DaemonState {
    let peers = [A, B, C].map(|(a, asn)| (IpAddr::V4(a), asn));
    let (mut state, receivers) = crate::daemon::tests::make_state(LOCAL_AS, &peers);
    // The receivers are dropped: nothing sent is looked at here.
    drop(receivers);
    state.set_oracles(FixedOracle, FixedOracle);
    for (addr, asn) in [A, B, C] {
        state.on_established(
            IpAddr::V4(addr),
            bgp_id(addr),
            PeerType::External,
            asn,
            90,
            &[],
            None,
        );
    }
    state
}

fn best(state: &DaemonState) -> Option<Ipv4Addr> {
    state
        .rib
        .loc_rib
        .best_peer(&prefix())
        .map(|p| match p.ip() {
            IpAddr::V4(a) => a,
            IpAddr::V6(_) => unreachable!("IPv4 peers"),
        })
}

fn audit(state: &DaemonState) {
    state.check_loc_ribs(0);
    assert_eq!(state.rib.loc_rib.consistency(), Ok(()));
}

/// A takes slot 0 and B slot 1; A is removed and C, announcing next, is
/// given slot 0. Each time the lowest BGP Identifier wins (f), and the
/// candidate C stored in A's old slot is C's, never A's.
#[test]
fn a_removed_peers_slot_goes_to_the_next_peer_and_ties_follow_identity() {
    // BGP Identifier = peer address: A highest, B lowest.
    let mut state = daemon(|a| a);
    state.on_route_update(IpAddr::V4(A.0), announce(A));
    state.on_route_update(IpAddr::V4(B.0), announce(B));
    assert_eq!(best(&state), Some(B.0), "(f): B's identifier is lowest");
    assert_eq!(state.rib.loc_rib.peer_slots(), (2, 2));
    audit(&state);

    // As at removal (`DaemonCommand::RemovePeer`): the session's hard stop
    // ends it, its Terminated withdraws the routes, then the peer goes.
    state.on_terminated(IpAddr::V4(A.0), TerminationReason::OperatorStop(None), true);
    assert!(state.remove_peer(IpAddr::V4(A.0)));
    assert_eq!(state.rib.loc_rib.peer_slots(), (1, 2), "A's slot is free");
    assert_eq!(
        state
            .rib
            .loc_rib
            .candidate_count(&PeerId::from(IpAddr::V4(A.0))),
        0
    );
    audit(&state);

    state.on_route_update(IpAddr::V4(C.0), announce(C));
    assert_eq!(
        state.rib.loc_rib.peer_slots(),
        (2, 2),
        "C reuses A's slot: no new one"
    );
    assert_eq!(best(&state), Some(B.0), "(f): B's identifier is below C's");
    let candidates: Vec<PeerId> = state
        .rib
        .loc_rib
        .candidates(&prefix())
        .unwrap()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    assert!(
        candidates.contains(&PeerId::from(IpAddr::V4(C.0)))
            && !candidates.contains(&PeerId::from(IpAddr::V4(A.0))),
        "the reused slot names C: {candidates:?}"
    );
    audit(&state);

    state.on_route_update(IpAddr::V4(B.0), withdraw());
    assert_eq!(best(&state), Some(C.0), "C's is the only candidate left");
    assert_eq!(state.rib.loc_rib.peer_slots(), (1, 2));
    audit(&state);
}

/// Equal BGP Identifiers (f) leave the peer address (g): the lowest wins,
/// whatever slot it holds.
#[test]
fn equal_identifiers_fall_to_the_lowest_peer_address() {
    let mut state = daemon(|_| Ipv4Addr::new(10, 0, 0, 1));
    state.on_route_update(IpAddr::V4(A.0), announce(A));
    state.on_route_update(IpAddr::V4(C.0), announce(C));
    assert_eq!(best(&state), Some(C.0), "(g): C's address is below A's");
    state.on_route_update(IpAddr::V4(B.0), announce(B));
    assert_eq!(best(&state), Some(B.0), "(g): B's address is lowest");
    state.on_route_update(IpAddr::V4(B.0), withdraw());
    assert_eq!(best(&state), Some(C.0));
    audit(&state);
}

/// Negative control for the invariants check the heartbeat runs: a Loc-RIB
/// whose peer slots disagree with its candidates fails it.
#[test]
#[should_panic(expected = "invariant violated")]
fn the_loc_rib_check_fails_for_a_slot_count_out_of_step() {
    let mut state = daemon(|a| a);
    state.on_route_update(IpAddr::V4(A.0), announce(A));
    std::sync::Arc::make_mut(&mut state.rib)
        .loc_rib
        .corrupt_peer_slot_for_test(&PeerId::from(IpAddr::V4(A.0)));
    state.check_loc_ribs(0);
}

/// The originated-route sets match the local-origin candidates through
/// origination and withdrawal; the check fails for a set entry with no
/// candidate behind it (negative control).
#[test]
fn the_originated_sets_follow_the_local_candidates() {
    use ironbgp_rib::RouteBuilder;
    use ironbgp_types::{NextHop, PeerType};
    let mut state = daemon(|a| a);
    let route = |n: u8| {
        RouteBuilder::new(
            Nlri::new(Ipv4Addr::new(203, 0, 113, n), 32).unwrap(),
            Origin::Igp,
            AsPath::new(),
        )
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 66)))
        .peer_type(PeerType::Local)
        .build()
    };
    state.originate_route(route(1));
    state.originate_route(route(2));
    state.check_originated_routes(0);
    state.withdraw_originated_routes(&[Nlri::new(Ipv4Addr::new(203, 0, 113, 1), 32).unwrap()]);
    state.check_originated_routes(0);

    // A local candidate the set does not name: every set entry has its
    // candidate, but the counts differ.
    let mut extra = daemon(|a| a);
    extra.originate_route(route(2));
    let _ = extra.rib_insert_v4(PeerId::from(super::LOCAL_ORIGIN_PEER), route(7));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        extra.check_originated_routes(1);
    }));
    assert!(
        caught.is_err(),
        "a local candidate the set misses is reported"
    );

    // A set entry with no candidate behind it.
    std::sync::Arc::make_mut(&mut state.rib)
        .originated_routes
        .insert(Nlri::new(Ipv4Addr::new(203, 0, 113, 9), 32).unwrap());
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.check_originated_routes(0);
    }));
    assert!(caught.is_err(), "a set entry with no candidate is reported");
    // And by a bounded slice, on a tick that is not a full check's.
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.check_originated_routes(1);
    }));
    assert!(caught.is_err(), "a slice reports it too");
}
