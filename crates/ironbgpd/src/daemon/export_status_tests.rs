// daemon/export_status_tests.rs — the per-peer export readback (#359,
// ADR-066), judged against what the peer is actually handed.
//
// The oracle is independent of the readback: the expected eligibility comes
// from a model of what was originated and of the RFC rules that apply
// (export policy; RFC 1997 NO_EXPORT on a received route toward an eBGP
// peer, not on one originated here (#695); RFC 4271 §5.1.3
// and ADR-018 for an EXACT next hop; RFC 4271 §9.1.2 for a next hop that
// does not resolve), and the delivery is checked against the UPDATEs the
// session's queue has accepted, read off the receiving end of that queue.
//
// What "sent" can mean: RFC 4271 §3.2, "The Adj-RIBs-Out stores
// information the local BGP speaker selected for advertisement to its
// peers", carried "in the local BGP speaker's UPDATE messages"; §9.2.1.1
// governs only when; §2 leaves "retransmission, acknowledgement, and
// sequencing" to TCP. Nothing in BGP acknowledges an UPDATE. So the furthest
// the oracle can check is the handoff to the session, which is what the
// receiving end of its queue sees: a SENT prefix must be there, as current;
// a prefix whose current state is not there must not be SENT.
//
// Negative controls (each named mutant makes the named test fail; see
// `mutants.rs`):
// - `ReadbackIgnoresSession`: a_disconnected_eligible_peer_is_pending.
// - `ReadbackIgnoresSuppression`: a_policy_suppressed_route_says_why.
// - `ReadbackReasonIsPolicy`: an_exact_next_hop_that_cannot_be_honoured_is_suppressed.
// - `ReadbackIgnoresQueue`: queued_and_sent_differ_for_a_peer_that_does_not_read,
//   and the model test.
// - `EndOfRibIgnoresBarrier`: the_replay_barrier_is_reported_while_it_holds.
// - `ReadbackIgnoresScopeChange`: a_session_change_between_chunks_refuses_the_read,
//   a_config_change_between_chunks_refuses_the_read.
// - `OriginatedWellKnownSuppressed`: well_known_communities_readback_agrees_with_the_wire,
//   an_exact_origination_with_no_export_is_judged_on_its_next_hop, and the model test.
// - `WellKnownJudgedAfterPolicy`: see `outbound_well_known_tests.rs`; the
//   daemon has no export policy here that edits communities.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use ironbgp_rib::{RouteBuilder, oracle::NextHopOracle};
use ironbgp_session::message::{Capability, PathAttribute, UpdateMessage};
use ironbgp_session::transport::{TerminationReason, UpdateSender};
use ironbgp_types::{AfiSafi, AsPath, Community, NextHop, Nlri, Origin, PeerType};
use tokio::sync::mpsc;

use super::export_status::{
    AnyPrefix, ExportRead, HOLD, MAX_PREFIXES, MAX_STATUS_BYTES, ReadRefused,
};
use super::mutants::{Mutant, activate};
use super::outbound_queue::HoldLimits;
use super::startup_gate::StartupGate;
use super::tests::make_state_configured;
use super::{DaemonState, MRAI};
use crate::proto::{
    self, EndOfRibStatus, ExportAction, ExportDelivery, ExportEligibility, ExportPending,
    ExportQueue, ExportSuppression, NextHopRequirement, RouteSource,
};

const LOCAL_AS: u32 = 64496;
const PEER_AS: u32 = 64497;
/// The peer's address and BGP Identifier.
const PEER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);
/// The daemon's own address on the session: the eBGP NEXT_HOP (RFC 4271
/// §5.1.3).
const LOCAL_ADDR: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 20);
/// The daemon's router ID in `make_state`: what the send path uses when the
/// session's own address is not known.
const ROUTER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
/// A next hop a controller asks for (a discard address, say).
const REQUESTED: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 1);
/// A next hop that does not resolve.
const UNRESOLVABLE: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 99);

fn peer() -> IpAddr {
    IpAddr::V4(PEER)
}

fn prefix(i: u8) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::new(203, 0, 113, i), 32).unwrap()
}

/// Every next hop resolves but [`UNRESOLVABLE`].
struct Oracle;

impl NextHopOracle for Oracle {
    fn is_reachable(&self, nh: &NextHop) -> bool {
        *nh != NextHop::V4(UNRESOLVABLE)
    }
    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }
}

/// The version a route carries, as a community the oracle reads back off
/// the wire.
fn version_community(version: u16) -> Community {
    Community::from_parts(64496, version)
}

fn route(i: u8, version: u16) -> ironbgp_rib::Route<Ipv4Addr> {
    RouteBuilder::new(prefix(i), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V4(REQUESTED))
        .community(version_community(version))
        .peer_type(PeerType::Local)
        .build()
}

/// A daemon with the peer configured (eBGP) and not established. The
/// session's queue, once it is, holds `capacity` UPDATEs: the peer reads
/// only what the test takes off `rx`.
fn daemon(capacity: usize) -> (DaemonState, mpsc::Receiver<UpdateMessage>) {
    daemon_with(capacity, |_| {})
}

fn daemon_with(
    capacity: usize,
    configure: impl Fn(&mut crate::config::PeerConfig),
) -> (DaemonState, mpsc::Receiver<UpdateMessage>) {
    let (mut state, _) = make_state_configured(LOCAL_AS, &[(peer(), PEER_AS)], configure);
    state.set_oracles(Oracle, Oracle);
    let (tx, rx) = mpsc::channel(capacity);
    state.update_senders.insert(peer(), tx);
    (state, rx)
}

/// The session comes up on a queue of `capacity` UPDATEs (a session's
/// own, as `adopt_update_queue` gives it).
fn establish(state: &mut DaemonState, capacity: usize) -> mpsc::Receiver<UpdateMessage> {
    let (tx, rx) = mpsc::channel(capacity);
    state.adopt_update_queue(peer(), Some(UpdateSender(tx)));
    state.on_established(
        peer(),
        PEER,
        PeerType::External,
        PEER_AS,
        90,
        &[
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ],
        Some(IpAddr::V4(LOCAL_ADDR)),
    );
    rx
}

fn terminate(state: &mut DaemonState) {
    state.on_terminated(peer(), TerminationReason::OperatorStop, false);
}

/// The readback of `prefixes`, read as the gRPC handler reads it.
fn read(state: &DaemonState, prefixes: &[Nlri<Ipv4Addr>]) -> proto::GetExportStatusResponse {
    let mut read = ExportRead::new(
        peer(),
        prefixes.iter().copied().map(AnyPrefix::V4).collect(),
        None,
        None,
    );
    while read.step(state, HOLD).expect("the peer is configured") {}
    read.finish()
}

fn one(state: &DaemonState, nlri: Nlri<Ipv4Addr>) -> proto::ExportStatus {
    read(state, &[nlri]).statuses.remove(0)
}

fn scope(state: &DaemonState) -> proto::ExportScope {
    read(state, &[prefix(0)]).scope.unwrap()
}

/// What the peer has been handed: each prefix's version, from the UPDATEs
/// taken off the session's queue, and the IPv4 End-of-RIB.
#[derive(Debug, Default)]
struct Wire {
    held: BTreeMap<Nlri<Ipv4Addr>, (u16, Ipv4Addr)>,
    /// The RFC 1997 well-known communities each held prefix was sent with.
    well_known: BTreeMap<Nlri<Ipv4Addr>, Vec<Community>>,
    end_of_rib: bool,
    /// Prefixes announced after End-of-RIB, in order.
    log: Vec<String>,
}

impl Wire {
    fn take(&mut self, rx: &mut mpsc::Receiver<UpdateMessage>) -> usize {
        let mut n = 0;
        while let Ok(update) = rx.try_recv() {
            self.apply(&update);
            n += 1;
        }
        n
    }

