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
//   update; never more. So when it comes, every prefix of the initial update
//   (`initial`, below) not changed since has been sent. §4: it "MUST be sent
//   by a BGP speaker to its peer once it completes the initial routing
//   update". The initial routing update is complete once the initial walk
//   (below) has visited its last prefix and every UPDATE it marked has been
//   accepted; from then on, End-of-RIB is the next UPDATE. That is checked
//   on the daemon's side, at each UPDATE it sends: a peer cannot tell when
//   the walk has finished. Changes made after the dump may go out before it,
//   between initial-update UPDATEs.
// - The initial update is a walk over the table (#281, `outbound_queue`): it
//   carries each prefix the table has when the walk reaches it. A change to
//   a prefix the walk has yet to reach is a change like any other: it must
//   not wait for the walk (a block made during a dump), nor be sent again by
//   it. A prefix withdrawn before the walk reached it, and never sent, is not
//   part of the initial update. Where the walk is (its cursor and end) is
//   read from the daemon's state; what "ahead" means is computed here from
//   those two fields, not by the daemon's own test.
// - RFC 2918 §4: after a ROUTE-REFRESH "the BGP speaker shall re-advertise to
//   that peer the Adj-RIB-Out". So at quiescence every prefix the peer holds
//   was sent again after the last refresh of the session, even one the
//   initial update had already sent (#281 amendment 5).
// - RFC 4271 §3.1, §9.2: an UPDATE carries a change; a prefix is sent at most
//   once per change to it (the initial update counts as one), so the two
//   queues never both send it.
// - RFC 2918 §4: a ROUTE-REFRESH re-advertises the Adj-RIB-Out; it must not
//   change what the peer ends up holding.
//
// The model computes the expected table from the steps alone (which routes
// were originated, in which version, and the export policy), and the peer's
// table from the UPDATEs alone. Room is given in steps of 0 to 3 messages, so
// the queue is full most of the time and changes land while earlier work
// still waits. Each hold of the lock may handle as few as one prefix, so a
// walk takes many steps and changes land ahead of its cursor and behind it.
// Bounded memory: what is owed never exceeds the prefixes there are. And at
// every step, the Adj-RIB-Out holds nothing the Loc-RIB does not (what lets a
// refresh walk the Loc-RIB alone).
//
// Negative controls: with a deliberate defect switched on (`mutants`), the
// same property must fail.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};

use ironbgp_policy::DefaultAction;
use ironbgp_rib::RouteBuilder;
use ironbgp_session::message::UpdateMessage;
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{AfiSafi, AsPath, NextHop, Nlri, Origin, PeerType};
use proptest::prelude::*;
use tokio::sync::mpsc;

use std::time::Duration;

use super::mutants::{self, Mutant};
use super::outbound_queue::{HoldLimits, WalkMode, hold_trace};
use super::pump::Until;
use super::{Class, DaemonState};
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
fn route(i: u8, med: u32) -> ironbgp_rib::Route<Ipv4Addr> {
    route_for(prefix(i), med)
}

fn route_for(prefix: Nlri<Ipv4Addr>, med: u32) -> ironbgp_rib::Route<Ipv4Addr> {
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
    /// As `Announce` and `Withdraw`, through the single-change path
    /// (`OriginateRoute`, `WithdrawOriginatedRoute`), which puts what is owed
    /// for the prefix ahead of the other later changes (ADR-082). The oracle
    /// is the same: only the order between prefixes may differ.
    SingleAnnounce(u8, u32),
    SingleWithdraw(u8),
    /// As `Announce` and `Withdraw`, asked for as urgent
    /// (`OriginateUrgentRoutes`, `WithdrawUrgentRoutes`, #789): again only the
    /// order between prefixes may differ.
    UrgentAnnounce(u8, u32),
    UrgentWithdraw(u8),
    /// The peer reads up to this many messages, and the event loop is told
    /// there is room.
    Room(usize),
    /// The peer sends a ROUTE-REFRESH for IPv4 unicast.
    Refresh,
    /// The event loop's heartbeat pumps every session.
    Heartbeat,
    /// The export policy toward the peer flips.
    FlipExport,
    /// The session ends and the next one is Established.
    Reconnect,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => (0..PREFIXES, 1..1000u32).prop_map(|(i, m)| Step::Announce(i, m)),
        2 => (0..PREFIXES).prop_map(Step::Withdraw),
        2 => (0..PREFIXES, 1..1000u32).prop_map(|(i, m)| Step::SingleAnnounce(i, m)),
        1 => (0..PREFIXES).prop_map(Step::SingleWithdraw),
        2 => (0..PREFIXES, 1..1000u32).prop_map(|(i, m)| Step::UrgentAnnounce(i, m)),
        1 => (0..PREFIXES).prop_map(Step::UrgentWithdraw),
        5 => (0..=QUEUE).prop_map(Step::Room),
        1 => Just(Step::Refresh),
        1 => Just(Step::Heartbeat),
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
    /// Those of them the session carried an UPDATE for before End-of-RIB.
    sent_initial: BTreeSet<Nlri<Ipv4Addr>>,
    /// Per prefix, how many changes were made to it after the session began
    /// (a ROUTE-REFRESH or an export policy change counts for every prefix),
    /// and how many UPDATEs carried it.
    changes: HashMap<Nlri<Ipv4Addr>, usize>,
    sends: HashMap<Nlri<Ipv4Addr>, usize>,
    /// Since the last ROUTE-REFRESH of this session, if there was one: the
    /// prefixes sent.
    refreshed: Option<BTreeSet<Nlri<Ipv4Addr>>>,
    /// The first broken guarantee seen, if any.
    violation: Option<String>,
}

impl ModelPeer {
    fn new(rx: mpsc::Receiver<UpdateMessage>, initial: &Table) -> Self {
        Self {
            rx,
            table: Table::new(),
            end_of_ribs: 0,
            initial: initial.keys().copied().collect(),
            sent_initial: BTreeSet::new(),
            changes: HashMap::new(),
            sends: HashMap::new(),
            refreshed: None,
            violation: None,
        }
    }

    /// A change to `prefix` made after the session began.
    fn changed(&mut self, prefix: Nlri<Ipv4Addr>) {
        *self.changes.entry(prefix).or_default() += 1;
    }

    fn unchanged(&self, prefix: &Nlri<Ipv4Addr>) -> bool {
        !self.changes.contains_key(prefix)
    }

