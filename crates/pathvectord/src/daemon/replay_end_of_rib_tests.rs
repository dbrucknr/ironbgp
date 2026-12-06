// daemon/replay_end_of_rib_tests.rs — issue #282, ADR-062: End-of-RIB is
// never sent for an originated table the controller has not declared
// complete, whatever started the session.
//
// Expected behaviour, from the RFC text (rfc-editor.org), not from the code:
//
// - RFC 4724 §4: "The End-of-RIB marker MUST be sent by a BGP speaker to its
//   peer once it completes the initial routing update (including the case
//   when there is no update to send) for an address family after the BGP
//   session is established." For an originated table, the initial routing
//   update is complete when the controller says so (`CompleteReplay`).
// - RFC 4724 §4.2, the peer: "The Receiving Speaker MUST replace the stale
//   routes by the routing updates received from the peer. Once the
//   End-of-RIB marker for an address family is received from the peer, it
//   MUST immediately remove any routes from the peer that are still marked
//   as stale for that address family." So an early End-of-RIB removes every
//   retained route the controller has yet to replay.
// - RFC 8538 updates RFC 4724; it changes neither clause (its §4.1 makes the
//   receiver's stale timer mandatory, which bounds how long the peer keeps
//   stale routes without End-of-RIB).
//
// Negative control: with `FamilyQueue::end_of_rib_ready` ignoring
// `awaiting_replay` (the behaviour before ADR-062), the first test fails at
// "End-of-RIB before CompleteReplay".

use std::net::{IpAddr, Ipv4Addr};

use pathvector_rib::RouteBuilder;
use pathvector_session::message::{Capability, PathAttribute, UpdateMessage};
use pathvector_types::{AfiSafi, AsPath, NextHop, Nlri, Origin, PeerType};

use super::DaemonState;
use super::last_feasible_tests::{
    AS_B, FixedOracle, LOCAL_AS, PEER_B, RESOLVABLE_V4, Receivers, expire_mrai, sent_to,
};
use super::startup_gate::{ReplayOutcome, StartupGate};
use super::tests::make_state;

fn is_ipv4_eor(m: &UpdateMessage) -> bool {
    m.announced.is_empty() && m.withdrawn.is_empty() && m.attributes.is_empty()
}

fn is_ipv6_eor(m: &UpdateMessage) -> bool {
    m.announced.is_empty()
        && m.withdrawn.is_empty()
        && matches!(m.attributes.as_slice(),
            [PathAttribute::MpUnreachNlri(u)] if u.afi_safi == AfiSafi::IPV6_UNICAST && u.prefixes.is_empty())
}

fn end_of_ribs(msgs: &[UpdateMessage]) -> usize {
    msgs.iter()
        .filter(|m| is_ipv4_eor(m) || is_ipv6_eor(m))
        .count()
}

fn announced(msgs: &[UpdateMessage]) -> Vec<Nlri<Ipv4Addr>> {
    msgs.iter().flat_map(|m| m.announced.clone()).collect()
}

fn withdrawn(msgs: &[UpdateMessage]) -> usize {
    msgs.iter().map(|m| m.withdrawn.len()).sum()
}

fn block(i: u8) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::new(198, 51, i, 0), 24).unwrap()
}

fn originate(state: &mut DaemonState, i: u8) {
    state.originate_route(
        RouteBuilder::new(block(i), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(RESOLVABLE_V4))
            .peer_type(PeerType::Local)
            .build(),
    );
}

/// B configured (eBGP), not established; the replay timeout has passed.
fn timed_out_daemon() -> (DaemonState, Receivers) {
    let (mut state, rx) = make_state(LOCAL_AS, &[(IpAddr::V4(PEER_B), AS_B)]);
    state.set_oracles(FixedOracle, FixedOracle);
    std::sync::Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::ff".parse().unwrap());
    state.startup_gate = StartupGate::new(30);
    state.startup_gate.start_timer(tokio::time::Instant::now());
    assert!(state.startup_gate.expire());
    (state, rx)
}

fn establish(state: &mut DaemonState) {
    state.on_established(
        IpAddr::V4(PEER_B),
        PEER_B,
        PeerType::External,
        AS_B,
        90,
        &[
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ],
        None,
    );
}

