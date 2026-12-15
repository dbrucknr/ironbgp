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
//
// The BLACKHOLE block set under backpressure and refresh has mutant controls
// (see `mutants.rs`), each failing at the named assertion:
// - `EndOfRibAtTimeout`: "End-of-RIB before CompleteReplay".
// - `EndOfRibIgnoresBarrier`: "incomplete block set at End-of-RIB".
// - `CommunitiesNotSent`: "BLACKHOLE absent from encoded community attribute".
// - `Ipv4OriginatedWithdrawalIgnored`: "incomplete block set at End-of-RIB,
//   family 0", the withdrawn blocks still held.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use ironbgp_rib::RouteBuilder;
use ironbgp_session::message::{
    AsnWidth, BgpMessage, Capability, PathAttribute, Prefix, UpdateMessage,
};
use ironbgp_session::transport::UpdateSender;
use ironbgp_types::{AfiSafi, AsPath, Community, NextHop, Nlri, Origin, PeerType};
use tokio::sync::mpsc;

use super::DaemonState;
use super::last_feasible_tests::{
    AS_B, FixedOracle, LOCAL_AS, PEER_B, RESOLVABLE_V4, RESOLVABLE_V6, Receivers, expire_mrai,
    sent_to,
};
use super::mutants::{Mutant, activate};
use super::outbound_queue::HoldLimits;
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

/// The COMMUNITIES values (RFC 1997: "Type Code 8", "a set of four octet
/// values") of one encoded UPDATE, read from its bytes by the layout of RFC
/// 4271 §4.1 and §4.3, not by the crate's decoder: a 16-octet marker of all
/// ones, a two-octet length, type 2, then Withdrawn Routes Length, the
/// withdrawn routes, Total Path Attribute Length, and attributes of flags,
/// type code and a length of one octet, or two with the Extended Length bit
/// (0x10).
fn communities_on_the_wire(bytes: &[u8]) -> Vec<u32> {
    let two = |at: usize| usize::from(u16::from_be_bytes([bytes[at], bytes[at + 1]]));
    assert_eq!(bytes[..16], [0xff; 16], "marker");
    assert_eq!(two(16), bytes.len(), "the header's length is the message's");
    assert_eq!(bytes[18], 2, "an UPDATE");
    let attributes = 21 + two(19);
    let end = attributes + 2 + two(attributes);
    let mut cursor = attributes + 2;
    let mut communities = Vec::new();
    while cursor < end {
        let (flags, code) = (bytes[cursor], bytes[cursor + 1]);
        let (len, value) = if flags & 0x10 != 0 {
            (two(cursor + 2), cursor + 4)
        } else {
            (usize::from(bytes[cursor + 2]), cursor + 3)
        };
        if code == 8 {
            let (values, rest) = bytes[value..value + len].as_chunks::<4>();
            assert!(rest.is_empty(), "COMMUNITIES is a set of four-octet values");
            communities.extend(values.iter().map(|c| u32::from_be_bytes(*c)));
        }
        cursor = value + len;
    }
    assert_eq!(cursor, end, "the attributes fill their stated length");
    communities
}

/// RFC 7999 §5: "BLACKHOLE (= 0xFFFF029A)". Written out, not taken from
/// `Community::BLACKHOLE`, so that the check does not share the
/// implementation's constant.
const BLACKHOLE_ON_THE_WIRE: u32 = 0xFFFF_029A;

