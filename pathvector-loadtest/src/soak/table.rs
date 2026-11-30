//! Downstream truth: what a peer should hold against what it was sent.
//!
//! An [`ObservedTable`] is built only from UPDATEs read off the wire, and is
//! emptied when the session is lost. An [`ExpectedTable`] comes from the
//! workload's own model and RFC 4271, never from asking the daemon. A prefix
//! the peer should hold and does not is *missing*; one it holds and should not
//! is *stale*; one with other attributes is *wrong*.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    net::Ipv4Addr,
    time::{Duration, Instant},
};

use super::wire::{Prefix, SeenAttrs, Segment, Update};

/// What an optional attribute is allowed to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Must not be sent.
    Absent,
    Exactly(u32),
    /// Sending it is a MAY: absent, or this value.
    AbsentOr(u32),
}

impl Rule {
    fn allows(self, seen: Option<u32>) -> bool {
        match self {
            Self::Absent => seen.is_none(),
            Self::Exactly(v) => seen == Some(v),
            Self::AbsentOr(v) => seen.is_none() || seen == Some(v),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalPrefRule {
    /// RFC 4271 §5.1.5: MUST NOT be sent to an external peer.
    Absent,
    /// A value was set, and must arrive.
    Exactly(u32),
    /// RFC 4271 §5.1.5 says it SHALL be included toward internal peers. The
    /// daemon omits it when nothing set one (`RFC_AUDIT.md`, tracked in
    /// #231), so its absence is counted separately instead of failing every
    /// route.
    KnownGap,
}

/// One route a peer should hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub origin: u8,
    /// The `AS_SEQUENCE`; empty for an empty `AS_PATH`.
    pub as_path: Vec<u32>,
    pub next_hop: Ipv4Addr,
    pub med: Rule,
    pub local_pref: LocalPrefRule,
    /// Sorted.
    pub communities: Vec<u32>,
    /// Sorted.
    pub large_communities: Vec<[u32; 3]>,
    /// Sorted.
    pub extended_communities: Vec<[u8; 8]>,
}

impl Expected {
    /// Why `seen` is not this route, if it is not.
    #[must_use]
    pub fn mismatch(&self, seen: &SeenAttrs) -> Option<String> {
        let path = if self.as_path.is_empty() {
            Vec::new()
        } else {
            vec![Segment {
                kind: 2,
                asns: self.as_path.clone(),
            }]
        };
        let mut wrong = Vec::new();
        if seen.origin != Some(self.origin) {
            wrong.push(format!("ORIGIN {:?} != {}", seen.origin, self.origin));
        }
        if seen.as_path.as_ref() != Some(&path) {
            wrong.push(format!("AS_PATH {:?} != {:?}", seen.as_path, self.as_path));
        }
        if seen.next_hop != Some(self.next_hop) {
            wrong.push(format!("NEXT_HOP {:?} != {}", seen.next_hop, self.next_hop));
        }
        if !self.med.allows(seen.med) {
            wrong.push(format!("MED {:?} not {:?}", seen.med, self.med));
        }
        let local_pref_ok = match self.local_pref {
            LocalPrefRule::Absent => seen.local_pref.is_none(),
            LocalPrefRule::Exactly(v) => seen.local_pref == Some(v),
            LocalPrefRule::KnownGap => true,
        };
        if !local_pref_ok {
            wrong.push(format!(
                "LOCAL_PREF {:?} not {:?}",
                seen.local_pref, self.local_pref
            ));
        }
        if seen.communities != self.communities {
            wrong.push(format!(
                "COMMUNITIES {:x?} != {:x?}",
                seen.communities, self.communities
            ));
        }
        if seen.large_communities != self.large_communities {
            let only = |a: &[[u32; 3]], b: &[[u32; 3]]| a.iter().find(|x| !b.contains(x)).copied();
            wrong.push(format!(
                "LARGE_COMMUNITIES: {} seen, {} expected; first only seen {:?}, first only \
                 expected {:?}",
                seen.large_communities.len(),
                self.large_communities.len(),
                only(&seen.large_communities, &self.large_communities),
                only(&self.large_communities, &seen.large_communities),
            ));
        }
        if seen.extended_communities != self.extended_communities {
            wrong.push(format!(
                "EXTENDED_COMMUNITIES {:x?} != {:x?}",
                seen.extended_communities, self.extended_communities
            ));
        }
        if !seen.other.is_empty() {
            wrong.push(format!("unexpected attribute types {:?}", seen.other));
        }
        (!wrong.is_empty()).then(|| wrong.join("; "))
    }
}

pub type ExpectedTable = BTreeMap<Prefix, Expected>;

#[derive(Debug, Clone)]
struct Held {
    attrs: SeenAttrs,
    /// When the route took its current form.
    since: Instant,
}

/// A peer's table as the wire built it.
#[derive(Debug, Default)]
pub struct ObservedTable {
    routes: BTreeMap<Prefix, Held>,
    removed_at: HashMap<Prefix, Instant>,
    /// The last two times each prefix was announced on this session (latest
    /// last), kept across withdrawals: what a
    /// `MinRouteAdvertisementIntervalTimer` counts from.
    announced_at: HashMap<Prefix, [Option<Instant>; 2]>,
    /// Advertisements someone is waiting for, stamped as they arrive, so that
    /// a verdict never depends on when it is looked at.
    owed: HashMap<Prefix, Owed>,
    /// Prefixes this peer must never be sent, not even briefly.
    forbidden: BTreeSet<Prefix>,
    forbidden_seen: BTreeSet<Prefix>,
    /// Every prefix ever received, to prove an export-reject peer got none.
    announced_total: u64,
}

#[derive(Debug)]
struct Owed {
    want: Expected,
    arrived: Option<Instant>,
    replaced: Option<Replaced>,
    released: Option<Instant>,
}

/// What a change replaces, and the span in which the daemon may still send it
/// because the change has not reached it yet.
#[derive(Debug, Clone)]
pub struct Replaced {
    pub old: Expected,
    pub from: Instant,
    pub until: Instant,
}

/// How a table differs from what it should be.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Diff {
    pub missing: Vec<Prefix>,
    pub stale: Vec<Prefix>,
    pub wrong: Vec<(Prefix, String)>,
}

impl Diff {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.stale.is_empty() && self.wrong.is_empty()
    }

