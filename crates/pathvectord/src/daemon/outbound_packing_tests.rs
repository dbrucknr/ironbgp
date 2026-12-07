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

use pathvector_rib::RouteBuilder;
use pathvector_session::message::{
    AsnWidth, BgpMessage, Capability, MAX_LEN, PathAttribute, UpdateMessage,
};
use pathvector_types::{AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::sync::mpsc;

use super::DaemonState;
use super::mutants::{self, Mutant};
use super::outbound_queue::{HoldLimits, HoldUnit, hold_trace};
use crate::config;

const LOCAL_AS: u32 = 65001;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
/// The session's UPDATE queue, as in the daemon (`pathvector_session`'s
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
fn route(prefix: Nlri<Ipv4Addr>, med: u32) -> pathvector_rib::Route<Ipv4Addr> {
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
        if med == BASE_MED && self.end_of_ribs == 0 {
            self.attributes_len.get_or_insert(attributes_len);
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
/// each read. Until the session has nothing left to send.
fn run(
    state: &mut DaemonState,
    rx: &mut mpsc::Receiver<UpdateMessage>,
    peer: &mut Peer,
    mut between: impl FnMut(&mut DaemonState, usize),
) {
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
            return;
        }
        for request in requests {
            state.on_room(request.peer, request.generation);
        }
    }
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
