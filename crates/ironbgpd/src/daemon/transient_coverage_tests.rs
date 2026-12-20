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
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use ironbgp_policy::DefaultAction;
use ironbgp_rib::RouteBuilder;
use ironbgp_session::message::{Capability, PathAttribute, Prefix, UpdateMessage};
use ironbgp_session::transport::{TerminationReason, UPDATE_CHANNEL, UpdateSender};
use ironbgp_types::{AfiSafi, AsPath, Community, NextHop, Nlri, Origin, PeerType};
use tokio::sync::mpsc;

use super::DaemonState;
use super::outbound_queue::HoldLimits;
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
}

impl World {
    fn new(capacity: usize) -> Self {
        let ip = IpAddr::V4(PEER);
        let (mut state, _) = make_state(LOCAL_AS, &[(ip, LOCAL_AS)]);
        let (tx, rx) = mpsc::channel(capacity);
        state.adopt_update_queue(ip, Some(UpdateSender(tx)));
        let mut world = Self {
            state,
            rx,
            peer: Receiver::default(),
            watched: vec![],
            gaps: vec![],
            updates: 0,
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
            &[
                Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
                Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            ],
            None,
        );
    }

    /// The session is lost and Established again, with a queue of `capacity`;
    /// `graceful`: the peer keeps our routes, stale.
    fn restart(&mut self, capacity: usize, graceful: bool) {
        let ip = IpAddr::V4(PEER);
        super::handle_session_terminated(&mut self.state, ip, TerminationReason::Unclean);
        let (tx, rx) = mpsc::channel(capacity);
        self.rx = rx;
        let held = std::mem::take(&mut self.peer.0);
        if graceful {
            self.peer.1.extend(held);
        }
        self.state.adopt_update_queue(ip, Some(UpdateSender(tx)));
        self.establish();
    }

    /// The peer reads everything it is owed, judged after every UPDATE.
    fn drain(&mut self) {
        loop {
            while let Ok(update) = self.rx.try_recv() {
                self.peer.apply(&update);
                self.updates += 1;
                for address in &self.watched {
                    if !self.peer.covers(address) {
                        self.gaps
                            .push(format!("UPDATE {}: {address} uncovered", self.updates));
                    }
                }
            }
            if !self.state.has_outbound_work() {
                return;
            }
            self.state.pump_all();
        }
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
#[test]
fn no_gap_behind_a_full_session_queue() {
    let failed = every_replacement(u32::try_from(UPDATE_CHANNEL).unwrap(), UPDATE_CHANNEL);
    assert!(failed.is_empty(), "{}", failed.join("\n"));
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

/// A new session's initial walk. (The peer keeps nothing from the last
/// session: no Graceful Restart.)
#[test]
fn no_gap_when_the_old_route_is_withdrawn_during_the_initial_walk() {
    let failed = withdrawn_during_a_walk(|world| world.restart(2, false));
    assert!(failed.is_empty(), "{}", failed.join("\n"));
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
#[test]
fn no_gap_when_end_of_rib_removes_the_old_route() {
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
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

// ── Changes to what is still unsent ──────────────────────────────────────────

/// The block and its parts: `(depth, k)` is the `k`th of the block's
/// 2^`depth` equal parts.
type Part = (u8, u16);

const WHOLE: &[Part] = &[(0, 0)];
const HALVES: &[Part] = &[(1, 0), (1, 1)];
const QUARTERS: &[Part] = &[(2, 0), (2, 1), (2, 2), (2, 3)];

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
];

/// Runs a sequence behind a session queue that is full, with one request per
/// step or one per prefix.
fn run_sequence(fam: Fam, held: &[Part], steps: &[Step], batches: bool) -> Vec<String> {
    let mut world = World::new(1);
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
            [WHOLE, HALVES, QUARTERS]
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

#[test]
fn no_gap_when_unsent_changes_change_again() {
    let mut failed = vec![];
    for &(name, held, steps) in SEQUENCES {
        for fam in [Fam::V4, Fam::V6] {
            for batches in [false, true] {
                let gaps = run_sequence(fam, held, steps, batches);
                if !gaps.is_empty() {
                    failed.push(format!("{fam:?} batches={batches} {name}: {gaps:?}"));
                }
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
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
                .collect::<Vec<_>>()
                .into();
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
#[test]
fn no_gap_when_the_old_route_grows_too_large() {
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
    assert!(failed.is_empty(), "{}", failed.join("\n"));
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
