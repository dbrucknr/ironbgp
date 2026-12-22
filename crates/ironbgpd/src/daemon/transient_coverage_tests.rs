// daemon/transient_coverage_tests.rs — issues #607, #673, ADR-101: an address that stays
// blocked through a change must not be uncovered at the receiver, not even
// between two UPDATEs.
//
// The controller replaces a block by others that cover the same addresses, and
// makes before it breaks: it originates the new routes, waits for the answer,
// then withdraws the old. Every desired set it ever asks for therefore covers
// the addresses, and so must every state the receiver passes through.
//
// The receiver applies each UPDATE as RFC 4271 says. §3.1: an announcement
// replaces the route for its prefix, a withdrawal removes it. §4.3: "A BGP
// speaker SHOULD treat an UPDATE message of this form [one prefix in both
// fields] as though the WITHDRAWN ROUTES do not contain the address prefix", so
// withdrawals are applied before announcements. §9.1.4: overlapping routes are
// both installed, so an address is covered if any held prefix contains it.
// Nothing here reads the daemon's own tables.
//
// RFC 4724 §4.2 adds a removal with no UPDATE for the prefix: "Once the
// End-of-RIB marker for an address family is received from the peer, it MUST
// immediately remove any routes from the peer that are still marked as stale".
// A receiver that kept our routes across a session loss is modelled so.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use ironbgp_policy::DefaultAction;
use ironbgp_rib::{RouteBuilder, UnsentIndex};
use ironbgp_rpki::RtrHandle;
use ironbgp_session::message::{
    Capability, GracefulRestartFamily, MpReachNlri, PathAttribute, Prefix, UpdateMessage,
};
use ironbgp_session::transport::{TerminationReason, UPDATE_CHANNEL, UpdateSender};
use ironbgp_types::{AfiSafi, AsPath, Asn, Community, NextHop, Nlri, Origin, PeerType};
use tokio::sync::mpsc;

use super::DaemonState;
use super::deferral::SelectionDeferral;
use super::mutants::{self, Mutant};
use super::outbound_queue::{FamilyQueue, HoldLimits, PendingSpare, Spare};
use super::overlap::{WAITING_CHECKS, WaitingSpare, index_trace};
use super::peering::{install_rov_import_term, retired};
use super::startup_gate::StartupGate;
use super::tests::make_state;

const LOCAL_AS: u32 = 64496;
const PEER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);

#[derive(Debug, Clone, Copy)]
enum Fam {
    V4,
    V6,
}

