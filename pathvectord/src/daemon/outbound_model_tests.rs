// daemon/outbound_model_tests.rs — a model peer against the outbound pump,
// over random interleavings of changes, room and session events (#281).
//
// The oracle is derived from the RFCs, not from the pump:
//
// - RFC 4271 §3.1: the peer holds what the UPDATEs it received leave it
//   holding (an announcement replaces, a withdrawal removes), and closing the
//   connection removes everything it was sent.
// - RFC 4271 §3, §9.1.3, §9.2: once nothing is owed, that is the Adj-RIB-Out,
//   which here is export(Loc-RIB): the originated routes if the export policy
//   accepts, nothing if it rejects.
// - RFC 4724 §2: one End-of-RIB per session (IPv4 only here), after the initial
//   update; never more. §4: it "MUST be sent by a BGP speaker to its peer once
//   it completes the initial routing update". So once the initial update is
//   out, nothing else may hold the marker back: before it, the peer is sent
//   only the initial update, each prefix of it once (`initial`, below).
// - RFC 2918 §4: a ROUTE-REFRESH re-advertises the Adj-RIB-Out; it must not
//   change what the peer ends up holding.
//
// The model computes the expected table from the steps alone (which routes
// were originated, in which version, and the export policy), and the peer's
// table from the UPDATEs alone. Room is given in steps of 0 to 3 messages, so
// the queue is full most of the time and changes land while earlier work
// still waits. Bounded memory: what is owed never exceeds the prefixes there
// are.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};

use pathvector_policy::DefaultAction;
use pathvector_rib::RouteBuilder;
use pathvector_session::message::UpdateMessage;
use pathvector_session::transport::TerminationReason;
use pathvector_types::{AfiSafi, AsPath, NextHop, Nlri, Origin, PeerType};
use proptest::prelude::*;
use tokio::sync::mpsc;

use super::DaemonState;
use crate::config;

const LOCAL_AS: u32 = 65001;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
/// The session's queue: small, so that it is full most of the time.
const QUEUE: usize = 3;
/// How many prefixes the steps use.
const PREFIXES: u8 = 8;

fn prefix(i: u8) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::new(10, i, 0, 0), 16).unwrap()
}

/// A route the daemon originates; its MULTI_EXIT_DISC is its version.
fn route(i: u8, med: u32) -> pathvector_rib::Route<Ipv4Addr> {
    route_for(prefix(i), med)
}

fn route_for(prefix: Nlri<Ipv4Addr>, med: u32) -> pathvector_rib::Route<Ipv4Addr> {
    RouteBuilder::new(prefix, Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .med(med.into())
        .peer_type(PeerType::Local)
        .build()
}

#[derive(Clone, Debug)]
enum Step {
    /// Originate prefix `.0`, as version `.1`: a new route or a replacement.
    Announce(u8, u32),
    Withdraw(u8),
    /// The peer reads up to this many messages, and the event loop is told
    /// there is room.
    Room(usize),
    /// The peer sends a ROUTE-REFRESH for IPv4 unicast.
    Refresh,
    /// The export policy toward the peer flips.
    FlipExport,
    /// The session ends and the next one is Established.
    Reconnect,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => (0..PREFIXES, 1..1000u32).prop_map(|(i, m)| Step::Announce(i, m)),
        2 => (0..PREFIXES).prop_map(Step::Withdraw),
        5 => (0..=QUEUE).prop_map(Step::Room),
        1 => Just(Step::Refresh),
        1 => Just(Step::FlipExport),
        1 => Just(Step::Reconnect),
    ]
}

/// What a peer holds: each prefix and the MULTI_EXIT_DISC of the version.
type Table = BTreeMap<Nlri<Ipv4Addr>, u32>;

