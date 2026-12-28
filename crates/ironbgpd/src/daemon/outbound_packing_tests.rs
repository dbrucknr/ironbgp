//! ADR-068: the pump's hold budget, and how full its UPDATEs are.
//!
//! Each test drives one session's whole initial update through the daemon's
//! state, with no event loop: the test reads what the session's queue holds,
//! then gives the pump the turn the event loop would. Every UPDATE is encoded
//! as the session would send it and decoded again by the session's own
//! decoder, and applied to a model of the peer's table. The expected table,
//! the expected End-of-RIB and the fewest UPDATEs a table can take are
//! derived from what the test originated and from the RFC's wire format, not
//! from the packer.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use ironbgp_rib::RouteBuilder;
use ironbgp_session::message::{
    AsnWidth, BgpMessage, Capability, MAX_LEN, PathAttribute, UpdateMessage,
};
use ironbgp_types::{AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::sync::mpsc;

use super::DaemonState;
use super::mutants::{self, Mutant};
use super::outbound_queue::{FamilyQueue, HOLD_PREFIXES, HoldLimits, HoldUnit, Work, hold_trace};
use crate::config;

const LOCAL_AS: u32 = 65001;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
/// The session's UPDATE queue, as in the daemon (`ironbgp_session`'s
/// `UPDATE_QUEUE`): large enough that room never limits a pump here.
const QUEUE: usize = 256;

/// The `i`th prefix of the base table: /32s in 10.0.0.0/8, and every 32nd a
/// /24 in 11.0.0.0/8 (as the capacity harness's table).
fn base_prefix(i: u32) -> Nlri<Ipv4Addr> {
    if i % 32 == 31 {
        Nlri::new(Ipv4Addr::from(0x0b00_0000 + (i << 8)), 24).unwrap()
    } else {
        Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap()
    }
}

/// The base table's MULTI_EXIT_DISC; every change has another.
const BASE_MED: u32 = 7;

/// A later change's prefix: a /32 in 100.64.0.0/10, after the base table's
/// last prefix, so the walk never visits it.
fn change_prefix(k: u32) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::from(0x6440_0000 + k), 32).unwrap()
}

