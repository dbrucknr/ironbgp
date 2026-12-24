//! What the tables share between routes: one read-only record per set of
//! attributes, so that a route costs its prefix and a pointer (ADR-113).
//!
//! An [`AttrRecord`] is made from the [`RouteAttrs`] of a route about to be
//! stored and never changes after that. There is no way to a `&mut` to what
//! is in one, not even for its only holder: a route is changed by editing a
//! [`Route`](crate::Route) of one's own and storing that. So a route that is
//! replaced, withdrawn or marked stale cannot reach another that shares its
//! record.
//!
//! Who shares is decided where routes enter the tables, always by comparing
//! every attribute:
//!
//! - [`RecordTable`]: routes that stay until they are withdrawn one by one
//!   and are given in no useful order (the daemon's originated routes). One
//!   record per distinct value, found by lookup, and forgotten with the last
//!   route that uses it.
//! - [`RecordSet`]: routes handled in one go (an UPDATE's, or a peer's when
//!   import policy is run again). One record per distinct value among them,
//!   and no table to keep afterwards.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ipnetx::interfaces::IpAddress;

use crate::{
    growing::GrowingTable,
    mutants::{Mutant, active},
    route::RouteAttrs,
    route_ref::RouteRef,
};

/// Records alive in this process: see [`live_records`].
static LIVE: AtomicUsize = AtomicUsize::new(0);

/// How many attribute records this process holds, in every table, snapshot
/// and change in hand together. O(1): counted as each is made and freed.
///
/// At rest it is the number of distinct records the Adj-RIBs-In and Loc-RIBs
/// use, so it returns to its earlier level once routes are withdrawn; growth
/// at rest is a leak. (An [`AdjRibOut`](crate::AdjRibOut) keeps sets of its
/// own, which are not counted.)
#[must_use]
pub fn live_records() -> usize {
    LIVE.load(Ordering::Relaxed)
}

/// A shared handle on one stored set of attributes. Cloning it takes a
/// reference, not a copy.
///
/// Two are equal when their attributes are, whether or not they are one
/// record ([`ptr_eq`](Self::ptr_eq)).
///
/// What is stored cannot be changed, by any holder:
///
/// ```compile_fail,E0594
/// # use ironbgp_rib::{AttrRecord, RouteBuilder};
/// # use ironbgp_types::{AsPath, Nlri, Origin};
/// # let nlri: Nlri<std::net::Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
/// # let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::new()).build();
/// let mut record = AttrRecord::new(route.attrs);
/// record.attrs().local_pref = None;
/// ```
///
/// # Examples
///
/// ```
/// use std::net::Ipv4Addr;
/// use ironbgp_rib::{AttrRecord, RouteBuilder, SharedRoute};
/// use ironbgp_types::{AsPath, Nlri, Origin};
///
/// let a: Nlri<Ipv4Addr> = "192.0.2.0/24".parse().unwrap();
/// let b: Nlri<Ipv4Addr> = "198.51.100.0/24".parse().unwrap();
/// let attrs = RouteBuilder::new(a, Origin::Igp, AsPath::new()).build().attrs;
/// let record = AttrRecord::new(attrs);
/// let first = SharedRoute::new(a, record.clone());
/// let second = SharedRoute::new(b, record);
/// assert!(first.view().ptr_eq(second.view()));
/// ```
#[derive(Clone)]
pub struct AttrRecord(Arc<Record>);

/// What an [`AttrRecord`] points at. Not `Clone`, so that `Arc::make_mut` on
/// one does not compile, in this module either.
struct Record {
    attrs: RouteAttrs,
    #[cfg(test)]
    defect: defects::Defects,
}

impl Drop for Record {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

impl AttrRecord {
    /// A new record of `attrs`, shared with nothing yet.
    #[must_use]
    pub fn new(attrs: RouteAttrs) -> Self {
        LIVE.fetch_add(1, Ordering::Relaxed);
        Self(Arc::new(Record {
            attrs,
            #[cfg(test)]
            defect: defects::Defects::default(),
        }))
    }

    /// The attributes.
    #[must_use]
    #[inline]
    pub fn attrs(&self) -> &RouteAttrs {
        #[cfg(test)]
        if let Some(edited) = self.0.defect.edited() {
            return edited;
        }
        &self.0.attrs
    }

    /// Whether the two are one record, not merely equal.
    #[must_use]
    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    #[cfg(test)]
    pub(crate) fn defects(&self) -> &defects::Defects {
        &self.0.defect
    }