    fn take_one(&mut self, rx: &mut mpsc::Receiver<UpdateMessage>) -> bool {
        rx.try_recv().map(|u| self.apply(&u)).is_ok()
    }

    fn apply(&mut self, update: &UpdateMessage) {
        if update.announced.is_empty()
            && update.withdrawn.is_empty()
            && update.attributes.is_empty()
        {
            self.end_of_rib = true;
            self.log.push("eor".into());
            return;
        }
        for nlri in &update.withdrawn {
            self.held.remove(nlri);
            self.well_known.remove(nlri);
            self.log.push(format!("-{nlri}"));
        }
        let well_known: Vec<Community> = update
            .attributes
            .iter()
            .find_map(|a| match a {
                PathAttribute::Communities(c) => Some(c.clone()),
                _ => None,
            })
            .unwrap_or_default()
            .into_iter()
            .filter(|c| c.high() == 0xFFFF)
            .collect();
        let version = update.attributes.iter().find_map(|a| match a {
            PathAttribute::Communities(c) => c.iter().find(|c| c.high() == 64496).map(|c| c.low()),
            _ => None,
        });
        let next_hop = update.attributes.iter().find_map(|a| match a {
            PathAttribute::NextHop(nh) => Some(*nh),
            _ => None,
        });
        for nlri in &update.announced {
            self.held.insert(
                *nlri,
                (
                    version.expect("every route carries its version"),
                    next_hop.expect("an IPv4 announcement carries NEXT_HOP"),
                ),
            );
            self.well_known.insert(*nlri, well_known.clone());
            self.log.push(format!("+{nlri}"));
        }
    }
}

fn delivery(s: &proto::ExportStatus) -> ExportDelivery {
    ExportDelivery::try_from(s.delivery).unwrap()
}

fn eligibility(s: &proto::ExportStatus) -> ExportEligibility {
    ExportEligibility::try_from(s.eligibility).unwrap()
}

fn suppression(s: &proto::ExportStatus) -> ExportSuppression {
    ExportSuppression::try_from(s.suppression).unwrap()
}

fn queue(s: &proto::ExportStatus) -> ExportQueue {
    ExportQueue::try_from(s.queue).unwrap()
}

fn action(s: &proto::ExportStatus) -> ExportAction {
    ExportAction::try_from(s.queued_action).unwrap()
}

fn end_of_rib(scope: &proto::ExportScope) -> EndOfRibStatus {
    EndOfRibStatus::try_from(scope.ipv4.unwrap().end_of_rib).unwrap()
}

// ── Pending, suppressed, EXACT ──────────────────────────────────────────────

/// ADR-018 item 6: "a disconnected peer is reported as pending". The peer is
/// eligible (nothing in its export policy or settings keeps the route from
/// it), and nothing can be sent: delivery PENDING, no session in the scope.
/// It is judged with the router ID for the session address, as the send
/// path does with none known.
#[test]
fn a_disconnected_eligible_peer_is_pending() {
    let (mut state, _rx) = daemon(64);
    state.originate_route(route(1, 1));

    let status = one(&state, prefix(1));
    assert_eq!(
        eligibility(&status),
        ExportEligibility::Eligible,
        "{status:?}"
    );
    assert_eq!(status.export_next_hop, ROUTER_ID.to_string());
    assert_eq!(delivery(&status), ExportDelivery::Pending, "{status:?}");
    assert_eq!(
        ExportPending::try_from(status.pending).unwrap(),
        ExportPending::NoSession
    );
    assert_eq!(status.outbound_next_hop, "");
    assert_eq!(
        RouteSource::try_from(status.selected_source).unwrap(),
        RouteSource::Originated
    );
    assert!(status.originated);
    assert_eq!(status.requested_next_hop, REQUESTED.to_string());
    let before = scope(&state);
    assert!(!before.established);
    assert_eq!(before.session_generation, 0);
    assert!(!before.ipv4.unwrap().negotiated);

    // Once established, the route goes, and the readback follows.
    let mut rx = establish(&mut state, 64);
    let mut wire = Wire::default();
    wire.take(&mut rx);
    let status = one(&state, prefix(1));
    assert_eq!(delivery(&status), ExportDelivery::Sent, "{status:?}");
    assert_eq!(wire.held[&prefix(1)], (1, LOCAL_ADDR));
    assert_eq!(status.outbound_next_hop, LOCAL_ADDR.to_string());
    assert_ne!(scope(&state).session_generation, 0);
}

/// Negative control for the test above.
#[test]
#[should_panic(expected = "Pending")]
fn control_a_disconnected_peer_read_from_its_adj_rib_out() {
    let _mutant = activate(Mutant::ReadbackIgnoresSession);
    a_disconnected_eligible_peer_is_pending();
}

/// A peer whose export policy rejects everything is sent nothing: SUPPRESSED,
/// with EXPORT_POLICY. A route the peer was sent before its policy changed
/// is QUEUED for withdrawal until the withdrawal is handed over. (A received
/// route RFC 1997 keeps from the peer, never sent at all, is
/// `well_known_communities_readback_agrees_with_the_wire`.)
#[test]
fn a_policy_suppressed_route_says_why() {
    let (mut state, _) = daemon(2);
    let mut rx = establish(&mut state, 2);
    let mut wire = Wire::default();
    wire.take(&mut rx);

    state.originate_route(route(3, 1));
    wire.take(&mut rx);
    assert!(wire.held.contains_key(&prefix(3)), "{wire:?}");

    // The peer stops reading; its export policy changes to reject.
    fill(&mut state, &mut rx, 10);
    let generation = scope(&state).config_generation;
    state.set_export_default(peer(), ironbgp_policy::DefaultAction::Reject);
    assert_ne!(
        scope(&state).config_generation,
        generation,
        "a new configuration"
    );
    let status = one(&state, prefix(3));
    assert_eq!(
        eligibility(&status),
        ExportEligibility::Suppressed,
        "{status:?}"
    );
    assert_eq!(suppression(&status), ExportSuppression::ExportPolicy);
    assert_eq!(delivery(&status), ExportDelivery::Queued, "{status:?}");
    assert_eq!(action(&status), ExportAction::Withdraw);
    assert!(wire.held.contains_key(&prefix(3)), "not withdrawn yet");

    // The peer reads; once the withdrawal is handed over, nothing is owed.
    settle(&mut state, &mut rx, &mut wire);
    assert!(!wire.held.contains_key(&prefix(3)), "{wire:?}");
    let status = one(&state, prefix(3));
    assert_eq!(
        delivery(&status),
        ExportDelivery::NotAdvertised,
        "{status:?}"
    );
}

#[test]
#[should_panic(expected = "Suppressed")]
fn control_suppression_ignored() {
    let _mutant = activate(Mutant::ReadbackIgnoresSuppression);
    a_policy_suppressed_route_says_why();
}

