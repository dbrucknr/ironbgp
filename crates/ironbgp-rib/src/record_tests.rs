//! The Adj-RIBs-In and the Loc-RIB hold records that routes share, and still
//! each route reads back as if it had attributes of its own (ADR-113).
//!
//! The oracle is a model with nothing shared: a map from who holds a route
//! and its prefix to a [`Route`] by value. Random steps announce prefixes
//! together, with attributes that are equal or differ in one field, some
//! changed by an import policy; replace, withdraw and originate them one at a
//! time; mark a peer's routes stale and import them again; and end its
//! session. After each, every route of every table equals the model's, the
//! record table counts what is originated, and no record is alive that no
//! table reads. What a peer is sent is checked the same way in the daemon
//! (`shared_attrs_tests.rs`), with its real import.
//!
//! Then the defects ADR-113 names (gate 2), switched on one at a time: each
//! must fail this check.

use std::collections::{BTreeMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::Arc;

use ironbgp_types::{AsPath, Asn, Community, LocalPref, Med, NextHop, Nlri, Origin, PeerType};

use crate::mutants::{AttrField, Mutant, activate};
use crate::oracle::AlwaysReachable;
use crate::{
    AdjRibIn, AttrRecord, LocRib, PeerId, RecordSet, RecordTable, Route, RouteAttrs, RouteBuilder,
    RouteRef, SharedRoute, Staleness,
};

const PEERS: usize = 2;
const PREFIXES: u64 = 12;
const STEPS: usize = 400;

/// A deterministic generator, so a failure names its seed and step.
struct XorShift(u64);

impl XorShift {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn prefix(i: u64) -> Nlri<Ipv4Addr> {
    let third = u8::try_from(i).unwrap();
    Nlri::new(Ipv4Addr::new(198, 18, third, 0), 24).unwrap()
}

fn peer(i: usize) -> PeerId {
    PeerId::from(Ipv4Addr::new(192, 0, 2, 1 + u8::try_from(i).unwrap()))
}

/// Who originates.
fn local() -> PeerId {
    PeerId::from(Ipv4Addr::UNSPECIFIED)
}

/// One set of attributes, and one that differs from it in each field alone.
/// Destructured, so that a new field does not compile until it has one.
fn attrs(variant: u64) -> RouteAttrs {
    let mut attrs = RouteBuilder::new(
        prefix(0),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(64496)]),
    )
    .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 9)))
    .local_pref(LocalPref::new(100))
    .med(Med::new(10))
    .community(Community::from_parts(64496, 1))
    .peer_bgp_id(Ipv4Addr::new(10, 0, 0, 1))
    .build()
    .attrs;
    let RouteAttrs {
        origin,
        as_path,
        next_hop,
        local_pref,
        med,
        peer_type,
        peer_bgp_id,
        rare,
    } = &mut attrs;
    match variant {
        0 => {}
        1 => *origin = Origin::Incomplete,
        2 => *as_path = Arc::new(AsPath::from_sequence(vec![Asn::new(64497)])),
        3 => *next_hop = Some(NextHop::V4(Ipv4Addr::new(192, 0, 2, 10))),
        4 => *local_pref = Some(LocalPref::new(200)),
        5 => *med = Some(Med::new(20)),
        6 => *peer_type = PeerType::Internal,
        7 => *peer_bgp_id = Some(Ipv4Addr::new(10, 0, 0, 2)),
        _ => *rare = None,
    }
    attrs
}

const VARIANTS: u64 = 9;

/// The model: routes by value.
type Held = BTreeMap<(PeerId, Nlri<Ipv4Addr>), Route<Ipv4Addr>>;

struct World {
    rng: XorShift,
    adj_in: Vec<AdjRibIn<Ipv4Addr>>,
    loc_rib: LocRib<Ipv4Addr>,
    originated: RecordTable,
    /// The model of the Adj-RIBs-In, and of the Loc-RIB's candidates.
    received: Held,
    candidates: Held,
    /// For each record ever stored, where it is, or `None` once it is freed.
    watched: Vec<Box<dyn Fn() -> Option<*const RouteAttrs>>>,
}

