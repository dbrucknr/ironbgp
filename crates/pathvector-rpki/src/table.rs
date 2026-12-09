//! ROA validity cache — RFC 6811 §2 Route Origin Validation, built on
//! [`routemap::RouteMap`].
//!
//! `RouteMap` gives a single-winner longest-prefix-match (`longest_match`) and
//! an exact-prefix index (`get`/`insert`/`remove`). RFC 6811 needs something
//! subtly different: it must consider **every** ROA whose prefix covers the
//! announced prefix at any length ≤ the announced length, not just the most
//! specific one — a *less specific* ROA can validate an announcement even
//! when the most specific covering ROA does not. `RouteMap` alone doesn't
//! hand back that whole set in one call, but it composes correctly:
//!
//! 1. **Fast `NotFound` short-circuit** — `longest_match_entry` on the
//!    announced prefix's base address. If this returns `None`, there is
//!    provably no covering ROA at *any* length (LPM guarantees: if the
//!    best/longest match doesn't exist, no shorter match exists either) →
//!    return `NotFound` immediately.
//! 2. **Slow path — only when step 1 found something** — walk candidate ROA
//!    prefix lengths from the announced length down to 0, calling `get` (exact
//!    match) at each length. Each hit yields a `Vec<RoaEntry>` (multiple ROAs
//!    can share one exact prefix — different max-lengths/ASNs); check each
//!    for `(asn == origin_asn && prefix_len <= max_len)`.
//!
//! See `crates/pathvector-rpki/README.md` for a note on a possible future
//! `routemap` API (`covering_matches`) that would let step 2 collapse to a
//! single trie walk instead of a sequence of `get()` calls — tracked as a
//! follow-up, not required for this to be correct.

use std::{
    collections::HashMap,
    net::{Ipv4Addr, Ipv6Addr},
};

use ipnetx::{interfaces::IpAddress, prefix::IpPrefix};
use routemap::RouteMap;

use crate::{error::RecordConflict, pdu::Pdu, vrp::Vrp};

/// RFC 6811 §2 origin validation state for a `(prefix, origin AS)` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoaValidity {
    /// A covering ROA authorizes this exact origin AS for this prefix length.
    Valid,
    /// At least one covering ROA exists, but none authorize this origin AS
    /// and prefix length combination.
    Invalid,
    /// No ROA covers this prefix at all.
    NotFound,
}

/// One Route Origin Authorization: the origin AS and maximum prefix length
/// it's allowed to announce, for the exact prefix it's stored under in the
/// table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RoaEntry {
    max_len: u8,
    asn: u32,
}

impl<A: IpAddress> From<Vrp<A>> for RoaEntry {
    fn from(vrp: Vrp<A>) -> Self {
        Self {
            max_len: vrp.max_len(),
            asn: vrp.asn(),
        }
    }
}

/// One address family's ROA table.
struct FamilyTable<A: IpAddress>(RouteMap<A, Vec<RoaEntry>>);

impl<A: IpAddress> FamilyTable<A> {
    fn new() -> Self {
        Self(RouteMap::new())
    }

    /// Whether this exact {prefix, length, max length, ASN} is held.
    fn contains(&self, vrp: Vrp<A>) -> bool {
        self.0
            .get(vrp.prefix())
            .is_some_and(|entries| entries.contains(&RoaEntry::from(vrp)))
    }

    /// Adds one ROA. Returns `false`, changing nothing, if it was already
    /// held: a record is held at most once, so one withdrawal removes it.
    fn insert(&mut self, vrp: Vrp<A>) -> bool {
        let (prefix, entry) = (vrp.prefix(), RoaEntry::from(vrp));
        let mut entries = self.0.get(prefix).cloned().unwrap_or_default();
        if entries.contains(&entry) {
            return false;
        }
        entries.push(entry);
        self.0.insert(prefix, entries);
        true
    }

    /// Removes one ROA. Returns `false`, changing nothing, if it was not held.
    /// If it was the last entry at that exact prefix, removes the `RouteMap`
    /// node entirely rather than leaving an empty `Vec` behind (an
    /// empty-but-present node would make the fast `NotFound` short-circuit in
    /// `validate` incorrectly see "some coverage" via `longest_match_entry`).
    fn remove(&mut self, vrp: Vrp<A>) -> bool {
        let (prefix, entry) = (vrp.prefix(), RoaEntry::from(vrp));
        let Some(mut entries) = self.0.get(prefix).cloned() else {
            return false;
        };
        let held = entries.len();
        entries.retain(|e| *e != entry);
        if entries.len() == held {
            return false;
        }
        if entries.is_empty() {
            self.0.remove(prefix);
        } else {
            self.0.insert(prefix, entries);
        }
        true
    }

    fn len(&self) -> usize {
        self.0.iter().map(|(_, entries)| entries.len()).sum()
    }