/// ADR-018, RFC 4271 §5.1.3: an EXACT next hop toward an eBGP peer that
/// rewrites it (the default) cannot be honoured, so the route is not sent at
/// all; the readback says NEXT_HOP_REQUIRED, with the next hop the peer
/// would have been sent instead. A peer set to preserve it is sent it, and
/// the readback shows the requested next hop as the outbound one.
#[test]
fn an_exact_next_hop_that_cannot_be_honoured_is_suppressed() {
    let exact = RouteBuilder::new(prefix(4), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V4(REQUESTED))
        .community(version_community(1))
        .next_hop_required()
        .peer_type(PeerType::Local)
        .build();

    let (mut state, _) = daemon(64);
    state.originate_route(exact.clone());
    let mut rx = establish(&mut state, 64);
    let mut wire = Wire::default();
    wire.take(&mut rx);
    assert!(!wire.held.contains_key(&prefix(4)), "{wire:?}");
    let status = one(&state, prefix(4));
    assert_eq!(
        eligibility(&status),
        ExportEligibility::Suppressed,
        "{status:?}"
    );
    assert_eq!(suppression(&status), ExportSuppression::NextHopRequired);
    assert_eq!(
        status.export_next_hop,
        LOCAL_ADDR.to_string(),
        "sent instead"
    );
    assert_eq!(status.requested_next_hop, REQUESTED.to_string());
    assert_eq!(
        NextHopRequirement::try_from(status.next_hop_requirement).unwrap(),
        NextHopRequirement::Exact
    );
    assert_eq!(delivery(&status), ExportDelivery::NotAdvertised);

    // The same peer, set to preserve originated next hops.
    let (mut state, _) = daemon_with(64, |p| {
        p.originated_next_hop_v4 = crate::config::OriginatedNextHop::Preserve;
    });
    state.originate_route(exact);
    let mut rx = establish(&mut state, 64);
    let mut wire = Wire::default();
    wire.take(&mut rx);
    assert_eq!(wire.held[&prefix(4)], (1, REQUESTED));
    let status = one(&state, prefix(4));
    assert_eq!(
        eligibility(&status),
        ExportEligibility::Eligible,
        "{status:?}"
    );
    assert_eq!(status.export_next_hop, REQUESTED.to_string());
    assert_eq!(delivery(&status), ExportDelivery::Sent);
    assert_eq!(status.outbound_next_hop, REQUESTED.to_string());
}

#[test]
#[should_panic(expected = "NextHopRequired")]
fn control_every_reason_is_policy() {
    let _mutant = activate(Mutant::ReadbackReasonIsPolicy);
    an_exact_next_hop_that_cannot_be_honoured_is_suppressed();
}

/// The case of #359's first comment: RFC 4271 §9.1.2 excludes a route whose
/// NEXT_HOP does not resolve from selection, so nothing is selected and no
/// peer is sent anything, End-of-RIB aside. The readback says why: an
/// originated route exists, its next hop does not resolve, no route is
/// selected.
#[test]
fn an_originated_route_whose_next_hop_does_not_resolve_says_so() {
    let (mut state, _) = daemon(64);
    let mut rx = establish(&mut state, 64);
    state.originate_route(
        RouteBuilder::new(prefix(5), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(UNRESOLVABLE))
            .community(version_community(1))
            .peer_type(PeerType::Local)
            .build(),
    );
    let mut wire = Wire::default();
    wire.take(&mut rx);
    assert!(wire.end_of_rib && wire.held.is_empty(), "{wire:?}");
    let status = one(&state, prefix(5));
    assert!(status.originated);
    assert!(!status.requested_next_hop_resolves, "{status:?}");
    assert_eq!(
        RouteSource::try_from(status.selected_source).unwrap(),
        RouteSource::Unspecified
    );
    assert_eq!(eligibility(&status), ExportEligibility::Suppressed);
    assert_eq!(suppression(&status), ExportSuppression::NoSelectedRoute);
    assert_eq!(delivery(&status), ExportDelivery::NotAdvertised);
}

/// A prefix nothing was originated or learned for: no route, nothing owed,
/// nothing held. Not an error: a controller asks about what it means to
/// hold, and the answer is that nothing is selected.
#[test]
fn a_prefix_with_no_route_is_answered() {
    let (mut state, _) = daemon(64);
    let _rx = establish(&mut state, 64);
    let status = one(&state, prefix(200));
    assert!(!status.originated);
    assert_eq!(status.prefix, "203.0.113.200/32");
    assert_eq!(suppression(&status), ExportSuppression::NoSelectedRoute);
    assert_eq!(delivery(&status), ExportDelivery::NotAdvertised);
    // Host bits are cleared, as for every prefix the daemon stores.
    let status = read(&state, &["203.0.113.0/24".parse().unwrap()])
        .statuses
        .remove(0);
    assert_eq!(status.prefix, "203.0.113.0/24");
}

/// An unknown peer is refused, not answered as one with no session.
#[test]
fn an_unknown_peer_is_refused() {
    let (state, _) = daemon(64);
    let mut read = ExportRead::new(
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 99)),
        vec![AnyPrefix::V4(prefix(1))],
        None,
        None,
    );
    assert_eq!(read.step(&state, HOLD), Err(ReadRefused::UnknownPeer));
}

/// An IPv6 prefix is read from the IPv6 tables, in the same request.
#[test]
fn both_families_in_one_request() {
    let (mut state, _) = daemon(64);
    std::sync::Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::20".parse().unwrap());
    let mut rx = establish(&mut state, 64);
    let v6: Nlri<Ipv6Addr> = "2001:db8:5::/48".parse().unwrap();
    state.originate_route_v6(
        RouteBuilder::new(v6, Origin::Igp, AsPath::new())
            .next_hop(NextHop::V6("2001:db8::1".parse().unwrap()))
            .peer_type(PeerType::Local)
            .build(),
    );
    state.originate_route(route(6, 1));
    while rx.try_recv().is_ok() {}
    let mut read = ExportRead::new(
        peer(),
        vec![AnyPrefix::V6(v6), AnyPrefix::V4(prefix(6))],
        None,
        None,
    );
    while read.step(&state, HOLD).unwrap() {}
    let response = read.finish();
    let [s6, s4] = response.statuses.as_slice() else {
        panic!("{response:?}");
    };
    assert_eq!(s6.prefix, "2001:db8:5::/48");
    assert_eq!(delivery(s6), ExportDelivery::Sent, "{s6:?}");
    assert_eq!(s6.export_next_hop, "2001:db8::20");
    assert_eq!(delivery(s4), ExportDelivery::Sent, "{s4:?}");
    assert!(response.scope.unwrap().ipv6.unwrap().negotiated);
}

// ── Queued and sent ─────────────────────────────────────────────────────────

/// Fills the session's queue with `n` UPDATEs' worth of changes, one route
/// each (each its own community, so each its own UPDATE), on prefixes 100..,
/// and returns nothing: the queue is the session's, which the peer is not
/// reading.
fn fill(
    state: &mut DaemonState,
    rx: &mut mpsc::Receiver<UpdateMessage>,
    n: u8,
) -> Vec<Nlri<Ipv4Addr>> {
    let _ = rx;
    let routes: Vec<_> = (0..n).map(|i| route(100 + i, u16::from(i) + 1)).collect();
    state.originate_routes(routes);
    (0..n).map(|i| prefix(100 + i)).collect()
}

/// The Minimum Route Advertisement Interval of every destination has run
/// (as the event loop's MRAI timer finds it).
fn expire_mrai(state: &mut DaemonState) {
    let past = crate::daemon::MraiInstant::now()
        .checked_sub(MRAI + Duration::from_secs(1))
        .unwrap();
    state.mrai.backdate_peer(peer(), past);
    state.flush_mrai_pending();
    state.flush_pending();
}

/// The peer reads everything, and the pump runs whenever it has room (as
/// the event loop's wait for room makes it), until nothing is owed.
fn settle(state: &mut DaemonState, rx: &mut mpsc::Receiver<UpdateMessage>, wire: &mut Wire) {
    for _ in 0..10_000 {
        wire.take(rx);
        state.pump_peer(peer());
        if rx.is_empty() && !state.has_outbound_work() {
            return;
        }
    }
    panic!("the session never settled");
}