    /// A few examples of each kind, for a failure message.
    #[must_use]
    pub fn summary(&self) -> String {
        fn head<T: std::fmt::Debug>(v: &[T]) -> String {
            format!("{:?}", &v[..v.len().min(3)])
        }
        format!(
            "{} missing {}, {} stale {}, {} wrong {}",
            self.missing.len(),
            head(&self.missing),
            self.stale.len(),
            head(&self.stale),
            self.wrong.len(),
            head(&self.wrong),
        )
    }
}

impl ObservedTable {
    pub fn forbid(&mut self, prefixes: impl IntoIterator<Item = Prefix>) {
        self.forbidden.extend(prefixes);
    }

    #[must_use]
    pub fn forbidden_seen(&self) -> Vec<Prefix> {
        self.forbidden_seen.iter().copied().collect()
    }

    #[must_use]
    pub fn announced_total(&self) -> u64 {
        self.announced_total
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.routes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// Applies one UPDATE received at `at`.
    pub fn apply(&mut self, update: &Update, at: Instant) {
        for p in &update.withdrawn {
            if self.routes.remove(p).is_some() {
                self.removed_at.insert(*p, at);
            }
        }
        for p in &update.nlri {
            if let Some(owed) = self.owed.get_mut(p)
                && owed.arrived.is_none()
            {
                if owed.want.mismatch(&update.attrs).is_none() {
                    owed.arrived = Some(at);
                } else if owed.replaced.as_ref().is_some_and(|r| {
                    (r.from..=r.until).contains(&at) && r.old.mismatch(&update.attrs).is_none()
                }) {
                    owed.released = Some(at);
                }
            }
            self.announced_total += 1;
            let times = self.announced_at.entry(*p).or_default();
            *times = [times[1], Some(at)];
            if self.forbidden.contains(p) {
                self.forbidden_seen.insert(*p);
            }
            match self.routes.get(p) {
                // A repeat of what we hold does not restart its clock.
                Some(held) if held.attrs == update.attrs => {}
                _ => {
                    self.routes.insert(
                        *p,
                        Held {
                            attrs: update.attrs.clone(),
                            since: at,
                        },
                    );
                }
            }
        }
    }

    /// The session is gone, and with it everything it had delivered.
    pub fn clear(&mut self, at: Instant) {
        self.announced_at.clear();
        for (p, _) in std::mem::take(&mut self.routes) {
            self.removed_at.insert(p, at);
        }
    }

    /// Starts watching for `prefix` to be advertised as `want`. What is
    /// already held counts from when it was received. With `replaced`, also
    /// watches for the old value being sent once more.
    pub fn owe(&mut self, prefix: Prefix, want: &Expected, replaced: Option<Replaced>) {
        let released = replaced.as_ref().and_then(|r| self.released(prefix, r));
        let arrived = self
            .routes
            .get(&prefix)
            .filter(|held| want.mismatch(&held.attrs).is_none())
            .map(|held| held.since);
        self.owed.insert(
            prefix,
            Owed {
                want: want.clone(),
                arrived,
                replaced,
                released,
            },
        );
    }

    /// When the advertisement owed for `prefix` first arrived, even if it has
    /// been replaced or the session lost since.
    #[must_use]
    pub fn arrived(&self, prefix: Prefix) -> Option<Instant> {
        self.owed.get(&prefix).and_then(|o| o.arrived)
    }

    /// Stops watching for `prefix`.
    pub fn settle_debt(&mut self, prefix: Prefix) {
        self.owed.remove(&prefix);
    }

    /// When the old value of a replacement was sent again within its span, if
    /// it is still what is held.
    #[must_use]
    pub fn released(&self, prefix: Prefix, replaced: &Replaced) -> Option<Instant> {
        let held = self.routes.get(&prefix)?;
        if replaced.old.mismatch(&held.attrs).is_some() {
            return None;
        }
        self.announced_before(prefix, replaced.until)
            .filter(|&at| at >= replaced.from)
    }

    /// When the owed advertisement's old value was released, if it was.
    #[must_use]
    pub fn owed_release(&self, prefix: Prefix) -> Option<Instant> {
        self.owed.get(&prefix).and_then(|o| o.released)
    }

    /// When `prefix` was last announced on this session before `time`.
    #[must_use]
    pub fn announced_before(&self, prefix: Prefix, time: Instant) -> Option<Instant> {
        self.announced_at
            .get(&prefix)?
            .iter()
            .rev()
            .flatten()
            .copied()
            .find(|&at| at < time)
    }

    #[must_use]
    pub fn diff(&self, expected: &ExpectedTable) -> Diff {
        let mut d = Diff::default();
        for (p, want) in expected {
            match self.routes.get(p) {
                None => d.missing.push(*p),
                Some(held) => {
                    if let Some(why) = want.mismatch(&held.attrs) {
                        d.wrong.push((*p, why));
                    }
                }
            }
        }
        d.stale = self
            .routes
            .keys()
            .filter(|p| !expected.contains_key(p))
            .copied()
            .collect();
        d
    }

    /// How long after `issued_at` the table came to hold `want` for `prefix`
    /// (`None`: to hold nothing). `None` if it still does not.
    #[must_use]
    pub fn latency(
        &self,
        prefix: Prefix,
        want: Option<&Expected>,
        issued_at: Instant,
    ) -> Option<Duration> {
        let reached_at = match (want, self.routes.get(&prefix)) {
            (Some(want), Some(held)) if want.mismatch(&held.attrs).is_none() => Some(held.since),
            (None, None) => self.removed_at.get(&prefix).copied().or(Some(issued_at)),
            _ => None,
        }?;
        Some(reached_at.saturating_duration_since(issued_at))
    }

    /// Of the routes where `LOCAL_PREF` is owed but known to be omitted, how
    /// many lack it and how many carry it.
    #[must_use]
    pub fn local_pref_gap(&self, expected: &ExpectedTable) -> (u64, u64) {
        let mut missing = 0;
        let mut present = 0;
        for (p, want) in expected {
            if want.local_pref != LocalPrefRule::KnownGap {
                continue;
            }
            match self.routes.get(p) {
                Some(h) if h.attrs.local_pref.is_some() => present += 1,
                Some(_) => missing += 1,
                None => {}
            }
        }
        (missing, present)
    }
}

/// What one step changed in what a peer should hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Announce,
    Modify,
    Withdraw,
}