/// A route the daemon originates; its MULTI_EXIT_DISC is its version.
fn route(prefix: Nlri<Ipv4Addr>, med: u32) -> ironbgp_rib::Route<Ipv4Addr> {
    RouteBuilder::new(prefix, Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .med(med.into())
        .peer_type(PeerType::Local)
        .build()
}

/// One session (iBGP, two-octet AS numbers on the wire), Established once
/// `table` is originated, so that its initial update carries it.
fn session(
    table: &BTreeMap<Nlri<Ipv4Addr>, u32>,
    limits: HoldLimits,
    extended: bool,
) -> (DaemonState, mpsc::Receiver<UpdateMessage>) {
    session_with_room(table, limits, extended, QUEUE)
}

/// As [`session`], with room for `queue` UPDATEs at a time: 1 is a peer so
/// slow that the pump runs for one UPDATE after another.
fn session_with_room(
    table: &BTreeMap<Nlri<Ipv4Addr>, u32>,
    limits: HoldLimits,
    extended: bool,
    queue: usize,
) -> (DaemonState, mpsc::Receiver<UpdateMessage>) {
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
    state.hold_limits = limits;
    state.originate_routes(table.iter().map(|(&p, &m)| route(p, m)).collect());
    let capabilities = if extended {
        vec![Capability::ExtendedMessage]
    } else {
        vec![]
    };
    state.on_established(
        PEER,
        Ipv4Addr::new(10, 0, 0, 2),
        PeerType::Internal,
        LOCAL_AS,
        90,
        &capabilities,
        None,
    );
    (state, rx)
}

/// What the peer saw, checked as it arrived.
#[derive(Default)]
struct Peer {
    /// RFC 8654 §4 / RFC 4271 §4.1: the longest message allowed.
    max_len: usize,
    table: BTreeMap<Nlri<Ipv4Addr>, u32>,
    /// The number of prefixes in each UPDATE with the base table's
    /// attributes before End-of-RIB: the walk's.
    walk_updates: Vec<usize>,
    /// The prefixes of those UPDATEs, in the order received.
    walked: Vec<Nlri<Ipv4Addr>>,
    /// UPDATEs that carried a later change.
    change_updates: usize,
    /// Every UPDATE but End-of-RIB: its withdrawn prefixes and its announced
    /// ones, in the order received.
    updates: Pumped,
    end_of_ribs: usize,
    /// Base prefixes announced before End-of-RIB.
    initial: BTreeSet<Nlri<Ipv4Addr>>,
    /// The length of the path attributes of the first announcement, as
    /// encoded on the wire.
    attributes_len: Option<usize>,
}

impl Peer {
    fn new(max_len: usize) -> Self {
        Self {
            max_len,
            ..Self::default()
        }
    }

    /// Receives one UPDATE as the session would send it: encoded, within the
    /// negotiated size, and decoded by the session's own decoder.
    fn receive(&mut self, sent: &UpdateMessage) {
        let wire = BgpMessage::Update(sent.clone()).encode_with(AsnWidth::Two);
        assert!(
            wire.len() <= self.max_len,
            "an UPDATE of {} octets, over {} (RFC 4271 §4.1, RFC 8654 §4)",
            wire.len(),
            self.max_len
        );
        let update = match BgpMessage::decode_with_limit_and_caps(
            &wire,
            self.max_len,
            AsnWidth::Two,
            PeerType::Internal,
        ) {
            Ok(BgpMessage::Update(update)) => update,
            other => panic!("an UPDATE that does not decode cleanly: {other:?}"),
        };
        if update.withdrawn.is_empty()
            && update.attributes.is_empty()
            && update.announced.is_empty()
        {
            self.end_of_ribs += 1;
            return;
        }
        // RFC 7606 §5.3: each prefix at most once in an UPDATE, withdrawn
        // or announced.
        let mut seen = BTreeSet::new();
        for p in update.withdrawn.iter().chain(&update.announced) {
            assert!(seen.insert(*p), "{p} twice in one UPDATE");
        }
        self.updates
            .push((update.withdrawn.clone(), update.announced.clone()));
        for p in &update.withdrawn {
            self.table.remove(p);
        }
        if update.announced.is_empty() {
            return;
        }
        let med = update
            .attributes
            .iter()
            .find_map(|a| match a {
                PathAttribute::Med(m) => Some(*m),
                _ => None,
            })
            .expect("every route originated here has a MULTI_EXIT_DISC");
        // Total path attribute length: the two octets before them on the
        // wire (RFC 4271 §4.3), after the header and the empty withdrawn
        // routes.
        let at = 19 + 2 + usize::from(u16::from_be_bytes([wire[19], wire[20]]));
        let attributes_len = usize::from(u16::from_be_bytes([wire[at], wire[at + 1]]));
        // The base table's attributes, before End-of-RIB: the walk's. A
        // change has attributes of its own.
        self.attributes_len.get_or_insert(attributes_len);
        if med == BASE_MED && self.end_of_ribs == 0 {
            self.walk_updates.push(update.announced.len());
            self.walked.extend(&update.announced);
        } else {
            self.change_updates += 1;
        }
        for &p in &update.announced {
            if self.end_of_ribs == 0 {
                self.initial.insert(p);
            }
            self.table.insert(p, med);
        }
    }
}

/// Reads everything the session's queue holds, then gives the pump the turns
/// it asked for, as the event loop would; `between(state, round)` runs after
/// each read. Until the session has nothing left to send; returns the
/// number of turns given.
fn run(
    state: &mut DaemonState,
    rx: &mut mpsc::Receiver<UpdateMessage>,
    peer: &mut Peer,
    mut between: impl FnMut(&mut DaemonState, usize),
) -> usize {
    let mut turns = 0;
    for round in 0.. {
        assert!(round < 100_000, "the session never finished");
        while let Ok(update) = rx.try_recv() {
            peer.receive(&update);
        }
        between(state, round);
        let requests = state.room.take();
        if requests.is_empty() {
            // Every pump that leaves work asks for its next turn: work left
            // without one would wait for the heartbeat.
            assert!(
                !state.has_outbound_work(),
                "work left with no turn asked for"
            );
            while let Ok(update) = rx.try_recv() {
                peer.receive(&update);
            }
            return turns;
        }
        for request in requests {
            turns += 1;
            state.on_room(request.peer, request.generation);
        }
    }
    unreachable!("the loop returns or panics")
}

/// The fewest announcing UPDATEs `n` prefixes of one attribute set can take,
/// from RFC 4271 §4.3's layout alone: 19 octets of header, two of Withdrawn
/// Routes Length, two of Total Path Attribute Length, the attributes, then
/// NLRI of one length octet and the prefix's significant octets.
fn fewest_updates(prefixes: &[Nlri<Ipv4Addr>], attributes_len: usize, max_len: usize) -> usize {
    let room = max_len - 19 - 2 - 2 - attributes_len;
    let mut updates = 0;
    let mut used = room;
    for p in prefixes {
        let len = 1 + usize::from(p.prefix_len()).div_ceil(8);
        if used + len > room {
            updates += 1;
            used = 0;
        }
        used += len;
    }
    updates
}

/// The base table: `n` routes of one attribute set.
fn base_table(n: u32) -> BTreeMap<Nlri<Ipv4Addr>, u32> {
    (0..n).map(|i| (base_prefix(i), BASE_MED)).collect()
}

/// A dump of `n` routes of one attribute set, with the daemon's hold limits
/// but no time bound (the count binds, so the run is the same on any
/// machine); and, if `changes`, a later change at every turn the pump is given: a new
/// prefix announced, a base prefix withdrawn, or a base prefix's attributes
/// changed. Returns the peer, and the table it must hold.
fn dump(n: u32, changes: bool, extended: bool) -> (Peer, BTreeMap<Nlri<Ipv4Addr>, u32>) {
    let table = base_table(n);
    let limits = HoldLimits {
        time: Duration::from_secs(3600),
        ..HoldLimits::DAEMON
    };
    let (mut state, mut rx) = session(&table, limits, extended);
    let max_len = if extended { 65_535 } else { MAX_LEN };
    let mut peer = Peer::new(max_len);
    let mut expected = table.clone();
    let mut k = 0;
    run(&mut state, &mut rx, &mut peer, |state, round| {
        if !changes || round == 0 || peer_done(state) {
            return;
        }
        k += 1;
        match k % 3 {
            0 => {
                let p = change_prefix(k);
                state.originate_routes(vec![route(p, 100 + k)]);
                expected.insert(p, 100 + k);
            }
            1 => {
                let p = base_prefix((k * 7919) % n);
                state.withdraw_originated_routes(&[p]);
                expected.remove(&p);
            }
            _ => {
                let p = base_prefix((k * 104_729) % n);
                if expected.contains_key(&p) {
                    state.originate_routes(vec![route(p, 200 + k)]);
                    expected.insert(p, 200 + k);
                }
            }
        }
        state.flush_pending();
    });
    assert_eq!(peer.end_of_ribs, 1, "one End-of-RIB (RFC 4724 §4)");
    (peer, expected)
}

/// Whether the session's initial update is over (End-of-RIB sent): changes
/// stop then, so that they all fall within the dump.
fn peer_done(state: &DaemonState) -> bool {
    state
        .outbound
        .get(&PEER)
        .is_none_or(|q| q.v4.end_of_rib == super::outbound_queue::EndOfRib::Sent)
}

/// RFC 4271 §3.1, §4.3; RFC 4724 §4; RFC 7606 §5.3: what the peer holds at
/// the end is exactly what was originated, every message is well formed and
/// within the size limit, no prefix appears twice in an UPDATE, and
/// End-of-RIB follows every prefix of the initial update not changed since.
fn check_delivery(peer: &Peer, expected: &BTreeMap<Nlri<Ipv4Addr>, u32>, n: u32) {
    assert_eq!(&peer.table, expected, "the peer's table at the end");
    let late: Vec<_> = (0..n)
        .map(base_prefix)
        .filter(|p| expected.get(p) == Some(&BASE_MED) && !peer.initial.contains(p))
        .take(5)
        .collect();
    assert!(late.is_empty(), "End-of-RIB went before {late:?}");
}

/// The walk's announcing UPDATEs, and the fewest that could carry the same
/// prefixes in the same order.
fn walk_updates(peer: &Peer) -> (usize, usize) {
    let fewest = fewest_updates(
        &peer.walked,
        peer.attributes_len.expect("an announcement"),
        peer.max_len,
    );
    (peer.walk_updates.len(), fewest)
}

const DUMP: u32 = 40_000;

/// A dump long enough for some 50 turns of the pump, each with a change.
const CHANGED_DUMP: u32 = 100_000;

/// ADR-068's flush rule, uniform table, no changes: every walk UPDATE but the
/// last before End-of-RIB is full, so the walk takes the fewest UPDATEs the
/// wire format allows (the first and last hold of the walk may each leave
/// one short).
#[test]
fn a_dump_fills_its_updates_to_the_size_limit() {
    let (peer, expected) = dump(DUMP, false, false);
    check_delivery(&peer, &expected, DUMP);
    let (sent, fewest) = walk_updates(&peer);
    eprintln!(
        "{sent} UPDATEs for {DUMP} prefixes, fewest {fewest}; sizes {:?}",
        &peer.walk_updates[..peer.walk_updates.len().min(12)]
    );
    assert!(sent <= fewest + 1, "{sent} UPDATEs where {fewest} suffice");
}

/// The same with later changes during the dump: they go in UPDATEs of their
/// own at once (urgent: they never wait to be filled), and the walk's
/// UPDATEs around them stay full.
#[test]
fn changes_during_a_dump_do_not_fragment_its_updates() {
    let (peer, expected) = dump(CHANGED_DUMP, true, false);
    check_delivery(&peer, &expected, CHANGED_DUMP);
    assert!(
        peer.change_updates >= 10,
        "precondition: changes went out mid-dump"
    );
    let (sent, fewest) = walk_updates(&peer);
    eprintln!(
        "{sent} walk UPDATEs, fewest {fewest}; {} change UPDATEs",
        peer.change_updates
    );
    assert!(
        sent <= fewest + 1,
        "{sent} walk UPDATEs where {fewest} suffice"
    );
}

/// Negative control: with every UPDATE sent as soon as it is built (no flush
/// rule), the hold boundaries leave short UPDATEs and both checks fail.
#[test]
fn the_packing_checks_fail_without_the_flush_rule() {
    let _on = mutants::activate(Mutant::OpenUpdatesFlushed);
    let full = std::panic::catch_unwind(a_dump_fills_its_updates_to_the_size_limit).is_err();
    let changes =
        std::panic::catch_unwind(changes_during_a_dump_do_not_fragment_its_updates).is_err();
    assert!(full && changes, "a check passed with every UPDATE flushed");
}

/// Held back is built and then built again: the flush rule's cost. With one
/// set of attributes the windows are whole UPDATEs at the size of the last
/// full one, so a window ends short only where that size is wrong: the first
/// (sized by a guess from the message size) and the one where the table's
/// /32s give way to its /24s. So at most two UPDATEs' worth is held back in
/// the whole dump. In the release build at 1M routes, an UPDATE filled
/// exactly but counted open was held back in almost every hold: 41 % of the
/// prefixes were built twice.
fn held_back_in_a_dump() -> (usize, usize) {
    hold_trace::take_held_back();
    let (peer, expected) = dump(DUMP, false, false);
    check_delivery(&peer, &expected, DUMP);
    let held = hold_trace::take_held_back();
    let largest = peer.walk_updates.iter().copied().max().unwrap_or(0);
    eprintln!("{held} prefixes held back; largest UPDATE {largest}");
    (held, largest)
}

#[test]
fn a_dump_holds_back_at_most_two_updates_worth() {
    let (held, largest) = held_back_in_a_dump();
    assert!(
        held <= 2 * largest,
        "{held} prefixes held back, more than two UPDATEs of {largest}"
    );
}

/// Negative control: with an UPDATE its group filled exactly counted as open,
/// full UPDATEs are held back and the check above fails.
#[test]
fn the_held_back_check_fails_when_full_updates_count_as_open() {
    let _on = mutants::activate(Mutant::ExactlyFullIsOpen);
    let (held, largest) = held_back_in_a_dump();
    assert!(
        held > 2 * largest,
        "only {held} prefixes held back with full UPDATEs counted as open"
    );
}

/// What a pump left walked but unsent, at most, over a uniform dump, and the
/// size of a full UPDATE of its /32s (the first UPDATE). A walked prefix left to a later hold has its Adj-RIB-Out
/// entry out of the cache by then, so its decision costs more: at 3M routes
/// to 8 peers, the time spent building decisions was 13 % higher with the
/// walk marking past what its hold could send in whole UPDATEs (ADR-068). The
/// walk marks no more than that, so a pump leaves at most the one open
/// UPDATE the flush rule holds back.
fn carried_over_in_a_dump() -> (usize, usize) {
    let table = base_table(DUMP);
    let limits = HoldLimits {
        time: Duration::from_secs(3600),
        ..HoldLimits::DAEMON
    };
    let (mut state, mut rx) = session(&table, limits, false);
    let mut peer = Peer::new(MAX_LEN);
    let mut most = 0;
    run(&mut state, &mut rx, &mut peer, |state, _| {
        if let Some(q) = state.outbound.get(&PEER)
            && q.v4.walk.is_some()
        {
            most = most.max(q.v4.walked.len());
        }
    });
    check_delivery(&peer, &table, DUMP);
    let full = peer.walk_updates[0];
    eprintln!("at most {most} walked prefixes left by a pump; a full UPDATE {full}");
    (most, full)
}

#[test]
fn a_pump_leaves_at_most_one_update_of_walked_prefixes() {
    let (most, full) = carried_over_in_a_dump();
    assert!(
        most < full,
        "a pump left {most} walked prefixes, an UPDATE of {full} or more"
    );
}

/// Negative control: with the walk marking up to its usual share whatever
/// the hold can send, pumps leave more and the check above fails.
#[test]
fn the_carry_over_check_fails_when_the_walk_marks_past_whole_updates() {
    let _on = mutants::activate(Mutant::WalkPastWholeUpdates);
    let (most, full) = carried_over_in_a_dump();
    assert!(
        most >= full,
        "only {most} walked prefixes left with the walk marking past whole UPDATEs"
    );
}

/// RFC 8654: with Extended Messages, UPDATEs may be up to 65,535 octets and
/// still decode; the delivery checks hold. (A hold sends at most
/// `HOLD_PREFIXES` prefixes, so the bound on a hold, not the message size,
/// limits how full these are.)
#[test]
fn extended_messages_are_delivered_within_their_limit() {
    let (peer, expected) = dump(DUMP, true, true);
    check_delivery(&peer, &expected, DUMP);
    assert!(
        peer.walk_updates.iter().any(|&n| n > 1_000),
        "precondition: UPDATEs larger than 4,096 octets were sent"
    );
}

/// The most units of any one kind of work a hold may do between two
/// readings of the clock: what a hold can run past its time (ADR-068). The
/// costliest unit measured in a release build is a walk visit in the slowest
/// steps of a 3M-route table, 1.9 µs; 16 of them are 30 µs, 1.5 % of
/// `HOLD_TIME`. Derived from that budget, not from `TIME_CHECK`.
const MOST_BETWEEN_READS: usize = 16;

/// A dump with the daemon's own hold limits and changes: what every hold did
/// between two readings of the clock. The clock is frozen, so the holds end
/// by their count and the run is the same however the test thread is
/// scheduled; the verdict is a count of work between readings, which no
/// reading's time enters.
fn work_between_reads() -> [usize; 4] {
    let _frozen = hold_trace::freeze();
    let table = base_table(DUMP);
    let (mut state, mut rx) = session(&table, HoldLimits::DAEMON, false);
    let mut peer = Peer::new(MAX_LEN);
    hold_trace::take_most();
    let mut k = 0;
    run(&mut state, &mut rx, &mut peer, |state, round| {
        if round % 3 == 1 && !peer_done(state) {
            k += 1;
            state.originate_routes(vec![route(change_prefix(k), 100 + k)]);
            state.flush_pending();
        }
    });
    hold_trace::take_most()
}

/// ADR-068: every kind of work a pump does under the lock is paced by the
/// clock, in steps of at most [`MOST_BETWEEN_READS`]: walk visits, decisions
/// built, decisions grouped into UPDATEs (the attribute encoding that
/// `UpdatePacker::new` once did for a whole window after the last reading),
/// and UPDATEs handed to the session.
#[test]
fn a_hold_reads_the_clock_between_every_few_units_of_work() {
    let most = work_between_reads();
    eprintln!("most between two readings: {most:?} (visited, decided, grouped, sent)");
    assert!(
        most[HoldUnit::Visited as usize] > 0,
        "precondition: the walk was traced"
    );
    assert!(
        most[HoldUnit::Grouped as usize] > 0,
        "precondition: grouping was traced"
    );
    for (unit, n) in [
        (HoldUnit::Visited, most[0]),
        (HoldUnit::Decided, most[1]),
        (HoldUnit::Grouped, most[2]),
        (HoldUnit::Sent, most[3]),
    ] {
        assert!(
            n <= MOST_BETWEEN_READS,
            "{n} units of {unit:?} between two readings of the clock"
        );
    }
}

/// Negative controls: with the clock read every 64 units, as before ADR-068,
/// or with a window's decisions grouped only after they are all built, the
/// check above fails.
#[test]
fn the_clock_check_fails_with_the_old_stride_or_unpaced_grouping() {
    for mutant in [Mutant::HoldCheckEvery64, Mutant::GroupingUnpaced] {
        let _on = mutants::activate(mutant);
        let failed =
            std::panic::catch_unwind(a_hold_reads_the_clock_between_every_few_units_of_work)
                .is_err();
        assert!(failed, "the check passed with {mutant:?}");
    }
}

/// Negative control for the delivery checks on the flush rule's own path:
/// with the prefixes of a held-back UPDATE dropped as if sent, the peer's
/// table misses them and the check fails.
#[test]
fn the_delivery_check_fails_when_held_back_prefixes_are_lost() {
    let _on = mutants::activate(Mutant::HeldBackLost);
    let (peer, expected) = dump(DUMP, false, false);
    let failed = std::panic::catch_unwind(|| check_delivery(&peer, &expected, DUMP)).is_err();
    assert!(
        failed,
        "the delivery check passed with held-back prefixes lost"
    );
}

// ── Counted cost: UPDATEs per change ─────────────────────────────────────
//
// These count UPDATE messages, not time, so they are deterministic and cheap
// enough for every PR (TESTING.md lessons 5 and 13). Each bound is
// derived from the RFC's wire format and the ADRs, not from today's counts.

/// An established session with `table` sent and End-of-RIB received, the
/// pump bounded by its prefix count only (no time bound: the run is the same
/// on any machine).
fn idle_session(
    table: &BTreeMap<Nlri<Ipv4Addr>, u32>,
) -> (DaemonState, mpsc::Receiver<UpdateMessage>, Peer) {
    let limits = HoldLimits {
        time: Duration::from_secs(3600),
        ..HoldLimits::DAEMON
    };
    let (mut state, mut rx) = session(table, limits, false);
    let mut peer = Peer::new(MAX_LEN);
    run(&mut state, &mut rx, &mut peer, |_, _| {});
    assert_eq!(
        peer.end_of_ribs, 1,
        "precondition: the initial update ended"
    );
    assert_eq!(&peer.table, table, "precondition: the peer holds the table");
    (state, rx, peer)
}

/// UPDATEs: each one's withdrawn and announced prefixes.
type Pumped = Vec<(Vec<Nlri<Ipv4Addr>>, Vec<Nlri<Ipv4Addr>>)>;

/// Reads what the pump that the caller's change already ran sent (a
/// management change pumps at once: `DaemonState::flush_pending`), then
/// gives the pump each turn it asks for, as the event loop would, reading
/// what each sent before the next. Returns the UPDATEs of each pump.
fn per_pump(
    state: &mut DaemonState,
    rx: &mut mpsc::Receiver<UpdateMessage>,
    peer: &mut Peer,
) -> Vec<Pumped> {
    let mut pumps = Vec::new();
    for turn in 0.. {
        assert!(turn < 100_000, "the session never finished");
        let before = peer.updates.len();
        while let Ok(update) = rx.try_recv() {
            peer.receive(&update);
        }
        pumps.push(peer.updates[before..].to_vec());
        let requests = state.room.take();
        if requests.is_empty() {
            assert!(
                !state.has_outbound_work(),
                "work left with no turn asked for"
            );
            break;
        }
        assert_eq!(requests.len(), 1, "one session, one turn at a time");
        for request in requests {
            state.on_room(request.peer, request.generation);
        }
    }
    pumps
}

/// Later changes: `k` new /32s of one attribute set, originated as a
/// management batch applies them, a run of `run_len` entries a hold of the
/// state lock (`grpc_batch::apply_in_holds`), each run pumped as it is
/// applied. Returns the peer and the UPDATEs of every pump.
fn later_batch(k: u32, run_len: usize) -> (Peer, Vec<Pumped>) {
    let (mut state, mut rx, mut peer) = idle_session(&BTreeMap::new());
    let prefixes: Vec<_> = (0..k).map(change_prefix).collect();
    let mut pumps = Vec::new();
    for run in prefixes.chunks(run_len) {
        state.originate_routes(run.iter().map(|&p| route(p, 100)).collect());
        pumps.extend(per_pump(&mut state, &mut rx, &mut peer));
    }
    (peer, pumps)
}

/// What is wrong with the UPDATEs of [`later_batch`], by the bounds below.
///
/// - **Per pump, the fewest UPDATEs.** RFC 4271 §4.3 lays an UPDATE out as
///   23 octets of header and lengths, the path attributes, then 1 + 4
///   octets per /32, within 4,096 octets (§4.1). Everything here has one
///   attribute set, so a pump that sends `n` prefixes needs
///   [`fewest_updates`] of them (810 a message here), and every UPDATE but
///   the pump's last is full. ADR-068 decision 4 lets a pump's last UPDATE
///   of later changes go short ("never held back"), so the hold boundary,
///   and nothing else, may leave one short UPDATE.
/// - **Pumps.** A pump sends at most `HOLD_PREFIXES` prefixes (ADR-022), so
///   `n` changes made at once take at most `ceil(n / HOLD_PREFIXES)` pumps,
///   and a batch in runs at most that many for each run.
/// - **No withdrawal.** Nothing was withdrawn, and nothing was announced
///   before (RFC 4271 §9.2: only "newly installed routes" are advertised).
///
/// And the peer must end with every route (delivery).
fn later_batch_failures(peer: &Peer, pumps: &[Pumped], k: u32, run_len: usize) -> Vec<String> {
    let attributes_len = peer.attributes_len.expect("an announcement");
    let mut wrong = Vec::new();
    let expected: BTreeMap<_, _> = (0..k).map(|i| (change_prefix(i), 100)).collect();
    if peer.table != expected {
        wrong.push(format!(
            "delivery: the peer holds {} routes, not the {k} originated",
            peer.table.len()
        ));
    }
    let mut sending = 0;
    for (i, pump) in pumps.iter().enumerate() {
        if pump.is_empty() {
            continue;
        }
        sending += 1;
        if pump.iter().any(|(withdrawn, _)| !withdrawn.is_empty()) {
            wrong.push(format!("pump {i} withdrew a prefix"));
        }
        let announced: Vec<_> = pump.iter().flat_map(|(_, a)| a.iter().copied()).collect();
        let fewest = fewest_updates(&announced, attributes_len, MAX_LEN);
        if pump.len() > fewest {
            wrong.push(format!(
                "pump {i}: {} UPDATEs for {} prefixes, where {fewest} suffice",
                pump.len(),
                announced.len()
            ));
        }
    }
    let k = k as usize;
    let calls = k.div_ceil(run_len);
    let most = calls
        * run_len
            .min(k)
            .div_ceil(super::outbound_queue::HOLD_PREFIXES);
    if sending > most {
        wrong.push(format!("{sending} pumps sent, more than {most}"));
    }
    wrong
}

/// Counted cost: a management batch of 20,000 routes with one attribute
/// set, in the daemon's runs of 4,096 entries (`HoldLimits::DAEMON`) and in
/// runs of 1,200 (what a 2 ms hold applies in a release build, ADR-088's
/// measurement), and all at once: each pump packs its UPDATEs to the size
/// limit. One UPDATE a route would be 20,000; ADR-068 measured 20 % more
/// UPDATEs than the fewest before its flush rule.
#[test]
fn a_batch_of_later_changes_packs_each_pump_to_the_size_limit() {
    for run_len in [super::outbound_queue::HOLD_PREFIXES, 1_200, 20_000] {
        let (peer, pumps) = later_batch(20_000, run_len);
        let sent: usize = pumps.iter().map(Vec::len).sum();
        eprintln!(
            "runs of {run_len}: {sent} UPDATEs in {} pumps, fewest for the whole batch {}",
            pumps.iter().filter(|p| !p.is_empty()).count(),
            fewest_updates(
                &(0..20_000).map(change_prefix).collect::<Vec<_>>(),
                peer.attributes_len.unwrap(),
                MAX_LEN
            )
        );
        let wrong = later_batch_failures(&peer, &pumps, 20_000, run_len);
        assert!(wrong.is_empty(), "runs of {run_len}: {wrong:?}");
    }
}

/// Negative controls: with one route an UPDATE, every pump that sends
/// fails the packing bound, and the batch takes more pumps than the bound
/// (a pump stops at the session's queue of [`QUEUE`] UPDATEs); with every
/// announcement preceded by a withdrawal, every pump that sends withdraws
/// and sends more UPDATEs than the fewest.
#[test]
fn the_batch_update_count_fails_with_a_route_an_update_or_a_withdrawal_first() {
    let run_len = super::outbound_queue::HOLD_PREFIXES;
    for mutant in [Mutant::OneRoutePerUpdate, Mutant::AnnounceWithdrawsFirst] {
        let _on = mutants::activate(mutant);
        let (peer, pumps) = later_batch(20_000, run_len);
        let wrong = later_batch_failures(&peer, &pumps, 20_000, run_len);
        let sending = pumps.iter().filter(|p| !p.is_empty()).count();
        let count = |what: &str| wrong.iter().filter(|w| w.contains(what)).count();
        let found = (
            count("suffice"),
            count("withdrew"),
            count("pumps sent"),
            count("delivery"),
        );
        eprintln!("{mutant:?}: {sending} pumps sent; {found:?}");
        let want = match mutant {
            Mutant::OneRoutePerUpdate => (sending, 0, 1, 0),
            // The pump also counts a prefix sent once its withdrawal goes,
            // so the routes of an announcement the hold did not reach are
            // lost: the delivery check fails too.
            _ => (sending, sending, 0, 1),
        };
        assert_eq!(found, want, "{mutant:?}: {wrong:?}");
    }
}

/// One management change at a time against a peer that holds a table:
/// what each pump sent for it.
struct SingleChanges {
    new: Vec<Pumped>,
    replaced: Vec<Pumped>,
    unchanged: Vec<Pumped>,
    withdrawn: Vec<Pumped>,
}

/// The table the peer holds before the single changes.
const SINGLE_TABLE: u32 = 100;

fn single_changes() -> SingleChanges {
    let mut table = base_table(SINGLE_TABLE);
    let (mut state, mut rx, mut peer) = idle_session(&table);
    let mut step = |state: &mut DaemonState, change: &dyn Fn(&mut DaemonState)| {
        change(state);
        per_pump(state, &mut rx, &mut peer)
    };
    let new = change_prefix(0);
    let (replaced, unchanged, withdrawn) = (base_prefix(5), base_prefix(6), base_prefix(7));
    let changes = SingleChanges {
        new: step(&mut state, &|s| s.originate_route(route(new, 100))),
        replaced: step(&mut state, &|s| s.originate_route(route(replaced, 300))),
        unchanged: step(&mut state, &|s| {
            s.originate_route(route(unchanged, BASE_MED));
        }),
        withdrawn: step(&mut state, &|s| s.withdraw_originated_route(withdrawn)),
    };
    table.insert(new, 100);
    table.insert(replaced, 300);
    table.remove(&withdrawn);
    assert_eq!(peer.table, table, "the peer's table at the end");
    changes
}

/// What is wrong with [`single_changes`]: each change must reach the peer as
/// exactly the UPDATEs RFC 4271 asks for, and no more.
///
/// - A new route: one UPDATE announcing it (§9.2, "All newly installed
///   routes ... SHALL be advertised").
/// - New attributes for a route the peer holds: one UPDATE announcing the
///   replacement, with no withdrawal (§3.1: "Changing the attribute(s) of a
///   route is accomplished by advertising a replacement route").
/// - The same route again: nothing (§9.2: "A BGP speaker SHOULD NOT
///   advertise a given feasible BGP route from its Adj-RIB-Out if it would
///   produce an UPDATE message containing the same BGP route as was
///   previously advertised").
/// - A withdrawal: one UPDATE withdrawing it, announcing nothing.
fn single_change_failures(changes: &SingleChanges) -> Vec<String> {
    let new = change_prefix(0);
    let (replaced, withdrawn) = (base_prefix(5), base_prefix(7));
    let mut wrong = Vec::new();
    let mut check = |name: &str, pumps: &[Pumped], want: Pumped| {
        let sent: Pumped = pumps.iter().flatten().cloned().collect();
        if sent != want {
            wrong.push(format!("{name}: sent {sent:?}, want {want:?}"));
        }
    };
    check("new", &changes.new, vec![(vec![], vec![new])]);
    check(
        "replaced",
        &changes.replaced,
        vec![(vec![], vec![replaced])],
    );
    check("unchanged", &changes.unchanged, vec![]);
    check(
        "withdrawn",
        &changes.withdrawn,
        vec![(vec![withdrawn], vec![])],
    );
    wrong
}

/// Counted cost: one intended change, one UPDATE (none for a change that
/// changes nothing): no duplicate, no withdrawal before a replacement.
#[test]
fn one_change_sends_exactly_one_update() {
    let wrong = single_change_failures(&single_changes());
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// Negative controls: with every announcement preceded by a withdrawal, the
/// new and the replaced route each take two UPDATEs; with the Adj-RIB-Out's
/// "unchanged" check skipped (#440's shape), the unchanged route is sent
/// again. Each fails exactly the changes it breaks.
#[test]
fn the_single_change_count_fails_with_a_withdrawal_first_or_a_resend() {
    for (mutant, failing) in [
        (Mutant::AnnounceWithdrawsFirst, vec!["new", "replaced"]),
        (Mutant::UnchangedResent, vec!["unchanged"]),
    ] {
        let _on = mutants::activate(mutant);
        let wrong = single_change_failures(&single_changes());
        eprintln!("{mutant:?}: {wrong:?}");
        let names: Vec<&str> = wrong.iter().map(|w| w.split(':').next().unwrap()).collect();
        assert_eq!(names, failing, "{mutant:?}: {wrong:?}");
    }
}

// ── Counted cost: decisions built per change ─────────────────────────────

/// Decisions built to send `k` changes that each have their own attributes,
/// so that each takes an UPDATE of its own, made at once after a table whose
/// routes share theirs. Checks that all of them arrive.
fn decisions_for_distinct_changes(k: u32) -> usize {
    let (mut state, mut rx, mut peer) = idle_session(&base_table(20_000));
    // The table's own later changes, which share theirs too.
    let shared = (0..20_000).map(|i| route(base_prefix(i), 1)).collect();
    state.originate_routes(shared);
    per_pump(&mut state, &mut rx, &mut peer);
    hold_trace::take_total();
    let distinct = (0..k).map(|i| route(base_prefix(i), 1_000 + i)).collect();
    state.originate_routes(distinct);
    let pumps = per_pump(&mut state, &mut rx, &mut peer);
    let sent: usize = pumps.iter().map(Vec::len).sum();
    assert_eq!(sent, k as usize, "one UPDATE for each");
    for i in 0..k {
        assert_eq!(peer.table[&base_prefix(i)], 1_000 + i);
    }
    hold_trace::take_total()[HoldUnit::Decided as usize]
}

/// The work of a hold is proportional to what it sends: a window's prefixes
/// left unsent are at most what was sent (`pump_family`), so there are at most
/// two decisions for each change, and one hold's worth more in the first pump,
/// which still has the table's guess.
///
/// Found by pausing a router (#286): with the table's guess kept, a release
/// build took 21 s to send 160,000 such changes, and takes 0.5 s without.
const fn most_decisions(k: usize) -> usize {
    2 * k + super::outbound_queue::HOLD_PREFIXES
}

#[test]
fn changes_that_share_nothing_are_built_about_once_each() {
    let built = decisions_for_distinct_changes(20_000);
    assert!(
        built <= most_decisions(20_000),
        "{built} decisions built to send 20,000 changes"
    );
}

/// Negative control: with the guess kept as it was, the check above fails.
#[test]
fn the_decision_count_fails_when_the_estimate_is_kept() {
    let _on = mutants::activate(Mutant::ChangeEstimateKept);
    let built = decisions_for_distinct_changes(20_000);
    assert!(
        built > most_decisions(20_000),
        "only {built} decisions with the estimate kept"
    );
}

/// UPDATEs that 20,000 changes with shared attributes take, right after a
/// single change that went alone; and the fewest they can take.
fn updates_for_a_batch_after_a_single_change() -> (usize, usize) {
    let (mut state, mut rx, mut peer) = idle_session(&BTreeMap::new());
    state.originate_route(route(change_prefix(50_000), 9));
    per_pump(&mut state, &mut rx, &mut peer);
    let batch: Vec<_> = (0..20_000).map(change_prefix).collect();
    let mut updates = 0;
    for run in batch.chunks(super::outbound_queue::HOLD_PREFIXES) {
        state.originate_routes(run.iter().map(|&p| route(p, 100)).collect());
        let pumps = per_pump(&mut state, &mut rx, &mut peer);
        updates += pumps.iter().map(Vec::len).sum::<usize>();
        state.originate_route(route(change_prefix(50_000), 10));
        per_pump(&mut state, &mut rx, &mut peer);
    }
    let fewest = batch
        .chunks(super::outbound_queue::HOLD_PREFIXES)
        .map(|run| fewest_updates(run, peer.attributes_len.unwrap(), MAX_LEN))
        .sum();
    (updates, fewest)
}

/// A single change goes alone because it is alone. It says nothing of how
/// many prefixes fit, so the batch after it is packed as full as ever.
#[test]
fn a_single_change_does_not_loosen_the_packing_of_the_next_batch() {
    let (updates, fewest) = updates_for_a_batch_after_a_single_change();
    assert_eq!(updates, fewest);
}

/// Negative control: with the guess lowered by every change, it isn't.
#[test]
fn the_packing_check_fails_when_a_single_change_lowers_the_estimate() {
    let _on = mutants::activate(Mutant::ChangeEstimateFollowsAll);
    let (updates, fewest) = updates_for_a_batch_after_a_single_change();
    assert!(updates > fewest, "{updates} UPDATEs, the fewest");
}

/// To a peer with room for one UPDATE at a time: 500 changes that share
/// nothing, then 20,000 that share their attributes. The UPDATEs of the
/// second batch, and the fewest it can take.
fn updates_for_a_shared_batch_after_distinct_ones() -> (usize, usize) {
    let limits = HoldLimits {
        time: Duration::from_secs(3600),
        ..HoldLimits::DAEMON
    };
    let (mut state, mut rx) = session_with_room(&base_table(2_000), limits, false, 1);
    let mut peer = Peer::new(MAX_LEN);
    run(&mut state, &mut rx, &mut peer, |_, _| {});
    state.originate_routes((0..500).map(|i| route(base_prefix(i), 1_000 + i)).collect());
    per_pump(&mut state, &mut rx, &mut peer);
    let batch: Vec<_> = (0..20_000).map(change_prefix).collect();
    state.originate_routes(batch.iter().map(|&p| route(p, 100)).collect());
    let pumps = per_pump(&mut state, &mut rx, &mut peer);
    assert!(batch.iter().all(|p| peer.table.get(p) == Some(&100)));
    let fewest = fewest_updates(&batch, peer.attributes_len.unwrap(), MAX_LEN);
    (pumps.iter().map(Vec::len).sum(), fewest)
}

/// The guess rises again once all that was built goes: doubled each time, so
/// from 1 to the 810 prefixes a full UPDATE holds here in ten UPDATEs.
const RAMP: usize = 10;

#[test]
fn a_slow_peer_gets_full_updates_again_after_changes_that_share_nothing() {
    let (updates, fewest) = updates_for_a_shared_batch_after_distinct_ones();
    assert!(
        updates <= fewest + RAMP,
        "{updates} UPDATEs, where {fewest} suffice"
    );
}

/// Negative control: with the guess never raised, each UPDATE has one prefix.
#[test]
fn the_slow_peer_check_fails_when_the_estimate_is_never_raised() {
    let _on = mutants::activate(Mutant::ChangeEstimateNeverRaised);
    let (updates, fewest) = updates_for_a_shared_batch_after_distinct_ones();
    assert!(updates > fewest + RAMP, "only {updates} UPDATEs");
}

/// To a peer with room for one UPDATE at a time: 2,000 /32s are replaced by the
/// /16 that covers them, so their withdrawals wait for it (ADR-101) and then
/// are all that is left. Before that, blocks replaced by halves that share
/// nothing. The UPDATEs that withdraw the /32s, and the fewest that can.
fn updates_that_withdraw_what_an_aggregate_replaces() -> (usize, usize) {
    let limits = HoldLimits {
        time: Duration::from_secs(3600),
        ..HoldLimits::DAEMON
    };
    let block = |i: u32, half: u32, len: u8| {
        Nlri::new(Ipv4Addr::from(0x0c00_0000 + (i << 8) + (half << 7)), len).unwrap()
    };
    let hosts: Vec<_> = (0..2_000).map(change_prefix).collect();
    let table = (0..50)
        .map(|i| block(i, 0, 24))
        .chain(hosts.iter().copied());
    let table = table.map(|p| (p, BASE_MED)).collect();
    let (mut state, mut rx) = session_with_room(&table, limits, false, 1);
    let mut peer = Peer::new(MAX_LEN);
    run(&mut state, &mut rx, &mut peer, |_, _| {});

    // Takes the room, so that all that follows is pending together.
    state.originate_routes(vec![route(change_prefix(60_000), 1)]);
    // What is withdrawn below has a change pending from before the routes that
    // replace it, so its turn comes before theirs, and it waits.
    let blocks: Vec<_> = (0..50).map(|i| block(i, 0, 24)).collect();
    let changed = blocks.iter().chain(&hosts).map(|&p| route(p, 2));
    state.originate_routes(changed.collect());
    let halves = (0..50).flat_map(|i| [(i, 0), (i, 1)]);
    let halves = halves.map(|(i, half)| route(block(i, half, 25), 1_000 + 2 * i + half));
    state.originate_routes(halves.collect());
    state.withdraw_originated_routes(&blocks);
    let aggregate = Nlri::new(Ipv4Addr::from(0x6440_0000), 16).unwrap();
    state.originate_routes(vec![route(aggregate, BASE_MED)]);
    state.withdraw_originated_routes(&hosts);
    let pumps = per_pump(&mut state, &mut rx, &mut peer);

    assert!(hosts.iter().all(|p| !peer.table.contains_key(p)));
    assert!(peer.table.contains_key(&aggregate));
    let withdrawing = pumps.iter().flatten();
    let withdrawing = withdrawing.filter(|(w, _)| w.iter().any(|p| p.prefix_len() == 32));
    // RFC 4271 §4.3: withdrawn routes take the same octets as NLRI, and an
    // UPDATE that only withdraws has no attributes.
    (withdrawing.count(), fewest_updates(&hosts, 0, MAX_LEN))
}

#[test]
fn a_slow_peer_gets_full_updates_of_what_an_aggregate_replaces() {
    let (updates, fewest) = updates_that_withdraw_what_an_aggregate_replaces();
    assert!(
        updates <= fewest + RAMP,
        "{updates} UPDATEs, where {fewest} suffice"
    );
}

/// The rules of [`FamilyQueue::learn_packing`], one by one, from a guess of 100
/// (`changes_per_update`'s documentation).
#[test]
fn what_a_pump_teaches_of_how_many_prefixes_fit() {
    // most_full, prefixes, updates, left unsent, more waits; then the guess of
    // changes, and of walked prefixes.
    let cases = [
        (
            "a full UPDATE says how many fit",
            (810, 900, 3, true, true),
            810,
            810,
        ),
        ("too many were built", (0, 30, 10, true, true), 3, 3),
        ("all went, more waits", (0, 100, 1, false, true), 200, 100),
        ("all went, nothing waits", (0, 1, 1, false, false), 100, 1),
        ("no room or time", (0, 0, 0, false, true), 100, 100),
        ("built, and nothing sent", (0, 0, 0, true, true), 100, 100),
    ];
    for (what, (most_full, prefixes, updates, unsent, more), changes, walked) in cases {
        for (work, expected) in [
            (Work::Later, changes),
            (Work::Waiting, changes),
            (Work::Urgent, changes),
            (Work::UrgentWaiting, changes),
            (Work::Walk, walked),
        ] {
            let mut queue = FamilyQueue::<Ipv4Addr>::default();
            *queue.per_update(work) = 100;
            if more {
                match work {
                    Work::Walk => queue.mark_walked(change_prefix(1), false),
                    Work::Later => queue.mark_change(change_prefix(1)),
                    Work::Waiting => queue.wait(change_prefix(1)),
                    Work::Urgent => {
                        queue.mark_change(change_prefix(1));
                        queue.make_urgent(change_prefix(1), false);
                    }
                    Work::UrgentWaiting => {
                        queue.mark_change(change_prefix(1));
                        queue.make_urgent(change_prefix(1), false);
                        queue.wait(change_prefix(1));
                    }
                }
            }
            queue.learn_packing(work, most_full, prefixes, updates, unsent);
            assert_eq!(*queue.per_update(work), expected, "{what}: {work:?}");
        }
    }
    let mut queue = FamilyQueue::<Ipv4Addr>::default();
    *queue.per_update(Work::Waiting) = HOLD_PREFIXES;
    queue.wait(change_prefix(1));
    queue.learn_packing(Work::Waiting, 0, 9, 1, false);
    assert_eq!(
        *queue.per_update(Work::Waiting),
        HOLD_PREFIXES,
        "a hold's worth at most"
    );
}