/// A peer that does not read: its session's queue holds 2 UPDATEs, and 20
/// prefixes, each in its own UPDATE, are originated. Exactly the prefixes
/// whose UPDATEs the queue accepted are SENT; the rest are QUEUED, as later
/// changes, to be announced. Each UPDATE the peer reads makes room for one
/// more, and the readback follows exactly.
#[test]
fn queued_and_sent_differ_for_a_peer_that_does_not_read() {
    let (mut state, _) = daemon(2);
    let mut rx = establish(&mut state, 2);
    let mut wire = Wire::default();
    wire.take(&mut rx); // End-of-RIB
    let prefixes = fill(&mut state, &mut rx, 20);

    // What the queue holds now is what was handed over.
    let mut handed = Wire::default();
    let mut peek = Vec::new();
    while let Ok(u) = rx.try_recv() {
        handed.apply(&u);
        peek.push(u);
    }
    assert_eq!(handed.held.len(), 2, "two UPDATEs of one route each");
    let statuses = read(&state, &prefixes).statuses;
    for (nlri, status) in prefixes.iter().zip(&statuses) {
        if handed.held.contains_key(nlri) {
            assert_eq!(delivery(status), ExportDelivery::Sent, "{nlri}: {status:?}");
        } else {
            assert_eq!(
                delivery(status),
                ExportDelivery::Queued,
                "{nlri}: {status:?}"
            );
            assert_eq!(queue(status), ExportQueue::Changes);
            assert_eq!(action(status), ExportAction::Announce);
            assert_eq!(eligibility(status), ExportEligibility::Eligible);
            assert_eq!(status.outbound_next_hop, LOCAL_ADDR.to_string());
        }
    }
    for u in &peek {
        wire.apply(u);
    }

    // The peer reads one UPDATE at a time; the pump refills the room.
    let mut sent = 2;
    while sent < prefixes.len() {
        state.pump_peer(peer());
        assert!(wire.take_one(&mut rx), "the pump refilled the queue");
        sent += 1;
        let statuses = read(&state, &prefixes).statuses;
        let not_queued = statuses
            .iter()
            .filter(|s| delivery(s) != ExportDelivery::Queued)
            .count();
        // One more UPDATE is in the queue, unread, besides what was read.
        let in_queue = rx.len();
        assert_eq!(not_queued, wire.held.len() + in_queue, "{statuses:?}");
    }
    settle(&mut state, &mut rx, &mut wire);
    for status in read(&state, &prefixes).statuses {
        assert_eq!(delivery(&status), ExportDelivery::Sent, "{status:?}");
    }
    assert_eq!(wire.held.len(), prefixes.len());
    assert_eq!(scope(&state).session_queue_depth, 0);
}

#[test]
#[should_panic(expected = "Queued")]
fn control_queue_ignored() {
    let _mutant = activate(Mutant::ReadbackIgnoresQueue);
    queued_and_sent_differ_for_a_peer_that_does_not_read();
}

/// The session's queue depth is what it holds unread: a peer that does not
/// read leaves it full.
#[test]
fn the_session_queue_depth_is_what_the_peer_has_not_taken() {
    let (mut state, _) = daemon(4);
    let mut rx = establish(&mut state, 4);
    while rx.try_recv().is_ok() {}
    fill(&mut state, &mut rx, 10);
    assert_eq!(scope(&state).session_queue_depth, 4);
    rx.try_recv().unwrap();
    assert_eq!(scope(&state).session_queue_depth, 3);
}

/// RFC 4271 §9.2.1.1: an announcement inside the Minimum Route
/// Advertisement Interval is held back. The readback says so (QUEUED at
/// MRAI), while the peer still has the earlier route, and SENT once the
/// interval has run and the new route is handed over.
#[test]
fn an_announcement_held_by_mrai_is_queued_there() {
    let (mut state, _) = daemon(64);
    state.set_advertisement_interval(peer(), 30);
    let mut rx = establish(&mut state, 64);
    let mut wire = Wire::default();
    state.originate_route(route(7, 1));
    wire.take(&mut rx);
    state.originate_route(route(7, 2));
    wire.take(&mut rx);
    assert_eq!(wire.held[&prefix(7)].0, 1, "held back");
    let status = one(&state, prefix(7));
    assert_eq!(delivery(&status), ExportDelivery::Queued, "{status:?}");
    assert_eq!(queue(&status), ExportQueue::Mrai);
    assert_eq!(action(&status), ExportAction::Announce);

    expire_mrai(&mut state);
    wire.take(&mut rx);
    assert_eq!(wire.held[&prefix(7)].0, 2);
    assert_eq!(delivery(&one(&state, prefix(7))), ExportDelivery::Sent);
}

/// The initial walk of a new session over a table larger than the session's
/// queue: what it has yet to reach is QUEUED at WALK (the initial walk),
/// what it marked and the queue has not taken is QUEUED at WALKED, and the
/// rest is SENT; the End-of-RIB is not due until the walk is over.
#[test]
fn the_initial_walk_is_reported_as_it_goes() {
    let (mut state, _) = daemon(1);
    let n = 40;
    state.originate_routes((0..n).map(|i| route(i, u16::from(i) + 1)).collect());
    state.hold_limits = HoldLimits {
        prefixes: 4,
        time: Duration::from_secs(3600),
    };
    let mut rx = establish(&mut state, 1);
    let prefixes: Vec<_> = (0..n).map(prefix).collect();
    let mut wire = Wire::default();
    let mut seen_walk = false;
    let mut seen_walked = false;
    for _ in 0..1000 {
        let statuses = read(&state, &prefixes).statuses;
        for (nlri, s) in prefixes.iter().zip(&statuses) {
            match delivery(s) {
                ExportDelivery::Queued => match queue(s) {
                    ExportQueue::Walk => seen_walk = true,
                    ExportQueue::Walked => seen_walked = true,
                    other => panic!("{nlri}: {other:?}"),
                },
                ExportDelivery::Sent => {}
                other => panic!("{nlri}: {other:?}"),
            }
            // Not handed to the session (read, or in its queue): not SENT.
            let in_queue = !rx.is_empty();
            if !wire.held.contains_key(nlri) && !in_queue {
                assert_eq!(delivery(s), ExportDelivery::Queued, "{nlri}: {s:?}");
            }
        }
        if statuses
            .iter()
            .any(|s| delivery(s) == ExportDelivery::Queued)
        {
            assert_ne!(end_of_rib(&scope(&state)), EndOfRibStatus::Sent);
        }
        if !wire.take_one(&mut rx) && !state.has_outbound_work() {
            break;
        }
        state.pump_peer(peer());
    }
    assert!(
        seen_walk && seen_walked,
        "walk {seen_walk}, walked {seen_walked}"
    );
    assert_eq!(wire.held.len(), usize::from(n));
    assert!(wire.end_of_rib);
    assert_eq!(end_of_rib(&scope(&state)), EndOfRibStatus::Sent);
}

/// ADR-101: a withdrawal that waits sends the routes it waits for ahead of the
/// initial walk. Such a route is SENT, though the walk has yet to reach it: the
/// walk will owe nothing for it.
#[test]
fn a_route_sent_ahead_of_the_initial_walk_is_sent() {
    let (mut state, _) = daemon(1);
    let n = 40;
    let block: Nlri<Ipv4Addr> = "203.0.113.0/24".parse().unwrap();
    let mut routes: Vec<_> = (0..n).map(|i| route(i, u16::from(i) + 1)).collect();
    routes.push(
        RouteBuilder::new(block, Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(REQUESTED))
            .community(version_community(1))
            .peer_type(PeerType::Local)
            .build(),
    );
    state.originate_routes(routes);
    state.hold_limits = HoldLimits {
        prefixes: 1,
        time: Duration::from_secs(3600),
    };
    let mut rx = establish(&mut state, 1);
    let mut wire = Wire::default();
    for _ in 0..10 {
        wire.take_one(&mut rx);
        if wire.held.contains_key(&block) {
            break;
        }
        state.pump_peer(peer());
    }
    assert!(wire.held.contains_key(&block), "the premise");
    state.withdraw_originated_route(block);
    let mut early = 0;
    for _ in 0..1000 {
        let read_any = wire.take_one(&mut rx);
        for nlri in (0..n).map(prefix) {
            let walk = state.outbound[&peer()].v4.walk;
            if wire.held.contains_key(&nlri) && walk.is_some_and(|walk| walk.is_ahead(nlri)) {
                early += 1;
                let status = one(&state, nlri);
                assert_eq!(
                    delivery(&status),
                    ExportDelivery::Sent,
                    "{nlri}: {status:?}"
                );
            }
        }
        if !read_any && !state.has_outbound_work() {
            break;
        }
        state.pump_peer(peer());
    }
    assert!(early > 0, "nothing went ahead of the walk");
    assert_eq!(wire.held.len(), usize::from(n));
}