/// The peer, as it reads its session's queue.
struct ModelPeer {
    rx: mpsc::Receiver<UpdateMessage>,
    table: Table,
    end_of_ribs: usize,
    /// The initial update: the prefixes exported when the session began.
    initial: BTreeSet<Nlri<Ipv4Addr>>,
    /// Those of them the session has carried an UPDATE for.
    sent_initial: BTreeSet<Nlri<Ipv4Addr>>,
    /// Set when an UPDATE before End-of-RIB was not part of the initial
    /// update: a prefix outside it, or one of it a second time.
    overtook_end_of_rib: Option<String>,
}

impl ModelPeer {
    fn new(rx: mpsc::Receiver<UpdateMessage>, initial: &Table) -> Self {
        Self {
            rx,
            table: Table::new(),
            end_of_ribs: 0,
            initial: initial.keys().copied().collect(),
            sent_initial: BTreeSet::new(),
            overtook_end_of_rib: None,
        }
    }
}

impl ModelPeer {
    /// Reads at most `n` messages; returns how many there were.
    fn read(&mut self, n: usize) -> usize {
        let mut read = 0;
        while read < n {
            let Ok(update) = self.rx.try_recv() else {
                break;
            };
            read += 1;
            if update.withdrawn.is_empty()
                && update.attributes.is_empty()
                && update.announced.is_empty()
            {
                self.end_of_ribs += 1;
                continue;
            }
            if self.end_of_ribs == 0 {
                for p in update.withdrawn.iter().chain(&update.announced) {
                    if !self.initial.contains(p) || !self.sent_initial.insert(*p) {
                        self.overtook_end_of_rib.get_or_insert_with(|| {
                            format!("{p} went out before End-of-RIB, after the initial update")
                        });
                    }
                }
            }
            for p in &update.withdrawn {
                self.table.remove(p);
            }
            if !update.announced.is_empty() {
                let med = update
                    .attributes
                    .iter()
                    .find_map(|a| match a {
                        pathvector_session::message::PathAttribute::Med(m) => Some(*m),
                        _ => None,
                    })
                    .expect("every route originated here has a MULTI_EXIT_DISC");
                for &p in &update.announced {
                    self.table.insert(p, med);
                }
            }
        }
        read
    }
}

struct World {
    state: DaemonState,
    peer: ModelPeer,
    /// The session's queue size.
    queue: usize,
    /// What is originated, by the steps alone.
    originated: Table,
    exporting: bool,
}

impl World {
    /// One session with a queue of `queue` messages, Established once
    /// `initial` is originated, so that its initial update carries it.
    fn new(queue: usize, initial: &Table) -> Self {
        let cfg: config::Config = toml::from_str(&format!(
            "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n\
             [[peers]]\naddress = \"{PEER}\"\nremote_as = {LOCAL_AS}\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n"
        ))
        .unwrap();
        let (tx, rx) = mpsc::channel(queue);
        let mut state = DaemonState::new(
            LOCAL_AS,
            LOCAL_ID,
            None,
            None,
            None,
            &cfg.peers,
            HashMap::from([(PEER, tx)]),
            vec![],
        );
        state.originate_routes(initial.iter().map(|(p, &m)| route_for(*p, m)).collect());
        establish(&mut state);
        Self {
            state,
            peer: ModelPeer::new(rx, initial),
            queue,
            originated: initial.clone(),
            exporting: true,
        }
    }

    /// What the event loop does when it is told there is room.
    fn room(&mut self) {
        for request in self.state.room.take() {
            self.state.on_room(request.peer, request.generation);
        }
    }