/// The whole block, its two halves, and one address of each half.
struct Names {
    whole: &'static str,
    halves: [&'static str; 2],
    addresses: [&'static str; 2],
}

impl Fam {
    fn names(self) -> Names {
        match self {
            Fam::V4 => Names {
                whole: "198.51.100.0/24",
                halves: ["198.51.100.0/25", "198.51.100.128/25"],
                addresses: ["198.51.100.1", "198.51.100.200"],
            },
            Fam::V6 => Names {
                whole: "2001:db8:1::/48",
                halves: ["2001:db8:1::/49", "2001:db8:1:8000::/49"],
                addresses: ["2001:db8:1::1", "2001:db8:1:8000::1"],
            },
        }
    }

    /// The `i`th block unrelated to the change under test.
    fn other(self, i: u32) -> String {
        match self {
            Fam::V4 => format!("10.{}.{}.0/24", i >> 8, i & 255),
            Fam::V6 => format!("2001:db8:f:{i:x}::/64"),
        }
    }
}

// ── The receiver ─────────────────────────────────────────────────────────────

/// (address, length) pairs the receiver holds: from this session, and kept
/// stale from the last (RFC 4724 §4.2).
#[derive(Default)]
struct Receiver(BTreeSet<(IpAddr, u8)>, BTreeSet<(IpAddr, u8)>);

impl Receiver {
    fn apply(&mut self, update: &UpdateMessage) {
        let mp = |p: &Prefix| match p {
            Prefix::V4(n) => (IpAddr::V4(n.prefix().ip()), n.prefix_len()),
            Prefix::V6(n) => (IpAddr::V6(n.prefix().ip()), n.prefix_len()),
        };
        let v4 = |n: &Nlri<Ipv4Addr>| (IpAddr::V4(n.prefix().ip()), n.prefix_len());
        // End-of-RIB (RFC 4724 §2), IPv4: the empty UPDATE; IPv6: only an
        // MP_UNREACH_NLRI with no prefixes.
        let end_of_rib = update.withdrawn.is_empty()
            && update.announced.is_empty()
            && match update.attributes.as_slice() {
                [] => Some(true),
                [PathAttribute::MpUnreachNlri(u)] if u.prefixes.is_empty() => Some(false),
                _ => None,
            }
            .is_some_and(|v4| {
                self.1.retain(|(a, _)| a.is_ipv4() != v4);
                true
            });
        if end_of_rib {
            return;
        }
        for n in &update.withdrawn {
            self.0.remove(&v4(n));
            self.1.remove(&v4(n));
        }
        for a in &update.attributes {
            if let PathAttribute::MpUnreachNlri(u) = a {
                for p in &u.prefixes {
                    self.0.remove(&mp(p));
                    self.1.remove(&mp(p));
                }
            }
        }
        for a in &update.attributes {
            if let PathAttribute::MpReachNlri(r) = a {
                self.0.extend(r.prefixes.iter().map(mp));
            }
        }
        self.0.extend(update.announced.iter().map(v4));
    }

    fn covers(&self, address: &str) -> bool {
        let bits = |a: IpAddr| match a {
            IpAddr::V4(a) => (u128::from(u32::from(a)) << 96, 32),
            IpAddr::V6(a) => (u128::from(a), 128),
        };
        let (address, width) = bits(address.parse().unwrap());
        self.0.iter().chain(&self.1).any(|&(net, len)| {
            let (net, w) = bits(net);
            w == width && (len == 0 || (net ^ address) >> (128 - u32::from(len)) == 0)
        })
    }
}

// ── The daemon ───────────────────────────────────────────────────────────────

struct World {
    state: DaemonState,
    rx: mpsc::Receiver<UpdateMessage>,
    peer: Receiver,
    watched: Vec<&'static str>,
    /// Each UPDATE after which a watched address was uncovered.
    gaps: Vec<String>,
    updates: usize,
    /// The ROAs that export validates against (RFC 8893).
    rtr: RtrHandle,
    /// Those of the peer's OPEN.
    capabilities: Vec<Capability>,
}

impl World {
    fn new(capacity: usize) -> Self {
        let ip = IpAddr::V4(PEER);
        let (mut state, _) = make_state(LOCAL_AS, &[(ip, LOCAL_AS)]);
        let rtr = ironbgp_rpki::for_testing(std::iter::empty(), std::iter::empty());
        state.install_rpki_export_terms(&rtr);
        let (tx, rx) = mpsc::channel(capacity);
        state.adopt_update_queue(ip, Some(UpdateSender(tx)));
        let mut world = Self {
            state,
            rx,
            peer: Receiver::default(),
            watched: vec![],
            gaps: vec![],
            updates: 0,
            rtr,
            capabilities: vec![
                Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
                Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            ],
        };
        world.establish();
        world
    }

    fn establish(&mut self) {
        self.state.on_established(
            IpAddr::V4(PEER),
            PEER,
            PeerType::Internal,
            LOCAL_AS,
            90,
            &self.capabilities,
            None,
        );
    }

    /// The session is lost and Established again, with a queue of `capacity`;
    /// `graceful`: the peer keeps our routes, stale.
    fn restart(&mut self, capacity: usize, graceful: bool) {
        self.lose(graceful);
        self.reconnect(capacity);
    }

    fn lose(&mut self, graceful: bool) {
        let ip = IpAddr::V4(PEER);
        super::handle_session_terminated(&mut self.state, ip, TerminationReason::Unclean);
        let held = std::mem::take(&mut self.peer.0);
        if graceful {
            self.peer.1.extend(held);
        }
    }

    fn reconnect(&mut self, capacity: usize) {
        let (tx, rx) = mpsc::channel(capacity);
        self.rx = rx;
        self.state
            .adopt_update_queue(IpAddr::V4(PEER), Some(UpdateSender(tx)));
        self.establish();
    }

    /// The peer reads one message, if there is one, judged.
    fn read_one(&mut self) -> Option<UpdateMessage> {
        let update = self.rx.try_recv().ok()?;
        self.peer.apply(&update);
        self.updates += 1;
        for address in &self.watched {
            if !self.peer.covers(address) {
                self.gaps
                    .push(format!("UPDATE {}: {address} uncovered", self.updates));
            }
        }
        Some(update)
    }

    /// The peer reads everything it is owed, judged after every UPDATE. If
    /// the daemon has work and sends nothing, turn after turn, or never
    /// stops, that is a failure too.
    fn drain(&mut self) {
        let mut idle = 0;
        for _ in 0..100_000 {
            while self.read_one().is_some() {
                idle = 0;
            }
            if !self.state.has_outbound_work() {
                return;
            }
            if idle == 2_000 {
                break;
            }
            idle += 1;
            self.state.pump_all();
        }
        self.gaps.push("the session never settles".to_owned());
    }

    /// `OriginateRoute`.
    fn originate(&mut self, prefix: &str, med: u32) {
        match prefix.parse() {
            Ok(n) => self.state.originate_route(route(n, "192.0.2.1", med)),
            Err(_) => {
                self.state
                    .originate_route_v6(route(prefix.parse().unwrap(), "2001:db8::1", med));
            }
        }
    }

    /// `OriginateRoutes`, one request.
    fn originate_batch(&mut self, fam: Fam, batch: &[(String, u32)]) {
        match fam {
            Fam::V4 => self.state.originate_routes(
                batch
                    .iter()
                    .map(|(p, med)| route(p.parse().unwrap(), "192.0.2.1", *med))
                    .collect(),
            ),
            Fam::V6 => self.state.originate_routes_v6(
                batch
                    .iter()
                    .map(|(p, med)| route(p.parse().unwrap(), "2001:db8::1", *med))
                    .collect(),
            ),
        }
    }

    /// `WithdrawOriginatedRoute`.
    fn withdraw(&mut self, prefix: &str) {
        match prefix.parse() {
            Ok(n) => self.state.withdraw_originated_route(n),
            Err(_) => self
                .state
                .withdraw_originated_route_v6(prefix.parse().unwrap()),
        }
    }

    /// `WithdrawOriginatedRoutes`, one request.
    fn withdraw_batch(&mut self, fam: Fam, prefixes: &[&str]) {
        match fam {
            Fam::V4 => self.state.withdraw_originated_routes(
                &prefixes
                    .iter()
                    .map(|p| p.parse().unwrap())
                    .collect::<Vec<_>>(),
            ),
            Fam::V6 => self.state.withdraw_originated_routes_v6(
                &prefixes
                    .iter()
                    .map(|p| p.parse().unwrap())
                    .collect::<Vec<_>>(),
            ),
        }
    }
}

fn route<A: ironbgp_types::IpAddress>(
    nlri: Nlri<A>,
    next_hop: &str,
    med: u32,
) -> ironbgp_rib::Route<A> {
    let next_hop = match next_hop.parse().unwrap() {
        IpAddr::V4(a) => NextHop::V4(a),
        IpAddr::V6(a) => NextHop::V6(a),
    };
    RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
        .next_hop(next_hop)
        .med(med.into())
        .peer_type(PeerType::Local)
        .build()
}

/// Fails with what `scenario` found.
fn passes(scenario: fn() -> Vec<String>) {
    let failed = scenario();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

// ── Replacements ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
enum Calls {
    /// `OriginateRoute`s, then `WithdrawOriginatedRoute`s.
    Single,
    /// `OriginateRoutes`, then `WithdrawOriginatedRoutes`.
    Batch,
    /// `OriginateRoutes` of `others` blocks and then the new routes, then a
    /// `WithdrawOriginatedRoute` for each old one.
    BatchThenSingle,
}

/// Replaces the block by its halves (`split`) or the halves by the block, with
/// `others` unrelated blocks originated just before by a controller that does
/// not wait for the peer, which reads only at the end. Returns the gaps.
fn replace(fam: Fam, split: bool, calls: Calls, others: u32, capacity: usize) -> Vec<String> {
    let names = fam.names();
    let (old, new) = if split {
        (vec![names.whole], names.halves.to_vec())
    } else {
        (names.halves.to_vec(), vec![names.whole])
    };
    let mut world = World::new(capacity);
    for p in &old {
        world.originate(p, 5);
    }
    world.drain();
    // The premise: the old block is at the peer.
    for address in names.addresses {
        assert!(world.peer.covers(address));
    }
    world.watched = names.addresses.to_vec();

    let mut batch: Vec<(String, u32)> = (0..others).map(|i| (fam.other(i), 1000 + i)).collect();
    batch.extend(new.iter().map(|p| ((*p).to_owned(), 5)));
    if calls == Calls::Single {
        for (p, med) in &batch {
            world.originate(p, *med);
        }
    } else {
        world.originate_batch(fam, &batch);
    }
    if calls == Calls::Batch {
        world.withdraw_batch(fam, &old);
    } else {
        for p in &old {
            world.withdraw(p);
        }
    }
    world.drain();

    // Converged: exactly the new routes and the others.
    assert_eq!(world.peer.0.len(), new.len() + others as usize);
    for address in names.addresses {
        assert!(world.peer.covers(address), "final state");
    }
    world.gaps
}

fn every_replacement(others: u32, capacity: usize) -> Vec<String> {
    let mut failed = vec![];
    for fam in [Fam::V4, Fam::V6] {
        for split in [true, false] {
            for calls in [Calls::Single, Calls::Batch, Calls::BatchThenSingle] {
                let gaps = replace(fam, split, calls, others, capacity);
                eprintln!("{fam:?} split={split} {calls:?}: {gaps:?}");
                if !gaps.is_empty() {
                    failed.push(format!("{fam:?} split={split} {calls:?}: {gaps:?}"));
                }
            }
        }
    }
    failed
}

/// Control for the oracle and the driver: with room in the session's queue for
/// everything, no replacement opens a gap.
#[test]
fn no_gap_while_the_session_queue_has_room() {
    assert_eq!(every_replacement(0, 64), Vec::<String>::new());
    assert_eq!(every_replacement(20, 64), Vec::<String>::new());
}

/// Negative control: a controller that withdraws first does open a gap, so the
/// oracle sees one.
#[test]
fn the_oracle_sees_a_controller_that_breaks_before_it_makes() {
    let names = Fam::V4.names();
    let mut world = World::new(64);
    world.originate(names.whole, 5);
    world.drain();
    world.watched = names.addresses.to_vec();
    world.withdraw(names.whole);
    world.originate(names.halves[0], 5);
    world.originate(names.halves[1], 5);
    world.drain();
    assert!(!world.gaps.is_empty());
}

/// The daemon's own queue depth, filled by unrelated blocks that share no
/// attributes: make-before-break must hold.
fn behind_a_full_session_queue() -> Vec<String> {
    every_replacement(u32::try_from(UPDATE_CHANNEL).unwrap(), UPDATE_CHANNEL)
}

#[test]
fn no_gap_behind_a_full_session_queue() {
    passes(behind_a_full_session_queue);
}

// ── A walk, and End-of-RIB ───────────────────────────────────────────────────

/// Blocks that sort before (`true`) or after the block under test, so that a
/// walk visits them before it, or never (its range ends at the block).
fn beside(fam: Fam, before: bool, i: u32) -> String {
    match (fam, before) {
        (Fam::V4, true) => format!("10.{}.{}.0/24", i >> 8, i & 255),
        (Fam::V4, false) => format!("203.0.113.{i}/32"),
        (Fam::V6, true) => format!("2001:db8:0:{i:x}::/64"),
        (Fam::V6, false) => format!("2001:db8:f:{i:x}::/64"),
    }
}

/// A hold visits a few prefixes, so a short table is a long walk.
fn short_holds(world: &mut World) {
    world.state.hold_limits = HoldLimits {
        prefixes: 8,
        time: Duration::from_secs(3600),
    };
}

/// The old and the new route are in the table, far apart, and `begin` starts a
/// walk of it. The old one is withdrawn when the walk has sent it and has not
/// yet reached the new.
fn withdrawn_during_a_walk(begin: fn(&mut World)) -> Vec<String> {
    let mut failed = vec![];
    for (fam, old, new, address) in [
        (Fam::V4, "10.0.0.0/8", "10.200.0.1/32", "10.200.0.1"),
        (
            Fam::V6,
            "2001:db8::/32",
            "2001:db8:ffff::1/128",
            "2001:db8:ffff::1",
        ),
    ] {
        let mut world = World::new(2);
        short_holds(&mut world);
        world.originate(old, 5);
        let table: Vec<_> = (0..100).map(|i| (fam.other(i), 1000 + i)).collect();
        world.originate_batch(fam, &table);
        world.originate(new, 6);
        world.drain();

        begin(&mut world);
        // The premise: the peer holds nothing when the walk starts.
        assert!(!world.peer.covers(address));
        while !world.peer.covers(address) {
            match world.rx.try_recv() {
                Ok(update) => world.peer.apply(&update),
                Err(_) => world.state.pump_all(),
            }
        }
        // The premise: one route, the old one, covers the address.
        let addr: IpAddr = address.parse().unwrap();
        assert!(!world.peer.0.iter().any(|&(a, _)| a == addr));
        world.watched = vec![address];
        world.withdraw(old);
        world.drain();
        assert!(world.peer.covers(address), "final state");
        if let Some(first) = world.gaps.first() {
            failed.push(format!(
                "{fam:?}: {} UPDATEs, from {first}",
                world.gaps.len()
            ));
        }
    }
    failed
}

/// The walk has marked the new route, which is inside the old one and next to
/// it in the table, and has sent the old one; the peer has read only that when
/// the old one is withdrawn. The new route is then pending in `walked`, noted
/// and not yet in the index (#706): the withdrawal must wait for it all the
/// same.
fn withdrawn_while_the_walk_has_the_new_route_pending() -> Vec<String> {
    let mut failed = vec![];
    for (fam, old, new, address) in [
        (
            Fam::V4,
            "198.51.100.0/24",
            "198.51.100.0/25",
            "198.51.100.1",
        ),
        (
            Fam::V6,
            "2001:db8:1::/48",
            "2001:db8:1::/49",
            "2001:db8:1::1",
        ),
    ] {
        let mut world = World::new(1);
        let table: Vec<_> = (0..40).map(|i| (fam.other(i), 1000 + i)).collect();
        world.originate_batch(fam, &table);
        world.originate(old, 5);
        world.originate(new, 6);
        world.drain();

        world.restart(1, false);
        while !world.peer.covers(address) {
            match world.rx.try_recv() {
                Ok(update) => world.peer.apply(&update),
                Err(_) => world.state.pump_all(),
            }
        }
        // The premise: the old route alone covers the address, and the new
        // one is noted by the walk, not in the index.
        let addr: IpAddr = address.parse().unwrap();
        assert!(!world.peer.0.iter().any(|&(a, len)| a == addr && len > 24));
        let queue = &world.state.outbound[&IpAddr::V4(PEER)];
        let noted = match fam {
            Fam::V4 => queue
                .v4
                .unsent
                .is_noted(&queue.v4.walked, new.parse().unwrap()),
            Fam::V6 => queue
                .v6
                .unsent
                .is_noted(&queue.v6.walked, new.parse().unwrap()),
        };
        let pending = match fam {
            Fam::V4 => queue.v4.walked.contains(&new.parse().unwrap()),
            Fam::V6 => queue.v6.walked.contains(&new.parse().unwrap()),
        };
        assert!(
            noted,
            "{fam:?}: the new route is noted (pending: {pending})"
        );
        world.watched = vec![address];
        world.withdraw(old);
        world.drain();
        assert!(world.peer.covers(address), "final state");
        if let Some(first) = world.gaps.first() {
            failed.push(format!(
                "{fam:?}: {} UPDATEs, from {first}",
                world.gaps.len()
            ));
        }
    }
    failed
}

#[test]
fn no_gap_when_the_old_route_is_withdrawn_while_the_walk_has_the_new_one_pending() {
    passes(withdrawn_while_the_walk_has_the_new_route_pending);
}

fn withdrawn_during_the_initial_walk() -> Vec<String> {
    withdrawn_during_a_walk(|world| world.restart(2, false))
}

/// A new session's initial walk. (The peer keeps nothing from the last
/// session: no Graceful Restart.)
#[test]
fn no_gap_when_the_old_route_is_withdrawn_during_the_initial_walk() {
    passes(withdrawn_during_the_initial_walk);
}

/// The walk after export policy changes from reject to accept: from that
/// moment the whole table is to be at the peer, so what the walk has not
/// reached is as unsent as in an initial walk.
#[test]
fn no_gap_when_the_old_route_is_withdrawn_during_a_policy_walk() {
    let failed = withdrawn_during_a_walk(|world| {
        let peer = IpAddr::V4(PEER);
        world.state.set_export_default(peer, DefaultAction::Reject);
        world.drain();
        world.state.set_export_default(peer, DefaultAction::Accept);
    });
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// End-of-RIB removes whatever the peer still holds stale, so it must not
/// overtake the routes that replace one the new session never sent. The peer
/// holds the block stale; during the initial walk, before the block's turn, the
/// controller originates its halves, then withdraws it. Nothing is sent for the
/// block (this session never announced it), and End-of-RIB removes it.
fn end_of_rib_removes_the_old_route() -> Vec<String> {
    let mut failed = vec![];
    for fam in [Fam::V4, Fam::V6] {
        let names = fam.names();
        let mut world = World::new(2);
        short_holds(&mut world);
        let table: Vec<_> = (0..40).map(|i| (beside(fam, true, i), 1000 + i)).collect();
        world.originate_batch(fam, &table);
        world.originate(names.whole, 5);
        world.drain();

        world.restart(2, true);
        world.watched = names.addresses.to_vec();
        let backlog: Vec<_> = (0..200)
            .map(|i| (beside(fam, false, i), 2000 + i))
            .collect();
        world.originate_batch(fam, &backlog);
        let halves = names.halves.map(|p| (p.to_owned(), 5));
        world.originate_batch(fam, &halves);
        world.withdraw(names.whole);
        world.drain();
        // The premise: End-of-RIB came, and the halves are there.
        assert!(world.peer.1.is_empty());
        for address in names.addresses {
            assert!(world.peer.covers(address), "final state");
        }
        if let Some(first) = world.gaps.first() {
            failed.push(format!(
                "{fam:?}: {} in all, from {first}",
                world.gaps.len()
            ));
        }
    }
    failed
}

#[test]
fn no_gap_when_end_of_rib_removes_the_old_route() {
    passes(end_of_rib_removes_the_old_route);
}

// ── Changes to what is still unsent ──────────────────────────────────────────

/// The block and its parts: `(depth, k)` is the `k`th of the block's
/// 2^`depth` equal parts.
type Part = (u8, u16);

const WHOLE: &[Part] = &[(0, 0)];
const HALVES: &[Part] = &[(1, 0), (1, 1)];
const QUARTERS: &[Part] = &[(2, 0), (2, 1), (2, 2), (2, 3)];
const EIGHTHS: &[Part] = &[
    (3, 0),
    (3, 1),
    (3, 2),
    (3, 3),
    (3, 4),
    (3, 5),
    (3, 6),
    (3, 7),
];

fn part(fam: Fam, (depth, k): Part) -> String {
    match fam {
        Fam::V4 => format!("198.51.100.{}/{}", k << (8 - depth), 24 + depth),
        Fam::V6 => format!(
            "2001:db8:1:{:x}::/{}",
            u32::from(k) << (16 - depth),
            48 + depth
        ),
    }
}

/// One request's worth of changes.
#[derive(Clone, Copy)]
enum Step {
    Originate(&'static [Part], u32),
    Withdraw(&'static [Part]),
}
use Step::{Originate, Withdraw};

/// What the peer holds first, then what the controller does while nothing can
/// be sent. Every desired set on the way covers the whole block. Named by what
/// a rule must get right.
const SEQUENCES: &[(&str, &[Part], &[Step])] = &[
    (
        "an unsent piece changes after the old block is withdrawn",
        WHOLE,
        &[Originate(HALVES, 5), Withdraw(WHOLE), Originate(HALVES, 6)],
    ),
    (
        "the pieces are replaced by smaller ones before they are sent",
        WHOLE,
        &[
            Originate(HALVES, 5),
            Withdraw(WHOLE),
            Originate(QUARTERS, 5),
            Withdraw(HALVES),
        ],
    ),
    (
        "the covering route is replaced by a larger part before it is sent",
        QUARTERS,
        &[
            Originate(HALVES, 5),
            Withdraw(QUARTERS),
            Originate(WHOLE, 5),
            Withdraw(HALVES),
        ],
    ),
    (
        "a piece is withdrawn and originated again before it is sent",
        WHOLE,
        &[
            Originate(HALVES, 5),
            Withdraw(HALVES),
            Originate(HALVES, 5),
            Withdraw(WHOLE),
        ],
    ),
    (
        "a block first withdrawn early, then originated again, is withdrawn for good",
        &[(0, 0), (1, 0), (1, 1)],
        &[
            Withdraw(WHOLE),
            Originate(WHOLE, 5),
            Originate(QUARTERS, 5),
            Withdraw(HALVES),
            Withdraw(WHOLE),
        ],
    ),
    (
        "several withdrawals wait for one announcement",
        QUARTERS,
        &[Originate(WHOLE, 5), Withdraw(QUARTERS)],
    ),
    (
        "a block withdrawn and back is withdrawn again after its parts change",
        &[(0, 0), (1, 0), (1, 1)],
        &[
            Withdraw(WHOLE),
            Originate(WHOLE, 5),
            Withdraw(HALVES),
            Originate(QUARTERS, 5),
            Withdraw(WHOLE),
        ],
    ),
    (
        "a block that stood in for withdrawn pieces is itself replaced",
        HALVES,
        &[
            Originate(QUARTERS, 5),
            Withdraw(HALVES),
            Originate(WHOLE, 5),
            Withdraw(QUARTERS),
            Originate(EIGHTHS, 5),
            Withdraw(WHOLE),
        ],
    ),
    (
        "the new block changes and changes back to what the peer holds",
        &[(0, 0), (1, 0), (1, 1)],
        &[Originate(WHOLE, 6), Originate(WHOLE, 5), Withdraw(HALVES)],
    ),
];

/// Runs a sequence behind a session queue that is full, with one request per
/// step or one per prefix, and at most `hold` units of work in a hold of the
/// state lock: with few, a turn ends in the middle of what it was doing.
fn run_sequence(
    fam: Fam,
    held: &[Part],
    steps: &[Step],
    batches: bool,
    hold: usize,
) -> Vec<String> {
    let mut world = World::new(1);
    world.state.hold_limits = HoldLimits {
        prefixes: hold,
        time: Duration::from_secs(3600),
    };
    for &p in held {
        world.originate(&part(fam, p), 5);
    }
    world.drain();
    world.watched = fam.names().addresses.to_vec();
    // Fills the queue, which the peer does not read until the end.
    world.originate(&fam.other(0), 1000);
    let mut desired: BTreeSet<Part> = held.iter().copied().collect();
    for step in steps {
        match *step {
            Originate(parts, med) => {
                let batch: Vec<_> = parts.iter().map(|&p| (part(fam, p), med)).collect();
                if batches {
                    world.originate_batch(fam, &batch);
                } else {
                    for (p, med) in &batch {
                        world.originate(p, *med);
                    }
                }
                desired.extend(parts);
            }
            Withdraw(parts) => {
                let prefixes: Vec<_> = parts.iter().map(|&p| part(fam, p)).collect();
                if batches {
                    let prefixes: Vec<_> = prefixes.iter().map(String::as_str).collect();
                    world.withdraw_batch(fam, &prefixes);
                } else {
                    for p in &prefixes {
                        world.withdraw(p);
                    }
                }
                for p in parts {
                    desired.remove(p);
                }
            }
        }
        // The premise: the controller never asked for less than the block.
        assert!(
            [WHOLE, HALVES, QUARTERS, EIGHTHS]
                .iter()
                .any(|all| all.iter().all(|p| desired.contains(p))),
            "the sequence opens a gap of its own"
        );
    }
    world.drain();
    let parsed = |p: String| {
        let (a, len) = p.split_once('/').unwrap();
        (a.parse().unwrap(), len.parse().unwrap())
    };
    let mut expected: BTreeSet<(IpAddr, u8)> =
        desired.iter().map(|&p| parsed(part(fam, p))).collect();
    expected.insert(parsed(fam.other(0)));
    assert_eq!(world.peer.0, expected, "final state");
    world.gaps
}

fn unsent_changes_change_again() -> Vec<String> {
    let mut failed = vec![];
    for &(name, held, steps) in SEQUENCES {
        for fam in [Fam::V4, Fam::V6] {
            for (batches, hold) in [(false, 4096), (true, 4096), (true, 1), (true, 2), (true, 3)] {
                let gaps = run_sequence(fam, held, steps, batches, hold);
                if !gaps.is_empty() {
                    failed.push(format!(
                        "{fam:?} batches={batches} hold={hold} {name}: {gaps:?}"
                    ));
                }
            }
        }
    }
    failed
}

#[test]
fn no_gap_when_unsent_changes_change_again() {
    passes(unsent_changes_change_again);
}

// ── Routes too large for one UPDATE ──────────────────────────────────────────

impl World {
    /// `OriginateRoute` with more communities than a 4096-octet UPDATE holds
    /// (1,100 of 4 octets each).
    fn originate_too_large(&mut self, prefix: &str) {
        fn grown<A: ironbgp_types::IpAddress>(
            mut route: ironbgp_rib::Route<A>,
        ) -> ironbgp_rib::Route<A> {
            route.rare_mut().communities = (0..1100)
                .map(|c| Community::new(0xFC00_0000 + c))
                .collect::<Vec<_>>();
            route
        }
        match prefix.parse() {
            Ok(n) => self.state.originate_route(grown(route(n, "192.0.2.1", 5))),
            Err(_) => self.state.originate_route_v6(grown(route(
                prefix.parse().unwrap(),
                "2001:db8::1",
                5,
            ))),
        }
    }
}

/// RFC 4271 §9.2: a route that does not fit "MUST not" be advertised, and RFC
/// 8654 §4: "if the NLRI was previously advertised to that peer, it must be
/// withdrawn from service". That withdrawal is made after the halves, which
/// cover the block, so it must not be sent before them.
fn the_old_route_grows_too_large() -> Vec<String> {
    let mut failed = vec![];
    for fam in [Fam::V4, Fam::V6] {
        let names = fam.names();
        let mut world = World::new(1);
        world.originate(names.whole, 5);
        world.drain();
        world.watched = names.addresses.to_vec();
        // Fills the queue, which the peer does not read until the end.
        world.originate(&fam.other(0), 1000);
        for half in names.halves {
            world.originate(half, 5);
        }
        world.originate_too_large(names.whole);
        world.drain();
        // The premise: the old route was withdrawn. The halves and the other
        // block are what is left.
        assert_eq!(world.peer.0.len(), 3, "final state");
        for address in names.addresses {
            assert!(world.peer.covers(address), "final state");
        }
        if !world.gaps.is_empty() {
            failed.push(format!("{fam:?}: {:?}", world.gaps));
        }
    }
    failed
}

#[test]
fn no_gap_when_the_old_route_grows_too_large() {
    passes(the_old_route_grows_too_large);
}

/// RFC 4271 §9.2.1.1 separates "two UPDATE messages sent" for a destination.
/// None was sent for halves that did not fit, so their corrected versions are
/// not held for `advertisement_interval`: they must be there before the block
/// they replace goes.
#[test]
fn no_gap_when_a_route_once_too_large_replaces_the_old_one() {
    let mut failed = vec![];
    for fam in [Fam::V4, Fam::V6] {
        let names = fam.names();
        let mut world = World::new(64);
        world.originate(names.whole, 5);
        world.drain();
        world.state.set_advertisement_interval(IpAddr::V4(PEER), 30);
        for half in names.halves {
            world.originate_too_large(half);
        }
        world.drain();
        // The premise: the peer was sent nothing for the halves.
        assert_eq!(world.peer.0.len(), 1);
        for half in names.halves {
            world.originate(half, 5);
        }
        world.drain();
        world.watched = names.addresses.to_vec();
        world.withdraw(names.whole);
        world.drain();
        if !world.gaps.is_empty() || !names.addresses.iter().all(|a| world.peer.covers(a)) {
            failed.push(format!(
                "{fam:?}: {:?}; held: {}",
                world.gaps,
                world.state.has_mrai_pending()
            ));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

// ── What a fix must not slow down ────────────────────────────────────────────

/// A withdrawal does not wait for overlapping routes originated after it: they
/// replace nothing, and the rest of the block is to be unblocked now. (It is
/// the first UPDATE after the one already in the session's queue.)
#[test]
fn a_withdrawal_does_not_wait_for_routes_originated_after_it() {
    for fam in [Fam::V4, Fam::V6] {
        let mut world = World::new(1);
        world.originate(fam.names().whole, 5);
        world.drain();
        world.originate(&fam.other(0), 1000);
        world.withdraw(fam.names().whole);
        let later: Vec<_> = QUARTERS
            .iter()
            .zip(0..)
            .map(|(&p, i)| (part(fam, p), 2000 + i))
            .collect();
        world.originate_batch(fam, &later);

        let queued = world.rx.try_recv().expect("the queue was full");
        world.peer.apply(&queued);
        world.state.pump_all();
        let next = world.rx.try_recv().expect("room for one UPDATE");
        world.peer.apply(&next);
        assert!(
            !world.peer.covers(fam.names().addresses[0]),
            "{fam:?}: the block outlived {next:?}"
        );
    }
}

// ── One part of the mechanism at a time ──────────────────────────────────────
//
// ADR-101, "How it is kept". A model of the mechanism found each of these
// needed, some in a few of 100,000 random runs only, so a random test of the
// daemon is no evidence for them. Every scenario keeps the watched address in
// the table throughout, and fails without the part it is for (`CONTROLS`).

/// Nested blocks around one address, with others that sort between them: a
/// walk that visits a few prefixes at a time passes `outer` long before it
/// reaches `inner`.
struct Nest {
    fam: Fam,
    outer: &'static str,
    inner: &'static str,
    address: &'static str,
}

const NESTS: [Nest; 2] = [
    Nest {
        fam: Fam::V4,
        outer: "198.51.0.0/16",
        inner: "198.51.100.0/24",
        address: "198.51.100.1",
    },
    Nest {
        fam: Fam::V6,
        outer: "2001:db8:1::/48",
        inner: "2001:db8:1:8000::/49",
        address: "2001:db8:1:8000::1",
    },
];

/// How many blocks are between `outer` and `inner`.
const BETWEEN: u32 = 60;

impl Nest {
    fn between(&self, i: u32) -> String {
        match self.fam {
            Fam::V4 => format!("198.51.{i}.0/24"),
            Fam::V6 => format!("2001:db8:1:{i:x}::/64"),
        }
    }

    /// The blocks between, as one request.
    fn all_between(&self) -> Vec<(String, u32)> {
        (0..BETWEEN).map(|i| (self.between(i), 1000 + i)).collect()
    }

    /// 200 blocks that sort after `inner`: later changes, for `outer` or
    /// `inner` to wait behind.
    fn backlog(&self) -> Vec<(String, u32)> {
        (0..200)
            .map(|i| (beside(self.fam, false, i), 2000 + i))
            .collect()
    }
}

impl World {
    /// A ROA for `prefix`, of its own length: for us, or for another AS.
    fn roa(&mut self, prefix: &str, ours: bool) {
        self.roa_for(prefix, if ours { LOCAL_AS } else { 64999 });
    }

    fn roa_for(&mut self, prefix: &str, asn: u32) {
        let (address, len) = prefix.split_once('/').unwrap();
        let len = len.parse().unwrap();
        match address.parse().unwrap() {
            IpAddr::V4(a) => self.rtr.insert_roa_v4(a, len, len, asn),
            IpAddr::V6(a) => self.rtr.insert_roa_v6(a, len, len, asn),
        }
    }

    /// The ROAs changed: as `rpki_feed` has export validated again.
    fn revalidate(&mut self) {
        self.state.reevaluate_all_exports();
    }

    /// Reads and pumps until `premise` holds.
    fn until(&mut self, what: &str, premise: impl Fn(&Self) -> bool) {
        for _ in 0..10_000 {
            if premise(self) {
                return;
            }
            if self.read_one().is_none() {
                self.state.pump_all();
            }
        }
        panic!("the premise never held: {what}");
    }

    fn holds(&self, prefix: &str) -> bool {
        let (address, len) = prefix.split_once('/').unwrap();
        let route = (address.parse().unwrap(), len.parse().unwrap());
        self.peer.0.contains(&route)
    }

    /// Whether the walk under way has yet to reach `prefix`.
    fn walk_is_ahead(&self, prefix: &str) -> bool {
        let queue = &self.state.outbound[&IpAddr::V4(PEER)];
        let v4 = prefix
            .parse()
            .map(|nlri| queue.v4.walk.map(|walk| walk.is_ahead(nlri)));
        let v6 = prefix
            .parse()
            .map(|nlri| queue.v6.walk.map(|walk| walk.is_ahead(nlri)));
        v4.ok().or(v6.ok()).flatten().unwrap_or(false)
    }

    /// Whether a withdrawal waits (ADR-101, rule 1).
    fn a_withdrawal_waits(&self) -> bool {
        let queue = &self.state.outbound[&IpAddr::V4(PEER)];
        !queue.v4.waiting.is_empty() || !queue.v6.waiting.is_empty()
    }
}

/// What failed in a scenario over both families, and whether the peer ended
/// with `expected`, of `outer` and `inner`.
fn each_nest(expected: (bool, bool), scenario: impl Fn(&Nest, &mut World)) -> Vec<String> {
    let mut failed = vec![];
    for nest in &NESTS {
        let mut world = World::new(2);
        short_holds(&mut world);
        scenario(nest, &mut world);
        world.drain();
        let held = (world.holds(nest.outer), world.holds(nest.inner));
        if held != expected {
            failed.push(format!("{:?}: final state {held:?}", nest.fam));
        }
        if let Some(first) = world.gaps.first() {
            failed.push(format!(
                "{:?}: {} in all, from {first}",
                nest.fam,
                world.gaps.len()
            ));
        }
    }
    failed
}

/// The walk finds that a ROA has made `inner` Invalid, after `outer` was
/// originated to take over. `inner` was to be sent since the walk began, so
/// `outer` takes that time, and End-of-RIB, which removes the stale `inner`,
/// waits for it.
fn a_walk_finds_the_route_rejected() -> Vec<String> {
    each_nest((true, false), |nest, world| {
        world.originate_batch(nest.fam, &nest.all_between());
        world.originate(nest.inner, 5);
        world.drain();
        world.restart(2, true);
        world.watched = vec![nest.address];
        let mut batch = nest.backlog();
        batch.push((nest.outer.to_owned(), 6));
        world.originate_batch(nest.fam, &batch);
        world.roa(nest.inner, false);
        world.revalidate();
    })
}

#[test]
fn no_gap_when_a_walk_finds_the_route_rejected() {
    passes(a_walk_finds_the_route_rejected);
}

/// `outer` was Invalid when the initial walk passed it, and is Valid before
/// `inner`, which the walk has not reached, is withdrawn. So the walk to follow
/// has to send `outer`, in place of a route of the initial update: End-of-RIB
/// waits for that walk.
fn a_later_walk_sends_what_takes_over() -> Vec<String> {
    each_nest((true, false), |nest, world| {
        for (prefix, _) in nest.all_between() {
            world.roa(&prefix, true);
        }
        world.roa(nest.inner, true);
        world.roa(nest.outer, false);
        world.revalidate();
        world.originate_batch(nest.fam, &nest.all_between());
        world.originate(nest.inner, 5);
        world.originate(nest.outer, 6);
        world.drain();
        assert!(world.holds(nest.inner) && !world.holds(nest.outer));
        world.restart(2, true);
        world.watched = vec![nest.address];
        world.originate_batch(nest.fam, &nest.backlog());
        world.roa(nest.outer, true);
        world.revalidate();
        world.withdraw(nest.inner);
    })
}

#[test]
fn no_gap_when_a_later_walk_sends_what_takes_over() {
    passes(a_later_walk_sends_what_takes_over);
}

/// `inner`, which the walk is about to reach, is changed after `outer`, which
/// the peer holds, is withdrawn. The change is new; the route is not, so it
/// still takes over from `outer`.
fn the_route_to_come_changes_after_the_withdrawal() -> Vec<String> {
    each_nest((false, true), |nest, world| {
        world.originate(nest.outer, 5);
        world.originate(nest.inner, 6);
        world.originate_batch(nest.fam, &nest.backlog());
        world.drain();
        // A hold is one visit, or one route sent.
        world.state.hold_limits.prefixes = 1;
        world.restart(1, false);
        world.until("the peer holds the outer block", |w| w.holds(nest.outer));
        assert!(world.walk_is_ahead(nest.inner), "the premise");
        // Fills the session's queue, so that nothing goes meanwhile.
        world.originate(&nest.between(0), 1);
        world.watched = vec![nest.address];
        world.withdraw(nest.outer);
        world.originate(nest.inner, 7);
    })
}

#[test]
fn no_gap_when_the_route_to_come_changes_after_the_withdrawal() {
    passes(the_route_to_come_changes_after_the_withdrawal);
}

/// Cover moves from `outer` to `inner` by a change of ROAs alone, while a
/// ROUTE-REFRESH is being answered: the walk that answers it finds `outer`
/// rejected long before it, or the walk to follow, reaches `inner`.
fn roas_move_the_cover_during_a_refresh() -> Vec<String> {
    each_nest((false, true), |nest, world| {
        for (prefix, _) in nest.all_between() {
            world.roa(&prefix, true);
        }
        world.roa(nest.inner, false);
        world.revalidate();
        world.originate(nest.outer, 5);
        world.originate_batch(nest.fam, &nest.all_between());
        world.originate(nest.inner, 6);
        world.drain();
        assert!(world.holds(nest.outer) && !world.holds(nest.inner));
        world.watched = vec![nest.address];
        // Fills the queue, so that the refresh has not passed `outer`.
        world.originate(&nest.backlog()[0].0, 1);
        world.originate(&nest.backlog()[1].0, 2);
        let afi_safi = match nest.fam {
            Fam::V4 => AfiSafi::IPV4_UNICAST,
            Fam::V6 => AfiSafi::IPV6_UNICAST,
        };
        world.state.on_route_refresh(IpAddr::V4(PEER), afi_safi);
        world.roa(nest.inner, true);
        world.roa(nest.outer, false);
        world.revalidate();
    })
}

#[test]
fn no_gap_when_roas_move_the_cover_during_a_refresh() {
    passes(roas_move_the_cover_during_a_refresh);
}

/// While the controller's replay is not complete, the peer holds `inner` from
/// before the daemon restarted. The controller replays `outer` in its place,
/// completes, and then replaces `outer`, still unsent, by `inner`'s pieces. They
/// take the time of `outer`, which is before `CompleteReplay`, and End-of-RIB
/// waits for them.
fn replaced_after_complete_replay() -> Vec<String> {
    let mut failed = vec![];
    for nest in &NESTS {
        let mut world = World::new(2);
        short_holds(&mut world);
        world.originate(nest.inner, 5);
        world.drain();
        world.lose(true);
        // A new process has none of the routes, and waits for the replay.
        world.withdraw(nest.inner);
        world.state.startup_gate = StartupGate::new(60);
        world.reconnect(2);
        world.drain();
        world.watched = vec![nest.address];

        world.originate_batch(nest.fam, &nest.backlog()[..50]);
        world.originate_batch(nest.fam, &[(nest.outer.to_owned(), 6)]);
        assert!(world.state.startup_gate.withholds_end_of_rib());
        let _ = world.state.startup_gate.complete();
        world.state.release_end_of_rib();
        let mut batch = nest.backlog().split_off(50);
        batch.push((nest.inner.to_owned(), 7));
        world.originate_batch(nest.fam, &batch);
        world.withdraw(nest.outer);
        world.drain();
        // The premise: End-of-RIB came.
        assert!(world.peer.1.is_empty());
        if let Some(first) = world.gaps.first() {
            failed.push(format!("{:?}: {first}", nest.fam));
        }
        if !world.holds(nest.inner) {
            failed.push(format!("{:?}: final state", nest.fam));
        }
    }
    failed
}

#[test]
fn no_gap_when_a_replayed_route_is_replaced_after_complete_replay() {
    passes(replaced_after_complete_replay);
}

/// As `end_of_rib_removes_the_old_route`, in a family whose route selection was
/// deferred when the session began (RFC 4724 §4.1: until then "the speaker has
/// no routes to advertise"): the initial update begins at the release.
fn end_of_rib_after_deferral() -> Vec<String> {
    let mut failed = vec![];
    for nest in &NESTS {
        let mut world = World::new(2);
        short_holds(&mut world);
        world.originate_batch(nest.fam, &nest.all_between());
        world.originate(nest.inner, 5);
        world.drain();
        world.lose(true);
        // Selection waits for the End-of-RIB of a peer that restarts gracefully.
        world.capabilities.push(Capability::GracefulRestart {
            restart_flags: 0,
            restart_time: 120,
            families: [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST]
                .map(|afi_safi| GracefulRestartFamily {
                    afi_safi,
                    forwarding_preserved: true,
                })
                .to_vec(),
        });
        world.state.selection_deferral = SelectionDeferral::new(Instant::now(), 120);
        world.reconnect(2);
        world.watched = vec![nest.address];
        assert!(
            world.read_one().is_none(),
            "the premise: nothing is sent yet"
        );
        world.state.force_release_selection_deferral();
        while world.state.selection_owed() {
            world.state.step_selection();
        }
        let mut batch = nest.backlog();
        batch.push((nest.outer.to_owned(), 6));
        world.originate_batch(nest.fam, &batch);
        world.withdraw(nest.inner);
        world.drain();
        assert!(world.peer.1.is_empty());
        if let Some(first) = world.gaps.first() {
            failed.push(format!("{:?}: {first}", nest.fam));
        }
        if !world.holds(nest.outer) {
            failed.push(format!("{:?}: final state", nest.fam));
        }
    }
    failed
}

#[test]
fn no_gap_when_end_of_rib_follows_a_deferral() {
    passes(end_of_rib_after_deferral);
}

/// A route comes back while its withdrawal waits. It must leave the lane of the
/// withdrawals, or it is never sent.
fn a_route_is_back_while_its_withdrawal_waits() -> Vec<String> {
    each_nest((true, true), |nest, world| {
        world.originate(nest.outer, 5);
        world.drain();
        world.watched = vec![nest.address];
        world.originate_batch(nest.fam, &nest.backlog());
        world.originate_batch(nest.fam, &[(nest.inner.to_owned(), 6)]);
        world.withdraw(nest.outer);
        world.until("the withdrawal waits", World::a_withdrawal_waits);
        world.originate(nest.outer, 7);
        assert!(!world.a_withdrawal_waits());
    })
}

#[test]
fn a_route_that_is_back_is_sent_again() {
    passes(a_route_is_back_while_its_withdrawal_waits);
}

/// Routes that a walk has yet to reach and that are too large to be sent, in
/// the way of a withdrawal: each leaves the Adj-RIB-Out again when its turn
/// comes, so waiting for it must end (`overlap_tests` shows that the withdrawal
/// looks at it once). With one unit of work in a hold, and with more.
fn routes_to_come_are_too_large() -> Vec<String> {
    let mut failed = vec![];
    for nest in &NESTS {
        for hold in [1, 2, 3, 4096] {
            let mut world = World::new(1);
            world.originate(nest.outer, 5);
            world.originate_batch(nest.fam, &nest.all_between()[..10]);
            world.originate_too_large(nest.inner);
            for i in 10..14 {
                world.originate_too_large(&nest.between(i));
            }
            world.drain();
            world.state.hold_limits = HoldLimits {
                prefixes: hold,
                time: Duration::from_secs(3600),
            };
            world.restart(1, false);
            world.until("the peer holds the outer block", |w| w.holds(nest.outer));
            world.withdraw(nest.outer);
            world.drain();
            if world.peer.0.len() != 10 {
                failed.push(format!("{:?} hold={hold}: final state", nest.fam));
            }
            failed.extend(world.gaps);
        }
    }
    failed
}

#[test]
fn a_withdrawal_does_not_wait_for_ever_for_routes_too_large() {
    passes(routes_to_come_are_too_large);
}

// ── Received routes ──────────────────────────────────────────────────────────

/// Cover moves from one peer's route to another's by a change of ROAs that
/// import is validated against: `outer` from one peer becomes Invalid, `inner`
/// from the other Valid. Import is evaluated again in one step, so the peer
/// that both go to is sent the new route first (ADR-101, "Where else it
/// applies").
fn roas_move_the_cover_between_peers() -> Vec<String> {
    let mut failed = vec![];
    for nest in &NESTS {
        let sources = [
            (Ipv4Addr::new(192, 0, 2, 20), 64510_u32),
            (Ipv4Addr::new(192, 0, 2, 21), 64511),
        ];
        let peer = IpAddr::V4(PEER);
        let mut world = World::new(64);
        let (state, _) = make_state(
            LOCAL_AS,
            &[
                (peer, LOCAL_AS),
                (sources[0].0.into(), sources[0].1),
                (sources[1].0.into(), sources[1].1),
            ],
        );
        world.state = state;
        let rtr = world.rtr.clone();
        for policy in world.state.import_policies.values_mut() {
            install_rov_import_term(policy, &rtr, Asn::new(LOCAL_AS));
        }
        for policy in world.state.import_policies_v6.values_mut() {
            install_rov_import_term(policy, &rtr, Asn::new(LOCAL_AS));
        }
        let capabilities = world.capabilities.clone();
        let mut queues = vec![];
        for (address, asn) in sources {
            let (tx, rx) = mpsc::channel(64);
            queues.push(rx);
            let ip = IpAddr::V4(address);
            world.state.adopt_update_queue(ip, Some(UpdateSender(tx)));
            world.state.on_established(
                ip,
                address,
                PeerType::External,
                asn,
                90,
                &capabilities,
                None,
            );
        }
        world.reconnect(64);
        world.roa_for(nest.inner, 64999);
        for ((address, asn), prefix) in sources.into_iter().zip([nest.outer, nest.inner]) {
            let reset = world
                .state
                .on_route_update(IpAddr::V4(address), received(prefix, asn));
            assert!(reset.is_none());
            world.state.flush_pending();
        }
        world.drain();
        assert!(world.holds(nest.outer) && !world.holds(nest.inner));
        world.watched = vec![nest.address];
        world.roa_for(nest.outer, 64999);
        world.roa_for(nest.inner, sources[1].1);
        world.state.reevaluate_all_import_policies();
        world.drain();
        if world.holds(nest.outer) || !world.holds(nest.inner) {
            failed.push(format!("{:?}: final state", nest.fam));
        }
        failed.extend(world.gaps);
    }
    failed
}

#[test]
fn no_gap_when_roas_move_the_cover_between_peers() {
    passes(roas_move_the_cover_between_peers);
}

/// An UPDATE from a peer of AS `asn`, announcing `prefix`.
fn received(prefix: &str, asn: u32) -> UpdateMessage {
    let mut update = UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(asn)])),
        ],
        announced: vec![],
    };
    if let Ok(nlri) = prefix.parse() {
        update.announced = vec![nlri];
        update
            .attributes
            .push(PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 20)));
    } else {
        update
            .attributes
            .push(PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6("2001:db8::20".parse().unwrap()),
                prefixes: vec![Prefix::V6(prefix.parse().unwrap())],
            }));
    }
    update
}