impl World {
    fn new(seed: u64) -> Self {
        Self {
            rng: XorShift(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
            adj_in: (0..PEERS).map(|i| AdjRibIn::new(peer(i))).collect(),
            loc_rib: LocRib::new(),
            originated: RecordTable::new(),
            received: Held::new(),
            candidates: Held::new(),
            watched: Vec::new(),
        }
    }

    fn prefixes(&mut self) -> Vec<Nlri<Ipv4Addr>> {
        let n = if self.rng.below(2) == 0 { 1 } else { 5 };
        (0..n).map(|_| prefix(self.rng.below(PREFIXES))).collect()
    }

    /// Imports `raw`, held in `p`'s Adj-RIB-In: the policy sets the MED of
    /// one prefix in three.
    fn import(&mut self, p: usize, raw: &SharedRoute<Ipv4Addr>, changed: &mut RecordSet) {
        let mut copy = raw.view().to_route();
        if copy.nlri.prefix().ip().octets()[2].is_multiple_of(3) {
            copy.med = Some(Med::new(99));
        }
        let candidate = raw.edited(copy.clone(), changed);
        self.watched.push(Box::new(candidate.record.watch()));
        self.loc_rib.insert(peer(p), candidate, &AlwaysReachable);
        self.candidates.insert((peer(p), copy.nlri), copy);
    }

    /// Several prefixes, each with one of two sets of attributes.
    fn announce(&mut self, p: usize) {
        let variants = [self.rng.below(VARIANTS), self.rng.below(VARIANTS)];
        let (mut records, mut changed) = (RecordSet::new(), RecordSet::new());
        let mut given: Vec<(u64, AttrRecord)> = Vec::new();
        for nlri in self.prefixes() {
            let variant = variants[usize::from(self.rng.below(2) == 0)];
            let record = records.share(attrs(variant));
            if let Some((_, same)) = given.iter().find(|(v, _)| *v == variant) {
                assert!(same.ptr_eq(&record), "equal attributes, two records");
            }
            given.push((variant, record.clone()));
            self.watched.push(Box::new(record.watch()));
            let raw = SharedRoute::new(nlri, record);
            self.adj_in[p].insert(raw.clone());
            let by_value = Route {
                nlri,
                staleness: Staleness::Fresh,
                attrs: attrs(variant),
            };
            assert_eq!(raw.view(), by_value.view(), "as announced");
            self.received.insert((peer(p), nlri), by_value);
            self.import(p, &raw, &mut changed);
        }
    }

    fn withdraw(&mut self, p: usize, nlri: Nlri<Ipv4Addr>) {
        self.adj_in[p].withdraw(&nlri);
        self.loc_rib.withdraw(&peer(p), &nlri, &AlwaysReachable);
        self.received.remove(&(peer(p), nlri));
        self.candidates.remove(&(peer(p), nlri));
    }

    /// RFC 4724 §4.2: marked stale, then imported again as they are.
    fn restart(&mut self, p: usize) {
        self.adj_in[p].mark_all_stale();
        for ((from, _), route) in &mut self.received {
            if *from == peer(p) {
                route.staleness = Staleness::GrStale;
            }
        }
        self.check("marked stale, not imported yet");
        let routes: Vec<_> = self.adj_in[p]
            .shared_routes()
            .map(|(_, r)| r.clone())
            .collect();
        let mut changed = RecordSet::new();
        for raw in &routes {
            self.import(p, raw, &mut changed);
        }
    }

    fn lose(&mut self, p: usize) {
        let held: Vec<_> = self.adj_in[p].routes().map(|(n, _)| *n).collect();
        drop(self.adj_in[p].clear());
        self.loc_rib
            .withdraw_peer_from(&peer(p), held, &AlwaysReachable);
        self.received.retain(|(from, _), _| *from != peer(p));
        self.candidates.retain(|(from, _), _| *from != peer(p));
    }

    fn originate(&mut self) {
        let variant = self.rng.below(VARIANTS);
        for nlri in self.prefixes() {
            let (record, _) = self.originated.intern(attrs(variant), |a| a);
            self.watched.push(Box::new(record.watch()));
            let (_, replaced) = self.loc_rib.insert_replacing(
                local(),
                SharedRoute::new(nlri, record),
                &AlwaysReachable,
            );
            if let Some(replaced) = replaced {
                self.originated.release(&replaced);
            }
            let by_value = Route {
                nlri,
                staleness: Staleness::Fresh,
                attrs: attrs(variant),
            };
            self.candidates.insert((local(), nlri), by_value);
        }
    }

    fn withdraw_originated(&mut self) {
        for nlri in self.prefixes() {
            let (_, removed) = self
                .loc_rib
                .withdraw_removing(&local(), &nlri, &AlwaysReachable);
            if let Some(removed) = removed {
                self.originated.release(&removed);
            }
            self.candidates.remove(&(local(), nlri));
        }
    }

    fn step(&mut self) {
        let p = usize::try_from(self.rng.below(PEERS as u64)).unwrap();
        match self.rng.below(16) {
            0..5 => self.announce(p),
            5..8 => {
                let nlri = prefix(self.rng.below(PREFIXES));
                self.withdraw(p, nlri);
            }
            8 => self.restart(p),
            9 => {
                let stale: Vec<_> = self.adj_in[p]
                    .routes()
                    .filter(|(_, r)| r.staleness().is_stale())
                    .map(|(n, _)| *n)
                    .collect();
                for nlri in stale {
                    self.withdraw(p, nlri);
                }
            }
            10 => self.lose(p),
            11..14 => self.originate(),
            _ => self.withdraw_originated(),
        }
    }

    fn check(&self, at: &str) {
        let mut in_use = HashSet::new();
        let mut place = |r: RouteRef<'_, Ipv4Addr>| {
            in_use.insert(std::ptr::from_ref(r.attrs()));
        };
        let mut received = Held::new();
        for table in &self.adj_in {
            for (nlri, route) in table.routes() {
                place(route);
                received.insert((table.peer(), *nlri), route.to_route());
            }
        }
        assert_eq!(received, self.received, "{at}: Adj-RIBs-In");
        let mut candidates = Held::new();
        let mut originated = Vec::new();
        for nlri in (0..PREFIXES).map(prefix) {
            for (from, route) in self.loc_rib.candidates(&nlri).unwrap_or_default() {
                place(route);
                let route_by_value = route.to_route();
                if from == local() {
                    originated.push(route_by_value.attrs.clone());
                }
                candidates.insert((from, nlri), route_by_value);
            }
        }
        assert_eq!(candidates, self.candidates, "{at}: candidates");
        assert_eq!(self.loc_rib.candidates_len(), candidates.len(), "{at}");

        assert_eq!(self.originated.routes(), originated.len(), "{at}: routes");
        let distinct: HashSet<_> = originated.into_iter().collect();
        assert_eq!(self.originated.len(), distinct.len(), "{at}: records held");
        self.originated.consistency().unwrap();

        let alive: HashSet<_> = self.watched.iter().filter_map(|place| place()).collect();
        assert_eq!(alive, in_use, "{at}: records alive, and records in use");
    }
}