// ── End-of-RIB and the replay barrier (ADR-062) ─────────────────────────────

/// ADR-062: End-of-RIB waits for `CompleteReplay`, then for every change
/// accepted before it. The readback reports each: AWAITING_REPLAY before the
/// call; REPLAY_BARRIER while a change from before it is still QUEUED (the
/// peer is not reading); and End-of-RIB is handed over right after the last
/// of them, before a change made after the call. RFC 4724 §4: End-of-RIB is
/// sent "once it completes the initial routing update".
#[test]
fn the_replay_barrier_is_reported_while_it_holds() {
    let (mut state, _) = daemon(2);
    state.startup_gate = StartupGate::new(30);
    state.startup_gate.start_timer(tokio::time::Instant::now());
    assert!(state.startup_gate.expire());
    let mut rx = establish(&mut state, 2);
    let mut wire = Wire::default();
    wire.take(&mut rx);
    assert_eq!(end_of_rib(&scope(&state)), EndOfRibStatus::AwaitingReplay);

    let replay = fill(&mut state, &mut rx, 10);
    state.startup_gate.complete();
    state.release_end_of_rib();
    // A change after the call: not part of the replay.
    state.originate_route(route(50, 1));
    let mut barrier_seen = 0;
    for _ in 0..1000 {
        let scope = scope(&state);
        let statuses = read(&state, &replay).statuses;
        let owed = statuses
            .iter()
            .filter(|s| delivery(s) == ExportDelivery::Queued)
            .count();
        if owed > 0 {
            assert_eq!(
                end_of_rib(&scope),
                EndOfRibStatus::ReplayBarrier,
                "{owed} owed"
            );
            barrier_seen += 1;
        }
        // The peer reads one UPDATE; the pump refills the room.
        let read_one = wire.take_one(&mut rx);
        state.pump_peer(peer());
        if !read_one && rx.is_empty() && !state.has_outbound_work() {
            break;
        }
    }
    assert!(barrier_seen > 0, "precondition: the barrier held");
    assert!(wire.end_of_rib);
    let eor = wire.log.iter().position(|e| e == "eor").unwrap();
    for nlri in &replay {
        let at = wire
            .log
            .iter()
            .position(|e| *e == format!("+{nlri}"))
            .unwrap();
        assert!(at < eor, "{nlri} after End-of-RIB: {:?}", wire.log);
    }
    assert_eq!(end_of_rib(&scope(&state)), EndOfRibStatus::Sent);
}

#[test]
#[should_panic(expected = "ReplayBarrier")]
fn control_barrier_ignored() {
    let _mutant = activate(Mutant::EndOfRibIgnoresBarrier);
    the_replay_barrier_is_reported_while_it_holds();
}

// ── Scope ───────────────────────────────────────────────────────────────────

/// `n` IPv6 host prefixes in the documentation range, none in the table.
fn many(n: usize) -> Vec<AnyPrefix> {
    (0..n)
        .map(|i| {
            let address =
                Ipv6Addr::from(0x2001_0db8_0000_0000_0000_0000_0000_0000_u128 + i as u128);
            AnyPrefix::V6(Nlri::new(address, 128).unwrap())
        })
        .collect()
}

/// A re-evaluation walk under the same policy owes an unchanged prefix
/// nothing; a ROUTE-REFRESH asked for while it runs is a follow-up pass that
/// re-sends everything the peer holds (RFC 2918 §4: the speaker "re-advertise
/// to the peer the Adj-RIB-Out"). A prefix the walk has yet to reach is
/// therefore still owed: QUEUED behind the walk, as a refresh announcement,
/// and the wire then re-announces it. Found by review: the readback looked
/// only at the walk under way, and said SENT.
#[test]
fn a_refresh_behind_a_walk_that_owes_nothing_is_queued() {
    let (mut state, _) = daemon(64);
    let n = 40;
    let mut rx = establish(&mut state, 64);
    state.originate_routes((0..n).map(|i| route(i, 1)).collect());
    let mut wire = Wire::default();
    settle(&mut state, &mut rx, &mut wire);
    assert_eq!(wire.held.len(), usize::from(n));

    state.hold_limits = HoldLimits {
        prefixes: 4,
        time: Duration::from_secs(3600),
    };
    // The same policy: the walk finds nothing changed.
    state.set_export_default(peer(), ironbgp_policy::DefaultAction::Accept);
    state.on_route_refresh(peer(), AfiSafi::IPV4_UNICAST);
    let last = prefix(n - 1);
    let status = one(&state, last);
    assert_eq!(delivery(&status), ExportDelivery::Queued, "{status:?}");
    assert_eq!(queue(&status), ExportQueue::FollowUp, "{status:?}");
    assert_eq!(action(&status), ExportAction::Announce, "{status:?}");
    assert_eq!(
        proto::ExportWalk::try_from(status.walk).unwrap(),
        proto::ExportWalk::Refresh,
        "{status:?}"
    );

    wire.log.clear();
    settle(&mut state, &mut rx, &mut wire);
    assert!(
        wire.log.contains(&format!("+{last}")),
        "the refresh re-announced it: {:?}",
        wire.log
    );
    assert_eq!(delivery(&one(&state, last)), ExportDelivery::Sent);
}

/// 300 prefixes are read in two chunks. A session that ends and comes back
/// between them would make the response mix two sessions: refused.
#[test]
fn a_session_change_between_chunks_refuses_the_read() {
    let (mut state, _) = daemon(64);
    let _rx = establish(&mut state, 64);
    let mut read = ExportRead::new(peer(), many(300), None, None);
    assert_eq!(
        read.step(&state, HOLD),
        Ok(true),
        "precondition: two chunks"
    );
    terminate(&mut state);
    let _rx = establish(&mut state, 64);
    assert!(
        matches!(read.step(&state, HOLD), Err(ReadRefused::Changed { first, now })
            if first.session_generation != now.session_generation),
        "a read across two sessions"
    );
}

#[test]
#[should_panic(expected = "a read across two sessions")]
fn control_session_change_ignored() {
    let _mutant = activate(Mutant::ReadbackIgnoresScopeChange);
    a_session_change_between_chunks_refuses_the_read();
}

/// Likewise an export policy change between chunks.
#[test]
fn a_config_change_between_chunks_refuses_the_read() {
    let (mut state, _) = daemon(64);
    let mut read = ExportRead::new(peer(), many(300), None, None);
    assert_eq!(read.step(&state, HOLD), Ok(true));
    state.set_export_default(peer(), ironbgp_policy::DefaultAction::Reject);
    assert!(
        matches!(read.step(&state, HOLD), Err(ReadRefused::Changed { first, now })
            if first.config_generation != now.config_generation),
        "a read across two configurations"
    );
}

#[test]
#[should_panic(expected = "a read across two configurations")]
fn control_config_change_ignored() {
    let _mutant = activate(Mutant::ReadbackIgnoresScopeChange);
    a_config_change_between_chunks_refuses_the_read();
}