/// Host blocks in both families, a peer that reads one UPDATE at a time, a
/// replay the timeout released, and ROUTE-REFRESH in both families after
/// `CompleteReplay`: each family's End-of-RIB follows exactly the blocks
/// still originated, once, and every announcement carries BLACKHOLE.
///
/// From an independent audit of main a85f465c. The expectations come from
/// the RFCs and ADR-062, and the expected set from the inputs alone (eight
/// blocks a family originated, three withdrawn):
///
/// - RFC 4724 §4: "The End-of-RIB marker MUST be sent by a BGP speaker to its
///   peer once it completes the initial routing update"; ADR-062: for an
///   originated table, that is `CompleteReplay`, never the timeout. §4.2: at
///   End-of-RIB the peer removes what it still holds stale, so what precedes
///   the marker must be the whole live set, and nothing withdrawn may be
///   left announced.
/// - RFC 2918 §4: on ROUTE-REFRESH the speaker "shall re-advertise to that
///   peer the Adj-RIB-Out"; the refresh must not add a second End-of-RIB.
/// - RFC 7999 §5 and RFC 1997: the BLACKHOLE community, Type Code 8.
/// - RFC 4271 §4: "The maximum message size is 4096 octets"; the peer did
///   not advertise Extended Message (RFC 8654 §2).
///
/// Run with no `advertisement_interval` and with 30 s (RFC 4271 §9.2.1.1).
/// The queue holds one UPDATE, and a hold sends one prefix.
fn each_end_of_rib_follows_the_live_blackhole_set() {
    let peer = IpAddr::V4(PEER_B);
    let v4 = |i: u8| Nlri::new(Ipv4Addr::new(203, 0, 113, i), 32).unwrap();
    let v6 = |i: u8| {
        Nlri::new(
            Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, u16::from(i)),
            128,
        )
        .unwrap()
    };
    let live: BTreeSet<String> = [1, 3, 5, 7, 8]
        .into_iter()
        .flat_map(|i| [v4(i).to_string(), v6(i).to_string()])
        .collect();
    let is_v6 = |p: &String| p.contains(':');
    let as_string = |p: &Prefix| match p {
        Prefix::V4(n) => n.to_string(),
        Prefix::V6(n) => n.to_string(),
    };

    for interval in [0, 30] {
        let (mut state, _) = timed_out_daemon();
        state.set_advertisement_interval(peer, interval);
        state.hold_limits = HoldLimits {
            prefixes: 1,
            time: Duration::from_secs(1),
        };
        let (tx, mut rx) = mpsc::channel(1);
        state.adopt_update_queue(peer, Some(UpdateSender(tx)));
        establish(&mut state);

        // What the peer holds, and how many End-of-RIB markers it has had,
        // IPv4 then IPv6.
        let mut held = BTreeSet::new();
        let mut eors = [0, 0];
        let mut observe = |update: UpdateMessage, replay_complete: bool| {
            let bytes = BgpMessage::Update(update.clone()).encode_with(AsnWidth::Two);
            assert!(bytes.len() <= 4096, "{} octets", bytes.len());
            let family = if is_ipv4_eor(&update) {
                Some(0)
            } else if is_ipv6_eor(&update) {
                Some(1)
            } else {
                None
            };
            if let Some(f) = family {
                assert!(replay_complete, "End-of-RIB before CompleteReplay");
                let in_family = |p: &&String| is_v6(p) == (f == 1);
                assert_eq!(
                    held.iter().filter(in_family).collect::<BTreeSet<_>>(),
                    live.iter().filter(in_family).collect::<BTreeSet<_>>(),
                    "interval {interval}: incomplete block set at End-of-RIB, family {f}"
                );
                eors[f] += 1;
                return;
            }
            for n in &update.withdrawn {
                held.remove(&n.to_string());
            }
            let mut announced: Vec<String> =
                update.announced.iter().map(ToString::to_string).collect();
            for attribute in &update.attributes {
                match attribute {
                    PathAttribute::MpReachNlri(m) => {
                        announced.extend(m.prefixes.iter().map(as_string));
                    }
                    PathAttribute::MpUnreachNlri(m) => {
                        for p in &m.prefixes {
                            held.remove(&as_string(p));
                        }
                    }
                    _ => {}
                }
            }
            if !announced.is_empty() {
                assert!(
                    communities_on_the_wire(&bytes).contains(&BLACKHOLE_ON_THE_WIRE),
                    "BLACKHOLE absent from encoded community attribute: {announced:?}"
                );
                held.extend(announced);
            }
        };

        for i in 1..=8 {
            state.originate_route(
                RouteBuilder::new(v4(i), Origin::Igp, AsPath::new())
                    .next_hop(NextHop::V4(RESOLVABLE_V4))
                    .community(Community::BLACKHOLE)
                    .peer_type(PeerType::Local)
                    .build(),
            );
            state.originate_route_v6(
                RouteBuilder::new(v6(i), Origin::Igp, AsPath::new())
                    .next_hop(NextHop::V6(RESOLVABLE_V6))
                    .community(Community::BLACKHOLE)
                    .peer_type(PeerType::Local)
                    .build(),
            );
        }
        // Withdrawn while the queue is full, most of them never sent.
        for i in [2, 4, 6] {
            state.withdraw_originated_route(v4(i));
            state.withdraw_originated_route_v6(v6(i));
        }
        while let Ok(update) = rx.try_recv() {
            observe(update, false);
        }

        assert_eq!(state.startup_gate.complete(), ReplayOutcome::TimedOut);
        state.release_end_of_rib();
        for family in [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST] {
            state.on_route_refresh(peer, family);
        }
        // The peer reads; each time it has, the pump has room (as the event
        // loop's wait for room does). Then the intervals end, and again.
        for round in 0..2 {
            if round == 1 {
                expire_mrai(&mut state);
            }
            for _ in 0..1000 {
                while let Ok(update) = rx.try_recv() {
                    observe(update, true);
                }
                state.pump_peer(peer);
                if rx.is_empty() && !state.has_outbound_work() {
                    break;
                }
            }
        }
        drop(observe);
        assert!(!state.has_outbound_work(), "interval {interval}: work left");
        assert_eq!(eors, [1, 1], "interval {interval}: one End-of-RIB a family");
        assert_eq!(held, live, "interval {interval}: the table after draining");
    }
}

#[test]
fn each_end_of_rib_follows_the_live_blackhole_set_under_backpressure_and_refresh() {
    each_end_of_rib_follows_the_live_blackhole_set();
}

#[test]
#[should_panic(expected = "End-of-RIB before CompleteReplay")]
fn control_end_of_rib_at_the_timeout() {
    let _mutant = activate(Mutant::EndOfRibAtTimeout);
    each_end_of_rib_follows_the_live_blackhole_set();
}

#[test]
#[should_panic(expected = "incomplete block set at End-of-RIB")]
fn control_end_of_rib_ignores_the_barrier() {
    let _mutant = activate(Mutant::EndOfRibIgnoresBarrier);
    each_end_of_rib_follows_the_live_blackhole_set();
}

#[test]
#[should_panic(expected = "BLACKHOLE absent from encoded community attribute")]
fn control_communities_not_sent() {
    let _mutant = activate(Mutant::CommunitiesNotSent);
    each_end_of_rib_follows_the_live_blackhole_set();
}

#[test]
#[should_panic(expected = "interval 0: incomplete block set at End-of-RIB, family 0")]
fn control_ipv4_originated_withdrawal_ignored() {
    let _mutant = activate(Mutant::Ipv4OriginatedWithdrawalIgnored);
    each_end_of_rib_follows_the_live_blackhole_set();
}