// ── Both families at once ────────────────────────────────────────────────────

/// Behind a full queue, in each family 30 blocks are split, each into halves of
/// their own attributes, with later changes besides. One UPDATE at a time, the
/// turns of the waiting withdrawals alternate with those of the later changes,
/// and in each the families take turns: were the two rotations one, each kind
/// of turn would serve one family only.
fn both_families_wait() -> Vec<String> {
    const BLOCKS: u32 = 30;
    let block = |fam: Fam, i: u32| match fam {
        Fam::V4 => format!("198.51.{i}.0/24"),
        Fam::V6 => format!("2001:db8:a:{i:x}::/64"),
    };
    let halves = |fam: Fam, i: u32| match fam {
        Fam::V4 => [format!("198.51.{i}.0/25"), format!("198.51.{i}.128/25")],
        Fam::V6 => [
            format!("2001:db8:a:{i:x}::/65"),
            format!("2001:db8:a:{i:x}:8000::/65"),
        ],
    };
    let mut world = World::new(1);
    for fam in [Fam::V4, Fam::V6] {
        let blocks: Vec<_> = (0..BLOCKS).map(|i| (block(fam, i), 5)).collect();
        world.originate_batch(fam, &blocks);
    }
    world.drain();
    world.originate(&Fam::V4.other(999), 1);
    for fam in [Fam::V4, Fam::V6] {
        let mut later: Vec<_> = (0..300).map(|i| (fam.other(i), 1000 + i)).collect();
        for i in 0..BLOCKS {
            later.extend(halves(fam, i).map(|p| (p, 5000 + i)));
        }
        world.originate_batch(fam, &later);
    }
    for fam in [Fam::V4, Fam::V6] {
        for i in 0..BLOCKS {
            world.withdraw(&block(fam, i));
        }
    }
    // Which family each UPDATE is of, for the halves, which only the waiting
    // withdrawals bring forward: the later changes have 300 UPDATEs before them.
    let mut order = vec![];
    for _ in 0..10_000 {
        match world.read_one() {
            Some(update) => {
                let med = update.attributes.iter().find_map(|a| match a {
                    PathAttribute::Med(med) => Some(*med),
                    _ => None,
                });
                if med.is_some_and(|med| med >= 5000) {
                    order.push(!update.announced.is_empty());
                }
            }
            None if world.state.has_outbound_work() => world.state.pump_all(),
            None => break,
        }
    }
    let both = 2 * BLOCKS as usize;
    let mut failed = vec![];
    if order.len() != both {
        failed.push(format!("{} UPDATEs of halves, not {both}", order.len()));
    }
    let first = order.iter().take(BLOCKS as usize);
    let v4 = first.filter(|&&v4| v4).count();
    if v4.abs_diff(BLOCKS as usize / 2) > 2 {
        failed.push(format!("of the first {BLOCKS} turns, IPv4 had {v4}"));
    }
    failed
}