    fn violated(&mut self, what: impl FnOnce() -> String) {
        self.violation.get_or_insert_with(what);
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
                // (i) After every prefix of the initial update: those changed
                // since may have been withdrawn before they were sent.
                if let Some(p) = self
                    .initial
                    .iter()
                    .find(|p| !self.sent_initial.contains(p) && self.unchanged(p))
                {
                    let p = *p;
                    self.violated(|| format!("End-of-RIB went before {p}, of the initial update"));
                }
                self.end_of_ribs += 1;
                continue;
            }
            for p in update.withdrawn.iter().chain(&update.announced) {
                if self.end_of_ribs == 0 && self.initial.contains(p) {
                    self.sent_initial.insert(*p);
                }
                if let Some(refreshed) = &mut self.refreshed {
                    refreshed.insert(*p);
                }
                // (iii) Once per change.
                let sends = self.sends.entry(*p).or_default();
                *sends += 1;
                let sends = *sends;
                let owed = self.changes.get(p).copied().unwrap_or_default()
                    + usize::from(self.initial.contains(p));
                if sends > owed {
                    self.violated(|| format!("{p} sent {sends} times for {owed} changes"));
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
                        ironbgp_session::message::PathAttribute::Med(m) => Some(*m),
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
    /// Every prefix ever originated.
    known: BTreeSet<Nlri<Ipv4Addr>>,
    /// Those originated as urgent and not withdrawn since; and what they were
    /// when the session began, which it is sent ahead of the initial walk.
    urgent: BTreeSet<Nlri<Ipv4Addr>>,
    sent_early: BTreeSet<Nlri<Ipv4Addr>>,
    /// The prefixes the last ROUTE-REFRESH has been counted as a change to.
    /// Prefixes whose send by the refresh pass now under way (or about to
    /// start) is already counted as a change, and the same for the follow-up
    /// refresh pass queued behind it: each pass sends a prefix at most once.
    refresh_counted: BTreeSet<Nlri<Ipv4Addr>>,
    follow_up_counted: BTreeSet<Nlri<Ipv4Addr>>,
    /// A follow-up refresh pass was queued when last looked at.
    follow_up_seen: bool,
    exporting: bool,
    /// The limit's clock moves only by the waits the pump asks for.
    _frozen: hold_trace::Frozen,
}

impl World {
    /// One session with a queue of `queue` messages, Established once
    /// `initial` is originated, so that its initial update carries it.
    fn new(queue: usize, initial: &Table) -> Self {
        Self::with_hold(queue, initial, HoldLimits::default().prefixes)
    }

    /// [`World::new`], each hold of the lock handling at most `hold`
    /// prefixes.
    fn with_hold(queue: usize, initial: &Table, hold: usize) -> Self {
        Self::limited(queue, initial, hold, None)
    }

    /// [`World::with_hold`], the peer with this `send_rate_limit` (ADR-123).
    fn limited(queue: usize, initial: &Table, hold: usize, limit: Option<u32>) -> Self {
        let frozen = hold_trace::freeze();
        let limit = limit.map_or_else(String::new, |n| format!("send_rate_limit = {n}\n"));
        let cfg: config::Config = toml::from_str(&format!(
            "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n\
             [[peers]]\naddress = \"{PEER}\"\nremote_as = {LOCAL_AS}\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n{limit}"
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
        // Deterministic: by count only.
        state.hold_limits = HoldLimits {
            prefixes: hold,
            time: Duration::from_secs(3600),
        };
        state.originate_routes(initial.iter().map(|(p, &m)| route_for(*p, m)).collect());
        establish(&mut state);
        Self {
            state,
            peer: ModelPeer::new(rx, initial),
            queue,
            originated: initial.clone(),
            known: initial.keys().copied().collect(),
            urgent: BTreeSet::new(),
            sent_early: BTreeSet::new(),
            refresh_counted: BTreeSet::new(),
            follow_up_counted: BTreeSet::new(),
            follow_up_seen: false,
            exporting: true,
            _frozen: frozen,
        }
    }

    /// Whether the session's initial walk has yet to reach `p`: it sorts
    /// after the walk's cursor and not after its end. From the walk's two
    /// fields, not from the daemon's own test of them.
    fn ahead_of_initial_walk(&self, p: Nlri<Ipv4Addr>) -> bool {
        let Some(walk) = self.state.outbound.get(&PEER).and_then(|q| q.v4.walk) else {
            return false;
        };
        walk.mode == WalkMode::Initial
            && walk.cursor.is_none_or(|c| p > c)
            && walk.end.is_some_and(|e| p <= e)
    }

    /// Whether a refresh pass asked for earlier will still visit `p`: one is
    /// queued to follow the current pass, or under way and yet to reach `p`.
    fn follow_up_refresh(&self) -> bool {
        self.state
            .outbound
            .get(&PEER)
            .is_some_and(|q| q.v4.follow_up == Some(WalkMode::Refresh))
    }

    /// Whether the refresh pass under way has yet to reach `p`.
    fn refresh_ahead(&self, p: Nlri<Ipv4Addr>) -> bool {
        self.state
            .outbound
            .get(&PEER)
            .and_then(|q| q.v4.walk)
            .is_some_and(|w| {
                w.mode == WalkMode::Refresh
                    && w.cursor.is_none_or(|c| p > c)
                    && w.end.is_some_and(|e| p <= e)
            })
    }

    /// A queued follow-up refresh that has since started is the pass under
    /// way: what was counted for it moves with it.
    fn sync_passes(&mut self) {
        let queued = self.follow_up_refresh();
        if self.follow_up_seen && !queued {
            self.refresh_counted = std::mem::take(&mut self.follow_up_counted);
        }
        self.follow_up_seen = queued;
    }

    /// A change to `p` is about to be made, after which the peer is to hold
    /// it if `exported`: part of the initial update if the initial walk has
    /// yet to reach it, else a change after it. A ROUTE-REFRESH re-advertises
    /// the Adj-RIB-Out as it is when it is answered (RFC 2918 §4): so a prefix
    /// added after the request, before the pass that answers it gets there,
    /// may be sent for the change and again for the refresh.
    fn change(&mut self, p: Nlri<Ipv4Addr>, exported: bool) {
        // A change ahead of the initial walk is a change like any other: it
        // must not wait for the walk, nor be sent again by it. A prefix
        // withdrawn before the walk reached it, and not sent, is not part
        // of the initial update. One that goes ahead of the walk may have been
        // sent, and not read yet.
        if self.ahead_of_initial_walk(p)
            && !exported
            && !self.peer.sends.contains_key(&p)
            && !self.sent_early.contains(&p)
        {
            self.peer.initial.remove(&p);
        }
        self.peer.changed(p);
        // Each refresh pass that has yet to reach `p` sends it once more: the
        // one under way, if it is ahead of the cursor, and a follow-up.
        self.sync_passes();
        if self.refresh_ahead(p) && self.refresh_counted.insert(p) {
            self.peer.changed(p);
        }
        if self.follow_up_refresh() && self.follow_up_counted.insert(p) {
            self.peer.changed(p);
        }
    }

    /// A change to every prefix (a ROUTE-REFRESH re-advertises them all).
    fn change_all(&mut self) {
        for &p in &self.known {
            self.peer.changed(p);
        }
    }

    /// A ROUTE-REFRESH: a change to every prefix known now; and, see
    /// [`World::change`], to one added before the pass answering it reaches
    /// it.
    fn refresh(&mut self) {
        self.sync_passes();
        let under_way = self
            .state
            .outbound
            .get(&PEER)
            .is_some_and(|q| q.v4.walk.is_some());
        if under_way {
            // It is a follow-up pass, once the one under way ends; requests
            // queued behind the same pass are one follow-up.
            let known: Vec<_> = self.known.iter().copied().collect();
            for p in known {
                if self.follow_up_counted.insert(p) {
                    self.peer.changed(p);
                }
            }
            // Queued by the request below; if it starts before the step
            // ends, `sync_passes` after the step sees it go.
            self.follow_up_seen = true;
        } else {
            // It starts now, over everything.
            self.change_all();
            self.refresh_counted = self.known.clone();
        }
        self.peer.refreshed = Some(BTreeSet::new());
    }

    /// What the event loop does when it is told there is room, or that a
    /// limit's time is over: it is, then.
    fn room(&mut self) {
        for request in self.state.room.take() {
            if let Until::Limit(time) = request.until {
                hold_trace::advance(time);
            }
            self.state.on_room(request.wake());
        }
    }

    fn apply(&mut self, step: &Step) {
        match *step {
            Step::Announce(i, med) => {
                self.change(prefix(i), self.exporting);
                self.known.insert(prefix(i));
                self.state.originate_routes(vec![route(i, med)]);
                self.originated.insert(prefix(i), med);
            }
            Step::Withdraw(i) => {
                self.change(prefix(i), false);
                self.state.withdraw_originated_routes(&[prefix(i)]);
                self.originated.remove(&prefix(i));
                self.urgent.remove(&prefix(i));
            }
            Step::SingleAnnounce(i, med) => {
                self.change(prefix(i), self.exporting);
                self.known.insert(prefix(i));
                self.state.originate_route(route(i, med));
                self.originated.insert(prefix(i), med);
            }
            Step::SingleWithdraw(i) => {
                self.change(prefix(i), false);
                self.state.withdraw_originated_route(prefix(i));
                self.originated.remove(&prefix(i));
                self.urgent.remove(&prefix(i));
            }
            Step::UrgentAnnounce(i, med) => {
                self.change(prefix(i), self.exporting);
                self.known.insert(prefix(i));
                self.state
                    .originate_routes_as(Class::Urgent, vec![route(i, med)]);
                self.urgent.insert(prefix(i));
                self.originated.insert(prefix(i), med);
            }
            Step::UrgentWithdraw(i) => {
                self.change(prefix(i), false);
                self.state
                    .withdraw_originated_routes_as(Class::Urgent, &[prefix(i)]);
                self.originated.remove(&prefix(i));
                self.urgent.remove(&prefix(i));
            }
            Step::Room(n) => {
                self.peer.read(n);
                self.room();
            }
            Step::Refresh => {
                self.refresh();
                self.state.on_route_refresh(PEER, AfiSafi::IPV4_UNICAST);
            }
            Step::Heartbeat => self.state.pump_all(),
            Step::FlipExport => {
                let known: Vec<_> = self.known.iter().copied().collect();
                for p in known {
                    let exported = !self.exporting && self.originated.contains_key(&p);
                    self.change(p, exported);
                }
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
                self.sent_early = self.urgent.clone();
                self.refresh_counted.clear();
                self.follow_up_counted.clear();
                self.follow_up_seen = false;
                establish(&mut self.state);
            }
        }
        self.state.flush_pending();
        self.sync_passes();
    }

    /// Room until nothing is owed and the peer has read everything.
    fn quiesce(&mut self) {
        for _ in 0..100_000 {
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
            self.peer.violation.is_none(),
            "{}",
            self.peer.violation.as_deref().unwrap_or_default()
        );
        prop_assert!(
            !self.state.closing.is_closing(PEER),
            "the session was closed"
        );
        // (ii) End-of-RIB is the next UPDATE once it is ready: the initial
        // walk has visited its last prefix and every UPDATE of what it
        // marked has been accepted. (Not "once every prefix of the initial
        // update is out": the walk may still have prefixes ahead to visit
        // that changes already sent.)
        prop_assert!(
            !self
                .state
                .outbound
                .get(&PEER)
                .is_some_and(|q| q.v4.end_of_rib_overtaken),
            "an UPDATE went ahead of a ready End-of-RIB"
        );
        let loc_rib = &self.state.rib.loc_rib;
        if let Some(stray) = self.state.adj_ribs_out[&PEER]
            .routes()
            .map(|(n, _)| *n)
            .find(|n| loc_rib.best(n).is_none())
        {
            return Err(TestCaseError::fail(format!(
                "the Adj-RIB-Out holds {stray}, which the Loc-RIB does not"
            )));
        }
        if let Some(queue) = self.state.outbound.get(&PEER) {
            prop_assert!(queue.v4.pending() <= usize::from(PREFIXES));
            for set in [&queue.v4.walked, &queue.v4.changes] {
                prop_assert!(set.order_len() <= 2 * usize::from(PREFIXES) + 64 + 1);
            }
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

/// The steps of one case: the table at Established, the most prefixes a
/// hold may handle, and what happens next.
fn case() -> impl Strategy<Value = (Table, usize, Vec<Step>)> {
    (
        prop::collection::btree_map(0..PREFIXES, 1..1000u32, 0..usize::from(PREFIXES)),
        prop_oneof![1..=4usize, Just(HoldLimits::default().prefixes)],
        prop::collection::vec(step(), 1..60),
    )
        .prop_map(|(initial, hold, steps)| {
            let initial = initial.into_iter().map(|(i, m)| (prefix(i), m)).collect();
            (initial, hold, steps)
        })
}

/// At quiescence the peer holds export(Loc-RIB), with one End-of-RIB, and
/// nothing in between closed the session, let the work owed grow past the
/// prefixes there are, let the Adj-RIB-Out hold what the Loc-RIB does not,
/// sent End-of-RIB before the initial update or not at once after it
/// (RFC 4724 §2, §4), or sent a prefix more often than it changed; and after
/// a ROUTE-REFRESH, everything the peer holds was sent again (RFC 2918 §4).
fn converges(initial: &Table, hold: usize, steps: &[Step]) -> Result<(), TestCaseError> {
    converges_limited(initial, hold, steps, None)
}

/// [`converges`], the peer with this `send_rate_limit`: it changes when things
/// are sent, and nothing of what the peer must end up with (ADR-123, 6).
fn converges_limited(
    initial: &Table,
    hold: usize,
    steps: &[Step],
    limit: Option<u32>,
) -> Result<(), TestCaseError> {
    let mut world = World::limited(QUEUE, initial, hold, limit);
    for step in steps {
        world.apply(step);
        world.check_step()?;
    }
    world.quiesce();
    world.check_step()?;
    prop_assert_eq!(&world.peer.table, &world.expected());
    prop_assert_eq!(world.peer.end_of_ribs, 1);
    if let Some(refreshed) = &world.peer.refreshed {
        let stale: Vec<_> = world
            .peer
            .table
            .keys()
            .filter(|p| !refreshed.contains(p))
            .collect();
        prop_assert!(
            stale.is_empty(),
            "not re-advertised after the refresh: {stale:?}"
        );
    }
    Ok(())
}

/// The number of cases: `IRONBGP_OUTBOUND_MODEL_CASES`, or 1,024.
fn model_cases() -> u32 {
    std::env::var("IRONBGP_OUTBOUND_MODEL_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1024)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(model_cases()))]

    #[test]
    fn at_quiescence_the_peer_holds_the_export_of_the_loc_rib(
        (initial, hold, steps) in case()
    ) {
        converges(&initial, hold, &steps)?;
    }
}

/// From one prefix at a time to a few.
fn limit() -> impl Strategy<Value = Option<u32>> {
    prop_oneof![Just(Some(1)), Just(Some(100)), Just(Some(200))]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(model_cases()))]

    #[test]
    fn a_limited_peer_ends_up_with_the_same(
        (initial, hold, steps) in case(), limit in limit()
    ) {
        converges_limited(&initial, hold, &steps, limit)?;
    }
}

/// Negative control: held back, and never woken.
#[test]
fn the_model_catches_a_limit_whose_wake_up_is_lost() {
    let _on = mutants::activate(Mutant::LimitWakeLost);
    let initial: Table = (0..PREFIXES)
        .map(|i| (prefix(i), 1 + u32::from(i)))
        .collect();
    let run = || converges_limited(&initial, 4, &[], Some(1));
    let panic = std::panic::catch_unwind(run).expect_err("the model passed");
    assert_eq!(panic.downcast_ref(), Some(&"never quiescent"));
}

/// After any history, a session comes back, and from then on more is made urgent
/// than the peer reads: that never pauses, so the peer is never up to date. End-of-RIB
/// must come all the same (RFC 4724 §4), after every prefix of the initial update,
/// which [`ModelPeer::read`] checks.
fn end_of_rib_comes_under_load(
    initial: &Table,
    hold: usize,
    steps: &[Step],
) -> Result<(), TestCaseError> {
    let mut world = World::with_hold(QUEUE, initial, hold);
    for step in steps {
        world.apply(step);
    }
    world.apply(&Step::Reconnect);
    // From the shares (ADR-122), for each prefix of the table: 1 UPDATE in 4 if
    // the walk sends it; if it is sent early, 1 in 4 of the urgent 3 in 4. Two
    // turns of the rest go to the end of a pass over each family's table, and
    // what is in the session's queue goes first.
    let table = usize::from(PREFIXES);
    let most = table * 4 + (table * 16).div_ceil(3) + 2 * 4 + QUEUE;
    let mut read = 0;
    let mut live = 0..u32::MAX;
    for _ in 0..10_000 {
        // Prefixes outside the table, each version with its own attributes.
        for i in live.by_ref().take(2) {
            let other = 100 + u8::try_from(i % 100).expect("below 100");
            world.apply(&Step::UrgentAnnounce(other, 2_000 + i));
        }
        read += world.peer.read(1);
        world.room();
        if let Some(violation) = &world.peer.violation {
            return Err(TestCaseError::fail(violation.clone()));
        }
        if world.peer.end_of_ribs == 1 {
            return Ok(());
        }
        prop_assert!(read <= most, "no End-of-RIB in {read} messages");
    }
    Err(TestCaseError::fail("the session stopped sending"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(model_cases()))]

    #[test]
    fn urgent_changes_that_never_pause_do_not_keep_end_of_rib_back(
        (initial, hold, steps) in case()
    ) {
        end_of_rib_comes_under_load(&initial, hold, &steps)?;
    }
}

/// Negative control: a walk that gets nothing of a hold with one prefix left
/// never moves while changes come. (That the prefixes sent early have their
/// turns is checked in `urgent_tests`: here the walk sends the same ones.)
#[test]
fn the_model_catches_a_walk_that_never_gets_the_last_prefix() {
    let _on = mutants::activate(Mutant::LastNeverWalks);
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 4096,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let failure = runner
        .run(&case(), |(initial, hold, steps)| {
            end_of_rib_comes_under_load(&initial, hold, &steps)
        })
        .expect_err("the model passed")
        .to_string();
    assert!(failure.contains("no End-of-RIB"), "{failure}");
}

/// Runs [`converges`] with `mutant` on, and returns the failure it finds.
fn finds_a_failure_with(mutant: Mutant) -> String {
    let _on = mutants::activate(mutant);
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 4096,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    match runner.run(&case(), |(initial, hold, steps)| {
        converges(&initial, hold, &steps)
    }) {
        Ok(()) => panic!("the model passed with {mutant:?} on"),
        Err(e) => e.to_string(),
    }
}

/// Negative control: if a change to a prefix the initial walk has already
/// passed were not marked, the peer would keep the version the walk sent.
/// The model must catch it.
#[test]
fn the_model_catches_a_change_behind_the_cursor_left_unmarked() {
    let failure = finds_a_failure_with(Mutant::NothingBehindTheCursor);
    eprintln!("{failure}");
}

/// Negative control (RFC 2918 §4, #281 amendment 5): if a ROUTE-REFRESH
/// during a walk joined it at its cursor, what the walk had already sent
/// would not be sent again. The model must catch it.
#[test]
fn the_model_catches_a_refresh_that_joins_the_walk_at_its_cursor() {
    let failure = finds_a_failure_with(Mutant::RefreshJoinsTheWalk);
    eprintln!("{failure}");
    assert!(
        failure.contains("not re-advertised after the refresh"),
        "caught, but not by the refresh check: {failure}"
    );
}

/// Negative control (#789): a window of urgent changes that carries the last
/// prefix of the initial update must not go on ahead of End-of-RIB. Found by
/// this model.
#[test]
fn the_model_catches_urgent_changes_that_overtake_end_of_rib() {
    let failure = finds_a_failure_with(Mutant::UrgentOvertakesEndOfRib);
    eprintln!("{failure}");
    assert!(
        failure.contains("ahead of a ready End-of-RIB"),
        "caught, but not by the End-of-RIB check: {failure}"
    );
}

/// RFC 4724 §4: End-of-RIB "MUST be sent ... once it completes the initial
/// routing update". A peer that reads one message at a time, while a change
/// is made after the dump at every step, keeps the queue full of later work.
/// End-of-RIB must still follow the initial update at once, not wait for the
/// later work to run out (it never does here). Later changes take turns with
/// the initial update, one UPDATE per `WALK_RUN` of it.
#[test]
fn end_of_rib_is_not_starved_by_changes_made_after_the_dump() {
    use super::outbound_queue::WALK_RUN;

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
        assert_eq!(world.peer.violation, None);
    }
    // The dump's UPDATEs, a later change's after each `WALK_RUN` of them
    // (and one first, as none was waiting), then End-of-RIB.
    let dump = usize::from(DUMP);
    let next = dump + dump.div_ceil(WALK_RUN) + 1;
    match end_of_rib_at {
        Some(at) => assert!(at <= next, "End-of-RIB was message {at}, not {next}"),
        None => panic!("End-of-RIB never sent in {read} messages"),
    }
}

/// What a blocking controller needs after a restart or reset: a change made
/// while a long initial update is under way reaches the peer within a few
/// messages, not after the whole dump and its End-of-RIB.
#[test]
fn a_change_made_during_a_long_dump_is_not_held_back_by_it() {
    use super::outbound_queue::WALK_RUN;

    const DUMP: u8 = 200;
    let initial: Table = (0..DUMP)
        .map(|i| (prefix(i), 1000 + u32::from(i)))
        .collect();
    let mut world = World::new(QUEUE, &initial);
    // The dump is under way: some of it read, most of it still owed.
    for _ in 0..10 {
        world.peer.read(1);
        world.room();
    }
    assert_eq!(world.peer.end_of_ribs, 0);
    let read_before = world.peer.table.len();

    // A new block, in a prefix of its own.
    let block = Nlri::new(Ipv4Addr::new(192, 0, 2, 0), 24).unwrap();
    world.peer.changed(block);
    world.state.originate_routes(vec![route_for(block, 7)]);
    world.state.flush_pending();

    let mut read = 0;
    while !world.peer.table.contains_key(&block) {
        assert!(read < 1000, "the change never arrived");
        read += world.peer.read(1);
        world.room();
    }
    assert_eq!(world.peer.violation, None);
    // What was already queued, then at most `WALK_RUN` more of the dump.
    let bound = QUEUE + WALK_RUN + 1;
    assert!(
        read <= bound,
        "the change was message {read} after it was made, not within {bound}"
    );
    assert_eq!(world.peer.end_of_ribs, 0, "well before the dump ends");
    assert!(
        world.peer.table.len() - read_before < usize::from(DUMP) / 2,
        "well before the dump ends"
    );

    world.quiesce();
    assert_eq!(world.peer.violation, None);
    let mut expected = initial;
    expected.insert(block, 7);
    assert_eq!(world.peer.table, expected);
    assert_eq!(world.peer.end_of_ribs, 1);
}

/// The same across families (RFC 4724 §4, per address family): a stream of
/// later IPv4 changes, read one message at a time, must not hold back the
/// IPv6 End-of-RIB once the IPv6 initial update is out, nor the IPv6
/// initial update itself beyond its share; and the IPv6 initial update must
/// not hold back the IPv4 changes.
#[test]
fn one_familys_later_changes_do_not_hold_back_the_other_familys_end_of_rib() {
    use ironbgp_session::message::{Capability, PathAttribute};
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
            state.on_room(request.wake());
        }
    }
    let v6_eor = received
        .iter()
        .position(is_v6_end_of_rib)
        .unwrap_or_else(|| panic!("no IPv6 End-of-RIB in {} messages", received.len()));
    // The IPv4 End-of-RIB (the IPv4 table was empty), the IPv6 initial
    // update (one UPDATE per route) with a later IPv4 change after each
    // `WALK_RUN` of it (and one first), then the IPv6 End-of-RIB.
    let dump = usize::from(DUMP);
    let later_v4 = received[..v6_eor]
        .iter()
        .filter(|u| !u.announced.is_empty())
        .count();
    assert_eq!(later_v4, dump.div_ceil(super::outbound_queue::WALK_RUN));
    assert!(
        v6_eor <= 1 + dump + later_v4,
        "IPv6 End-of-RIB was message {}, after {} later IPv4 changes",
        v6_eor + 1,
        received[..v6_eor]
            .iter()
            .filter(|u| !u.announced.is_empty())
            .count()
    );
}

/// Later changes of both families get their share during a walk, whatever
/// the room per wake-up. A single rotation of which family goes first, shared
/// by walked prefixes and later changes, can phase-lock with the 3:1 share
/// when the room is a multiple of the share's cycle (4 UPDATEs): then every
/// later-change turn starts with the same family, and the other's changes
/// wait for the whole walk.
#[test]
fn both_families_later_changes_are_served_during_a_walk() {
    use ironbgp_session::message::{Capability, PathAttribute};
    use std::net::Ipv6Addr;

    // Longer than a walk's first step, which visits three UPDATEs' worth at
    // the size guess for an IPv4 UPDATE of 4,096 octets (814 prefixes, ADR-068):
    // the walks must still be under way after the steps below.
    const DUMP: u16 = 3_000;
    let v6_route = |i: u16, med: u32| {
        RouteBuilder::new(
            Nlri::new(Ipv6Addr::new(0x2001, 0xdb8, i, 0, 0, 0, 0, 0), 48).unwrap(),
            Origin::Igp,
            AsPath::from_sequence(vec![]),
        )
        .next_hop(NextHop::V6("2001:db8::99".parse().unwrap()))
        .med(med.into())
        .peer_type(PeerType::Local)
        .build()
    };
    let is_v6 = |u: &UpdateMessage| {
        u.attributes
            .iter()
            .any(|a| matches!(a, PathAttribute::MpReachNlri(_)))
    };
    for room in [4_usize, 8, 12] {
        let cfg: config::Config = toml::from_str(&format!(
            "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n\
             [[peers]]\naddress = \"{PEER}\"\nremote_as = {LOCAL_AS}\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n"
        ))
        .unwrap();
        let (tx, mut rx) = mpsc::channel(room);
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
        // Both tables, one UPDATE per route.
        state.originate_routes(
            (0..DUMP)
                .map(|i| {
                    route_for(
                        Nlri::new(Ipv4Addr::from(0x0a00_0000 + (u32::from(i) << 8)), 24).unwrap(),
                        1000 + u32::from(i),
                    )
                })
                .collect(),
        );
        state.originate_routes_v6(
            (0..DUMP)
                .map(|i| v6_route(i, 1000 + u32::from(i)))
                .collect(),
        );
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
        // Later changes in both families at every step, with their own
        // attributes (one UPDATE each), sorting after both walks' ends.
        let (mut later_v4, mut later_v6) = (0, 0);
        for step in 0..12_u16 {
            state.originate_routes(vec![route(
                200 + u8::try_from(step).unwrap(),
                1 + u32::from(step),
            )]);
            state.originate_routes_v6(vec![v6_route(0x1000 + step, 1 + u32::from(step))]);
            state.flush_pending();
            for _ in 0..room {
                let Ok(update) = rx.try_recv() else { break };
                let med = update.attributes.iter().find_map(|a| match a {
                    PathAttribute::Med(m) => Some(*m),
                    _ => None,
                });
                if med.is_some_and(|m| m < 1000) {
                    if is_v6(&update) {
                        later_v6 += 1;
                    } else {
                        later_v4 += 1;
                    }
                }
            }
            for request in state.room.take() {
                state.on_room(request.wake());
            }
        }
        let queue = &state.outbound[&PEER];
        assert!(
            queue.v4.walk.is_some() || queue.v6.walk.is_some(),
            "room {room}: precondition: still walking"
        );
        assert!(
            later_v4 >= 3 && later_v6 >= 3,
            "room {room}: later changes served: IPv4 {later_v4}, IPv6 {later_v6}"
        );
    }
}

// ── Both families' later changes during a dump ──────────────────────────────

/// What an UPDATE on a two-family session carries, told by its
/// MULTI_EXIT_DISC (see [`two_families`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Initial { v6: bool },
    Later { v6: bool },
    EndOfRib,
}

const V4_INITIAL: u32 = 10_000;
const V4_LATER: u32 = 20_000;
const V6_INITIAL: u32 = 30_000;
const V6_LATER: u32 = 40_000;

fn kind(update: &UpdateMessage) -> Kind {
    use ironbgp_session::message::PathAttribute;
    let Some(med) = update.attributes.iter().find_map(|a| match a {
        PathAttribute::Med(m) => Some(*m),
        _ => None,
    }) else {
        return Kind::EndOfRib;
    };
    match med / 10_000 {
        1 => Kind::Initial { v6: false },
        2 => Kind::Later { v6: false },
        3 => Kind::Initial { v6: true },
        4 => Kind::Later { v6: true },
        _ => panic!("unexpected MULTI_EXIT_DISC {med}"),
    }
}

/// An IPv4 route, `/24` number `i`, with MULTI_EXIT_DISC `base + i`: its
/// own attributes, so its own UPDATE.
fn v4_route(base: u32, i: u16) -> ironbgp_rib::Route<Ipv4Addr> {
    let [hi, lo] = i.to_be_bytes();
    let octet = u8::try_from(base / 10_000).unwrap();
    route_for(
        Nlri::new(Ipv4Addr::new(10 + octet, hi, lo, 0), 24).unwrap(),
        base + u32::from(i),
    )
}

/// The same for IPv6, a `/48`.
fn v6_route(base: u32, i: u16) -> ironbgp_rib::Route<std::net::Ipv6Addr> {
    let net = u16::try_from(base / 10_000).unwrap();
    RouteBuilder::new(
        Nlri::new(
            std::net::Ipv6Addr::new(0x2001, 0xdb8, net, i, 0, 0, 0, 0),
            64,
        )
        .unwrap(),
        Origin::Igp,
        AsPath::from_sequence(vec![]),
    )
    .next_hop(NextHop::V6("2001:db8::99".parse().unwrap()))
    .med((base + u32::from(i)).into())
    .peer_type(PeerType::Local)
    .build()
}

/// A session negotiating IPv4 and IPv6 unicast, with a queue of `queue`
/// messages, Established once `v4_dump` IPv4 and `v6_dump` IPv6 routes are
/// originated: its initial update. Every UPDATE carries one route.
fn two_families(
    queue: usize,
    v4_dump: u16,
    v6_dump: u16,
) -> (DaemonState, mpsc::Receiver<UpdateMessage>) {
    use ironbgp_session::message::Capability;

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
    std::sync::Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::1".parse().unwrap());
    state.originate_routes((0..v4_dump).map(|i| v4_route(V4_INITIAL, i)).collect());
    state.originate_routes_v6((0..v6_dump).map(|i| v6_route(V6_INITIAL, i)).collect());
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
    (state, rx)
}

/// Originates `v4` and `v6` later changes, each its own UPDATE.
fn later_changes(state: &mut DaemonState, v4: u16, v6: u16) {
    state.originate_routes((0..v4).map(|i| v4_route(V4_LATER, i)).collect());
    state.originate_routes_v6((0..v6).map(|i| v6_route(V6_LATER, i)).collect());
    state.flush_pending();
}

/// Reads `reads[k]` messages at the `k`th step (cycling), telling the event
/// loop there is room after each, until nothing is owed. Returns what was
/// read, in order.
fn drain(
    state: &mut DaemonState,
    rx: &mut mpsc::Receiver<UpdateMessage>,
    reads: &[usize],
) -> Vec<Kind> {
    let mut kinds = Vec::new();
    for step in 0..100_000 {
        for _ in 0..reads[step % reads.len()] {
            match rx.try_recv() {
                Ok(update) => kinds.push(kind(&update)),
                Err(_) => break,
            }
        }
        for request in state.room.take() {
            state.on_room(request.wake());
        }
        if !state.has_outbound_work() && rx.is_empty() {
            return kinds;
        }
    }
    panic!("never quiescent");
}

/// The first place, while the initial update is still going out and both
/// families have later changes pending, where one family's later changes
/// were sent twice in a row: the other's waited a whole later slot more
/// than its turn. `None` if there is none.
fn later_turn_skipped(kinds: &[Kind], v4_later: usize, v6_later: usize) -> Option<usize> {
    let last_initial = kinds
        .iter()
        .rposition(|k| matches!(k, Kind::Initial { .. }))?;
    let (mut sent_v4, mut sent_v6) = (0, 0);
    let mut previous = None;
    for (at, k) in kinds[..last_initial].iter().enumerate() {
        let Kind::Later { v6 } = *k else {
            continue;
        };
        if sent_v4 < v4_later && sent_v6 < v6_later && previous == Some(v6) {
            return Some(at);
        }
        if v6 {
            sent_v6 += 1;
        } else {
            sent_v4 += 1;
        }
        previous = Some(v6);
    }
    None
}

/// Codex's case on #379: a 200-UPDATE IPv6 dump, both families with later
/// changes pending, and room for 4 at each wake-up. Each family's later
/// changes must get every other later slot during the dump; with one
/// rotation for both kinds of turn, IPv4 took all of them and IPv6's waited
/// for End-of-RIB.
#[test]
fn both_familys_later_changes_take_turns_during_a_dump() {
    let (mut state, mut rx) = two_families(4, 0, 200);
    later_changes(&mut state, 100, 100);
    let kinds = drain(&mut state, &mut rx, &[4]);

    let v6_end = kinds
        .iter()
        .rposition(|k| *k == Kind::EndOfRib)
        .expect("End-of-RIB");
    let count = |want: Kind| kinds[..v6_end].iter().filter(|&&k| k == want).count();
    let (v4, v6) = (
        count(Kind::Later { v6: false }),
        count(Kind::Later { v6: true }),
    );
    assert!(
        v6 > 0 && v4.abs_diff(v6) <= 1,
        "during the IPv6 dump: {v4} later IPv4 UPDATEs, {v6} later IPv6"
    );
    assert_eq!(later_turn_skipped(&kinds, 100, 100), None);
    assert_eq!(count(Kind::Initial { v6: true }), 200);
    assert_eq!(kinds.iter().filter(|&&k| k == Kind::EndOfRib).count(), 2);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Whichever family dumps, whatever the queue and the room at each
    /// wake-up (multiples of the 4-UPDATE share cycle included): while the
    /// initial update is going out and both families have later changes
    /// pending, they take turns, so each waits at most one later-change
    /// UPDATE of the other. And every route is sent once.
    #[test]
    fn later_changes_of_both_families_take_turns_whatever_the_room(
        queue in 1..=8usize,
        reads in prop::collection::vec(1..=8usize, 1..6),
        v4_dump in 0..40u16,
        v6_dump in 0..40u16,
        v4_later in 1..20u16,
        v6_later in 1..20u16,
    ) {
        let (mut state, mut rx) = two_families(queue, v4_dump, v6_dump);
        later_changes(&mut state, v4_later, v6_later);
        let kinds = drain(&mut state, &mut rx, &reads);
        prop_assert_eq!(
            later_turn_skipped(&kinds, usize::from(v4_later), usize::from(v6_later)),
            None,
            "{:?}",
            kinds
        );
        let count = |want: Kind| kinds.iter().filter(|&&k| k == want).count();
        prop_assert_eq!(count(Kind::Initial { v6: false }), usize::from(v4_dump));
        prop_assert_eq!(count(Kind::Initial { v6: true }), usize::from(v6_dump));
        prop_assert_eq!(count(Kind::Later { v6: false }), usize::from(v4_later));
        prop_assert_eq!(count(Kind::Later { v6: true }), usize::from(v6_later));
        prop_assert_eq!(count(Kind::EndOfRib), 2);
    }
}

// ── A walk that visits only what it need not send ───────────────────────────

/// Later changes of both families are sent within a few holds while each
/// family's walk is visiting routes its export rejects (here AS 0 in the
/// AS_PATH, which RFC 7607 §2 says a speaker "MUST NOT originate or
/// propagate"; until #695 these were originated routes tagged NO_ADVERTISE,
/// which RFC 1997 does not keep back). Each
/// step then visits a hold's worth of prefixes and leaves nothing pending to
/// send; if it may spend the whole hold, so does every hold after it until
/// the walk ends, and the later changes wait for that with room in the
/// session's queue. Codex's review of #386 found it; the same holds for a
/// re-evaluation that finds routes unchanged.
fn check_later_changes_pass_rejected_routes(hold: usize) {
    use ironbgp_session::message::Capability;
    use ironbgp_types::Asn;

    const DUMP: u16 = 2_000;
    // Each walk needs DUMP / HOLD = 31 holds to reach its end; a later
    // change must not wait for that.
    const MOST_HOLDS: usize = 4;

    // The initial routes of `v4_route` and `v6_route`, each with its own
    // attributes, with AS 0 in the AS_PATH.
    let rejected_v4 = |i: u16| {
        let [hi, lo] = i.to_be_bytes();
        RouteBuilder::new(
            Nlri::new(Ipv4Addr::new(11, hi, lo, 0), 24).unwrap(),
            Origin::Igp,
            AsPath::from_sequence(vec![Asn::ZERO]),
        )
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .med((V4_INITIAL + u32::from(i)).into())
        .peer_type(PeerType::Local)
        .build()
    };
    let rejected_v6 = |i: u16| {
        RouteBuilder::new(
            Nlri::new(std::net::Ipv6Addr::new(0x2001, 0xdb8, 3, i, 0, 0, 0, 0), 64).unwrap(),
            Origin::Igp,
            AsPath::from_sequence(vec![Asn::ZERO]),
        )
        .next_hop(NextHop::V6("2001:db8::99".parse().unwrap()))
        .med((V6_INITIAL + u32::from(i)).into())
        .peer_type(PeerType::Local)
        .build()
    };
    let cfg: config::Config = toml::from_str(&format!(
        "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n\
         [[peers]]\naddress = \"{PEER}\"\nremote_as = {LOCAL_AS}\n\
         import_default = \"accept\"\nexport_default = \"accept\"\n"
    ))
    .unwrap();
    let (tx, mut rx) = mpsc::channel(64);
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
    state.hold_limits = HoldLimits {
        prefixes: hold,
        time: Duration::from_secs(3600),
    };
    state.originate_routes((0..DUMP).map(rejected_v4).collect());
    state.originate_routes_v6((0..DUMP).map(rejected_v6).collect());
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
    // One later change in each family, sorting after both walks' ends.
    later_changes(&mut state, 1, 1);

    let mut sent = Vec::new();
    let mut holds = 1;
    loop {
        while let Ok(update) = rx.try_recv() {
            sent.push(kind(&update));
        }
        let both =
            sent.contains(&Kind::Later { v6: false }) && sent.contains(&Kind::Later { v6: true });
        if both {
            break;
        }
        let queue = &state.outbound[&PEER];
        assert!(
            queue.v4.walk.is_some() && queue.v6.walk.is_some(),
            "precondition: both walks still under way after {holds} holds; sent {sent:?}"
        );
        assert!(
            holds < MOST_HOLDS,
            "later changes not both sent within {MOST_HOLDS} holds; sent {sent:?}"
        );
        // Each wake-up of the event loop is one hold.
        for request in state.room.take() {
            state.on_room(request.wake());
        }
        holds += 1;
    }
    assert!(
        !sent.iter().any(|k| matches!(k, Kind::Initial { .. })),
        "a rejected route was sent: {sent:?}"
    );
}

#[test]
fn later_changes_are_sent_while_the_walks_visit_only_rejected_routes() {
    check_later_changes_pass_rejected_routes(64);
}

/// The same with holds of one prefix, which the walks and the changes take in
/// turn.
#[test]
fn later_changes_pass_rejected_routes_in_holds_of_one() {
    check_later_changes_pass_rejected_routes(1);
}

#[test]
fn control_a_walk_that_always_gets_the_last_prefix_holds_changes_back() {
    let _on = mutants::activate(Mutant::LastAlwaysWalks);
    let failed = std::panic::catch_unwind(|| check_later_changes_pass_rejected_routes(1));
    assert!(failed.is_err(), "the check passed with the mutant on");
}

/// The check above fails when a walk step may spend the whole hold and is
/// taken before a later-change turn that is owed.
#[test]
fn the_rejected_walk_check_fails_when_walk_steps_starve_sending() {
    let _mutant = mutants::activate(Mutant::WalkStepsStarveSending);
    let failed =
        std::panic::catch_unwind(later_changes_are_sent_while_the_walks_visit_only_rejected_routes)
            .is_err();
    assert!(failed, "the check passed with the mutant on");
}

/// Bounded holds (#281, `outbound_queue`'s "Bounded holds"): a pump reads the
/// clock every `TIME_CHECK` prefixes of its work, and building an UPDATE's
/// decisions (an Adj-RIB-Out lookup and a route copy per prefix) is most of
/// that work. With the hold's time already up, a pump whose window holds
/// 1,000 pending prefixes may build at most `TIME_CHECK` of them before it
/// stops: the rest wait for the next hold. Built untimed, the whole window
/// goes into the first UPDATE (some 800 /32s in 4,096 octets) before the
/// clock is read.
fn first_pump_with_time_up() -> usize {
    let cfg: config::Config = toml::from_str(&format!(
        "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n\
         [[peers]]\naddress = \"{PEER}\"\nremote_as = {LOCAL_AS}\n\
         import_default = \"accept\"\nexport_default = \"accept\"\n"
    ))
    .unwrap();
    let (tx, mut rx) = mpsc::channel(16);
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
    state.hold_limits = HoldLimits {
        prefixes: usize::MAX,
        time: Duration::from_secs(3600),
    };
    establish(&mut state);
    // The empty table's End-of-RIB.
    assert!(rx.try_recv().is_ok_and(|u| u.announced.is_empty()));
    assert!(rx.try_recv().is_err());
    // A pump that found 1,000 prefixes per UPDATE last time sizes its window
    // for the whole queue; its time is up from the start.
    state.hold_limits.time = Duration::ZERO;
    state
        .outbound
        .get_mut(&PEER)
        .unwrap()
        .v4
        .prefixes_per_update = 1_000;
    let hosts: Vec<_> = (0..1_000u32)
        .map(|i| route_for(Nlri::new(Ipv4Addr::from(0x6440_0000 + i), 32).unwrap(), 1))
        .collect();
    state.originate_routes(hosts);
    let mut sent = 0;
    while let Ok(update) = rx.try_recv() {
        sent += update.announced.len();
    }
    assert!(sent > 0, "a hold always sends something");
    sent
}

#[test]
fn a_hold_whose_time_is_up_stops_building_its_updates() {
    use super::outbound_queue::TIME_CHECK;
    let sent = first_pump_with_time_up();
    assert!(
        sent <= TIME_CHECK,
        "{sent} prefixes went in the hold, past {TIME_CHECK} after its time was up"
    );
}

/// Negative control: with the decisions built untimed, the same pump sends
/// the first UPDATE's worth of the window, and the check above fails.
#[test]
fn the_hold_time_check_fails_when_decisions_are_untimed() {
    use super::outbound_queue::TIME_CHECK;
    let _on = mutants::activate(Mutant::DecisionsUntimed);
    let sent = first_pump_with_time_up();
    assert!(
        sent > TIME_CHECK,
        "only {sent} sent with the decisions untimed"
    );
}

/// Regression (#700): the outbound model's shrunk case, as fixed steps (no
/// seed, nothing drawn). 10.3/16 is put ahead by a single change; after the
/// second policy flip its withdrawal waits (ADR-101), and the next
/// announcement offers it again. The lane then held two live items for it,
/// and the next window of later changes packed it twice into one UPDATE
/// (the test-build check in `GroupingV4::push`).
#[test]
fn issue_700_a_prefix_is_not_pushed_twice_in_one_batch() {
    use Step::{Announce, FlipExport, Room, SingleAnnounce, SingleWithdraw};
    let initial: Table = [(prefix(2), 3), (prefix(3), 1), (prefix(6), 2)].into();
    let steps = [
        SingleWithdraw(6),
        SingleAnnounce(2, 1),
        SingleAnnounce(5, 1),
        SingleAnnounce(1, 1),
        SingleAnnounce(0, 2),
        FlipExport,
        Announce(2, 1),
        Room(1),
        Announce(5, 1),
        SingleAnnounce(3, 1),
        FlipExport,
        Room(1),
        Announce(3, 2),
        SingleAnnounce(0, 1),
        Announce(0, 1),
    ];
    converges(&initial, 4096, &steps).unwrap();
}

/// #702, RFC 2918 §4: "the BGP speaker should re-advertise to that peer the
/// Adj-RIB-Out". The peer holds the route of prefix 2 and is owed its
/// withdrawal when it asks. The pass finds no such route. The route then
/// comes back before the withdrawal has gone: the peer must be sent it.
#[test]
fn issue_702_a_route_back_after_a_refresh_is_sent_again() {
    use Step::{Announce, FlipExport, Refresh, Room, SingleAnnounce, SingleWithdraw, Withdraw};
    let initial: Table = [(prefix(0), 2), (prefix(2), 997), (prefix(3), 1)].into();
    let steps = [
        Announce(0, 1),
        SingleAnnounce(3, 2),
        Withdraw(2),
        Announce(0, 3),
        Room(2),
        FlipExport,
        Refresh,
        Announce(0, 1),
        Room(1),
        Announce(2, 997),
        Announce(0, 1),
        Room(1),
        FlipExport,
    ];
    converges(&initial, 4096, &steps).unwrap();
    // Those steps depend on how many changes a pump takes at once, and stopped
    // reaching the defect when that changed (#286). These reach it now.
    let initial: Table = [(prefix(0), 1), (prefix(2), 2)].into();
    let steps = [
        Announce(5, 1),
        Announce(4, 2),
        Announce(2, 1),
        Announce(2, 3),
        Room(0),
        Announce(2, 3),
        Withdraw(0),
        Withdraw(5),
        Announce(2, 3),
        Room(3),
        SingleAnnounce(6, 1),
        FlipExport,
        FlipExport,
        SingleAnnounce(0, 1),
        FlipExport,
        SingleWithdraw(5),
        Room(3),
        Refresh,
        Announce(2, 1),
        FlipExport,
    ];
    converges(&initial, 4, &steps).unwrap();
}

/// The two sequences #702 was reported with, found with a generator over four
/// prefixes.
#[test]
fn issue_702_the_reported_sequences_re_send_the_table() {
    use Step::{
        Announce, FlipExport, Heartbeat, Reconnect, Refresh, Room, SingleAnnounce, Withdraw,
    };
    let first = [
        Room(2),
        Announce(2, 781),
        Announce(2, 237),
        Refresh,
        Room(2),
        Room(2),
        Room(0),
        Announce(0, 628),
        SingleAnnounce(2, 655),
        SingleAnnounce(2, 335),
        FlipExport,
        FlipExport,
        Room(1),
        SingleAnnounce(2, 146),
        SingleAnnounce(0, 382),
        Room(3),
        Reconnect,
        Announce(1, 17),
        FlipExport,
        Room(1),
        FlipExport,
        Refresh,
        FlipExport,
        Announce(1, 178),
        Withdraw(2),
        Announce(3, 977),
        Room(3),
        FlipExport,
    ];
    let second = [
        Room(2),
        FlipExport,
        Announce(1, 300),
        Refresh,
        SingleAnnounce(3, 300),
        Withdraw(3),
        Announce(0, 769),
        Announce(1, 513),
        Room(0),
        SingleAnnounce(0, 998),
        Room(1),
        Announce(2, 977),
        Announce(1, 910),
        Announce(2, 183),
        Refresh,
        Room(2),
        Withdraw(1),
        FlipExport,
        FlipExport,
        Room(0),
        Room(2),
        Refresh,
        Withdraw(2),
        Refresh,
        Announce(1, 820),
        Announce(1, 638),
        Announce(2, 766),
        FlipExport,
        Room(3),
        Room(3),
        Withdraw(2),
        Heartbeat,
        Heartbeat,
        FlipExport,
        Announce(2, 654),
        Room(3),
        Refresh,
        Withdraw(0),
        FlipExport,
        Withdraw(2),
    ];
    converges(&Table::new(), 4, &first).unwrap();
    converges(&Table::new(), 2, &second).unwrap();
}

/// Negative control for [`issue_702_a_route_back_after_a_refresh_is_sent_again`].
#[test]
fn the_issue_702_check_fails_when_changes_settle_during_a_refresh() {
    let _on = mutants::activate(Mutant::RefreshLetsChangesSettle);
    let failed =
        std::panic::catch_unwind(issue_702_a_route_back_after_a_refresh_is_sent_again).is_err();
    assert!(failed, "the #702 steps passed with changes settling");
}

/// Negative control for [`issue_700_a_prefix_is_not_pushed_twice_in_one_batch`]:
/// with the lane keeping a second item for a prefix that goes ahead again, as
/// before the fix, the same steps fail.
#[test]
fn the_issue_700_check_fails_with_two_lane_items() {
    let _on = mutants::activate(Mutant::LaneItemTwice);
    let failed =
        std::panic::catch_unwind(issue_700_a_prefix_is_not_pushed_twice_in_one_batch).is_err();
    assert!(failed, "the #700 steps passed with two lane items");
}
