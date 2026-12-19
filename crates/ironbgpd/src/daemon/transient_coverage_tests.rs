// daemon/transient_coverage_tests.rs — issue #607: an address that stays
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

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use ironbgp_rib::RouteBuilder;
use ironbgp_session::message::{Capability, PathAttribute, Prefix, UpdateMessage};
use ironbgp_session::transport::{UPDATE_CHANNEL, UpdateSender};
use ironbgp_types::{AfiSafi, AsPath, NextHop, Nlri, Origin, PeerType};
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

/// (address, length) pairs the receiver holds.
#[derive(Default)]
struct Receiver(BTreeSet<(IpAddr, u8)>);

impl Receiver {
    fn apply(&mut self, update: &UpdateMessage) {
        let mp = |p: &Prefix| match p {
            Prefix::V4(n) => (IpAddr::V4(n.prefix().ip()), n.prefix_len()),
            Prefix::V6(n) => (IpAddr::V6(n.prefix().ip()), n.prefix_len()),
        };
        let v4 = |n: &Nlri<Ipv4Addr>| (IpAddr::V4(n.prefix().ip()), n.prefix_len());
        for n in &update.withdrawn {
            self.0.remove(&v4(n));
        }
        for a in &update.attributes {
            if let PathAttribute::MpUnreachNlri(u) = a {
                for p in &u.prefixes {
                    self.0.remove(&mp(p));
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
        self.0.iter().any(|&(net, len)| {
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

/// The new routes are in the table and the old is withdrawn while a new
/// session's initial walk has sent the old and not yet reached the new. (The
/// peer keeps nothing from the last session: no Graceful Restart.)
#[test]
fn no_gap_when_the_old_route_is_withdrawn_during_the_initial_walk() {
    let mut world = World::new(2);
    // A hold visits a few prefixes, so a short table is a long walk.
    world.state.hold_limits = HoldLimits {
        prefixes: 8,
        time: Duration::from_secs(3600),
    };
    let ip = IpAddr::V4(PEER);
    // Covers the watched address, and sorts first; then the rest of the
    // table; then the host route that replaces it.
    world.originate("10.0.0.0/8", 5);
    let table: Vec<_> = (0..100).map(|i| (Fam::V4.other(i), 1000 + i)).collect();
    world.originate_batch(Fam::V4, &table);
    world.originate("10.200.0.1/32", 6);
    world.drain();

    // The session restarts; its table is the one above.
    let (tx, rx) = mpsc::channel(2);
    world.rx = rx;
    world.state.adopt_update_queue(ip, Some(UpdateSender(tx)));
    world.establish();
    world.peer = Receiver::default();
    while !world.peer.covers("10.200.0.1") {
        let update = world.rx.try_recv().expect("the walk sends the /8 first");
        world.peer.apply(&update);
    }
    assert!(!world.peer.0.contains(&("10.200.0.1".parse().unwrap(), 32)));
    world.watched = vec!["10.200.0.1"];
    world.withdraw("10.0.0.0/8");
    world.drain();
    assert!(
        world.gaps.is_empty(),
        "{} UPDATEs: {:?}",
        world.gaps.len(),
        world.gaps
    );
}