fn run(seed: u64) {
    let mut world = World::new(seed);
    for step in 0..STEPS {
        world.step();
        world.check(&format!("seed {seed} step {step}"));
    }
    // Everything withdrawn, one route at a time: no record is left.
    for p in 0..PEERS {
        for i in 0..PREFIXES {
            world.withdraw(p, prefix(i));
        }
    }
    while !world.candidates.is_empty() {
        world.withdraw_originated();
    }
    world.check("all withdrawn");
    assert!(world.originated.is_empty());
    assert!(world.watched.iter().all(|place| place().is_none()));
}

#[test]
fn routes_that_share_records_read_back_as_if_they_did_not() {
    for seed in 1..=20 {
        run(seed);
    }
}

fn caught(mutant: Mutant) -> bool {
    (1..=20).any(|seed| {
        let _m = activate(mutant);
        std::panic::catch_unwind(|| run(seed)).is_err()
    })
}

/// Gate 2: a key that leaves any one field out gives one record to routes
/// that differ in it.
#[test]
fn a_record_key_without_any_one_field_is_caught() {
    for field in [
        AttrField::Origin,
        AttrField::AsPath,
        AttrField::NextHop,
        AttrField::LocalPref,
        AttrField::Med,
        AttrField::PeerType,
        AttrField::PeerBgpId,
        AttrField::Rare,
    ] {
        assert!(caught(Mutant::RecordKeyIgnores(field)), "{field:?}");
    }
}

/// Gate 2: replacing one route by writing to its record changes the others.
#[test]
fn a_record_edited_in_place_is_caught() {
    assert!(caught(Mutant::RecordEditedInPlace));
}

/// Gate 2: staleness kept in the record marks what else reads it.
#[test]
fn staleness_kept_in_the_record_is_caught() {
    assert!(caught(Mutant::StalenessInRecord));
}

/// Gate 2: a candidate made from a stale route says it is stale.
#[test]
fn staleness_lost_from_a_candidate_is_caught() {
    assert!(caught(Mutant::CandidateNotStale));
}

/// Gate 2: the record of routes still stored stays known, so that the next
/// equal route shares it.
#[test]
fn a_withdrawal_that_frees_a_record_in_use_is_caught() {
    assert!(caught(Mutant::RecordFreedWhileUsed));
}

/// Gates 2 and 3: a record goes with its last route.
#[test]
fn a_record_kept_after_its_last_route_is_caught() {
    assert!(caught(Mutant::RecordNeverFreed));
}

/// `holds_attrs` tells the table's record from an equal one, and `consistency`
/// notices a route more than were stored.
#[test]
fn the_audit_of_a_record_table_sees_what_does_not_match() {
    let mut table = RecordTable::new();
    let (record, held) = table.intern(attrs(0), |a| a);
    assert!(!held);
    assert!(table.intern(attrs(0), |a| a).1);
    assert_eq!((table.len(), table.routes()), (1, 2));
    assert!(table.holds_attrs(record.attrs()));
    assert!(!table.holds_attrs(&attrs(0)), "equal, not the record held");
    assert!(!table.holds_attrs(&attrs(1)));
    table.consistency().unwrap();
    {
        let _m = activate(Mutant::RecordNeverFreed);
        table.release(&record);
        table.release(&record);
    }
    assert!(table.consistency().unwrap_err().contains("no route uses"));
}

/// ADR-071: no call moves more entries than a segment holds, however many
/// distinct records there are.
#[test]
fn a_record_table_grows_a_segment_at_a_time() {
    use crate::growing::{SEGMENT_ENTRIES, moved};
    let mut table = RecordTable::new();
    moved::take_most();
    for med in 0..20_000 {
        let mut attrs = attrs(0);
        attrs.med = Some(Med::new(med));
        moved::begin();
        let _ = table.intern(attrs, |a| a);
    }
    assert_eq!(table.len(), 20_000);
    let most = moved::take_most();
    assert!(most <= SEGMENT_ENTRIES, "{most} entries moved in one call");
}