/// A caller that pins the scope it read before is refused once it is
/// another, so answers to several requests are of one session and one
/// configuration or fail.
#[test]
fn an_expected_scope_that_is_not_current_is_refused() {
    let (mut state, _) = daemon(64);
    let _rx = establish(&mut state, 64);
    let first = scope(&state);
    let ask = |state: &DaemonState, config, session| {
        ExportRead::new(peer(), vec![AnyPrefix::V4(prefix(1))], config, session).step(state, HOLD)
    };
    assert_eq!(
        ask(
            &state,
            Some(first.config_generation),
            Some(first.session_generation)
        ),
        Ok(false)
    );
    terminate(&mut state);
    let _rx = establish(&mut state, 64);
    assert!(matches!(
        ask(
            &state,
            Some(first.config_generation),
            Some(first.session_generation)
        ),
        Err(ReadRefused::NotExpected { .. })
    ));
    terminate(&mut state);
    assert_eq!(
        ask(&state, None, Some(0)),
        Ok(false),
        "no session pinned as 0"
    );
    let removed = state.remove_peer(peer());
    assert!(removed);
    assert_eq!(ask(&state, None, None), Err(ReadRefused::UnknownPeer));
}

// ── Bounds ──────────────────────────────────────────────────────────────────

/// A response is at most MAX_PREFIXES statuses of at most MAX_STATUS_BYTES
/// each, plus a scope: under 512 KiB, whatever the table or peer count. The
/// largest status: every string at its longest text and every enum at its
/// largest value.
#[test]
fn the_largest_status_is_within_its_bound() {
    use prost::Message as _;
    let address = "ffff:ffff:ffff:ffff:ffff:ffff:255.255.255.255".to_string();
    assert_eq!(address.len(), 45);
    let status = proto::ExportStatus {
        prefix: "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff/128".into(),
        selected_source: i32::MAX,
        selected_peer: address.clone(),
        selected_next_hop: address.clone(),
        originated: true,
        requested_next_hop: address.clone(),
        next_hop_requirement: i32::MAX,
        requested_next_hop_resolves: true,
        eligibility: i32::MAX,
        suppression: i32::MAX,
        export_next_hop: address.clone(),
        delivery: i32::MAX,
        pending: i32::MAX,
        queue: i32::MAX,
        walk: i32::MAX,
        queued_action: i32::MAX,
        outbound_next_hop: address.clone(),
    };
    let size = status.encoded_len();
    assert!(size <= MAX_STATUS_BYTES, "{size}");
    let family = proto::ExportFamilyScope {
        negotiated: true,
        selection_deferred: true,
        end_of_rib: i32::MAX,
    };
    let response = proto::GetExportStatusResponse {
        scope: Some(proto::ExportScope {
            peer_address: address,
            daemon_instance_id: "x".repeat(64),
            config_generation: u64::MAX,
            established: true,
            session_generation: u64::MAX,
            ipv4: Some(family),
            ipv6: Some(family),
            session_queue_depth: u32::MAX,
        }),
        statuses: vec![status; MAX_PREFIXES],
    };
    let total = response.encoded_len();
    assert!(total < 512 * 1024, "{total}");
    eprintln!("largest status {size} B, largest response {total} B");
}

// ── RFC 1997 well-known communities (#695) ──────────────────────────────────

/// A second external peer, which the received routes come from. Its export
/// policy rejects everything, so the routes it is sent never matter here.
const SOURCE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 30);
const SOURCE_AS: u32 = 64498;

fn source() -> IpAddr {
    IpAddr::V4(SOURCE)
}

/// [`daemon`] with the source peer too, both sessions established. Returns
/// the peer's queue and the source's.
fn daemon_with_source(
    capacity: usize,
) -> (
    DaemonState,
    mpsc::Receiver<UpdateMessage>,
    mpsc::Receiver<UpdateMessage>,
) {
    let (mut state, _) =
        make_state_configured(LOCAL_AS, &[(peer(), PEER_AS), (source(), SOURCE_AS)], |p| {
            if p.address == source() {
                p.export_default = Some(crate::config::ExportDefault::Reject);
            }
        });
    state.set_oracles(Oracle, Oracle);
    let rx = establish(&mut state, capacity);
    let (tx, source_rx) = mpsc::channel(1024);
    state.adopt_update_queue(source(), Some(UpdateSender(tx)));
    state.on_established(
        source(),
        SOURCE,
        PeerType::External,
        SOURCE_AS,
        90,
        &[Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)],
        Some(IpAddr::V4(LOCAL_ADDR)),
    );
    (state, rx, source_rx)
}

/// The source peer announces prefix `i`, at `version`, with `well_known`.
fn receive(state: &mut DaemonState, i: u8, version: u16, well_known: &[Community]) {
    let mut communities = vec![version_community(version)];
    communities.extend_from_slice(well_known);
    let notification = state.on_route_update(
        source(),
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![ironbgp_types::Asn::new(
                    SOURCE_AS,
                )])),
                PathAttribute::NextHop(REQUESTED),
                PathAttribute::Communities(communities),
            ],
            announced: vec![prefix(i)],
        },
    );
    assert!(notification.is_none(), "{notification:?}");
}

/// Originates prefix `i`, at `version`, with `well_known`.
fn originate(state: &mut DaemonState, i: u8, version: u16, well_known: &[Community]) {
    let mut builder = RouteBuilder::new(prefix(i), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V4(REQUESTED))
        .community(version_community(version))
        .peer_type(PeerType::Local);
    for &c in well_known {
        builder = builder.community(c);
    }
    state.originate_route(builder.build());
}

/// [`settle`] for both sessions, through the MRAI interval.
fn settle_both(
    state: &mut DaemonState,
    rx: &mut mpsc::Receiver<UpdateMessage>,
    source_rx: &mut mpsc::Receiver<UpdateMessage>,
    wire: &mut Wire,
) {
    for round in 0..2 {
        for _ in 0..10_000 {
            wire.take(rx);
            while source_rx.try_recv().is_ok() {}
            state.pump_peer(peer());
            state.pump_peer(source());
            if rx.is_empty() && !state.has_outbound_work() {
                break;
            }
        }
        if round == 0 {
            expire_mrai(state);
        }
    }
    assert!(rx.is_empty() && !state.has_outbound_work(), "never settled");
}

/// Asserts that the peer holds exactly the prefixes `want` gives, with the
/// well-known communities it gives, and that the readback says the same:
/// ELIGIBLE and SENT for each one held, SUPPRESSED (EXPORT_POLICY) and
/// NOT_ADVERTISED, with no export next hop, for each one not.
fn agree(state: &DaemonState, wire: &Wire, want: &[(u8, Option<Vec<Community>>)], at: &str) {
    for (i, want) in want {
        let status = one(state, prefix(*i));
        let held = wire.well_known.get(&prefix(*i));
        assert_eq!(held, want.as_ref(), "{at}: prefix {i} on the wire");
        if want.is_some() {
            assert_eq!(
                eligibility(&status),
                ExportEligibility::Eligible,
                "{at}: prefix {i}: {status:?}"
            );
            assert_eq!(delivery(&status), ExportDelivery::Sent, "{at}: prefix {i}");
        } else {
            assert_eq!(
                eligibility(&status),
                ExportEligibility::Suppressed,
                "{at}: prefix {i}: {status:?}"
            );
            assert_eq!(
                suppression(&status),
                ExportSuppression::ExportPolicy,
                "{at}: prefix {i}"
            );
            assert_eq!(
                delivery(&status),
                ExportDelivery::NotAdvertised,
                "{at}: prefix {i}"
            );
            assert_eq!(status.export_next_hop, "", "{at}: prefix {i}");
        }
    }
}