/// More withdrawals wait than one turn looks at (`WAITING_CHECKS`), each for
/// halves of its own.
#[test]
fn more_withdrawals_wait_than_one_turn_looks_at() {
    const BLOCKS: u32 = 192;
    const { assert!(BLOCKS as usize == 3 * WAITING_CHECKS) };
    for hold in [5, 4096] {
        let mut world = World::new(1);
        let block = |i: u32| format!("10.{}.{}.0/24", i >> 8, i & 255);
        let blocks: Vec<_> = (0..BLOCKS).map(|i| (block(i), 5)).collect();
        world.originate_batch(Fam::V4, &blocks);
        world.drain();
        world.state.hold_limits.prefixes = hold;
        world.watched = vec!["10.0.0.1", "10.0.70.1", "10.0.130.200", "10.0.191.1"];
        world.originate(&Fam::V4.other(60_000), 1);
        let mut halves = vec![];
        for i in 0..BLOCKS {
            let (hi, lo) = (i >> 8, i & 255);
            halves.push((format!("10.{hi}.{lo}.0/25"), 5000 + i));
            halves.push((format!("10.{hi}.{lo}.128/25"), 5000 + i));
        }
        world.originate_batch(Fam::V4, &halves);
        for i in 0..BLOCKS {
            world.withdraw(&block(i));
        }
        world.drain();
        assert_eq!(world.gaps, Vec::<String>::new(), "hold={hold}");
        assert_eq!(world.peer.0.len(), 2 * BLOCKS as usize + 1);
    }
}