    /// For a test that a record is freed: where its attributes are, or `None`
    /// once it has been, without keeping it.
    #[cfg(test)]
    pub(crate) fn watch(&self) -> impl Fn() -> Option<*const RouteAttrs> + use<> {
        let weak = Arc::downgrade(&self.0);
        move || weak.upgrade().map(|record| &raw const record.attrs)
    }
}

impl PartialEq for AttrRecord {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other) || self.attrs() == other.attrs()
    }
}

/// The attributes' own `Debug`.
impl std::fmt::Debug for AttrRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.attrs().fmt(f)
    }
}

/// What a stored record could wrongly allow, for the mutants that show the
/// tests would see it: nothing outside test builds has these.
#[cfg(test)]
pub(crate) mod defects {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::route::RouteAttrs;

    /// Changes made to a record after it was stored.
    #[derive(Default)]
    pub(crate) struct Defects {
        edited: OnceLock<RouteAttrs>,
        stale: AtomicBool,
    }

    impl Defects {
        pub(super) fn edited(&self) -> Option<&RouteAttrs> {
            self.edited.get()
        }

        /// `Mutant::RecordEditedInPlace`. A record can be edited once: whether
        /// it was.
        pub(crate) fn edit(&self, attrs: RouteAttrs) -> bool {
            self.edited.set(attrs).is_ok()
        }

        /// `Mutant::StalenessInRecord`.
        pub(crate) fn mark_stale(&self) {
            self.stale.store(true, Ordering::Relaxed);
        }

        pub(crate) fn is_stale(&self) -> bool {
            self.stale.load(Ordering::Relaxed)
        }
    }
}

/// Whether two sets of attributes may share a record: only when every field
/// is equal.
fn same(a: &RouteAttrs, b: &RouteAttrs) -> bool {
    #[cfg(test)]
    if let Some(field) = crate::mutants::record_key_ignores() {
        return without(a, field) == without(b, field);
    }
    a == b
}

fn hash(hasher: &ahash::RandomState, attrs: &RouteAttrs) -> u64 {
    #[cfg(test)]
    if let Some(field) = crate::mutants::record_key_ignores() {
        return hasher.hash_one(without(attrs, field));
    }
    hasher.hash_one(attrs)
}

/// `attrs` with one field made the same as in any other, as a key without it
/// would compare them.
#[cfg(test)]
fn without(attrs: &RouteAttrs, field: crate::mutants::AttrField) -> RouteAttrs {
    use crate::mutants::AttrField;
    let mut attrs = attrs.clone();
    match field {
        AttrField::Origin => attrs.origin = ironbgp_types::Origin::Igp,
        AttrField::AsPath => attrs.as_path = Arc::default(),
        AttrField::NextHop => attrs.next_hop = None,
        AttrField::LocalPref => attrs.local_pref = None,
        AttrField::Med => attrs.med = None,
        AttrField::PeerType => attrs.peer_type = ironbgp_types::PeerType::Local,
        AttrField::PeerBgpId => attrs.peer_bgp_id = None,
        AttrField::Rare => attrs.rare = None,
        AttrField::Staleness => unreachable!("a record holds no staleness"),
    }
    attrs
}

/// A record in a [`RecordTable`], and how many routes use it.
struct Counted {
    record: AttrRecord,
    routes: usize,
}

/// One record per distinct set of attributes, for routes that are stored one
/// by one and stay until they are replaced or withdrawn.
///
/// The caller reports both ends of a route's stay: [`intern`](Self::intern)
/// as it is stored and [`release`](Self::release) with the record it had when
/// it leaves. A record is forgotten with the last route that uses it, in the
/// same call, so the table never holds a record no route has, and there is no
/// sweep: what a call costs depends neither on the size of the table nor on
/// how many routes share the record. Whoever still reads the record (a
/// snapshot of a table) keeps it alive, not known, until it lets go.
///
/// On a [`GrowingTable`], so no call moves more than a segment (ADR-071).
#[derive(Default)]
pub struct RecordTable {
    records: GrowingTable<Counted>,
    hasher: ahash::RandomState,
    /// The routes of all records together.
    routes: usize,
}