/// RFC 1997: a route *received* carrying NO_EXPORT, NO_ADVERTISE or
/// NO_EXPORT_SUBCONFED "MUST NOT be advertised" to an external peer; one this
/// speaker originated with any of them is sent, with it (#695). The wire and
/// the readback agree throughout: at first; after the peer's export policy
/// rejects everything and then accepts again (a re-evaluation walk: a
/// received route stays contained); and after the routes change whether they
/// may be sent (a received route losing its community is announced, one
/// gaining one is withdrawn, an originated one losing it is sent without it).
#[test]
fn well_known_communities_readback_agrees_with_the_wire() {
    use Community as C;
    let (mut state, mut rx, mut source_rx) = daemon_with_source(64);
    let mut wire = Wire::default();
    receive(&mut state, 10, 1, &[C::NO_EXPORT]);
    receive(&mut state, 11, 1, &[C::NO_ADVERTISE]);
    receive(&mut state, 12, 1, &[C::NO_EXPORT_SUBCONFED]);
    receive(&mut state, 13, 1, &[]);
    originate(&mut state, 20, 1, &[C::NO_EXPORT]);
    originate(&mut state, 21, 1, &[C::NO_ADVERTISE]);
    originate(&mut state, 22, 1, &[C::NO_EXPORT_SUBCONFED]);
    settle_both(&mut state, &mut rx, &mut source_rx, &mut wire);
    let first = [
        (10, None),
        (11, None),
        (12, None),
        (13, Some(vec![])),
        (20, Some(vec![C::NO_EXPORT])),
        (21, Some(vec![C::NO_ADVERTISE])),
        (22, Some(vec![C::NO_EXPORT_SUBCONFED])),
    ];
    agree(&state, &wire, &first, "first");

    state.set_export_default(peer(), ironbgp_policy::DefaultAction::Reject);
    settle_both(&mut state, &mut rx, &mut source_rx, &mut wire);
    assert!(wire.held.is_empty(), "{wire:?}");
    state.set_export_default(peer(), ironbgp_policy::DefaultAction::Accept);
    settle_both(&mut state, &mut rx, &mut source_rx, &mut wire);
    agree(&state, &wire, &first, "after re-evaluation");

    receive(&mut state, 10, 2, &[]);
    receive(&mut state, 13, 2, &[C::NO_ADVERTISE]);
    originate(&mut state, 20, 2, &[]);
    settle_both(&mut state, &mut rx, &mut source_rx, &mut wire);
    agree(
        &state,
        &wire,
        &[
            (10, Some(vec![])),
            (13, None),
            (20, Some(vec![])),
            (21, Some(vec![C::NO_ADVERTISE])),
        ],
        "after the changes",
    );
    assert_eq!(wire.held[&prefix(20)].0, 2, "the new version of 20");
}

#[test]
#[should_panic(expected = "first: prefix 20 on the wire")]
fn control_well_known_readback_originated_suppressed() {
    let _mutant = activate(Mutant::OriginatedWellKnownSuppressed);
    well_known_communities_readback_agrees_with_the_wire();
}

/// ADR-018: an `EXACT` origination is refused when a peer would be sent
/// another next hop. NO_EXPORT on the route does not hide such a peer: the
/// route is to be sent to it (#695), so its next hop is judged. Before, the
/// check took the route for one the peer is not sent, and committed it.
#[test]
fn an_exact_origination_with_no_export_is_judged_on_its_next_hop() {
    let exact = RouteBuilder::new(prefix(6), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V4(REQUESTED))
        .community(version_community(1))
        .community(Community::NO_EXPORT)
        .next_hop_required()
        .peer_type(PeerType::Local)
        .build();
    let (mut state, _) = daemon(64);
    let _rx = establish(&mut state, 64);
    let unmet = state.unmet_required_next_hop_v4(&exact);
    assert_eq!(
        unmet.len(),
        1,
        "the eBGP peer rewrites the next hop: {unmet:?}"
    );
    assert_eq!(unmet[0].peer, peer());

    // A peer that preserves it is sent the route with NO_EXPORT.
    let (mut state, _) = daemon_with(64, |p| {
        p.originated_next_hop_v4 = crate::config::OriginatedNextHop::Preserve;
    });
    let mut rx = establish(&mut state, 64);
    assert!(state.unmet_required_next_hop_v4(&exact).is_empty());
    state.originate_route(exact);
    let mut wire = Wire::default();
    wire.take(&mut rx);
    assert_eq!(wire.held[&prefix(6)], (1, REQUESTED), "{wire:?}");
    assert_eq!(wire.well_known[&prefix(6)], vec![Community::NO_EXPORT]);
    let status = one(&state, prefix(6));
    assert_eq!(
        eligibility(&status),
        ExportEligibility::Eligible,
        "{status:?}"
    );
    assert_eq!(delivery(&status), ExportDelivery::Sent);
}

#[test]
#[should_panic(expected = "the eBGP peer rewrites the next hop")]
fn control_exact_with_no_export_originated_suppressed() {
    let _mutant = activate(Mutant::OriginatedWellKnownSuppressed);
    an_exact_origination_with_no_export_is_judged_on_its_next_hop();
}

#[test]
#[should_panic(expected = "seed 1")]
fn control_random_run_originated_suppressed() {
    let _mutant = activate(Mutant::OriginatedWellKnownSuppressed);
    random_run(1);
}

// ── The model ───────────────────────────────────────────────────────────────

/// What the test did, independent of the daemon: what is originated (a
/// version, and whether it carries NO_EXPORT), whether the peer's export
/// policy rejects, and whether the session is up.
#[derive(Default)]
struct Model {
    originated: BTreeMap<u8, (u16, bool)>,
    reject: bool,
    up: bool,
}

impl Model {
    /// The version the peer is to hold, if any. NO_EXPORT does not keep an
    /// originated route back: RFC 1997 restricts routes "received carrying"
    /// it (#695). It is sent with the route.
    fn desired(&self, i: u8) -> Option<u16> {
        let &(version, _no_export) = self.originated.get(&i)?;
        (!self.reject).then_some(version)
    }

    /// The well-known communities the peer is to hold the route with.
    fn desired_well_known(&self, i: u8) -> Option<Vec<Community>> {
        self.desired(i)?;
        let &(_, no_export) = self.originated.get(&i)?;
        Some(if no_export {
            vec![Community::NO_EXPORT]
        } else {
            vec![]
        })
    }

    fn expected_suppression(&self, i: u8) -> ExportSuppression {
        match self.originated.get(&i) {
            None => ExportSuppression::NoSelectedRoute,
            // The policy.
            Some(_) => ExportSuppression::ExportPolicy,
        }
    }
}

/// A small deterministic generator, so a failure can be replayed.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

/// Every readback agrees with the model and with what the session was
/// handed, after every step of a random run: originations (new versions,
/// some with NO_EXPORT), withdrawals, MRAI expiry, an export policy that
/// flips, a session that ends and comes back, and a peer that reads a few
/// UPDATEs at a time from a queue of 3.
///
/// At each check the session's queue is read out without pumping, so
/// "handed" is what the wire view holds. Then for each prefix:
/// - eligibility is the model's;
/// - with no session, delivery is PENDING;
/// - SENT: the peer holds the model's version, with our session address;
/// - NOT_ADVERTISED: the peer holds nothing, and the model wants nothing;
/// - QUEUED announce / withdraw: the model wants a route / none;
/// - whenever the peer's view differs from the model's, QUEUED (never SENT
///   or NOT_ADVERTISED while the peer has not been handed the current
///   state).
#[test]
fn the_readback_agrees_with_the_wire_in_a_random_run() {
    // 500 seeds passed when this was written; 16 keep CI quick.
    for seed in 1..=16 {
        random_run(seed);
    }
}

#[test]
#[should_panic(expected = "delivery: ")]
fn control_random_run_queue_ignored() {
    let _mutant = activate(Mutant::ReadbackIgnoresQueue);
    random_run(1);
}