    /// RFC 6811 §2, composed from `RouteMap` primitives — see module docs.
    fn validate(&self, prefix: A, prefix_len: u8, origin_asn: u32) -> RoaValidity {
        // Fast path: `longest_match_entry` finds the most specific *registered*
        // prefix containing `prefix`'s address, at *any* length — including
        // lengths longer (more specific) than `prefix_len`, which are not
        // "covering" in RFC 6811's sense (a covering ROA must have
        // `mask <= prefix_len`). So this can only be trusted in the `None`
        // direction: if nothing in the trie contains the address at all, then
        // nothing can cover it at any shorter length either. A `Some` result
        // does NOT mean a covering ROA exists — it might be more specific
        // than our query — so we still must walk ancestors to confirm.
        if self.0.longest_match_entry(prefix).is_none() {
            return RoaValidity::NotFound;
        }
        let mut saw_covering = false;
        for len in (0..=prefix_len).rev() {
            let Ok(ancestor) = IpPrefix::new(prefix, len) else {
                continue;
            };
            if let Some(entries) = self.0.get(ancestor) {
                saw_covering = true;
                // RFC 6811 §2: "no valid Route can have an Origin ASN of
                // zero [AS0] ... no Route can be Matched by a VRP whose ASN
                // is zero" — excluded explicitly here (not just relied upon
                // as "no real VRP has ASN 0") because `origin_asn == 0` is
                // also this crate's sentinel for the "NONE" Route Origin ASN
                // (a terminal `AS_SET` — see `RoaValidityCondition`), which
                // per the same section "cannot be Matched by any VRP".
                if entries
                    .iter()
                    .any(|e| e.asn != 0 && e.asn == origin_asn && prefix_len <= e.max_len)
                {
                    return RoaValidity::Valid;
                }
            }
        }
        if saw_covering {
            RoaValidity::Invalid
        } else {
            RoaValidity::NotFound
        }
    }
}

/// One decoded VRP change: announce or withdraw one `(prefix, max_len, asn)`.
///
/// Staging works on these instead of raw PDUs, so a staged delta can only
/// ever contain prefix changes — and, through [`Vrp`], only legal ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VrpOp {
    announce: bool,
    vrp: FamilyVrp,
}

/// The identity of a record: RFC 8210 §12's {Prefix, Len, Max-Len, ASN}.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FamilyVrp {
    V4(Vrp<Ipv4Addr>),
    V6(Vrp<Ipv6Addr>),
}

impl std::fmt::Display for FamilyVrp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn record<A: IpAddress + std::fmt::Display>(
            f: &mut std::fmt::Formatter<'_>,
            vrp: Vrp<A>,
        ) -> std::fmt::Result {
            write!(
                f,
                "{}/{} max length {} AS{}",
                vrp.prefix().ip(),
                vrp.prefix().mask(),
                vrp.max_len(),
                vrp.asn()
            )
        }
        match *self {
            Self::V4(vrp) => record(f, vrp),
            Self::V6(vrp) => record(f, vrp),
        }
    }
}

impl VrpOp {
    /// The change a Prefix PDU describes; `None` for any other PDU.
    pub(crate) fn from_pdu(pdu: &Pdu) -> Option<Self> {
        match *pdu {
            Pdu::Ipv4Prefix { flags, vrp } => Some(Self {
                announce: flags.announce,
                vrp: FamilyVrp::V4(vrp),
            }),
            Pdu::Ipv6Prefix { flags, vrp } => Some(Self {
                announce: flags.announce,
                vrp: FamilyVrp::V6(vrp),
            }),
            _ => None,
        }
    }

    /// The record the change is about, for diagnostics.
    pub(crate) fn record(&self) -> impl std::fmt::Display + use<> {
        self.vrp
    }
}

/// The net effect of an incremental (Serial Query) update: for every record it
/// has mentioned, whether that record is held afterwards.
///
/// Keeping the net effect, not the list of PDUs, is what makes each PDU
/// checkable as it arrives, and bounds memory by the number of distinct
/// records however often the cache repeats them.
#[derive(Default)]
pub(crate) struct ChangeSet(HashMap<FamilyVrp, bool>);

impl ChangeSet {
    /// Adds one change. `installed` answers whether the set the update is
    /// relative to holds a record; it is asked only about records the update
    /// has not mentioned yet.
    ///
    /// # Errors
    ///
    /// [`RecordConflict`] if the change announces a record that is held, or
    /// withdraws one that is not, at this point of the update. Nothing is
    /// recorded.
    pub(crate) fn record(
        &mut self,
        op: VrpOp,
        installed: impl FnOnce(VrpOp) -> bool,
    ) -> Result<(), RecordConflict> {
        let held = self
            .0
            .get(&op.vrp)
            .copied()
            .unwrap_or_else(|| installed(op));
        match (op.announce, held) {
            (true, true) => Err(RecordConflict::DuplicateAnnouncement),
            (false, false) => Err(RecordConflict::UnknownWithdrawal),
            _ => {
                self.0.insert(op.vrp, op.announce);
                Ok(())
            }
        }
    }

