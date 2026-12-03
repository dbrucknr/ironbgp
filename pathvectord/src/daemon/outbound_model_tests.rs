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
//   update; never more.
// - RFC 2918 §4: a ROUTE-REFRESH re-advertises the Adj-RIB-Out; it must not
//   change what the peer ends up holding.
//
// The model computes the expected table from the steps alone (which routes
// were originated, in which version, and the export policy), and the peer's
// table from the UPDATEs alone. Room is given in steps of 0 to 3 messages, so
// the queue is full most of the time and changes land while earlier work
// still waits. Bounded memory: what is owed never exceeds the prefixes there
// are.

use std::collections::{BTreeMap, HashMap};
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
    RouteBuilder::new(prefix(i), Origin::Igp, AsPath::from_sequence(vec![]))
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
    /// What is originated, by the steps alone.
    originated: Table,
    exporting: bool,
}

impl World {
    fn new() -> Self {
        let cfg: config::Config = toml::from_str(&format!(
            "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n\
             [[peers]]\naddress = \"{PEER}\"\nremote_as = {LOCAL_AS}\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n"
        ))
        .unwrap();
        let (tx, rx) = mpsc::channel(QUEUE);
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
        establish(&mut state);
        Self {
            state,
            peer: ModelPeer {
                rx,
                table: Table::new(),
                end_of_ribs: 0,
            },
            originated: Table::new(),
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
                let (tx, rx) = mpsc::channel(QUEUE);
                self.state.update_senders.insert(PEER, tx);
                self.peer = ModelPeer {
                    rx,
                    table: Table::new(),
                    end_of_ribs: 0,
                };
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
    /// nothing in between closed the session or let the work owed grow past
    /// the prefixes there are.
    #[test]
    fn at_quiescence_the_peer_holds_the_export_of_the_loc_rib(
        steps in prop::collection::vec(step(), 1..60)
    ) {
        let mut world = World::new();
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