fn random_run(seed: u64) {
    const N: u8 = 24;
    const CAPACITY: usize = 3;
    let mut rng = Lcg(seed);
    let (mut state, _) = daemon(CAPACITY);
    // Walks span several pump turns, so that changes, refreshes and
    // re-evaluations meet a walk under way.
    state.hold_limits = HoldLimits {
        prefixes: 3,
        time: Duration::from_secs(3600),
    };
    let mut rx = establish(&mut state, CAPACITY);
    let mut model = Model {
        up: true,
        ..Model::default()
    };
    let mut wire = Wire::default();
    let mut version = 0_u16;
    let prefixes: Vec<_> = (0..N).map(prefix).collect();
    // Prefixes the last read said were SENT or NOT_ADVERTISED: nothing owed.
    let mut settled: Vec<Nlri<Ipv4Addr>> = Vec::new();
    for step in 0..400 {
        // Whether this step only lets what is owed move (the pump, the peer
        // reading, MRAI ending), changing nothing the readback derives from.
        let mut passive = true;
        let mark = wire.log.len();
        match rng.next(11) {
            0..=2 => {
                passive = false;
                let i = u8::try_from(rng.next(u64::from(N))).unwrap();
                version += 1;
                let no_export = rng.next(5) == 0;
                let mut builder = RouteBuilder::new(prefix(i), Origin::Igp, AsPath::new())
                    .next_hop(NextHop::V4(REQUESTED))
                    .community(version_community(version))
                    .peer_type(PeerType::Local);
                if no_export {
                    builder = builder.community(Community::NO_EXPORT);
                }
                state.originate_route(builder.build());
                model.originated.insert(i, (version, no_export));
            }
            3 => {
                passive = false;
                let i = u8::try_from(rng.next(u64::from(N))).unwrap();
                state.withdraw_originated_route(prefix(i));
                model.originated.remove(&i);
            }
            4 | 5 => {
                for _ in 0..=rng.next(3) {
                    wire.take_one(&mut rx);
                }
                state.pump_peer(peer());
            }
            6 => {
                expire_mrai(&mut state);
            }
            7 if rng.next(4) == 0 => {
                passive = false;
                // Half the time the same policy again: a re-evaluation walk
                // that finds nothing changed.
                if rng.next(2) == 0 {
                    model.reject = !model.reject;
                }
                let action = if model.reject {
                    ironbgp_policy::DefaultAction::Reject
                } else {
                    ironbgp_policy::DefaultAction::Accept
                };
                state.set_export_default(peer(), action);
            }
            8 if rng.next(6) == 0 => {
                passive = false;
                if model.up {
                    terminate(&mut state);
                    // The session's queue goes with it (RFC 4271 §3.1: a
                    // closed session's routes are withdrawn at the peer).
                    while rx.try_recv().is_ok() {}
                    wire = Wire::default();
                    model.up = false;
                } else {
                    rx = establish(&mut state, CAPACITY);
                    model.up = true;
                }
            }
            // RFC 2918 §4: the peer asks for the Adj-RIB-Out again.
            9 if rng.next(4) == 0 => {
                passive = false;
                state.on_route_refresh(peer(), AfiSafi::IPV4_UNICAST);
            }
            _ => state.pump_peer(peer()),
        }
        let settled_now = check(&state, &mut rx, &mut wire, &model, &prefixes, seed, step);
        // A prefix with nothing owed gets no UPDATE, and comes to owe none,
        // until something changes.
        if passive {
            for nlri in &settled {
                assert!(
                    settled_now.contains(nlri),
                    "seed {seed} step {step}: {nlri} was SENT or NOT_ADVERTISED, \
                     with nothing owed, and now owes an UPDATE though nothing changed"
                );
                let sent = wire.log[mark..]
                    .iter()
                    .any(|e| e == &format!("+{nlri}") || e == &format!("-{nlri}"));
                assert!(
                    !sent,
                    "seed {seed} step {step}: {nlri} was SENT or NOT_ADVERTISED, \
                     with nothing owed, and then an UPDATE for it went out"
                );
            }
        }
        settled = settled_now;
    }
    // Converged: the peer reads everything, and the readback is the model.
    if !model.up {
        rx = establish(&mut state, CAPACITY);
        model.up = true;
    }
    // MRAI holds announcements until their interval ends.
    settle(&mut state, &mut rx, &mut wire);
    expire_mrai(&mut state);
    settle(&mut state, &mut rx, &mut wire);
    let statuses = read(&state, &prefixes).statuses;
    for (i, s) in (0..N).zip(&statuses) {
        let want = model.desired(i);
        assert_eq!(
            wire.held.get(&prefix(i)).map(|h| h.0),
            want,
            "seed {seed}, {i}"
        );
        assert_eq!(
            wire.well_known.get(&prefix(i)),
            model.desired_well_known(i).as_ref(),
            "seed {seed}, {i}: the well-known communities sent"
        );
        let expected = if want.is_some() {
            ExportDelivery::Sent
        } else {
            ExportDelivery::NotAdvertised
        };
        assert_eq!(delivery(s), expected, "seed {seed}, {i}: {s:?}");
    }
}

fn check(
    state: &DaemonState,
    rx: &mut mpsc::Receiver<UpdateMessage>,
    wire: &mut Wire,
    model: &Model,
    prefixes: &[Nlri<Ipv4Addr>],
    seed: u64,
    step: usize,
) -> Vec<Nlri<Ipv4Addr>> {
    // Everything handed so far, read without letting the pump run.
    wire.take(rx);
    let response = read(state, prefixes);
    let mut settled = Vec::new();
    let scope = response.scope.unwrap();
    assert_eq!(scope.established, model.up, "seed {seed} step {step}");
    for (i, s) in (0_u8..).zip(&response.statuses) {
        let at = format!("seed {seed} step {step} prefix {i}: {s:?}");
        let want = model.desired(i);
        if want.is_some() {
            assert_eq!(eligibility(s), ExportEligibility::Eligible, "{at}");
        } else {
            assert_eq!(eligibility(s), ExportEligibility::Suppressed, "{at}");
            assert_eq!(suppression(s), model.expected_suppression(i), "{at}");
        }
        if !model.up {
            assert_eq!(delivery(s), ExportDelivery::Pending, "{at}");
            continue;
        }
        let held = wire.held.get(&prefix(i));
        if matches!(
            delivery(s),
            ExportDelivery::Sent | ExportDelivery::NotAdvertised
        ) {
            settled.push(prefix(i));
        }
        match delivery(s) {
            ExportDelivery::Sent => {
                assert_eq!(
                    held.map(|h| h.0),
                    want,
                    "delivery: SENT but not handed: {at}"
                );
                assert_eq!(held.map(|h| h.1), Some(LOCAL_ADDR), "{at}");
                assert_eq!(s.outbound_next_hop, LOCAL_ADDR.to_string(), "{at}");
            }
            ExportDelivery::NotAdvertised => {
                assert!(
                    held.is_none() && want.is_none(),
                    "delivery: NOT_ADVERTISED, yet held or wanted: {at}"
                );
            }
            ExportDelivery::Queued => match action(s) {
                ExportAction::Announce => assert!(want.is_some(), "{at}"),
                ExportAction::Withdraw => assert!(want.is_none(), "{at}"),
                ExportAction::Unspecified => panic!("{at}"),
            },
            other => panic!("{other:?}: {at}"),
        }
        if held.map(|h| h.0) != want {
            assert_eq!(
                delivery(s),
                ExportDelivery::Queued,
                "the peer's view is not current, so QUEUED: {at}"
            );
        }
    }
    settled
}

/// The readback's hold of the shared lock is bounded like a pump's: at most
/// [`CHUNK`](super::export_status::CHUNK) prefixes, or the pump's 2 ms,
/// whichever comes first. A request of the most prefixes is read in
/// several holds.
#[test]
fn a_full_request_is_read_in_several_holds() {
    let (mut state, _) = daemon(64);
    let _rx = establish(&mut state, 64);
    let mut read = ExportRead::new(peer(), many(MAX_PREFIXES), None, None);
    let mut holds = 1;
    while read.step(&state, HOLD).unwrap() {
        holds += 1;
    }
    assert!(
        holds >= MAX_PREFIXES / super::export_status::CHUNK,
        "{holds}"
    );
    assert_eq!(read.finish().statuses.len(), MAX_PREFIXES);
}