    fn apply(&mut self, step: &Step) {
        match *step {
            Step::Announce(i, med) => {
                self.state.originate_routes(vec![route(i, med)]);
                self.originated.insert(prefix(i), med);
            }
            Step::Withdraw(i) => {
                self.state.withdraw_originated_routes(&[prefix(i)]);
                self.originated.remove(&prefix(i));
            }
            Step::Room(n) => {
                self.peer.read(n);
                self.room();
            }
            Step::Refresh => self.state.on_route_refresh(PEER, AfiSafi::IPV4_UNICAST),
            Step::FlipExport => {
                self.exporting = !self.exporting;
                let action = if self.exporting {
                    DefaultAction::Accept
                } else {
                    DefaultAction::Reject
                };
                self.state.set_export_default(PEER, action);
            }
            Step::Reconnect => {
                self.state
                    .on_terminated(PEER, TerminationReason::Unclean, false);
                // The new session has its own queue; whatever was still on
                // the old one is gone with its connection.
                let (tx, rx) = mpsc::channel(self.queue);
                self.state.update_senders.insert(PEER, tx);
                self.peer = ModelPeer::new(rx, &self.expected());
                establish(&mut self.state);
            }
        }
        self.state.flush_pending();
    }

    /// Room until nothing is owed and the peer has read everything.
    fn quiesce(&mut self) {
        for _ in 0..1000 {
            let read = self.peer.read(usize::MAX);
            self.room();
            if read == 0 && !self.state.has_outbound_work() && self.peer.rx.is_empty() {
                return;
            }
        }
        panic!("never quiescent");
    }

    fn expected(&self) -> Table {
        if self.exporting {
            self.originated.clone()
        } else {
            Table::new()
        }
    }

    /// What holds after every step.
    fn check_step(&self) -> Result<(), TestCaseError> {
        prop_assert!(self.peer.end_of_ribs <= 1, "End-of-RIB more than once");
        prop_assert!(
            self.peer.overtook_end_of_rib.is_none(),
            "{}",
            self.peer.overtook_end_of_rib.as_deref().unwrap_or_default()
        );
        prop_assert!(
            !self.state.closing.is_closing(PEER),
            "the session was closed"
        );
        if let Some(queue) = self.state.outbound.get(&PEER) {
            prop_assert!(queue.v4.dirty.len() <= usize::from(PREFIXES));
            prop_assert!(queue.v4.dirty.order_len() <= 2 * usize::from(PREFIXES) + 64 + 1);
        }
        Ok(())
    }
}

