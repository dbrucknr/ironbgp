//! Urgent changes (#789, ADR-122): `OriginateUrgentRoutes` and
//! `WithdrawUrgentRoutes`, and what each session is sent while it is owed them
//! and everything else.
//!
//! Each test drives one session through the daemon's state, with no event
//! loop. The session's queue has room for one UPDATE, a peer so slow that the
//! pump runs for one at a time, unless the test says otherwise: then what
//! each kind has had must be kept from one wake-up to the next. Every route
//! has a MULTI_EXIT_DISC of its own, so that each takes an UPDATE of its own
//! (RFC 4271 §4.3: one set of attributes an UPDATE) and UPDATEs can be counted
//! by the prefix they carry. What is expected is the rule as the ADR states
//! it, 3 urgent UPDATEs and then 1 of the rest while both are pending, and the
//! table the calls ask for.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use ironbgp_rib::RouteBuilder;
use ironbgp_session::message::{Capability, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AfiSafi, AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::sync::mpsc;

use super::mutants::{self, Mutant};
use super::{Class, DaemonState};
use crate::config;

const LOCAL_AS: u32 = 65001;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
pub(super) const PEER: IpAddr = IpAddr::V4(PEER_ID);

/// A prefix of either family, as written.
pub(super) type Name = String;

/// One UPDATE as the peer reads it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Update {
    pub(super) announced: Vec<(Name, u32)>,
    pub(super) withdrawn: Vec<Name>,
}

fn name(prefix: &Prefix) -> Name {
    match prefix {
        Prefix::V4(nlri) => nlri.to_string(),
        Prefix::V6(nlri) => nlri.to_string(),
    }
}

impl Update {
    pub(super) fn read(message: &UpdateMessage) -> Self {
        let med = message.attributes.iter().find_map(|a| match a {
            PathAttribute::Med(m) => Some(*m),
            _ => None,
        });
        let mut update = Self::default();
        let mut announce = |name: Name| {
            update
                .announced
                .push((name, med.expect("every route here has one")));
        };
        message
            .announced
            .iter()
            .for_each(|n| announce(n.to_string()));
        for attribute in &message.attributes {
            if let PathAttribute::MpReachNlri(reach) = attribute {
                reach.prefixes.iter().for_each(|p| announce(name(p)));
            }
        }
        update
            .withdrawn
            .extend(message.withdrawn.iter().map(ToString::to_string));
        for attribute in &message.attributes {
            if let PathAttribute::MpUnreachNlri(unreach) = attribute {
                update.withdrawn.extend(unreach.prefixes.iter().map(name));
            }
        }
        update
    }

    /// Whether it is an End-of-RIB (RFC 4724 §2).
    pub(super) fn is_end_of_rib(&self) -> bool {
        self.announced.is_empty() && self.withdrawn.is_empty()
    }

    /// The prefix it carries, which must be one.
    pub(super) fn prefix(&self) -> &str {
        let names: Vec<_> = self
            .announced
            .iter()
            .map(|(n, _)| n)
            .chain(&self.withdrawn)
            .collect();
        assert_eq!(names.len(), 1, "one prefix an UPDATE here: {self:?}");
        names[0]
    }
}

/// The daemon, and its one peer, which reads when it is told to.
pub(super) struct Net {
    pub(super) state: DaemonState,
    rx: mpsc::Receiver<UpdateMessage>,
    /// What the peer holds after the UPDATEs read.
    pub(super) table: BTreeMap<Name, u32>,
    pub(super) end_of_ribs: usize,
}

impl Net {
    /// A session with room for `queue` UPDATEs, whose initial update is
    /// `table`, in the order of the table. Nothing has been read.
    pub(super) fn new(queue: usize, table: &[(&str, u32)]) -> Self {
        Self::with_holds(queue, table, usize::MAX)
    }

    /// [`new`](Self::new), each hold of the state lock handling at most
    /// `prefixes`.
    fn with_holds(queue: usize, table: &[(&str, u32)], prefixes: usize) -> Self {
        Self::configured(queue, table, prefixes, "")
    }