/// Negative control for `check_unsent`, which every test here runs after every
/// pump: it sees an announcement in the index that is not owed, and one owed
/// that is not in the index.
#[test]
fn the_index_check_sees_a_difference() {
    let peer = IpAddr::V4(PEER);
    let differs = |spoil: fn(&mut UnsentIndex<Ipv4Addr>)| {
        let mut world = World::new(1);
        world.originate("10.0.0.0/8", 1);
        world.originate("10.0.0.0/9", 2);
        let queue = &mut world.state.outbound.get_mut(&peer).unwrap().v4;
        spoil(queue.unsent.index(&queue.walked));
        let check = std::panic::AssertUnwindSafe(|| world.state.check_unsent(peer));
        std::panic::catch_unwind(check).is_err()
    };
    assert!(!differs(|_| {}));
    assert!(differs(
        |index| index.insert("10.1.0.0/16".parse().unwrap(), 1)
    ));
    assert!(differs(|index| {
        assert!(index.remove("10.0.0.0/9".parse().unwrap()).is_some());
    }));
}

// ── Cost ─────────────────────────────────────────────────────────────────────

/// Insertions into the index while a new session's initial walk sends a table
/// of `ROUTES` routes that do not overlap, to a peer that reads as it comes.
fn insertions_during_a_walk() -> usize {
    const ROUTES: u32 = 5_000;
    let table: Vec<_> = (0..ROUTES).map(|i| (Fam::V4.other(i), 5)).collect();
    let mut world = World::new(4);
    world.originate_batch(Fam::V4, &table);
    world.drain();
    index_trace::take();
    world.restart(4, false);
    world.drain();
    assert_eq!(world.peer.0.len(), ROUTES as usize, "the table was sent");
    index_trace::take()
}