fn establish(state: &mut DaemonState) {
    state.on_established(
        PEER,
        Ipv4Addr::new(10, 0, 0, 2),
        PeerType::Internal,
        LOCAL_AS,
        90,
        &[],
        None,
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// At quiescence the peer holds export(Loc-RIB), with one End-of-RIB, and
    /// nothing in between closed the session, let the work owed grow past the
    /// prefixes there are, or went out ahead of End-of-RIB that was not part
    /// of the initial update (RFC 4724 §4).
    #[test]
    fn at_quiescence_the_peer_holds_the_export_of_the_loc_rib(
        initial in prop::collection::btree_map(0..PREFIXES, 1..1000u32, 0..usize::from(PREFIXES)),
        steps in prop::collection::vec(step(), 1..60)
    ) {
        let initial: Table = initial.into_iter().map(|(i, m)| (prefix(i), m)).collect();
        let mut world = World::new(QUEUE, &initial);
        for step in &steps {
            world.apply(step);
            world.check_step()?;
        }
        world.quiesce();
        world.check_step()?;
        prop_assert_eq!(&world.peer.table, &world.expected());
        prop_assert_eq!(world.peer.end_of_ribs, 1);
    }
}

/// RFC 4724 §4: End-of-RIB "MUST be sent ... once it completes the initial
/// routing update". A peer that reads one message at a time, while a change
/// is made after the dump at every step, keeps the queue full of later work.
/// End-of-RIB must still follow the initial update at once, not wait for the
/// later work to run out (it never does here).
#[test]
fn end_of_rib_is_not_starved_by_changes_made_after_the_dump() {
    const DUMP: u8 = 5;
    let initial: Table = (0..DUMP)
        .map(|i| (prefix(i), 1000 + u32::from(i)))
        .collect();
    let mut world = World::new(1, &initial);
    let mut read = 0;
    let mut end_of_rib_at = None;
    for step in 0..40u8 {
        // A change after the dump, with its own attributes: its own UPDATE.
        world.apply(&Step::Announce(100 + step, 1 + u32::from(step)));
        read += world.peer.read(1);
        world.room();
        if world.peer.end_of_ribs == 1 && end_of_rib_at.is_none() {
            end_of_rib_at = Some(read);
        }
    }
    // The dump's UPDATEs, then End-of-RIB: the next message read after them.
    let next = usize::from(DUMP) + 1;
    match end_of_rib_at {
        Some(at) => assert!(at <= next, "End-of-RIB was message {at}, not {next}"),
        None => panic!("End-of-RIB never sent in {read} messages"),
    }
    assert!(
        world.peer.overtook_end_of_rib.is_none(),
        "{:?}",
        world.peer.overtook_end_of_rib
    );
}

/// The same across families (RFC 4724 §4, per address family): a stream of
/// later IPv4 changes, read one message at a time, must not hold back the
/// IPv6 End-of-RIB once the IPv6 initial update is out, nor the IPv6
/// initial update itself.
#[test]
fn one_familys_later_changes_do_not_hold_back_the_other_familys_end_of_rib() {
    use pathvector_session::message::{Capability, PathAttribute};
    use std::net::Ipv6Addr;

    const DUMP: u16 = 4;
    let cfg: config::Config = toml::from_str(&format!(
        "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n\
         [[peers]]\naddress = \"{PEER}\"\nremote_as = {LOCAL_AS}\n\
         import_default = \"accept\"\nexport_default = \"accept\"\n"
    ))
    .unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    let mut state = DaemonState::new(
        LOCAL_AS,
        LOCAL_ID,
        None,
        None,
        None,
        &cfg.peers,
        HashMap::from([(PEER, tx)]),
        vec![],
    );
    std::sync::Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::1".parse().unwrap());
    let v6_route = |i: u16| {
        RouteBuilder::new(
            Nlri::new(Ipv6Addr::new(0x2001, 0xdb8, i, 0, 0, 0, 0, 0), 48).unwrap(),
            Origin::Igp,
            AsPath::from_sequence(vec![]),
        )
        .next_hop(NextHop::V6("2001:db8::99".parse().unwrap()))
        .med((1000 + u32::from(i)).into())
        .peer_type(PeerType::Local)
        .build()
    };
    state.originate_routes_v6((0..DUMP).map(v6_route).collect());
    state.on_established(
        PEER,
        Ipv4Addr::new(10, 0, 0, 2),
        PeerType::Internal,
        LOCAL_AS,
        90,
        &[
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ],
        None,
    );

    let is_v6_end_of_rib = |u: &UpdateMessage| {
        u.withdrawn.is_empty()
            && u.announced.is_empty()
            && matches!(
                u.attributes.as_slice(),
                [PathAttribute::MpUnreachNlri(m)] if m.prefixes.is_empty()
            )
    };
    let mut received = Vec::new();
    for step in 0..40u8 {
        // A later IPv4 change with its own attributes: its own UPDATE.
        state.originate_routes(vec![route(100 + step, 1 + u32::from(step))]);
        state.flush_pending();
        if let Ok(update) = rx.try_recv() {
            received.push(update);
        }
        for request in state.room.take() {
            state.on_room(request.peer, request.generation);
        }
    }
    let v6_eor = received
        .iter()
        .position(is_v6_end_of_rib)
        .unwrap_or_else(|| panic!("no IPv6 End-of-RIB in {} messages", received.len()));
    // The IPv6 initial update (one UPDATE per route), the IPv4 End-of-RIB
    // (the IPv4 table was empty), the IPv6 End-of-RIB: nothing else first.
    assert!(
        v6_eor <= usize::from(DUMP) + 1,
        "IPv6 End-of-RIB was message {}, after {} later IPv4 changes",
        v6_eor + 1,
        received[..v6_eor]
            .iter()
            .filter(|u| !u.announced.is_empty())
            .count()
    );
}