    /// [`with_holds`](Self::with_holds), the peer with `setting` as well.
    pub(super) fn configured(
        queue: usize,
        table: &[(&str, u32)],
        prefixes: usize,
        setting: &str,
    ) -> Self {
        let cfg: config::Config = toml::from_str(&format!(
            "[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n\
             [[peers]]\naddress = \"{PEER}\"\nremote_as = {LOCAL_AS}\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n{setting}\n"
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
        Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::ff".parse().unwrap());
        state.hold_limits.prefixes = state.hold_limits.prefixes.min(prefixes);
        let mut net = Self {
            state,
            rx,
            table: BTreeMap::new(),
            end_of_ribs: 0,
        };
        net.originate(Class::Ordinary, table);
        net.state.on_established(
            PEER,
            PEER_ID,
            PeerType::Internal,
            LOCAL_AS,
            90,
            &[
                Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
                Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            ],
            None,
        );
        net
    }

    /// [`new`](Self::new), with the initial update read.
    pub(super) fn idle(queue: usize, table: &[(&str, u32)]) -> Self {
        let mut net = Self::new(queue, table);
        net.read_all();
        assert_eq!(net.end_of_ribs, 2, "one for each family");
        net
    }

    /// How many IPv4 prefixes are pending for the peer, and for how many
    /// batches of changes a time is kept.
    pub(super) fn pending_v4(&self) -> (usize, usize) {
        let queue = &self.state.outbound[&PEER].v4;
        (queue.pending(), queue.changes.checkpoints())
    }

    /// The daemon, and the peer's end of the session's queue.
    pub(super) fn into_parts(self) -> (DaemonState, mpsc::Receiver<UpdateMessage>) {
        (self.state, self.rx)
    }

    /// The session ends, and the next is Established, with room for `queue`
    /// UPDATEs. The peer holds nothing then (RFC 4271 §3.1).
    pub(super) fn reconnect(&mut self, queue: usize) {
        self.state.on_terminated(
            PEER,
            ironbgp_session::transport::TerminationReason::Unclean,
            false,
        );
        let (tx, rx) = mpsc::channel(queue);
        self.state.update_senders.insert(PEER, tx);
        self.rx = rx;
        self.table.clear();
        self.end_of_ribs = 0;
        self.state.on_established(
            PEER,
            PEER_ID,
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

    /// One batch, as the management API applies it: a hold for each family.
    pub(super) fn originate(&mut self, class: Class, routes: &[(&str, u32)]) {
        let (v6, v4): (Vec<_>, Vec<_>) = routes.iter().partition(|(p, _)| p.contains(':'));
        if !v4.is_empty() {
            let v4 = v4.into_iter().map(|&(p, med)| {
                RouteBuilder::new(
                    p.parse::<Nlri<Ipv4Addr>>().unwrap(),
                    Origin::Igp,
                    AsPath::from_sequence(vec![]),
                )
                .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
                .med(med.into())
                .peer_type(PeerType::Local)
                .build()
            });
            self.state.originate_routes_as(class, v4.collect());
        }
        if !v6.is_empty() {
            let v6 = v6.into_iter().map(|&(p, med)| {
                RouteBuilder::new(
                    p.parse::<Nlri<Ipv6Addr>>().unwrap(),
                    Origin::Igp,
                    AsPath::from_sequence(vec![]),
                )
                .med(med.into())
                .peer_type(PeerType::Local)
                .build()
            });
            self.state.originate_routes_v6_as(class, v6.collect());
        }
    }

    /// An originated IPv4 route, for the single-change calls.
    pub(super) fn route_v4(prefix: &str, med: u32) -> ironbgp_rib::Route<Ipv4Addr> {
        RouteBuilder::new(
            prefix.parse::<Nlri<Ipv4Addr>>().unwrap(),
            Origin::Igp,
            AsPath::from_sequence(vec![]),
        )
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .med(med.into())
        .peer_type(PeerType::Local)
        .build()
    }

    pub(super) fn withdraw(&mut self, class: Class, prefix: &str) {
        self.state
            .withdraw_originated_routes_as(class, &[prefix.parse().unwrap()]);
    }

    /// Takes one UPDATE from the queue, if there is one, without waking the
    /// pump.
    pub(super) fn take(&mut self) -> Option<Update> {
        let update = Update::read(&self.rx.try_recv().ok()?);
        if update.is_end_of_rib() {
            self.end_of_ribs += 1;
        }
        for name in &update.withdrawn {
            self.table.remove(name);
        }
        for (name, med) in &update.announced {
            self.table.insert(name.clone(), *med);
        }
        Some(update)
    }

    /// Gives the pump the turns it asked for, as the event loop would.
    fn wake(&mut self) -> bool {
        let requests = self.state.room.take();
        for request in &requests {
            self.state.on_room(request.wake());
        }
        !requests.is_empty()
    }

    /// Reads UPDATEs, End-of-RIBs left out, waking the pump after each, until
    /// `n` are read or nothing is owed.
    fn read(&mut self, n: usize) -> Vec<Update> {
        let mut read = Vec::new();
        for _ in 0..100_000 {
            if read.len() == n {
                return read;
            }
            let update = self.take();
            let woken = self.wake();
            match update {
                Some(update) if !update.is_end_of_rib() => read.push(update),
                None if !woken => {
                    assert!(!self.state.has_outbound_work(), "work left with no turn");
                    return read;
                }
                _ => {}
            }
        }
        panic!("the session never finished");
    }

    fn read_all(&mut self) -> Vec<Update> {
        self.read(usize::MAX)
    }
}

pub(super) fn urgent(i: u32) -> Name {
    format!("198.18.{}.{}/32", i / 256, i % 256)
}

pub(super) fn bulk(i: u32) -> Name {
    format!("100.64.{}.{}/32", i / 256, i % 256)
}

fn is_urgent(update: &Update) -> bool {
    update.prefix().starts_with("198.18.")
}

pub(super) fn routes(names: &[Name], first_med: u32) -> Vec<(&str, u32)> {
    names.iter().map(String::as_str).zip(first_med..).collect()
}

/// `n` prefixes named by `name`.
pub(super) fn names(n: u32, name: impl Fn(u32) -> Name) -> Vec<Name> {
    (0..n).map(name).collect()
}

/// Whether each UPDATE is urgent, as `U` and `.`.
fn kinds(updates: &[Update]) -> String {
    updates
        .iter()
        .map(|u| if is_urgent(u) { 'U' } else { '.' })
        .collect()
}

/// What the rule makes of `n` urgent UPDATEs, with more of the rest pending
/// than it takes: 3 urgent, 1 of the rest, and so on until the last urgent.
fn shared(n: usize) -> String {
    let mut expected = String::new();
    for i in 0..n {
        if i > 0 && i % 3 == 0 {
            expected.push('.');
        }
        expected.push('U');
    }
    expected
}

/// `count` urgent routes while 400 ordinary changes are owed: what the peer
/// is sent from then on, up to the last urgent one. The UPDATE already in the
/// session's queue is left out.
fn behind_a_backlog(count: u32) -> String {
    let mut net = Net::idle(1, &[]);
    let (bulk, blocks) = (names(400, bulk), names(count, urgent));
    net.originate(Class::Ordinary, &routes(&bulk, 1_000));
    net.originate(Class::Urgent, &routes(&blocks, 1));
    assert!(!is_urgent(&net.read(1)[0]), "queued before");
    let sent = kinds(&net.read_all());
    // Nothing is lost, of either kind.
    let expected: BTreeMap<_, _> = routes(&bulk, 1_000)
        .into_iter()
        .chain(routes(&blocks, 1))
        .map(|(p, m)| (p.to_owned(), m))
        .collect();
    assert_eq!(net.table, expected);
    sent.trim_end_matches('.').to_owned()
}

/// Whether `check` fails under `mutant`.
pub(super) fn fails_under(mutant: Mutant, check: fn()) -> bool {
    let _on = mutants::activate(mutant);
    std::panic::catch_unwind(check).is_err()
}

fn check_backlog() {
    for count in [1, 3, 4, 64, 65] {
        assert_eq!(
            behind_a_backlog(count),
            shared(count as usize),
            "{count} urgent"
        );
    }
}

/// Behind a batch's backlog, urgent changes get 3 of every 4 UPDATEs, and the
/// batch the other one: at once, and until the last of them.
#[test]
fn urgent_changes_get_three_of_four_updates_of_a_backlog() {
    check_backlog();
}

#[test]
fn control_the_share_of_a_backlog() {
    for mutant in [
        Mutant::UrgentIsOrdinary,
        Mutant::UrgentRunForgotten,
        Mutant::UrgentStarvesTheRest,
    ] {
        assert!(fails_under(mutant, check_backlog), "{mutant:?}");
    }
}

/// The same while a table is being sent and later changes wait too: the table
/// and the changes share the fourth UPDATE as they share the session
/// otherwise. The urgent prefixes are in the table, so the walk comes to those
/// still pending and takes them over, to go before End-of-RIB; they stay
/// urgent.
fn check_table() {
    let table = names(600, |i| format!("198.18.{}.{}/32", i / 256, i % 256));
    // Small holds, so that the walk is not far ahead of what is sent, and
    // comes to urgent prefixes that are still pending.
    let mut net = Net::with_holds(1, &routes(&table, 10_000), 16);
    net.read(5);
    let changes = names(40, bulk);
    net.originate(Class::Ordinary, &routes(&changes, 1_000));
    // From one the walk is about to reach, on.
    let blocks = names(65, |i| urgent(i + 10));
    net.originate(Class::Urgent, &routes(&blocks, 1));
    net.read(1);
    let mut left = blocks.len();
    let mut sent = String::new();
    let mut later = 0;
    while left > 0 {
        let updates = net.read(1);
        let (_, med) = &updates[0].announced[0];
        if *med < 1_000 {
            left -= 1;
            sent.push('U');
        } else {
            later += usize::from(*med < 10_000);
            sent.push('.');
        }
    }
    assert_eq!(sent, shared(blocks.len()));
    assert!(later > 0, "the later changes have their part of the rest");
    assert_eq!(
        net.end_of_ribs, 1,
        "IPv6's, which has no routes; not IPv4's yet"
    );
    net.read_all();
    assert_eq!(net.end_of_ribs, 2);
    let mut expected: BTreeMap<Name, u32> = routes(&table, 10_000)
        .into_iter()
        .chain(routes(&changes, 1_000))
        .map(|(p, m)| (p.to_owned(), m))
        .collect();
    expected.extend(
        routes(&blocks, 1)
            .into_iter()
            .map(|(p, m)| (p.to_owned(), m)),
    );
    assert_eq!(net.table, expected);
}

#[test]
fn urgent_changes_get_three_of_four_updates_of_a_table_load() {
    check_table();
}

#[test]
fn control_the_share_of_a_table_load() {
    for mutant in [Mutant::UrgentIsOrdinary, Mutant::UrgentLostToTheWalk] {
        assert!(fails_under(mutant, check_table), "{mutant:?}");
    }
}

/// An urgent change made while the session has room goes into that room, not
/// what was waiting before it.
fn check_room() {
    let mut net = Net::idle(1, &[]);
    let bulk = names(20, bulk);
    net.originate(Class::Ordinary, &routes(&bulk, 1_000));
    // Read, and the pump not woken yet.
    assert!(!is_urgent(&net.take().unwrap()));
    net.originate(Class::Urgent, &[(&urgent(0), 1)]);
    assert!(is_urgent(&net.take().unwrap()), "the first UPDATE after it");
}

#[test]
fn an_urgent_change_takes_the_room_there_is() {
    check_room();
}

#[test]
fn control_the_class_is_given_after_the_pump() {
    assert!(fails_under(Mutant::UrgentAfterThePump, check_room));
}

/// An ordinary change to a prefix owed as urgent replaces what is sent, and
/// not when: the last change applied decides the contents.
fn check_overwritten() {
    let mut net = Net::idle(1, &[]);
    let bulk = names(40, bulk);
    net.originate(Class::Ordinary, &routes(&bulk, 1_000));
    net.originate(Class::Urgent, &[(&urgent(0), 1), (&urgent(1), 2)]);
    net.originate(Class::Ordinary, &[(&urgent(1), 77)]);
    net.read(1);
    let sent = net.read(2);
    assert_eq!(kinds(&sent), "UU");
    assert_eq!(sent[1].announced, [(urgent(1), 77)]);
    // Sent, it is urgent no longer: the next ordinary change to it waits.
    net.originate(Class::Ordinary, &[(&urgent(1), 78)]);
    let rest = kinds(&net.read_all());
    assert_eq!(rest.find('U'), Some(rest.len() - 1), "{rest}");
    assert_eq!(net.table[&urgent(1)], 78);
}

#[test]
fn an_ordinary_change_replaces_the_route_and_not_the_class() {
    check_overwritten();
}

#[test]
fn control_an_ordinary_change_demotes() {
    assert!(fails_under(
        Mutant::UrgentDemotedByOrdinary,
        check_overwritten
    ));
}

/// RFC 4271 §9.2.1.1: a change held back for `MinRouteAdvertisementInterval`
/// is urgent when it is released, even if an ordinary change replaced it
/// meanwhile. One that came to nothing leaves nothing behind: a later
/// ordinary change is ordinary.
fn check_mrai() {
    let mut net = Net::idle(1, &[]);
    net.state.set_advertisement_interval(PEER, 30);
    let (held, undone) = (urgent(0), urgent(1));
    net.originate(Class::Ordinary, &[(&held, 1), (&undone, 1)]);
    net.read_all();
    net.originate(Class::Urgent, &[(&held, 2), (&undone, 2)]);
    net.originate(Class::Ordinary, &[(&held, 3), (&undone, 1)]);
    assert_eq!(net.read_all(), [], "held back");
    let bulk = names(40, bulk);
    net.originate(Class::Ordinary, &routes(&bulk, 1_000));
    let past = super::MraiInstant::now()
        .checked_sub(std::time::Duration::from_secs(31))
        .unwrap();
    net.state.mrai.backdate_peer(PEER, past);
    net.state.flush_mrai_pending();
    net.state.flush_pending();
    net.read(1);
    assert_eq!(net.read(1)[0].announced, [(held, 3)]);
    net.originate(Class::Ordinary, &[(&undone, 4)]);
    let rest = kinds(&net.read_all());
    assert_eq!(rest.find('U'), Some(rest.len() - 1), "{rest}");
}

#[test]
fn a_change_held_by_mrai_is_urgent_when_released() {
    check_mrai();
}

#[test]
fn control_the_class_is_forgotten_at_the_release() {
    assert!(fails_under(Mutant::UrgentForgottenAtMrai, check_mrai));
}

/// Both families have their turns of the urgent share, whatever the rest is
/// made of (here only IPv4).
fn check_families() {
    let mut net = Net::idle(1, &[]);
    let bulk = names(40, bulk);
    net.originate(Class::Ordinary, &routes(&bulk, 1_000));
    let v4 = names(12, urgent);
    let v6 = names(12, |i| format!("2001:db8:{i:x}::/48"));
    net.originate(Class::Urgent, &routes(&v4, 1));
    net.originate(Class::Urgent, &routes(&v6, 101));
    net.read(1);
    let sent: Vec<_> = net
        .read(32)
        .iter()
        .map(|u| u.announced[0].1)
        .filter(|med| *med < 1_000)
        .collect();
    let v6_among_first = sent[..12].iter().filter(|med| **med > 100).count();
    assert_eq!(sent.len(), 24, "{sent:?}");
    assert_eq!(v6_among_first, 6, "{sent:?}");
}

#[test]
fn the_families_take_turns_of_the_urgent_share() {
    check_families();
}

#[test]
fn control_the_families_turns_are_shared_with_the_rest() {
    assert!(fails_under(Mutant::UrgentSharesRotation, check_families));
}

/// ADR-101: an urgent withdrawal goes after the routes that took over from
/// it, and takes them along in the urgent share, though they were originated
/// in an ordinary batch and are at its end.
///
/// By the rule: the two halves and the withdrawal take 3 UPDATEs of the kind
/// that alternates with other urgent ones, so 6 urgent UPDATEs, and at most 2
/// of the rest among them.
fn check_split() {
    let block = "203.0.113.0/24";
    let halves = ["203.0.113.0/25", "203.0.113.128/25"];
    let mut net = Net::idle(1, &[(block, 9)]);
    let bulk = names(200, bulk);
    net.originate(Class::Ordinary, &routes(&bulk, 1_000));
    net.originate(Class::Ordinary, &[(halves[0], 10), (halves[1], 11)]);
    let blocks = names(64, urgent);
    net.originate(Class::Urgent, &routes(&blocks, 100));
    net.withdraw(Class::Urgent, block);
    net.read(1);
    let mut read = 0;
    while net.table.contains_key(block) {
        net.read(1);
        read += 1;
        assert!(
            net.table.contains_key(block) || halves.iter().all(|h| net.table.contains_key(*h)),
            "uncovered after {read}"
        );
    }
    assert!(read <= 9, "withdrawn after {read} UPDATEs");
    net.read_all();
    assert_eq!(net.table.len(), 200 + 64 + 2);
}

#[test]
fn an_urgent_withdrawal_takes_its_replacements_along() {
    check_split();
}

#[test]
fn control_an_urgent_withdrawal_waits_with_the_rest() {
    assert!(fails_under(Mutant::UrgentWaitsWithTheRest, check_split));
}

/// An urgent withdrawal of a route the peer was never sent owes it nothing,
/// and with nothing but such changes no turn is spent on them.
#[test]
fn an_urgent_change_undone_before_it_went_sends_nothing() {
    let mut net = Net::idle(1, &[]);
    let bulk = names(10, bulk);
    net.originate(Class::Ordinary, &routes(&bulk, 1_000));
    net.originate(Class::Urgent, &[(&urgent(0), 1)]);
    net.withdraw(Class::Urgent, &urgent(0));
    assert_eq!(kinds(&net.read_all()), "..........");
}

/// The class ends with the session: what the next one is sent is its initial
/// update, whole.
#[test]
fn a_new_session_is_sent_everything() {
    let mut net = Net::idle(1, &[]);
    let (bulk, blocks) = (names(30, bulk), names(5, urgent));
    net.originate(Class::Ordinary, &routes(&bulk, 1_000));
    net.originate(Class::Urgent, &routes(&blocks, 1));
    net.state.on_terminated(
        PEER,
        ironbgp_session::transport::TerminationReason::Unclean,
        false,
    );
    let (tx, rx) = mpsc::channel(1);
    net.state.update_senders.insert(PEER, tx);
    net.rx = rx;
    net.table.clear();
    net.state.on_established(
        PEER,
        PEER_ID,
        PeerType::Internal,
        LOCAL_AS,
        90,
        &[Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)],
        None,
    );
    net.read_all();
    assert_eq!(net.table.len(), 35);
}

/// RFC 4724 §4: End-of-RIB is sent "once it completes the initial routing
/// update". If an urgent change is to the last prefix of that update, other
/// urgent changes made with it go after End-of-RIB, however much room there is.
fn check_end_of_rib() {
    let mut net = Net::new(1, &[(&urgent(0), 1_000), (&urgent(1), 1_001)]);
    // One UPDATE is in the queue, and the other prefix is left.
    let (tx, rx) = mpsc::channel(16);
    let first = net.take().unwrap();
    let left = u32::from(first.prefix() == urgent(0));
    net.state.update_senders.insert(PEER, tx);
    net.rx = rx;
    net.originate(
        Class::Urgent,
        &[(&urgent(left), 1), (&urgent(7), 2), (&urgent(8), 3)],
    );
    assert_eq!(net.take().unwrap().prefix(), urgent(left));
    assert!(net.take().unwrap().is_end_of_rib(), "at once");
    assert_eq!(kinds(&net.read_all()), "UU");
}

#[test]
fn end_of_rib_goes_before_the_rest_of_an_urgent_batch() {
    check_end_of_rib();
}

#[test]
fn control_an_urgent_batch_overtakes_end_of_rib() {
    assert!(fails_under(
        Mutant::UrgentOvertakesEndOfRib,
        check_end_of_rib
    ));
}

/// The session ends while urgent and ordinary changes are pending, in the
/// urgent share or in the turn of the rest, which comes after 3 urgent UPDATEs
/// (`sent` were read, and the next is in the session's queue): the queue is
/// over at once (RFC 4271 §3.1: the session's routes go with it), and a later
/// urgent change is not marked for it. The next session is sent everything.
fn a_session_ends_after(sent: usize) {
    let mut net = Net::idle(1, &[]);
    let (blocks, list) = (names(10, urgent), names(10, bulk));
    net.originate(Class::Ordinary, &routes(&list, 1_000));
    net.originate(Class::Urgent, &routes(&blocks, 1));
    // The ordinary one in the queue already, then `sent` urgent ones.
    let read = net.read(1 + sent);
    assert_eq!(kinds(&read), format!(".{}", "U".repeat(sent)));

    let run = net.state.outbound[&PEER].urgent_run;
    assert_eq!(run, sent + 1, "precondition: whose turn it is");
    // The session takes the UPDATE left in its queue, and is gone.
    let (_, gone) = mpsc::channel(1);
    while net.rx.try_recv().is_ok() {}
    net.rx = gone;
    net.wake();
    assert!(net.state.outbound[&PEER].closed, "nobody reads this queue");
    net.originate(Class::Urgent, &[(&urgent(20), 500)]);
    assert!(!net.state.has_outbound_work());

    let (tx, rx) = mpsc::channel(1);
    net.state.on_terminated(
        PEER,
        ironbgp_session::transport::TerminationReason::Unclean,
        false,
    );
    net.state.update_senders.insert(PEER, tx);
    net.rx = rx;
    net.table.clear();
    net.state
        .on_established(PEER, PEER_ID, PeerType::Internal, LOCAL_AS, 90, &[], None);
    net.read_all();
    let mut expected: BTreeMap<Name, u32> = blocks.into_iter().zip(1..).collect();
    expected.extend(list.into_iter().zip(1_000..));
    expected.insert(urgent(20), 500);
    assert_eq!(net.table, expected);
}

#[test]
fn a_session_that_ends_in_the_urgent_share_leaves_nothing_owed() {
    a_session_ends_after(1);
}

#[test]
fn a_session_that_ends_in_the_turn_of_the_rest_leaves_nothing_owed() {
    a_session_ends_after(2);
}

/// Choosing which urgent prefixes go next is work under the state lock like
/// any other, and ends with the hold's time (ADR-068). Holds with no time at
/// all still send every change.
#[test]
fn urgent_changes_go_in_holds_that_have_run_out_of_time() {
    let mut net = Net::idle(16, &[]);
    net.state.hold_limits.time = std::time::Duration::ZERO;
    let blocks = names(200, urgent);
    // One set of attributes, so that a window has many prefixes.
    let same: Vec<_> = blocks.iter().map(|b| (b.as_str(), 7)).collect();
    net.originate(Class::Urgent, &same);
    let read = net.read_all();
    assert!(
        read.len() > 1,
        "precondition: no hold had the time for them all"
    );
    assert_eq!(net.table, blocks.into_iter().map(|b| (b, 7)).collect());
}

// ── After a reconnect ───────────────────────────────────────────────────────

/// `table` ordinary routes and then `count` urgent ones, all of which the peer
/// has; the urgent ones sort last in the table.
fn before_a_reconnect(table: u32, count: u32) -> Net {
    let (list, blocks) = (names(table, bulk), names(count, urgent));
    let mut net = Net::idle(1, &routes(&list, 10_000));
    net.originate(Class::Urgent, &routes(&blocks, 1));
    net.read_all();
    net
}

/// A new session is sent what was last originated as urgent first, in the
/// urgent share, and then the rest: every route once, then End-of-RIB.
///
/// Three urgent UPDATEs to one of the rest, except that the end of a pass over
/// a family's table takes a turn of the rest: two passes, so two turns.
fn check_reconnect() {
    let mut net = before_a_reconnect(300, 20);
    let before = net.table.clone();
    net.reconnect(1);
    let sent = net.read_all();
    let order = kinds(&sent);
    let last = order.rfind('U').expect("the urgent routes");
    assert!(order.starts_with("UUU"), "{order}");
    assert!(last < shared(20).len(), "{order}");
    let rest = order[..last].matches('.').count();
    assert!(rest + 2 >= shared(20).matches('.').count(), "{order}");
    let blocks: Vec<Name> = sent
        .iter()
        .filter(|u| is_urgent(u))
        .map(|u| u.prefix().to_owned())
        .collect();
    assert_eq!(blocks, names(20, urgent), "in the order they were made");
    assert_eq!(net.table, before, "every route");
    assert_eq!(sent.len(), 320, "and each of them once");
    assert_eq!(net.end_of_ribs, 2);
}

/// Routes with the same attributes fill one UPDATE: the first of the session.
#[test]
fn the_last_urgent_routes_share_updates() {
    let blocks = names(500, urgent);
    let same: Vec<(&str, u32)> = blocks.iter().map(|n| (n.as_str(), 7)).collect();
    let mut net = Net::idle(1, &routes(&names(300, bulk), 10_000));
    net.originate(Class::Urgent, &same);
    net.read_all();
    net.reconnect(1);
    assert_eq!(net.read(1)[0].announced.len(), 500);
}

#[test]
fn a_new_session_is_sent_the_last_urgent_routes_first() {
    check_reconnect();
}

#[test]
fn control_the_last_urgent_routes_are_not_evaluated_or_move_the_walk() {
    for mutant in [Mutant::RecentNotEvaluated, Mutant::RecentMovesTheWalk] {
        assert!(fails_under(mutant, check_reconnect), "{mutant:?}");
    }
}

/// A prefix withdrawn, urgently or not, is not remembered: originated again as
/// an ordinary route, it goes in its place in the table. An ordinary change to
/// one that is still originated leaves it remembered.
fn check_what_is_remembered() {
    let mut net = before_a_reconnect(100, 4);
    net.withdraw(Class::Ordinary, &urgent(0));
    net.withdraw(Class::Urgent, &urgent(1));
    net.originate(
        Class::Ordinary,
        &[(&urgent(0), 50), (&urgent(1), 51), (&urgent(2), 52)],
    );
    net.read_all();
    assert_eq!(net.state.recent_urgent.len(), 2);
    net.reconnect(1);
    let first: Vec<Name> = net.read(2).iter().map(|u| u.prefix().to_owned()).collect();
    assert_eq!(first, [urgent(2), urgent(3)]);
    let rest: Vec<Name> = net
        .read_all()
        .iter()
        .map(|u| u.prefix().to_owned())
        .collect();
    assert_eq!(rest[100..], [urgent(0), urgent(1)], "last in the table");
}

#[test]
fn a_withdrawn_prefix_is_not_remembered_as_urgent() {
    check_what_is_remembered();
}

#[test]
fn control_a_withdrawal_leaves_its_prefix_remembered() {
    assert!(fails_under(
        Mutant::RecentKeepsWithdrawn,
        check_what_is_remembered
    ));
}

/// Past the most that are remembered, the oldest go in their place in the
/// table. One made urgent again is the latest again.
#[test]
fn the_oldest_urgent_routes_are_forgotten_first() {
    let mut net = Net::idle(1, &routes(&names(50, bulk), 10_000));
    net.state.recent_urgent.remember_at_most(3);
    net.originate(Class::Urgent, &routes(&names(4, urgent), 1));
    net.originate(Class::Urgent, &[(&urgent(1), 9)]);
    net.originate(Class::Urgent, &[(&urgent(9), 10)]);
    net.read_all();
    assert_eq!(net.state.recent_urgent.len(), 3);
    let before = net.table.clone();
    net.reconnect(1);
    let first: Vec<Name> = net.read(3).iter().map(|u| u.prefix().to_owned()).collect();
    assert_eq!(first, [urgent(3), urgent(1), urgent(9)]);
    net.read_all();
    assert_eq!(net.table, before);
}

/// A change made urgent while the list is being sent goes before what is left
/// of the list: it waits only for the UPDATE in the session's queue and a turn of
/// the rest. So does a change to a prefix of the list itself.
fn check_new_before_the_list() {
    for changed in [urgent(999), urgent(150)] {
        let mut net = before_a_reconnect(300, 200);
        net.reconnect(1);
        net.read(8);
        net.originate(Class::Urgent, &[(&changed, 5)]);
        let next = net.read(3);
        assert!(
            next.iter().any(|u| u.announced == [(changed.clone(), 5)]),
            "{next:?}"
        );
        net.read_all();
        assert_eq!(
            net.table.len(),
            if changed == urgent(999) { 501 } else { 500 }
        );
    }
}

#[test]
fn a_new_urgent_change_goes_before_the_list() {
    check_new_before_the_list();
}

#[test]
fn control_the_list_goes_before_a_new_urgent_change() {
    assert!(fails_under(
        Mutant::RecentBeforeNew,
        check_new_before_the_list
    ));
}

/// A session that ends part way through the list leaves nothing to the next,
/// which is sent all of it; and so for IPv6.
#[test]
fn each_session_is_sent_the_whole_list() {
    let blocks = names(12, |i| format!("2001:db8:ffff::{:x}/128", i + 1));
    let mut list = names(60, bulk);
    list.extend(names(60, |i| format!("2001:db8::{i:x}/128")));
    let mut net = Net::idle(1, &routes(&list, 10_000));
    net.originate(Class::Urgent, &routes(&blocks, 1));
    net.originate(Class::Urgent, &routes(&names(12, urgent), 100));
    net.read_all();
    let before = net.table.clone();
    for _ in 0..3 {
        net.reconnect(1);
        // 24 in the urgent share, and the turns of the rest between them.
        let first = net.read(shared(24).len());
        let urgent_ones = first
            .iter()
            .filter(|u| is_urgent(u) || blocks.iter().any(|b| b == u.prefix()))
            .count();
        assert_eq!(urgent_ones, 24);
        // The next session begins here, but for the last.
    }
    net.read_all();
    assert_eq!(net.table, before);
    assert_eq!(net.end_of_ribs, 2);
}

/// RFC 2918 §4: a ROUTE-REFRESH while the list is being sent still has every
/// route sent again, those of the list too.
#[test]
fn a_refresh_during_the_list_sends_every_route_again() {
    let mut net = before_a_reconnect(40, 20);
    let before = net.table.clone();
    net.reconnect(1);
    net.read(10);
    net.state.on_route_refresh(PEER, AfiSafi::IPV4_UNICAST);
    let after = net.read_all();
    let sent: std::collections::BTreeSet<Name> =
        after.iter().map(|u| u.prefix().to_owned()).collect();
    assert_eq!(sent.len(), before.len(), "every route after the request");
    assert_eq!(net.table, before);
}

/// The later changes' turn during a table (ADR-022, ADR-101): the /24 that the
/// peer holds is withdrawn, and waits for the routes inside it, which are the
/// table still being sent; `changes` follow it. Each hold handles at most `hold`
/// prefixes. Returns where each change comes in what the peer is sent then, which
/// may begin with one UPDATE that was in the session's queue.
fn changes_behind_a_waiting_withdrawal(hold: usize, changes: &[Name]) -> Vec<usize> {
    use super::outbound_queue::{HoldLimits, WALK_RUN};
    let mut list = vec!["10.0.0.0/24".to_owned()];
    list.extend(names(200, |i| format!("10.0.0.{i}/32")));
    let mut net = Net::new(1, &routes(&list, 10_000));
    assert_eq!(net.read(1)[0].prefix(), "10.0.0.0/24");
    net.state.hold_limits = HoldLimits {
        prefixes: hold,
        time: std::time::Duration::from_secs(3600),
    };
    net.withdraw(Class::Ordinary, "10.0.0.0/24");
    net.originate(Class::Ordinary, &routes(changes, 1));
    assert!(net.state.outbound[&PEER].walk_run >= WALK_RUN, "their turn");
    let sent = net.read_all();
    changes
        .iter()
        .map(|c| sent.iter().position(|u| u.prefix() == c).expect("sent"))
        .collect()
}

/// A hold that ends when the turn has only set the withdrawal aside has not used
/// the turn up. The next hold has it, for a route the withdrawal waits for; and
/// after a run of the table at the most, the change.
#[test]
fn a_turn_that_only_sets_a_withdrawal_aside_is_not_used_up() {
    use super::outbound_queue::WALK_RUN;
    let at = changes_behind_a_waiting_withdrawal(1, &["203.0.113.1/32".to_owned()]);
    assert!(at[0] <= 1 + 1 + WALK_RUN, "{at:?}");
}

/// A turn that sets the withdrawal aside and sends a change is used up. Before
/// the next change come a run of the table, the withdrawal's turn, which
/// alternates with the changes' (ADR-101), and another run.
#[test]
fn a_turn_that_also_sends_is_used_up() {
    use super::outbound_queue::WALK_RUN;
    let changes = names(4, |i| format!("203.0.113.{i}/32"));
    let at = changes_behind_a_waiting_withdrawal(4_096, &changes);
    assert!(at[0] <= 1, "at once: {at:?}");
    assert_eq!(at[1] - at[0], WALK_RUN + 1 + WALK_RUN + 1, "{at:?}");
}

/// While changes made urgent in the session and prefixes of the list are both
/// pending, 3 UPDATEs of the first go for each of the second, whether the
/// session has room for one UPDATE or for many.
#[test]
fn the_list_has_one_urgent_update_in_four() {
    for queue in [1, 8] {
        let mut net = before_a_reconnect(60, 20);
        net.reconnect(queue);
        let new = names(200, |i| urgent(1_000 + i));
        net.originate(Class::Urgent, &routes(&new, 1_000));
        let list = names(20, urgent);
        let sent = net.read_all();
        let from_list: Vec<bool> = sent
            .iter()
            .filter(|u| is_urgent(u))
            .map(|u| list.iter().any(|name| name == u.prefix()))
            // The session had taken these before there was anything new.
            .skip_while(|&of_the_list| of_the_list)
            .collect();
        let at: Vec<usize> = (0..from_list.len()).filter(|&i| from_list[i]).collect();
        assert!(at.len() > 2, "queue {queue}: too few of the list: {at:?}");
        for pair in at.windows(2) {
            assert_eq!(pair[1] - pair[0], 4, "queue {queue}: {at:?}");
        }
    }
}

/// Changes made urgent without a pause, one for each UPDATE the peer reads, do
/// not keep the list, and End-of-RIB after it, from the peer: of 4 urgent
/// UPDATEs, at least 1 is of the list while both are pending.
fn check_the_list_is_not_starved() {
    let mut net = before_a_reconnect(60, 20);
    net.reconnect(1);
    let mut sent = Vec::new();
    let mut live = 1_000;
    while net.end_of_ribs < 2 {
        // 60 of the table at 1 UPDATE in 4, and what it takes to begin and end.
        assert!(sent.len() < 4 * 60 + 40, "no End-of-RIB: {}", kinds(&sent));
        net.originate(Class::Urgent, &[(&urgent(live), live)]);
        live += 1;
        sent.extend(net.read(1));
    }
    let list = names(20, urgent);
    let last = sent
        .iter()
        .rposition(|u| list.iter().any(|name| name == u.prefix()))
        .expect("the list");
    // 20 of the list at 1 in 4 of 3 in 4, and a run of each kind around it.
    assert!(last < 20 * 16 / 3 + 8, "the list ended at {last}");
}

#[test]
fn urgent_changes_without_a_pause_do_not_starve_the_list() {
    check_the_list_is_not_starved();
}

#[test]
fn control_urgent_changes_starve_the_list() {
    assert!(fails_under(
        Mutant::RecentStarved,
        check_the_list_is_not_starved
    ));
}

/// ADR-126: a change is timed until nothing is owed for it, though the session
/// has no room and its entry stays pending: withdrawn unsent, by whatever kind
/// of call, it is late for nobody.
#[test]
fn a_change_withdrawn_unsent_is_not_timed() {
    let mut net = Net::new(1, &[]);
    // The session's queue is full, of one route.
    net.originate(Class::Ordinary, &[("203.0.113.1/32", 1)]);
    let since = |net: &Net| net.state.outbound[&PEER].hurried_since();
    let prefix = "203.0.113.9/32";
    for class in [Class::Ordinary, Class::Urgent] {
        net.originate(Class::Urgent, &[(prefix, 1)]);
        assert!(since(&net).is_some(), "owed, and urgent");
        net.withdraw(class, prefix);
        assert_eq!(since(&net), None, "{class:?}");
    }
    net.state.originate_route(Net::route_v4(prefix, 1));
    assert!(since(&net).is_some(), "owed, and a single change");
    net.state.withdraw_originated_route(prefix.parse().unwrap());
    assert_eq!(since(&net), None, "a single withdrawal");
}