/// #706: the walk's own announcements do not go through the index, which ADR-101
/// put on every prefix of a dump. What the last steps marked may, once End-of-RIB
/// asks what it waits for.
#[test]
fn a_walk_that_nothing_overlaps_leaves_the_index_alone() {
    let inserted = insertions_during_a_walk();
    assert!(inserted < 500, "{inserted} insertions");
    let _on = mutants::activate(Mutant::WalkedIndexedAtOnce);
    let eager = insertions_during_a_walk();
    assert!(eager >= 5_000, "negative control: {eager}");
}

// ── Memory ───────────────────────────────────────────────────────────────────

/// What the queue and its index keep of a large load is freed off the state
/// lock, like the Adj-RIB-Out (`retire_on_establish_tests`): when the load has
/// been sent, and when the session is found closed.
#[test]
fn what_a_large_load_took_is_freed_off_the_lock() {
    let load: Vec<_> = (0..5_000).map(|i| (Fam::V4.other(i), 5)).collect();
    let mut world = World::new(1);
    world.originate_batch(Fam::V4, &load);
    world.drain();
    assert!(retired::take::<Spare>(), "a load that was sent");
    world.originate(&Fam::V4.other(1), 6);
    world.drain();
    assert!(!retired::take::<Spare>(), "nothing to free");

    let load: Vec<_> = (0..5_000).map(|i| (Fam::V4.other(i), 7)).collect();
    world.originate_batch(Fam::V4, &load);
    drop(std::mem::replace(&mut world.rx, mpsc::channel(1).1));
    world.state.pump_all();
    assert!(
        world.state.outbound[&IpAddr::V4(PEER)].closed,
        "the premise"
    );
    assert!(retired::take::<(
        FamilyQueue<Ipv4Addr>,
        FamilyQueue<Ipv6Addr>
    )>());
}