#[must_use]
pub fn changes(before: &ExpectedTable, after: &ExpectedTable) -> Vec<(Prefix, ChangeKind)> {
    let mut out = Vec::new();
    for (p, want) in after {
        match before.get(p) {
            None => out.push((*p, ChangeKind::Announce)),
            Some(old) if old != want => out.push((*p, ChangeKind::Modify)),
            Some(_) => {}
        }
    }
    out.extend(
        before
            .keys()
            .filter(|p| !after.contains_key(p))
            .map(|p| (*p, ChangeKind::Withdraw)),
    );
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn p(n: u8) -> Prefix {
        Prefix::new(Ipv4Addr::new(10, 0, n, 0), 24)
    }

    pub(crate) fn want() -> Expected {
        Expected {
            origin: 0,
            as_path: vec![64500, 64501],
            next_hop: Ipv4Addr::LOCALHOST,
            med: Rule::Absent,
            local_pref: LocalPrefRule::Absent,
            communities: vec![1],
            large_communities: Vec::new(),
            extended_communities: Vec::new(),
        }
    }

    /// The attributes that satisfy [`want`].
    fn good() -> SeenAttrs {
        SeenAttrs {
            origin: Some(0),
            as_path: Some(vec![Segment {
                kind: 2,
                asns: vec![64500, 64501],
            }]),
            next_hop: Some(Ipv4Addr::LOCALHOST),
            communities: vec![1],
            ..SeenAttrs::default()
        }
    }

    fn announce(attrs: SeenAttrs, prefixes: &[Prefix]) -> Update {
        Update {
            attrs,
            nlri: prefixes.to_vec(),
            ..Update::default()
        }
    }

    fn expected(prefixes: &[Prefix]) -> ExpectedTable {
        prefixes.iter().map(|p| (*p, want())).collect()
    }

    #[test]
    fn a_matching_table_has_no_difference() {
        let mut t = ObservedTable::default();
        t.apply(&announce(good(), &[p(1), p(2)]), Instant::now());
        assert!(t.diff(&expected(&[p(1), p(2)])).is_empty());
    }

    #[test]
    fn an_injected_missing_route_is_reported_missing() {
        let mut t = ObservedTable::default();
        t.apply(&announce(good(), &[p(1)]), Instant::now());
        let d = t.diff(&expected(&[p(1), p(2)]));
        assert_eq!(
            (d.missing, d.stale.len(), d.wrong.len()),
            (vec![p(2)], 0, 0)
        );
    }

    #[test]
    fn an_injected_stale_route_is_reported_stale() {
        let mut t = ObservedTable::default();
        t.apply(&announce(good(), &[p(1), p(9)]), Instant::now());
        let d = t.diff(&expected(&[p(1)]));
        assert_eq!(
            (d.stale, d.missing.len(), d.wrong.len()),
            (vec![p(9)], 0, 0)
        );
    }

    /// Each attribute the expectation covers, altered alone, is caught.
    #[test]
    fn every_altered_attribute_is_reported_wrong() {
        type Alter = fn(&mut SeenAttrs);
        let alterations: [(&str, Alter); 9] = [
            ("ORIGIN", |a| a.origin = Some(2)),
            ("AS_PATH", |a| a.as_path = Some(Vec::new())),
            ("NEXT_HOP", |a| {
                a.next_hop = Some(Ipv4Addr::new(192, 0, 2, 9));
            }),
            // RFC 4271 §5.1.4: a received MED MUST NOT reach another AS.
            ("MED", |a| a.med = Some(5)),
            // RFC 4271 §5.1.5: LOCAL_PREF MUST NOT reach an external peer.
            ("LOCAL_PREF", |a| a.local_pref = Some(100)),
            ("COMMUNITIES", |a| a.communities.clear()),
            ("LARGE_COMMUNITIES", |a| a.large_communities.push([1, 2, 3])),
            ("EXTENDED_COMMUNITIES", |a| {
                a.extended_communities.push([0; 8]);
            }),
            ("unexpected", |a| a.other.push(9)),
        ];
        for (name, alter) in alterations {
            let mut attrs = good();
            alter(&mut attrs);
            let mut t = ObservedTable::default();
            t.apply(&announce(attrs, &[p(1)]), Instant::now());
            let d = t.diff(&expected(&[p(1)]));
            assert_eq!(d.wrong.len(), 1, "{name}");
            assert!(d.wrong[0].1.contains(name), "{name}: {}", d.wrong[0].1);
        }
    }

    #[test]
    fn a_late_route_has_the_latency_of_its_arrival() {
        let t0 = Instant::now();
        let mut t = ObservedTable::default();
        assert_eq!(t.latency(p(1), Some(&want()), t0), None, "not there yet");
        t.apply(&announce(good(), &[p(1)]), t0 + Duration::from_secs(12));
        assert_eq!(
            t.latency(p(1), Some(&want()), t0),
            Some(Duration::from_secs(12))
        );
        // A later identical UPDATE does not make it look later still.
        t.apply(&announce(good(), &[p(1)]), t0 + Duration::from_secs(60));
        assert_eq!(
            t.latency(p(1), Some(&want()), t0),
            Some(Duration::from_secs(12))
        );
    }

    #[test]
    fn a_late_withdrawal_has_the_latency_of_the_withdrawal() {
        let t0 = Instant::now();
        let mut t = ObservedTable::default();
        t.apply(&announce(good(), &[p(1)]), t0);
        let issued = t0 + Duration::from_secs(1);
        assert_eq!(t.latency(p(1), None, issued), None, "still held");
        t.apply(
            &Update {
                withdrawn: vec![p(1)],
                ..Update::default()
            },
            issued + Duration::from_secs(20),
        );
        assert_eq!(t.latency(p(1), None, issued), Some(Duration::from_secs(20)));
    }

    /// An announcement that answers a change must not look like the one the
    /// rate limit counts from.
    #[test]
    fn the_previous_announcement_is_found_behind_a_new_one() {
        let t0 = Instant::now();
        let issued = t0 + Duration::from_secs(5);
        let mut t = ObservedTable::default();
        t.apply(&announce(good(), &[p(1)]), t0);
        t.apply(&announce(good(), &[p(2)]), issued + Duration::from_secs(1));
        assert_eq!(t.announced_before(p(2), issued), None);
        t.apply(&announce(good(), &[p(1)]), issued + Duration::from_secs(1));
        assert_eq!(t.announced_before(p(1), issued), Some(t0));
        t.clear(issued);
        assert_eq!(t.announced_before(p(1), issued), None);
    }

    #[test]
    fn an_owed_arrival_keeps_its_time_whatever_happens_after() {
        let t0 = Instant::now();
        let mut t = ObservedTable::default();
        t.owe(p(1), &want(), None);
        assert_eq!(t.arrived(p(1)), None);
        let at = t0 + Duration::from_secs(3);
        t.apply(&announce(good(), &[p(1)]), at);
        t.apply(&announce(good(), &[p(1)]), at + Duration::from_secs(9));
        let mut other = good();
        other.origin = Some(2);
        t.apply(&announce(other, &[p(1)]), at + Duration::from_secs(10));
        t.clear(at + Duration::from_secs(11));
        assert_eq!(t.arrived(p(1)), Some(at));
        t.settle_debt(p(1));
        assert_eq!(t.arrived(p(1)), None);
    }

    #[test]
    fn losing_the_session_empties_the_table() {
        let t0 = Instant::now();
        let mut t = ObservedTable::default();
        t.apply(&announce(good(), &[p(1), p(2)]), t0);
        t.clear(t0);
        assert!(t.is_empty());
        assert_eq!(t.diff(&expected(&[p(1)])).missing, vec![p(1)]);
    }

    /// A route that must never be sent is remembered even once withdrawn.
    #[test]
    fn a_forbidden_route_is_remembered_after_it_is_withdrawn() {
        let mut t = ObservedTable::default();
        t.forbid([p(7)]);
        t.apply(&announce(good(), &[p(7)]), Instant::now());
        t.apply(
            &Update {
                withdrawn: vec![p(7)],
                ..Update::default()
            },
            Instant::now(),
        );
        assert!(t.diff(&ExpectedTable::new()).is_empty());
        assert_eq!(t.forbidden_seen(), vec![p(7)]);
    }

    #[test]
    fn the_known_local_pref_gap_is_counted_not_hidden() {
        let mut e = expected(&[p(1), p(2)]);
        for w in e.values_mut() {
            w.local_pref = LocalPrefRule::KnownGap;
        }
        let mut t = ObservedTable::default();
        t.apply(&announce(good(), &[p(1)]), Instant::now());
        let mut with = good();
        with.local_pref = Some(100);
        t.apply(&announce(with, &[p(2)]), Instant::now());
        assert!(t.diff(&e).is_empty());
        assert_eq!(t.local_pref_gap(&e), (1, 1));
    }

    #[test]
    fn changes_name_announced_modified_and_withdrawn_prefixes() {
        let before = expected(&[p(1), p(2)]);
        let mut after = expected(&[p(2), p(3)]);
        after.get_mut(&p(2)).unwrap().origin = 2;
        assert_eq!(
            changes(&before, &after),
            vec![
                (p(2), ChangeKind::Modify),
                (p(3), ChangeKind::Announce),
                (p(1), ChangeKind::Withdraw)
            ]
        );
    }
}