    /// How many distinct records the update has mentioned.
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// The changes to apply to the installed set, in no particular order:
    /// there is at most one per record.
    pub(crate) fn into_ops(self) -> impl Iterator<Item = VrpOp> {
        self.0
            .into_iter()
            .map(|(vrp, announce)| VrpOp { announce, vrp })
    }
}

/// A complete VRP set built off to the side — no locks, invisible to
/// validation until [`RoaTable::install`] swaps it in. Used to stage a full
/// (Reset Query) load.
pub(crate) struct Snapshot {
    v4: FamilyTable<Ipv4Addr>,
    v6: FamilyTable<Ipv6Addr>,
    /// Records added: kept, because counting the tables walks them.
    len: usize,
}

impl Snapshot {
    pub(crate) fn new() -> Self {
        Self {
            v4: FamilyTable::new(),
            v6: FamilyTable::new(),
            len: 0,
        }
    }

    /// How many records it holds.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Adds one record of a Reset Query response.
    ///
    /// # Errors
    ///
    /// [`RecordConflict`] for a repeated announcement, or for any withdrawal:
    /// the response may only announce (RFC 8210 §5.5).
    pub(crate) fn add(&mut self, op: VrpOp) -> Result<(), RecordConflict> {
        if op.announce {
            let added = match op.vrp {
                FamilyVrp::V4(vrp) => self.v4.insert(vrp),
                FamilyVrp::V6(vrp) => self.v6.insert(vrp),
            };
            if added {
                self.len += 1;
                Ok(())
            } else {
                Err(RecordConflict::DuplicateAnnouncement)
            }
        } else {
            let announced = match op.vrp {
                FamilyVrp::V4(vrp) => self.v4.contains(vrp),
                FamilyVrp::V6(vrp) => self.v6.contains(vrp),
            };
            Err(if announced {
                RecordConflict::WithdrawalInResetResponse
            } else {
                RecordConflict::UnknownWithdrawal
            })
        }
    }
}

/// Combined IPv4 + IPv6 ROA cache. Uses interior mutability so an
/// [`crate::RtrHandle`] can hand out cheap `Arc` clones while the RTR client
/// task applies incremental diffs from the wire.
pub struct RoaTable {
    v4: std::sync::RwLock<FamilyTable<Ipv4Addr>>,
    v6: std::sync::RwLock<FamilyTable<Ipv6Addr>>,
}

impl RoaTable {
    pub(crate) fn new() -> Self {
        Self {
            v4: std::sync::RwLock::new(FamilyTable::new()),
            v6: std::sync::RwLock::new(FamilyTable::new()),
        }
    }

    /// # Panics
    ///
    /// Panics only if the internal table lock is poisoned (a prior holder
    /// panicked while holding it) — not an expected runtime condition.
    #[must_use]
    pub fn validate_v4(&self, prefix: Ipv4Addr, prefix_len: u8, origin_asn: u32) -> RoaValidity {
        self.v4
            .read()
            .unwrap()
            .validate(prefix, prefix_len, origin_asn)
    }

    /// # Panics
    ///
    /// Panics only if the internal table lock is poisoned (a prior holder
    /// panicked while holding it) — not an expected runtime condition.
    #[must_use]
    pub fn validate_v6(&self, prefix: Ipv6Addr, prefix_len: u8, origin_asn: u32) -> RoaValidity {
        self.v6
            .read()
            .unwrap()
            .validate(prefix, prefix_len, origin_asn)
    }