/// The controller sends part of its table, the timeout starts the session,
/// the controller sends the rest: B is sent each block as it comes and no
/// End-of-RIB, and nothing is left owed that could keep the pump busy. On
/// `CompleteReplay` both End-of-RIB markers go, once.
#[test]
fn end_of_rib_follows_complete_replay_not_the_timeout() {
    let (mut state, mut rx) = timed_out_daemon();
    originate(&mut state, 1);
    establish(&mut state);
    let first = sent_to(&mut state, &mut rx, PEER_B);
    assert_eq!(announced(&first), [block(1)], "{first:?}");
    assert_eq!(end_of_ribs(&first), 0, "End-of-RIB before CompleteReplay");
    assert!(!state.has_outbound_work(), "nothing is pumped for it");

    originate(&mut state, 2);
    expire_mrai(&mut state);
    let later = sent_to(&mut state, &mut rx, PEER_B);
    assert_eq!(announced(&later), [block(2)], "{later:?}");
    assert_eq!(end_of_ribs(&later), 0, "End-of-RIB before CompleteReplay");

    assert_eq!(state.startup_gate.complete(), ReplayOutcome::TimedOut);
    state.release_end_of_rib();
    let done = sent_to(&mut state, &mut rx, PEER_B);
    assert_eq!(end_of_ribs(&done), 2, "IPv4 and IPv6: {done:?}");
    assert_eq!(withdrawn(&first) + withdrawn(&later) + withdrawn(&done), 0);

    state.release_end_of_rib();
    let again = sent_to(&mut state, &mut rx, PEER_B);
    assert_eq!(end_of_ribs(&again), 0, "once per session and family");
}

/// A session established after `CompleteReplay` is sent its End-of-RIB as
/// soon as its initial update is out.
#[test]
fn after_complete_replay_end_of_rib_waits_for_nothing() {
    let (mut state, mut rx) = timed_out_daemon();
    originate(&mut state, 1);
    state.startup_gate.complete();
    state.release_end_of_rib();
    establish(&mut state);
    let sent = sent_to(&mut state, &mut rx, PEER_B);
    assert_eq!(announced(&sent), [block(1)]);
    assert_eq!(end_of_ribs(&sent), 2, "{sent:?}");
}

/// `replay_timeout = 0`: nothing waits for a controller (the documented
/// behaviour without the hold), so End-of-RIB follows the initial walk.
#[test]
fn without_the_hold_end_of_rib_follows_the_initial_walk() {
    let (mut state, mut rx) = timed_out_daemon();
    state.startup_gate = StartupGate::new(0);
    establish(&mut state);
    let sent = sent_to(&mut state, &mut rx, PEER_B);
    assert_eq!(end_of_ribs(&sent), 2, "{sent:?}");
}

/// ADR-062, decision 3: End-of-RIB after `CompleteReplay` follows the replay
/// still queued for a peer that is behind, and a pass asked for after the
/// call (here a ROUTE-REFRESH, RFC 2918 §4) does not stall it. That pass
/// queues the blocks already sent again, to go after End-of-RIB; the pump
/// must go on sending the replay, not keep choosing walk work it cannot send
/// yet (it once did, sending nothing, ever).
///
/// The session's queue holds 64 UPDATEs; 200 blocks, each with a
/// MULTI_EXIT_DISC of its own, need 200.
#[test]
fn a_pass_asked_for_after_complete_replay_does_not_stall_end_of_rib() {
    const BLOCKS: u8 = 200;
    let (mut state, mut rx) = timed_out_daemon();
    establish(&mut state);
    assert_eq!(end_of_ribs(&sent_to(&mut state, &mut rx, PEER_B)), 0);
    for i in 0..BLOCKS {
        state.originate_route(
            RouteBuilder::new(block(i), Origin::Igp, AsPath::new())
                .next_hop(NextHop::V4(RESOLVABLE_V4))
                .med(u32::from(i).into())
                .peer_type(PeerType::Local)
                .build(),
        );
    }
    state.flush_pending();

    // The peer has read nothing: its queue is full, the rest of the replay
    // is owed. The controller completes, then the peer asks for a refresh.
    assert_eq!(state.startup_gate.complete(), ReplayOutcome::TimedOut);
    state.release_end_of_rib();
    state.on_route_refresh(IpAddr::V4(PEER_B), AfiSafi::IPV4_UNICAST);

    // The peer reads; each time it has, the pump has room (as the event
    // loop's wait for room does).
    let mut seen: Vec<UpdateMessage> = Vec::new();
    for _ in 0..100 {
        let read = sent_to(&mut state, &mut rx, PEER_B);
        seen.extend(read);
        if seen.iter().any(is_ipv4_eor) {
            break;
        }
        state.pump_peer(IpAddr::V4(PEER_B));
    }
    let eor = seen
        .iter()
        .position(is_ipv4_eor)
        .expect("no IPv4 End-of-RIB: the pump stalled");
    let before: std::collections::HashSet<_> = announced(&seen[..eor]).into_iter().collect();
    let missing = (0..BLOCKS).filter(|&i| !before.contains(&block(i))).count();
    assert_eq!(missing, 0, "End-of-RIB came before {missing} blocks");
}
