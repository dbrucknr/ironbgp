//! Deliberate defects, for negative controls: a test switches one on for its
//! own thread and shows that the checks it relies on then fail. Only test
//! builds of this crate can switch one on.

/// A defect a negative control can switch on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Mutant {
    /// An evaluation made while the oracle is out of sync with the cached
    /// tokens is not recorded, so a change undone before the next
    /// `reresolve` leaves the prefix as it was evaluated.
    NoDirtyMarking,
    /// A next hop that changes again while its dependents are being walked
    /// keeps its cursor: the prefixes already walked are not run again.
    ChangeDuringWalkKeepsCursor,
    /// A next hop's first token is read without the generation check, and
    /// cached as if read at the generation the cache describes.
    TokenReadOutsideGenerationCheck,
    /// A growing table never splits a segment, so it grows as one `hashbrown`
    /// table, moving every entry in the insert that finds it full (ADR-071).
    GrowAllAtOnce,
    /// A growing table's split leaves the directory naming the old segment
    /// for the entries it moved to the new one (ADR-071).
    SplitLeavesDirectory,
    /// `LocRib::withdraw_peer_from` looks only at the prefixes it is told,
    /// and never at every prefix (ADR-071).
    WithdrawPeerTrustsLikely,
    /// `LocRib::insert` asks whether the prefix is already linked to the new
    /// candidate's next hop after storing the candidate, so the candidate
    /// finds itself and a next hop new to the prefix is never linked (#522).
    LinkCheckSeesNewCandidate,
    /// `LocRib::insert` replacing a candidate through another next hop
    /// leaves the prefix linked to the old one (#522).
    ReplaceKeepsOldNextHopLink,
    /// An Adj-RIB-Out's attribute sets are matched ignoring one field, so
    /// routes that differ only in it share one set (ADR-084).
    InternKeyIgnores(AttrField),
    /// An Adj-RIB-Out keeps an attribute set once no stored route uses it
    /// (ADR-084).
    AttrSetsNeverFreed,
    /// An Adj-RIB-Out's attribute sets are kept in one `hashbrown` table,
    /// which moves every set when it grows (ADR-084, ADR-071).
    AttrSetsInOneTable,
    /// `prepare_outbound` makes the eBGP `AS_PATH` again for every route,
    /// even one with the same path as the route before it, as before #509.
    EbgpPathEveryRoute,
    /// The Loc-RIB looks a prefix up again where it already holds its entry:
    /// `get_or_insert_with` finds it, then looks it up mutably, and
    /// selection after an insert or a withdrawal looks it up once more, as
    /// before #522.
    PrefixLookedUpAgain,
    /// An Adj-RIB-Out owes the withdrawal of a route the peer may hold stale
    /// even once a route for the prefix is stored again (#703): it looks at
    /// the stale routes first.
    StaleShadowsRoute,
    /// An Adj-RIB-Out takes the peer to hold a route it may hold stale even
    /// after End-of-RIB swept it (#703 review).
    StaleHeldPastWindow,
    /// An `UnsentIndex` drops a time taken over a whole subtree when a change
    /// passes through, instead of handing it to the nodes below (ADR-101).
    UnsentCapNotPassedDown,
    /// An `UnsentIndex` forgets that part of a route has been waiting longer
    /// than the rest (ADR-101).
    UnsentPartForgotten,
    /// A peer slot is freed at any candidate's removal, not the last, so a
    /// new peer can be given an index candidates still name (ADR-105).
    PeerSlotFreedWhileHeld,
    /// Selection compares candidates by a stand-in address made from their
    /// peer index, so the final tie-breaker follows index order, not peer
    /// address (ADR-105).
    SelectionComparesIndices,
    /// `LocRib::insert` does not watch a locally originated route's next
    /// hop, as #506 step 3 proposed (ADR-106).
    LocalRoutesNotWatched,
    /// Attribute records are matched ignoring one field, so routes that
    /// differ only in it share one record (ADR-113).
    RecordKeyIgnores(AttrField),
    /// An Adj-RIB-In given another route for a prefix writes the attributes
    /// into the record it has, which other routes share (ADR-113).
    RecordEditedInPlace,
    /// Marking a route stale marks its record (ADR-113).
    StalenessInRecord,
    /// A Loc-RIB candidate made from a stale route is not stale (ADR-113).
    CandidateNotStale,
    /// A record table forgets a record when any route lets go of it, not the
    /// last (ADR-113).
    RecordFreedWhileUsed,
    /// A record table keeps a record once its last route is gone (ADR-113).
    RecordNeverFreed,
}

/// A field of an Adj-RIB-Out's attribute set or, but for the last, of an
/// attribute record: for [`Mutant::InternKeyIgnores`] and
/// [`Mutant::RecordKeyIgnores`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum AttrField {
    Origin,
    AsPath,
    NextHop,
    LocalPref,
    Med,
    PeerType,
    PeerBgpId,
    Rare,
    Staleness,
}

/// The field [`Mutant::InternKeyIgnores`] leaves out, if it is on.
#[cfg(test)]
pub(crate) fn intern_key_ignores() -> Option<AttrField> {
    ACTIVE.with(|a| match a.get() {
        Some(Mutant::InternKeyIgnores(field)) => Some(field),
        _ => None,
    })
}

/// The field [`Mutant::RecordKeyIgnores`] leaves out, if it is on.
#[cfg(test)]
pub(crate) fn record_key_ignores() -> Option<AttrField> {
    ACTIVE.with(|a| match a.get() {
        Some(Mutant::RecordKeyIgnores(field)) => Some(field),
        _ => None,
    })
}

#[cfg(test)]
thread_local! {
    static ACTIVE: std::cell::Cell<Option<Mutant>> = const { std::cell::Cell::new(None) };
}

/// Whether `mutant` is on for this thread.
#[cfg(test)]
pub(crate) fn active(mutant: Mutant) -> bool {
    ACTIVE.with(|a| a.get() == Some(mutant))
}

/// Whether `mutant` is on: never, outside this crate's tests.
#[cfg(not(test))]
#[inline]
pub(crate) fn active(_: Mutant) -> bool {
    false
}

/// Switches `mutant` on for this thread until the guard is dropped.
#[cfg(test)]
pub(crate) fn activate(mutant: Mutant) -> Guard {
    ACTIVE.with(|a| a.set(Some(mutant)));
    Guard
}

/// See [`activate`].
#[cfg(test)]
pub(crate) struct Guard;

#[cfg(test)]
impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.with(|a| a.set(None));
    }
}