    /// Total ROA entry count across both address families.
    ///
    /// # Panics
    ///
    /// Panics only if an internal table lock is poisoned (a prior holder
    /// panicked while holding it) — not an expected runtime condition.
    #[must_use]
    pub fn len(&self) -> usize {
        self.v4.read().unwrap().len() + self.v6.read().unwrap().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Applies one Prefix PDU's announce/withdraw to the table. No-ops for
    /// any other `Pdu` variant (the client only calls this for
    /// `Pdu::Ipv4Prefix`/`Pdu::Ipv6Prefix`, but taking the whole enum keeps
    /// the call site in `client.rs` a single match-free line).
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn apply_prefix_pdu(&self, pdu: &Pdu) {
        if let Some(op) = VrpOp::from_pdu(pdu) {
            self.apply_delta([op]);
        }
    }

    /// Replaces the whole VRP set with `snapshot` in O(1): both family locks
    /// are taken (always v4 then v6) and the trees swapped, so a validation
    /// sees either the old set or the new one — never a mixture, and never a
    /// partially loaded one.
    ///
    /// The previous trees are *returned*, not dropped here: freeing a
    /// 500 000-VRP tree is O(size), and doing it while the write guards are
    /// held would block validation for that long. The caller drops the
    /// [`Retired`] value once no lock is held.
    #[must_use = "drop the retired trees after releasing locks, not while holding them"]
    pub(crate) fn install(&self, snapshot: Snapshot) -> Retired {
        let mut v4 = self.v4.write().unwrap();
        let mut v6 = self.v6.write().unwrap();
        Retired {
            v4: std::mem::replace(&mut *v4, snapshot.v4),
            v6: std::mem::replace(&mut *v6, snapshot.v6),
        }
    }

    /// Whether the installed set holds the record `op` is about.
    pub(crate) fn contains(&self, op: VrpOp) -> bool {
        match op.vrp {
            FamilyVrp::V4(vrp) => self.v4.read().unwrap().contains(vrp),
            FamilyVrp::V6(vrp) => self.v6.read().unwrap().contains(vrp),
        }
    }

    /// Applies a staged change set in order under both family locks, so a
    /// concurrent validation sees either none of it or all of it. The lock
    /// hold is O(number of changes); a typical RPKI serial-to-serial delta is
    /// a few hundred to a few thousand VRPs.
    pub(crate) fn apply_delta(&self, ops: impl IntoIterator<Item = VrpOp>) {
        let mut v4 = self.v4.write().unwrap();
        let mut v6 = self.v6.write().unwrap();
        for op in ops {
            match op.vrp {
                FamilyVrp::V4(vrp) => apply_flagged(&mut v4, vrp, op.announce),
                FamilyVrp::V6(vrp) => apply_flagged(&mut v6, vrp, op.announce),
            }
        }
    }

    /// Removes all ROA data in O(1), returning the old trees for the caller
    /// to drop once no lock is held (see [`RoaTable::install`]).
    #[must_use = "drop the retired trees after releasing locks, not while holding them"]
    pub(crate) fn take_all(&self) -> Retired {
        self.install(Snapshot::new())
    }

    /// Clears all ROA data. The old trees are freed after the table locks
    /// are released.
    #[cfg(test)]
    pub(crate) fn clear(&self) {
        drop(self.take_all());
    }
}

/// The previous generation's trees, swapped out of the table so their
/// destruction (O(size)) happens outside any lock.
pub(crate) struct Retired {
    // Held only so that dropping `Retired` drops them.
    #[allow(dead_code)]
    v4: FamilyTable<Ipv4Addr>,
    #[allow(dead_code)]
    v6: FamilyTable<Ipv6Addr>,
}

impl Retired {
    #[cfg(test)]
    fn len(&self) -> usize {
        self.v4.len() + self.v6.len()
    }
}

/// Applies a change that has already been judged (see [`ChangeSet`]): one that
/// finds the table as it asks for it to be is fine.
fn apply_flagged<A: IpAddress>(table: &mut FamilyTable<A>, vrp: Vrp<A>, announce: bool) {
    let _changed = if announce {
        table.insert(vrp)
    } else {
        table.remove(vrp)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p4(s: &str) -> IpPrefix<Ipv4Addr> {
        s.parse().unwrap()
    }

    fn p6(s: &str) -> IpPrefix<Ipv6Addr> {
        s.parse().unwrap()
    }

    fn vrp<A: IpAddress>(prefix: IpPrefix<A>, entry: RoaEntry) -> Vrp<A> {
        Vrp::new(prefix.ip(), prefix.mask(), entry.max_len, entry.asn).unwrap()
    }

    // ── FamilyTable ──────────────────────────────────────────────────────

    #[test]
    fn empty_table_is_not_found() {
        let t: FamilyTable<Ipv4Addr> = FamilyTable::new();
        assert_eq!(
            t.validate("192.0.2.1".parse().unwrap(), 24, 65001),
            RoaValidity::NotFound
        );
    }

    #[test]
    fn exact_match_is_valid() {
        let mut t: FamilyTable<Ipv4Addr> = FamilyTable::new();
        t.insert(vrp(
            p4("192.0.2.0/24"),
            RoaEntry {
                max_len: 24,
                asn: 65001,
            },
        ));
        assert_eq!(
            t.validate("192.0.2.1".parse().unwrap(), 24, 65001),
            RoaValidity::Valid
        );
    }

    #[test]
    fn exceeds_max_len_is_invalid() {
        let mut t: FamilyTable<Ipv4Addr> = FamilyTable::new();
        t.insert(vrp(
            p4("192.0.2.0/24"),
            RoaEntry {
                max_len: 24,
                asn: 65001,
            },
        ));
        // Announcing a /25 under a ROA whose max_len is /24.
        assert_eq!(
            t.validate("192.0.2.0".parse().unwrap(), 25, 65001),
            RoaValidity::Invalid
        );
    }

    #[test]
    fn asn_mismatch_is_invalid() {
        let mut t: FamilyTable<Ipv4Addr> = FamilyTable::new();
        t.insert(vrp(
            p4("192.0.2.0/24"),
            RoaEntry {
                max_len: 24,
                asn: 65001,
            },
        ));
        assert_eq!(
            t.validate("192.0.2.1".parse().unwrap(), 24, 65002),
            RoaValidity::Invalid
        );
    }

    #[test]
    fn disjoint_prefix_is_not_found() {
        let mut t: FamilyTable<Ipv4Addr> = FamilyTable::new();
        t.insert(vrp(
            p4("192.0.2.0/24"),
            RoaEntry {
                max_len: 24,
                asn: 65001,
            },
        ));
        assert_eq!(
            t.validate("198.51.100.1".parse().unwrap(), 24, 65001),
            RoaValidity::NotFound
        );
    }

    #[test]
    fn less_specific_roa_can_validate_when_more_specific_does_not() {
        // ROA at /16 authorizes AS 65001 up to /24; ROA at /24 (a subset)
        // authorizes only AS 65002. Announcing the exact /24 under AS 65001
        // must find the /16 ROA even though the /24 ROA doesn't match.
        let mut t: FamilyTable<Ipv4Addr> = FamilyTable::new();
        t.insert(vrp(
            p4("10.0.0.0/16"),
            RoaEntry {
                max_len: 24,
                asn: 65001,
            },
        ));
        t.insert(vrp(
            p4("10.0.5.0/24"),
            RoaEntry {
                max_len: 24,
                asn: 65002,
            },
        ));
        assert_eq!(
            t.validate("10.0.5.1".parse().unwrap(), 24, 65001),
            RoaValidity::Valid
        );
    }

    #[test]
    fn multiple_overlapping_roas_no_match_is_invalid_not_not_found() {
        let mut t: FamilyTable<Ipv4Addr> = FamilyTable::new();
        t.insert(vrp(
            p4("10.0.0.0/16"),
            RoaEntry {
                max_len: 24,
                asn: 65001,
            },
        ));
        t.insert(vrp(
            p4("10.0.5.0/24"),
            RoaEntry {
                max_len: 24,
                asn: 65002,
            },
        ));
        assert_eq!(
            t.validate("10.0.5.1".parse().unwrap(), 24, 65003),
            RoaValidity::Invalid
        );
    }

    #[test]
    fn multiple_roas_at_same_prefix_any_match_wins() {
        let mut t: FamilyTable<Ipv4Addr> = FamilyTable::new();
        t.insert(vrp(
            p4("192.0.2.0/24"),
            RoaEntry {
                max_len: 24,
                asn: 65001,
            },
        ));
        t.insert(vrp(
            p4("192.0.2.0/24"),
            RoaEntry {
                max_len: 24,
                asn: 65002,
            },
        ));
        assert_eq!(
            t.validate("192.0.2.1".parse().unwrap(), 24, 65002),
            RoaValidity::Valid
        );
    }

    #[test]
    fn insert_then_withdraw_returns_to_not_found() {
        let mut t: FamilyTable<Ipv4Addr> = FamilyTable::new();
        let entry = RoaEntry {
            max_len: 24,
            asn: 65001,
        };
        t.insert(vrp(p4("192.0.2.0/24"), entry));
        t.remove(vrp(p4("192.0.2.0/24"), entry));
        assert_eq!(
            t.validate("192.0.2.1".parse().unwrap(), 24, 65001),
            RoaValidity::NotFound
        );
    }

    /// A record is held at most once, so one withdrawal removes it, and both
    /// mutations say whether they changed anything.
    #[test]
    fn duplicate_insert_dedupes() {
        let mut t: FamilyTable<Ipv4Addr> = FamilyTable::new();
        let entry = RoaEntry {
            max_len: 24,
            asn: 65001,
        };
        assert!(t.insert(vrp(p4("192.0.2.0/24"), entry)));
        assert!(!t.insert(vrp(p4("192.0.2.0/24"), entry)));
        assert_eq!(t.len(), 1);
        assert!(t.remove(vrp(p4("192.0.2.0/24"), entry)));
        assert!(!t.remove(vrp(p4("192.0.2.0/24"), entry)));
        assert_eq!(t.len(), 0);
        assert_eq!(
            t.validate("192.0.2.1".parse().unwrap(), 24, 65001),
            RoaValidity::NotFound
        );
    }

    #[test]
    fn withdraw_of_one_of_several_leaves_others_intact() {
        let mut t: FamilyTable<Ipv4Addr> = FamilyTable::new();
        let a = RoaEntry {
            max_len: 24,
            asn: 65001,
        };
        let b = RoaEntry {
            max_len: 24,
            asn: 65002,
        };
        t.insert(vrp(p4("192.0.2.0/24"), a));
        t.insert(vrp(p4("192.0.2.0/24"), b));
        t.remove(vrp(p4("192.0.2.0/24"), a));
        assert_eq!(
            t.validate("192.0.2.1".parse().unwrap(), 24, 65001),
            RoaValidity::Invalid // a is gone, but the prefix still has coverage from b
        );
        assert_eq!(
            t.validate("192.0.2.1".parse().unwrap(), 24, 65002),
            RoaValidity::Valid
        );
    }

    // ── IPv6 equivalents ─────────────────────────────────────────────────

    #[test]
    fn v6_exact_match_is_valid() {
        let mut t: FamilyTable<Ipv6Addr> = FamilyTable::new();
        t.insert(vrp(
            p6("2001:db8::/32"),
            RoaEntry {
                max_len: 32,
                asn: 65001,
            },
        ));
        assert_eq!(
            t.validate("2001:db8::1".parse().unwrap(), 32, 65001),
            RoaValidity::Valid
        );
    }

    #[test]
    fn v6_exceeds_max_len_is_invalid() {
        let mut t: FamilyTable<Ipv6Addr> = FamilyTable::new();
        t.insert(vrp(
            p6("2001:db8::/32"),
            RoaEntry {
                max_len: 32,
                asn: 65001,
            },
        ));
        assert_eq!(
            t.validate("2001:db8::".parse().unwrap(), 48, 65001),
            RoaValidity::Invalid
        );
    }

    #[test]
    fn v6_disjoint_is_not_found() {
        let mut t: FamilyTable<Ipv6Addr> = FamilyTable::new();
        t.insert(vrp(
            p6("2001:db8::/32"),
            RoaEntry {
                max_len: 32,
                asn: 65001,
            },
        ));
        assert_eq!(
            t.validate("2001:db9::1".parse().unwrap(), 32, 65001),
            RoaValidity::NotFound
        );
    }

    // ── RoaTable (combined v4/v6, apply_prefix_pdu, serial) ─────────────

    #[test]
    fn roa_table_dispatches_v4_and_v6_independently() {
        let table = RoaTable::new();
        table.apply_prefix_pdu(&Pdu::announce_v4(
            "192.0.2.0".parse().unwrap(),
            24,
            24,
            65001,
        ));
        table.apply_prefix_pdu(&Pdu::announce_v6(
            "2001:db8::".parse().unwrap(),
            32,
            32,
            65002,
        ));
        assert_eq!(
            table.validate_v4("192.0.2.1".parse().unwrap(), 24, 65001),
            RoaValidity::Valid
        );
        assert_eq!(
            table.validate_v6("2001:db8::1".parse().unwrap(), 32, 65002),
            RoaValidity::Valid
        );
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn roa_table_withdraw_via_pdu() {
        let table = RoaTable::new();
        let announce = Pdu::announce_v4("192.0.2.0".parse().unwrap(), 24, 24, 65001);
        table.apply_prefix_pdu(&announce);
        let withdraw = Pdu::announce_v4("192.0.2.0".parse().unwrap(), 24, 24, 65001).withdrawn();
        table.apply_prefix_pdu(&withdraw);
        assert_eq!(
            table.validate_v4("192.0.2.1".parse().unwrap(), 24, 65001),
            RoaValidity::NotFound
        );
        assert!(table.is_empty());
    }

    /// `install` hands the previous generation back instead of freeing it
    /// under the write locks (O(size) otherwise), and the new generation is
    /// what validation sees.
    #[test]
    fn install_returns_the_previous_generation_for_deferred_drop() {
        let table = RoaTable::new();
        for asn in [65001, 65002] {
            let prefix = Ipv4Addr::new(192, 0, 2, 0);
            table.apply_prefix_pdu(&Pdu::announce_v4(prefix, 24, 24, asn));
        }
        let mut snap = Snapshot::new();
        snap.add(
            VrpOp::from_pdu(&Pdu::announce_v6(
                "2001:db8::".parse().unwrap(),
                32,
                32,
                65009,
            ))
            .unwrap(),
        )
        .unwrap();
        let retired = table.install(snap);
        assert_eq!(retired.len(), 2);
        assert_eq!(table.len(), 1);
        assert_eq!(table.take_all().len(), 1);
        assert!(table.is_empty());
    }

    #[test]
    fn roa_table_clear_removes_data() {
        let table = RoaTable::new();
        table.apply_prefix_pdu(&Pdu::announce_v4(
            "192.0.2.0".parse().unwrap(),
            24,
            24,
            65001,
        ));
        table.clear();
        assert!(table.is_empty());
    }

    /// Memory one staged record costs, for sizing `max_answer_records`
    /// (ADR-077). Linux only (reads `/proc/self/statm`). Not a pass/fail test —
    /// run with
    /// `cargo test --release -p pathvector-rpki -- --ignored --nocapture staged_memory`.
    #[test]
    #[ignore = "measurement, not an assertion"]
    #[cfg(target_os = "linux")]
    fn staged_memory_report() {
        fn resident() -> usize {
            let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
            let pages: usize = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
            pages * 4096
        }
        const N: u32 = 1_000_000;
        let ops = |base: u32| {
            (0..N).map(move |i| {
                VrpOp::from_pdu(&Pdu::announce_v4(
                    Ipv4Addr::from((base + i) << 8),
                    24,
                    24,
                    64_512 + (i % 1000),
                ))
                .unwrap()
            })
        };

        let before = resident();
        let mut snapshot = Snapshot::new();
        for op in ops(0x0A_0000) {
            snapshot.add(op).unwrap();
        }
        let full = resident() - before;
        println!(
            "full load: {N} records, {full} bytes resident, {} bytes per record",
            full / N as usize
        );

        let installed = RoaTable::new();
        let before = resident();
        let mut changes = ChangeSet::default();
        for op in ops(0x2A_0000) {
            changes.record(op, |op| installed.contains(op)).unwrap();
        }
        let delta = resident() - before;
        println!(
            "update: {N} records, {delta} bytes resident, {} bytes per record",
            delta / N as usize
        );
        drop((snapshot, changes));
    }

    /// Cost of staging vs applying records directly (issue #88's performance
    /// question). Not a pass/fail test — run with
    /// `cargo test --release -p pathvector-rpki -- --ignored --nocapture staging_cost`.
    #[test]
    #[ignore = "measurement, not an assertion"]
    fn staging_cost_report() {
        use std::time::Instant;

        fn pdus(n: u32, base: u32) -> Vec<Pdu> {
            (0..n)
                .map(|i| {
                    Pdu::announce_v4(Ipv4Addr::from((base + i) << 8), 24, 24, 64_512 + (i % 1000))
                })
                .collect()
        }
        let full = pdus(500_000, 0x0A_0000);
        let delta = pdus(20_000, 0x2A_0000);

        // Before: every Prefix PDU applied to the live table as it arrived.
        let live = RoaTable::new();
        let t = Instant::now();
        for p in &full {
            live.apply_prefix_pdu(p);
        }
        println!(
            "direct apply   500k VRPs (old behaviour): {:?}",
            t.elapsed()
        );

        // After: build a private snapshot, then swap it in.
        let staged_target = RoaTable::new();
        let t = Instant::now();
        let mut snap = Snapshot::new();
        for p in &full {
            snap.add(VrpOp::from_pdu(p).unwrap()).unwrap();
        }
        let build = t.elapsed();
        let t = Instant::now();
        let retired = staged_target.install(snap);
        println!(
            "stage+install  500k VRPs over an empty table: build {build:?}, install (both locks held) {:?}",
            t.elapsed()
        );
        drop(retired);

        // The full-reload path replaces an already-populated table: the
        // locks must be held only for the swap, not for freeing the old
        // trees.
        let mut replacement = Snapshot::new();
        for p in &full {
            replacement.add(VrpOp::from_pdu(p).unwrap()).unwrap();
        }
        let t = Instant::now();
        let retired = staged_target.install(replacement);
        let held = t.elapsed();
        let t = Instant::now();
        drop(retired);
        println!(
            "replace populated 500k table: locks held {held:?}; old trees freed afterwards, lock-free: {:?}",
            t.elapsed()
        );

        // Incremental: a 20k-record update is staged (one installed-table
        // lookup per record) without the write locks, then applied under them.
        let ops: Vec<VrpOp> = delta.iter().map(|p| VrpOp::from_pdu(p).unwrap()).collect();
        let t = Instant::now();
        let mut changes = ChangeSet::default();
        for &op in &ops {
            changes.record(op, |op| staged_target.contains(op)).unwrap();
        }
        println!(
            "stage          20k ops against a 500k table: {:?}",
            t.elapsed()
        );
        let t = Instant::now();
        staged_target.apply_delta(changes.into_ops());
        println!(
            "apply_delta    20k ops on a 500k table (both locks held): {:?}",
            t.elapsed()
        );
        println!("VrpOp size: {} bytes", std::mem::size_of::<VrpOp>());
    }

    #[test]
    fn non_prefix_pdu_is_a_no_op() {
        let table = RoaTable::new();
        table.apply_prefix_pdu(&Pdu::ResetQuery);
        assert!(table.is_empty());
    }
}

#[cfg(test)]
mod prop_tests {
    use proptest::prelude::*;

    use super::*;

    fn vrp(prefix: IpPrefix<Ipv4Addr>, entry: RoaEntry) -> Vrp<Ipv4Addr> {
        Vrp::new(prefix.ip(), prefix.mask(), entry.max_len, entry.asn).unwrap()
    }

    #[derive(Debug, Clone)]
    enum Op {
        Insert(IpPrefix<Ipv4Addr>, RoaEntry),
        Remove(IpPrefix<Ipv4Addr>, RoaEntry),
    }

    fn arb_prefix() -> impl Strategy<Value = IpPrefix<Ipv4Addr>> {
        (any::<u32>(), 0u8..=32)
            .prop_map(|(addr, len)| IpPrefix::new(Ipv4Addr::from(addr), len).unwrap().masked())
    }

    /// A record a cache could legally send: `prefix_len <= max_len <= 32`.
    fn arb_record() -> impl Strategy<Value = (IpPrefix<Ipv4Addr>, RoaEntry)> {
        arb_prefix().prop_flat_map(|prefix| {
            (Just(prefix), prefix.mask()..=32, 1u32..=10)
                .prop_map(|(prefix, max_len, asn)| (prefix, RoaEntry { max_len, asn }))
        })
    }

    fn arb_op() -> impl Strategy<Value = Op> {
        prop_oneof![
            arb_record().prop_map(|(p, e)| Op::Insert(p, e)),
            arb_record().prop_map(|(p, e)| Op::Remove(p, e)),
        ]
    }

    /// Naive reference model: a flat `Vec` of `(prefix, entry)`, validated by
    /// linear scan. Differential-tested against the `routemap`-backed
    /// `FamilyTable` to catch bugs in the short-circuit + ancestor-walk
    /// composition.
    fn naive_validate(
        entries: &[(IpPrefix<Ipv4Addr>, RoaEntry)],
        addr: Ipv4Addr,
        prefix_len: u8,
        origin_asn: u32,
    ) -> RoaValidity {
        let addr_prefix = IpPrefix::new(addr, prefix_len).unwrap();
        let covering: Vec<_> = entries
            .iter()
            .filter(|(p, _)| p.contains(addr) && p.mask() <= prefix_len)
            .collect();
        let _ = addr_prefix;
        if covering.is_empty() {
            return RoaValidity::NotFound;
        }
        if covering
            .iter()
            .any(|(_, e)| e.asn == origin_asn && prefix_len <= e.max_len)
        {
            RoaValidity::Valid
        } else {
            RoaValidity::Invalid
        }
    }

    /// A universe small enough that sequences collide: 2 prefixes, 2 max
    /// lengths, 2 origins.
    fn small_record() -> impl Strategy<Value = (u8, u8, u32)> {
        (0u8..2, 24u8..26, 65001u32..65003)
    }

    fn small_op(record: (u8, u8, u32), announce: bool) -> VrpOp {
        let (net, max_len, asn) = record;
        let pdu = Pdu::announce_v4(Ipv4Addr::new(10, 0, net, 0), 24, max_len, asn);
        let pdu = if announce { pdu } else { pdu.withdrawn() };
        VrpOp::from_pdu(&pdu).unwrap()
    }

    proptest! {
        /// RFC 8210 §12 against a set as the model: in an update, announcing a
        /// member is a duplicate and withdrawing a non-member is unknown;
        /// everything else changes the set. A refused change changes nothing,
        /// and applying the recorded changes to the installed set yields the
        /// model.
        #[test]
        fn change_set_agrees_with_a_set_model(
            installed in prop::collection::hash_set(small_record(), 0..8),
            ops in prop::collection::vec((small_record(), any::<bool>()), 0..40),
        ) {
            let table = RoaTable::new();
            table.apply_delta(installed.iter().map(|&r| small_op(r, true)));
            let mut model = installed.clone();
            let mut changes = ChangeSet::default();

            for &(record, announce) in &ops {
                let expected = match (announce, model.contains(&record)) {
                    (true, true) => Err(RecordConflict::DuplicateAnnouncement),
                    (false, false) => Err(RecordConflict::UnknownWithdrawal),
                    (true, false) => {
                        model.insert(record);
                        Ok(())
                    }
                    (false, true) => {
                        model.remove(&record);
                        Ok(())
                    }
                };
                let got = changes.record(small_op(record, announce), |op| table.contains(op));
                prop_assert_eq!(got, expected);
            }

            table.apply_delta(changes.into_ops());
            prop_assert_eq!(table.len(), model.len());
            for record in model {
                prop_assert!(table.contains(small_op(record, true)));
            }
        }

        /// The same for a full load, where nothing may be withdrawn (§5.5).
        #[test]
        fn snapshot_agrees_with_a_set_model(
            ops in prop::collection::vec((small_record(), any::<bool>()), 0..20),
        ) {
            let mut snapshot = Snapshot::new();
            let mut model = std::collections::HashSet::new();
            for &(record, announce) in &ops {
                let expected = match (announce, model.contains(&record)) {
                    (true, false) => {
                        model.insert(record);
                        Ok(())
                    }
                    (true, true) => Err(RecordConflict::DuplicateAnnouncement),
                    (false, false) => Err(RecordConflict::UnknownWithdrawal),
                    (false, true) => Err(RecordConflict::WithdrawalInResetResponse),
                };
                prop_assert_eq!(snapshot.add(small_op(record, announce)), expected);
            }
            let table = RoaTable::new();
            drop(table.install(snapshot));
            prop_assert_eq!(table.len(), model.len());
        }

        #[test]
        fn family_table_agrees_with_naive_model(
            ops in prop::collection::vec(arb_op(), 0..50),
            query_addr in any::<u32>(),
            query_len in 0u8..=32,
            query_asn in 1u32..=10,
        ) {
            let mut table: FamilyTable<Ipv4Addr> = FamilyTable::new();
            let mut naive: Vec<(IpPrefix<Ipv4Addr>, RoaEntry)> = Vec::new();

            for op in &ops {
                match op {
                    Op::Insert(p, e) => {
                        let new = !naive.contains(&(*p, *e));
                        prop_assert_eq!(table.insert(vrp(*p, *e)), new);
                        if new {
                            naive.push((*p, *e));
                        }
                    }
                    Op::Remove(p, e) => {
                        let held = naive.contains(&(*p, *e));
                        prop_assert_eq!(table.remove(vrp(*p, *e)), held);
                        naive.retain(|(np, ne)| !(np == p && ne == e));
                    }
                }
            }

            let query_addr = Ipv4Addr::from(query_addr);
            let expected = naive_validate(&naive, query_addr, query_len, query_asn);
            let actual = table.validate(query_addr, query_len, query_asn);
            prop_assert_eq!(actual, expected);
        }
    }
}