/// What the pending set of a large load took is retired by the pump off the
/// state lock (review of #286), not freed where the load's last prefix is
/// sent: freeing it takes time in proportion to the most that was pending.
fn a_large_pending_set_is_retired() -> bool {
    let load: Vec<_> = (0..5_000).map(|i| (Fam::V4.other(i), 5)).collect();
    let mut world = World::new(1);
    world.originate_batch(Fam::V4, &load);
    let pending = world.state.outbound[&IpAddr::V4(PEER)].v4.changes.len();
    assert!(
        pending > 2 * ironbgp_rib::growing::SEGMENT_ENTRIES,
        "the premise: {pending} pending at once, more than one segment"
    );
    retired::take::<()>();
    world.drain();
    assert!(!world.state.has_outbound_work(), "the premise: all sent");
    retired::take::<PendingSpare>()
}

#[test]
fn what_a_large_pending_set_took_is_freed_off_the_lock() {
    assert!(a_large_pending_set_is_retired());
    let _on = mutants::activate(Mutant::PendingDroppedInPlace);
    assert!(!a_large_pending_set_is_retired(), "negative control");
}

/// What a burst of waiting withdrawals took is retired by the pump off the
/// state lock (Codex review of #674), not freed where the last one stops
/// waiting. The burst is made directly in the session's queue: a table of more
/// than one segment needs more than `SEGMENT_ENTRIES` waiting at once.
fn a_burst_of_waiting_is_retired() -> bool {
    let mut world = World::new(1);
    world.originate(&Fam::V4.other(1), 5);
    world.drain();
    let size = u32::try_from(3 * ironbgp_rib::growing::SEGMENT_ENTRIES).unwrap();
    let burst: Vec<Nlri<Ipv4Addr>> = (0..size)
        .map(|i| Fam::V4.other(1_000 + i).parse().unwrap())
        .collect();
    let queue = world.state.outbound.get_mut(&IpAddr::V4(PEER)).unwrap();
    for nlri in &burst {
        queue.v4.wait(*nlri);
    }
    for nlri in &burst {
        queue.v4.remove(nlri);
    }
    retired::take::<()>();
    world.originate(&Fam::V4.other(2), 5);
    world.drain();
    retired::take::<WaitingSpare>()
}