impl RecordTable {
    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The record equal to `attrs`, for one more route, and whether the table
    /// had it. A new one is made of what `prepare` makes of `attrs`: the same
    /// attributes, perhaps with parts shared more widely. One hash, and one
    /// more search if the record is new.
    ///
    /// To replace a route, intern the new attributes before releasing the old
    /// record: if they are equal, the record is not freed and made again.
    pub fn intern(
        &mut self,
        attrs: RouteAttrs,
        prepare: impl FnOnce(RouteAttrs) -> RouteAttrs,
    ) -> (AttrRecord, bool) {
        self.routes += 1;
        let hash = hash(&self.hasher, &attrs);
        if let Some(held) = self
            .records
            .find_mut(hash, |held| same(held.record.attrs(), &attrs))
        {
            held.routes += 1;
            return (held.record.clone(), true);
        }
        let prepared = prepare(attrs);
        debug_assert_eq!(self::hash(&self.hasher, &prepared), hash, "prepared alike");
        let record = AttrRecord::new(prepared);
        let Self {
            records, hasher, ..
        } = self;
        records.insert_new(
            hash,
            Counted {
                record: record.clone(),
                routes: 1,
            },
            |held| self::hash(hasher, held.record.attrs()),
        );
        (record, false)
    }

    /// One route no longer uses `record`, which [`intern`](Self::intern) gave
    /// for it. Forgets the record if it was the last. One hash and a search.
    pub fn release(&mut self, record: &AttrRecord) {
        let hash = hash(&self.hasher, record.attrs());
        let is_it = |held: &Counted| held.record.ptr_eq(record);
        let found = self.records.find_mut(hash, is_it);
        debug_assert!(
            found.is_some() || active(Mutant::RecordFreedWhileUsed),
            "a stored route's record is not in the table"
        );
        let Some(held) = found else {
            return;
        };
        held.routes -= 1;
        let unused = held.routes == 0 || active(Mutant::RecordFreedWhileUsed);
        self.routes -= 1;
        if unused && !active(Mutant::RecordNeverFreed) {
            self.records.remove(hash, is_it);
        }
    }

    /// Distinct records held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether no record is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Routes interned and not released: as many as the caller stores. O(1).
    #[must_use]
    pub fn routes(&self) -> usize {
        self.routes
    }

    /// Whether `route` reads its attributes from the record this table holds
    /// for their value, as every route stored through it must. For
    /// consistency checks ([`invariants`](crate::invariants)).
    #[must_use]
    pub fn holds<A: IpAddress>(&self, route: RouteRef<'_, A>) -> bool {
        self.holds_attrs(route.attrs())
    }

    pub(crate) fn holds_attrs(&self, attrs: &RouteAttrs) -> bool {
        self.records
            .find(hash(&self.hasher, attrs), |held| {
                std::ptr::eq(held.record.attrs(), attrs)
            })
            .is_some()
    }

    /// Checks every record against its value and the routes counted: O(table).
    ///
    /// # Errors
    ///
    /// What does not match.
    pub fn consistency(&self) -> Result<(), String> {
        let mut routes = 0;
        for held in self.records.iter() {
            if held.routes == 0 {
                return Err(format!("no route uses {:?}", held.record));
            }
            if !self.holds_attrs(held.record.attrs()) {
                return Err(format!("not found by its value: {:?}", held.record));
            }
            routes += held.routes;
        }
        if routes == self.routes {
            Ok(())
        } else {
            Err(format!(
                "{routes} routes by record, {} counted",
                self.routes
            ))
        }
    }
}

/// One record per distinct set of attributes among routes handled together.
///
/// Drop it when they are done: it holds a reference to each record it made.
#[derive(Default)]
pub struct RecordSet {
    /// The last record given out: the routes of an UPDATE mostly repeat it,
    /// and comparing it costs no hash.
    last: Option<AttrRecord>,
    /// Every record, once there have been two. Most sets never have, and one
    /// is made for each UPDATE, so until then not even the hasher is.
    all: Option<(GrowingTable<AttrRecord>, ahash::RandomState)>,
}

impl RecordSet {
    /// An empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The record equal to `attrs`: one given out before, or a new one.
    pub fn share(&mut self, attrs: RouteAttrs) -> AttrRecord {
        let Some(last) = &self.last else {
            return self.last.insert(AttrRecord::new(attrs)).clone();
        };
        if same(last.attrs(), &attrs) {
            return last.clone();
        }
        let (records, hasher) = self.all.get_or_insert_with(|| {
            let hasher = ahash::RandomState::new();
            let mut records = GrowingTable::new();
            let hash = hash(&hasher, last.attrs());
            records.insert_new(hash, last.clone(), |r: &AttrRecord| {
                self::hash(&hasher, r.attrs())
            });
            (records, hasher)
        });
        let hash = hash(hasher, &attrs);
        let record = if let Some(held) = records.find(hash, |r| same(r.attrs(), &attrs)) {
            held.clone()
        } else {
            records
                .insert_new(hash, AttrRecord::new(attrs), |r| {
                    self::hash(hasher, r.attrs())
                })
                .clone()
        };
        self.last = Some(record.clone());
        record
    }
}