#[test]
fn what_a_burst_of_waiting_took_is_freed_off_the_lock() {
    assert!(a_burst_of_waiting_is_retired());
    let _on = mutants::activate(Mutant::WaitingDroppedInPlace);
    assert!(!a_burst_of_waiting_is_retired(), "negative control");
}

#[test]
fn the_waiting_withdrawals_of_both_families_take_turns() {
    passes(both_families_wait);
}

// ── Negative controls ────────────────────────────────────────────────────────

/// Each part of the mechanism left out, and a scenario that then fails, with
/// a word of how.
/// A scenario: what went wrong, by family.
type Scenario = fn() -> Vec<String>;

const CONTROLS: &[(Mutant, Scenario, &str)] = &[
    (
        Mutant::RemovalsDoNotWait,
        behind_a_full_session_queue,
        "uncovered",
    ),
    (
        Mutant::LossNotInherited,
        unsent_changes_change_again,
        "replaced by smaller ones",
    ),
    (
        Mutant::PartNotHandedOn,
        unsent_changes_change_again,
        "is itself replaced",
    ),
    (
        Mutant::WithdrawalTimedFirst,
        unsent_changes_change_again,
        "withdrawn again after its parts",
    ),
    (
        Mutant::NoChangeIgnored,
        unsent_changes_change_again,
        "final state",
    ),
    (
        Mutant::NoChangeIgnored,
        end_of_rib_removes_the_old_route,
        "uncovered",
    ),
    (
        Mutant::WalkNotConsulted,
        withdrawn_during_the_initial_walk,
        "uncovered",
    ),
    (
        Mutant::WalkNotConsulted,
        roas_move_the_cover_during_a_refresh,
        "uncovered",
    ),
    (
        Mutant::WalkedLeftOut,
        withdrawn_while_the_walk_has_the_new_route_pending,
        "uncovered",
    ),
    (
        Mutant::ChangeAheadTimedNow,
        the_route_to_come_changes_after_the_withdrawal,
        "uncovered",
    ),
    (
        Mutant::RejectedVisitNoLoss,
        a_walk_finds_the_route_rejected,
        "uncovered",
    ),
    (
        Mutant::WalkDoesNotInherit,
        a_later_walk_sends_what_takes_over,
        "uncovered",
    ),
    (
        Mutant::EndOfRibDoesNotWait,
        end_of_rib_removes_the_old_route,
        "uncovered",
    ),
    (
        Mutant::EndOfRibDoesNotWait,
        end_of_rib_after_deferral,
        "uncovered",
    ),
    (
        Mutant::EndOfRibTimeNotMoved,
        replaced_after_complete_replay,
        "uncovered",
    ),
    (
        Mutant::NeededHeldByEndOfRib,
        a_later_walk_sends_what_takes_over,
        "never settles",
    ),
    (
        Mutant::TooLargeWithdrawnAtOnce,
        the_old_route_grows_too_large,
        "uncovered",
    ),
    (
        Mutant::RestoredStaysAside,
        a_route_is_back_while_its_withdrawal_waits,
        "never settles",
    ),
    (
        Mutant::RemovalsDoNotWait,
        roas_move_the_cover_between_peers,
        "uncovered",
    ),
    (
        Mutant::WaitingSharesRotation,
        both_families_wait,
        "of the first",
    ),
];

#[test]
fn each_scenario_fails_without_the_part_it_is_for() {
    let mut missed = vec![];
    for &(mutant, scenario, how) in CONTROLS {
        let on = mutants::activate(mutant);
        let found = std::panic::catch_unwind(scenario).unwrap_or_else(|panic| {
            let text = panic.downcast_ref::<String>().cloned();
            vec![format!("panicked: {}", text.unwrap_or_default())]
        });
        drop(on);
        eprintln!("{mutant:?}: {:?}", found.first());
        if !found.iter().any(|f| f.contains(how)) {
            missed.push(format!("{mutant:?}, by \"{how}\": {found:?}"));
        }
    }
    assert!(missed.is_empty(), "{}", missed.join("\n"));
}
