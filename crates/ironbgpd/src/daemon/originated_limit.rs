//! The limit on originated routes (ADR-093, #621): how many routes of each
//! family the management API may have originated at once.
//!
//! Past it an origination is refused whole, before anything is written or
//! applied, so every route already originated stays. Without it, a table
//! that keeps growing meets the receiving router's maximum-prefix limit or
//! this host's memory, and either removes every originated route at once.
//!
//! # Why a request claims its routes
//!
//! A batch is checked whole and then applied in many holds of the state lock
//! (ADR-064), and a single change with a store waits for a flush between its
//! check and its apply (ADR-088). Other changes are applied in between. So a
//! request registers a [`Claim`] on its prefixes when it is checked, and holds
//! it until it has ended. What is compared with the limit is
//!
//! > the routes originated now, plus the *slots* every claim still holds,
//! > plus the routes the request would add.
//!
//! A claim's slots are the routes it may yet add to the count:
//!
//! - when it is checked, one for each distinct prefix that is not originated;
//! - an entry applied that adds a route gives its slot up: the route is in
//!   the count from then on;
//! - a withdrawal of a prefix the claim has still to apply gives it one more.
//!   Its entry was a replacement and will now add a route, and the place the
//!   withdrawal freed must not be given to another request meanwhile;
//! - a claim dropped (the request ended, was refused or was cut off) gives up
//!   what is left.
//!
//! So slots never fall short of what a claim can still add, the sum never
//! exceeds the limit, and neither does the count, whatever the interleaving.
//! The sum can overstate: two requests in flight that both add one prefix hold
//! a slot each. Near the limit such a request can be refused where it would
//! just have fitted; it succeeds when sent again.
//!
//! Every step is made under the state lock (a read hold is enough to check:
//! nothing is originated or withdrawn during it) except the drop, which only
//! lowers the sum. The mutex inside is for the readers and the drop, and is
//! held for no longer than one step.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use super::{DaemonState, rib_snapshot::RibSnapshot};
use crate::config::{DEFAULT_ORIGINATED_ROUTES_WARN_PERCENT, DaemonConfig};
use crate::originated_store::Key;
use crate::route_log::SUMMARY_INTERVAL;

/// Each family's index in the arrays here, `afi` label and setting.
const FAMILIES: [(&str, &str); 2] = [
    ("ipv4", "max_originated_routes_v4"),
    ("ipv6", "max_originated_routes_v6"),
];

fn family(key: &Key) -> usize {
    usize::from(key.is_v6())
}

/// The limits, and the claims of the requests in flight.
#[derive(Debug)]
pub(crate) struct OriginatedLimit {
    /// `None`: no limit.
    max: [Option<usize>; 2],
    /// [`Self::near_limit`] from this percentage of a limit on.
    warn_percent: u8,
    claims: Mutex<Claims>,
    /// Routes originated now, for readers that must not take the state lock
    /// (`/readyz`).
    originated: [AtomicUsize; 2],
    /// New routes refused since the last log line.
    refused: [AtomicU64; 2],
    said: Mutex<Said>,
}

#[derive(Debug, Default)]
struct Claims {
    next: u64,
    claims: Vec<Claimed>,
}

/// One request's claim.
#[derive(Debug)]
struct Claimed {
    id: u64,
    /// Every entry's prefix, sorted, with its place in the request
    /// ([`crate::originated_store::index`]).
    index: Arc<[(Key, u32)]>,
    /// How much of `index` has been looked up.
    judged: usize,
    /// Entries applied, from the first in request order.
    applied: usize,
    /// The routes it may yet add to each family's count.
    slots: [usize; 2],
    /// Accepted: its slots count against other requests. While a request is
    /// still being checked they do not, so that one that will be refused
    /// cannot crowd out another.
    admitted: bool,
}

/// What [`OriginatedLimit::log_changes`] last said.
#[derive(Debug)]
struct Said {
    at: Option<Instant>,
    near: [bool; 2],
}

/// One line for [`OriginatedLimit::log_changes`] to write.
#[derive(Debug)]
struct Change {
    family: usize,
    originated: usize,
    limit: usize,
    what: What,
}

#[derive(Debug)]
enum What {
    /// This many new routes were refused since the last line.
    Refused(u64),
    Near,
    NoLongerNear,
}

impl Change {
    fn log(self) {
        let (afi, setting) = FAMILIES[self.family];
        let Self {
            originated, limit, ..
        } = self;
        match self.what {
            What::Refused(refused) => tracing::warn!(
                afi,
                refused,
                originated,
                limit,
                setting,
                "originations refused: they would have passed the limit on originated routes"
            ),
            What::Near => tracing::warn!(
                afi,
                originated,
                limit,
                setting,
                "originated routes are near their limit; past it originations are refused"
            ),
            What::NoLongerNear => tracing::info!(
                afi,
                originated,
                limit,
                setting,
                "originated routes are no longer near their limit"
            ),
        }
    }
}

/// A refused request: each limit it would pass, at least one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused(Vec<Over>);

/// A limit a refused request would pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Over {
    family: usize,
    limit: usize,
    /// Routes originated now.
    originated: usize,
    /// Slots of other requests in flight.
    in_flight: usize,
    /// Routes the request would add.
    adds: usize,
}

impl std::fmt::Display for Over {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (afi, setting) = FAMILIES[self.family];
        write!(
            f,
            "{setting} is {}: {} {afi} routes are originated now",
            self.limit, self.originated
        )?;
        if self.in_flight > 0 {
            write!(f, ", requests in progress may add {} more", self.in_flight)?;
        }
        write!(f, " and this request would add {}", self.adds)
    }
}

impl From<Refused> for tonic::Status {
    fn from(refused: Refused) -> Self {
        let over: Vec<String> = refused.0.iter().map(ToString::to_string).collect();
        Self::resource_exhausted(format!(
            "{}; nothing was originated, and withdrawals are still accepted",
            over.join("; ")
        ))
    }
}

/// A request's claim on the prefixes it will originate; gives up what it
/// still holds when dropped.
#[derive(Debug)]
pub(crate) struct Claim {
    limit: Arc<OriginatedLimit>,
    id: u64,
    /// As in [`Claimed`], to look prefixes up without the mutex.
    index: Arc<[(Key, u32)]>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every update under these mutexes is whole before anything can panic.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl OriginatedLimit {
    pub(crate) fn new(v4: Option<usize>, v6: Option<usize>, warn_percent: u8) -> Arc<Self> {
        Arc::new(Self {
            max: [v4, v6],
            warn_percent,
            claims: Mutex::default(),
            originated: Default::default(),
            refused: Default::default(),
            said: Mutex::new(Said {
                at: None,
                near: [false; 2],
            }),
        })
    }

    /// No limit for either family.
    pub(crate) fn unlimited() -> Arc<Self> {
        Self::new(None, None, DEFAULT_ORIGINATED_ROUTES_WARN_PERCENT)
    }

    /// As configured.
    pub(crate) fn of(config: &DaemonConfig) -> Arc<Self> {
        Self::new(
            config.max_originated_routes_v4.map(usize::from),
            config.max_originated_routes_v6.map(usize::from),
            config.originated_routes_warn_percent,
        )
    }

    /// Whether either family has a limit. Without one nothing here costs a
    /// request anything.
    pub(crate) fn is_set(&self) -> bool {
        self.max.iter().any(Option::is_some)
    }

    /// Each family's limit, IPv4 first.
    pub(crate) fn max(&self) -> [Option<usize>; 2] {
        self.max
    }

    /// Registers a request's prefixes, not yet checked: `index` is
    /// [`crate::originated_store::index`] of them. Check them with
    /// [`Claim::judge`], then [`Claim::admit`].
    pub(crate) fn claim(self: &Arc<Self>, index: Arc<[(Key, u32)]>) -> Claim {
        let mut claims = lock(&self.claims);
        claims.next += 1;
        let id = claims.next;
        claims.claims.push(Claimed {
            id,
            index: Arc::clone(&index),
            judged: 0,
            applied: 0,
            slots: [0; 2],
            admitted: false,
        });
        Claim {
            limit: Arc::clone(self),
            id,
            index,
        }
    }

    /// Checks and claims a single change of `key` in one step, under the
    /// state lock. `None` without a limit.
    pub(crate) fn claim_single(
        self: &Arc<Self>,
        rib: &RibSnapshot,
        key: Key,
    ) -> Result<Option<Claim>, Refused> {
        if !self.is_set() {
            return Ok(None);
        }
        let claim = self.claim(Arc::from([(key, 0)]));
        claim.judge(rib, 0..1);
        claim.admit(rib)?;
        Ok(Some(claim))
    }

    /// `keys`, each of which was originated, were withdrawn. Under the state
    /// lock that withdrew them.
    pub(crate) fn withdrawn(&self, keys: impl IntoIterator<Item = Key>) {
        if !self.is_set() {
            return;
        }
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::OriginatedLimitForgetsWithdrawals) {
            return;
        }
        let mut claims = lock(&self.claims);
        if claims.claims.is_empty() {
            return;
        }
        for key in keys {
            if self.max[family(&key)].is_none() {
                continue;
            }
            for claim in &mut claims.claims {
                // The last entry of the prefix: it is still to be applied if
                // any is.
                let end = claim.index.partition_point(|(k, _)| *k <= key);
                let Some(last) = end.checked_sub(1) else {
                    continue;
                };
                let (found, entry) = claim.index[last];
                if found == key && last < claim.judged && entry as usize >= claim.applied {
                    claim.slots[family(&key)] += 1;
                }
            }
        }
    }

    /// Test only: how many requests hold a claim.
    #[cfg(test)]
    pub(crate) fn claims_held(&self) -> usize {
        lock(&self.claims).claims.len()
    }

    /// Records how many routes are originated now, after a change.
    pub(crate) fn set_originated(&self, v4: usize, v6: usize) {
        self.originated[0].store(v4, Ordering::Relaxed);
        self.originated[1].store(v6, Ordering::Relaxed);
    }

    /// The family's count and limit, while the count is at least
    /// `warn_percent` of the limit.
    fn near(&self, family: usize) -> Option<(usize, usize)> {
        let max = self.max[family]?;
        let originated = self.originated[family].load(Ordering::Relaxed);
        (originated as u128 * 100 >= max as u128 * u128::from(self.warn_percent))
            .then_some((originated, max))
    }

    /// The detail of the degraded reason `originated_routes_near_limit`, while
    /// a family is near its limit.
    pub(crate) fn near_limit(&self) -> Option<String> {
        let near: Vec<String> = (0..2)
            .filter_map(|f| {
                let (originated, max) = self.near(f)?;
                let (afi, setting) = FAMILIES[f];
                Some(format!("{originated} {afi} routes of {setting} = {max}"))
            })
            .collect();
        (!near.is_empty()).then(|| {
            format!(
                "{}: an origination past the limit is refused; routes already originated stay",
                near.join(", ")
            )
        })
    }

    /// Logs a family coming near its limit or leaving it, and how many new
    /// routes were refused since the last line. Called from the heartbeat;
    /// says something at most once per [`SUMMARY_INTERVAL`], so neither a
    /// controller that retries nor a count that hovers can flood the log.
    ///
    /// Not under the state lock: the write can wait for the log's reader
    /// (ADR-080, #623). No lock of its own is held while it writes, either.
    pub(crate) fn log_changes(&self, now: Instant) {
        for change in self.changes(now) {
            change.log();
        }
    }

    /// What [`Self::log_changes`] has to say at `now`. It counts as said: not
    /// logging it loses it.
    fn changes(&self, now: Instant) -> Vec<Change> {
        let mut changes = Vec::new();
        if !self.is_set() {
            return changes;
        }
        let mut said = lock(&self.said);
        if said
            .at
            .is_some_and(|at| now.saturating_duration_since(at) < SUMMARY_INTERVAL)
        {
            return changes;
        }
        for family in 0..2 {
            let Some(limit) = self.max[family] else {
                continue;
            };
            let originated = self.originated[family].load(Ordering::Relaxed);
            let mut say = |what| {
                changes.push(Change {
                    family,
                    originated,
                    limit,
                    what,
                });
            };
            let refused = self.refused[family].swap(0, Ordering::Relaxed);
            if refused > 0 {
                say(What::Refused(refused));
            }
            let near = self.near(family).is_some();
            if near != said.near[family] {
                said.near[family] = near;
                say(if near { What::Near } else { What::NoLongerNear });
            }
        }
        if !changes.is_empty() {
            said.at = Some(now);
        }
        changes
    }
}

impl Claim {
    fn with<T>(&self, f: impl FnOnce(&mut Claimed) -> T) -> T {
        let mut claims = lock(&self.limit.claims);
        let claim = claims
            .claims
            .iter_mut()
            .find(|c| c.id == self.id)
            .expect("a claim is registered while its handle lives");
        f(claim)
    }

    /// Looks up the entries `range` of the index, the next ones in order:
    /// each distinct prefix of them that is not originated takes a slot.
    /// Under the state lock, a read hold or more.
    pub(crate) fn judge(&self, rib: &RibSnapshot, range: Range<usize>) {
        let mut slots = [0; 2];
        for i in range.clone() {
            let (key, _) = self.index[i];
            // Repeats are next to each other; the last one stands for all.
            if self.index.get(i + 1).is_some_and(|(next, _)| *next == key) {
                continue;
            }
            let f = family(&key);
            if self.limit.max[f].is_some() && !originates(rib, &key) {
                slots[f] += 1;
            }
        }
        self.with(|claim| {
            claim.judged = range.end;
            claim.slots[0] += slots[0];
            claim.slots[1] += slots[1];
        });
    }

    /// Accepts the request, all of it judged, if the routes originated now,
    /// the slots of the requests in flight and its own fit every limit; from
    /// then on its slots count against other requests. Otherwise says which
    /// limits it would pass, and counts the refusal. Under the state lock, a
    /// read hold or more.
    pub(crate) fn admit(&self, rib: &RibSnapshot) -> Result<(), Refused> {
        let originated = [rib.originated_routes.len(), rib.originated_routes_v6.len()];
        let mut claims = lock(&self.limit.claims);
        let mut in_flight = [0; 2];
        let mut mine = None;
        for claim in &mut claims.claims {
            if claim.id == self.id {
                mine = Some(claim);
            } else if claim.admitted && !forgets_in_flight() {
                in_flight[0] += claim.slots[0];
                in_flight[1] += claim.slots[1];
            }
        }
        let mine = mine.expect("a claim is registered while its handle lives");
        debug_assert_eq!(mine.judged, mine.index.len(), "judged whole");
        let over: Vec<Over> = (0..2)
            .filter_map(|f| {
                let limit = self.limit.max[f]?;
                let adds = mine.slots[f];
                // A request that adds nothing to a family cannot pass its
                // limit.
                (adds > 0 && originated[f] + in_flight[f] + adds > limit).then_some(Over {
                    family: f,
                    limit,
                    originated: originated[f],
                    in_flight: in_flight[f],
                    adds,
                })
            })
            .collect();
        if over.is_empty() || unchecked() {
            mine.admitted = true;
            return Ok(());
        }
        drop(claims);
        for o in &over {
            self.limit.refused[o.family].fetch_add(o.adds as u64, Ordering::Relaxed);
            crate::metrics::on_originated_routes_refused(FAMILIES[o.family].0, o.adds);
        }
        Err(Refused(over))
    }

    /// The next `n` entries in request order were applied, and added `new`
    /// routes to each family's count. Under the state lock that applied them.
    fn applied(&self, n: usize, new: [usize; 2]) {
        self.with(|claim| {
            claim.applied += n;
            for (f, new) in new.into_iter().enumerate() {
                if self.limit.max[f].is_some() {
                    debug_assert!(
                        new <= claim.slots[f] || tested_without_slots(),
                        "an entry added a route without a slot"
                    );
                    claim.slots[f] = claim.slots[f].saturating_sub(new);
                }
            }
        });
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        lock(&self.limit.claims).claims.retain(|c| c.id != self.id);
    }
}

/// Applies the next `n` entries of a request with `apply`, under `claim`
/// (`None`: no limit).
pub(crate) fn apply_claimed(
    claim: Option<&Claim>,
    state: &mut DaemonState,
    n: usize,
    apply: impl FnOnce(&mut DaemonState),
) {
    let Some(claim) = claim else {
        return apply(state);
    };
    let count = |s: &DaemonState| {
        [
            s.rib.originated_routes.len(),
            s.rib.originated_routes_v6.len(),
        ]
    };
    let before = count(state);
    apply(state);
    let after = count(state);
    claim.applied(n, [after[0] - before[0], after[1] - before[1]]);
}

/// Whether the prefix `key` stands for is originated.
fn originates(rib: &RibSnapshot, key: &Key) -> bool {
    #[cfg(test)]
    if super::mutants::active(super::mutants::Mutant::OriginatedLimitCountsReplacements) {
        return false;
    }
    key.as_v4()
        .is_some_and(|nlri| rib.originated_routes.contains(&nlri))
        || key
            .as_v6()
            .is_some_and(|nlri| rib.originated_routes_v6.contains(&nlri))
}

/// `Mutant::OriginatedLimitUnchecked`: every request is accepted.
fn unchecked() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::OriginatedLimitUnchecked);
    #[cfg(not(test))]
    false
}

/// `Mutant::OriginatedLimitForgetsInFlight`: a request is compared with the
/// routes originated now only.
fn forgets_in_flight() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::OriginatedLimitForgetsInFlight);
    #[cfg(not(test))]
    false
}

/// With `Mutant::OriginatedLimitForgetsWithdrawals` a slot is missing by
/// design, and the count passing the limit is what must show it.
fn tested_without_slots() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::OriginatedLimitForgetsWithdrawals);
    #[cfg(not(test))]
    false
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use ironbgp_types::{AsPath, NextHop, Nlri, Origin};
    use tokio::sync::RwLock;

    use super::*;
    use crate::daemon::mutants::{Mutant, activate};
    use crate::daemon::tests::make_state;
    use crate::log_capture::capture;
    use crate::originated_store::index;

    const REFUSED: &str =
        "originations refused: they would have passed the limit on originated routes";

    fn nlri(i: u8) -> Nlri<Ipv4Addr> {
        Nlri::new(Ipv4Addr::new(10, 1, i, 0), 24).unwrap()
    }

    fn key(i: u8) -> Key {
        Key::v4(nlri(i))
    }

    fn originate(state: &mut DaemonState, i: u8) {
        state.originate_route(
            ironbgp_rib::RouteBuilder::new(nlri(i), Origin::Igp, AsPath::new())
                .next_hop(NextHop::V4("192.0.2.1".parse().unwrap()))
                .build(),
        );
    }

    /// A state that has originated `originated`, with `max` for IPv4.
    fn state(max: usize, originated: &[u8]) -> (DaemonState, Arc<OriginatedLimit>) {
        let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
        let (mut state, _receivers) = make_state(64497, &[(peer, 64496)]);
        let limit = OriginatedLimit::new(Some(max), None, 90);
        state.originated_limit = Arc::clone(&limit);
        for &i in originated {
            originate(&mut state, i);
        }
        (state, limit)
    }

    fn slots(claim: &Claim) -> usize {
        claim.with(|c| c.slots[0])
    }

    /// A withdrawal between two holds of the check: a prefix already looked
    /// up as originated will now be added, one not looked up yet is found
    /// missing when it is, and neither is counted twice.
    #[test]
    fn a_withdrawal_during_the_check_is_counted_once() {
        for withdrawn in [1, 3] {
            let (mut state, limit) = state(4, &[1, 2, 3, 4]);
            let claim = limit.claim(index(&[key(1), key(2), key(3)]));
            claim.judge(&state.rib, 0..2);
            assert_eq!(slots(&claim), 0);
            state.withdraw_originated_route(nlri(withdrawn));
            claim.judge(&state.rib, 2..3);
            assert_eq!(slots(&claim), 1, "withdrew {withdrawn}");
            claim.admit(&state.rib).unwrap();
            // The place is the claim's.
            assert!(limit.claim_single(&state.rib, key(9)).is_err());
            drop(claim);
            assert!(limit.claim_single(&state.rib, key(9)).is_ok());
        }
    }

    /// A request still being checked takes no place from another: it may yet
    /// be refused.
    #[test]
    fn a_request_not_yet_accepted_does_not_crowd_out_another() {
        let (state, limit) = state(2, &[]);
        let big = limit.claim(index(&[key(1), key(2), key(3)]));
        big.judge(&state.rib, 0..3);
        let single = limit.claim_single(&state.rib, key(9)).unwrap();
        assert!(single.is_some());
        assert_eq!(
            big.admit(&state.rib).unwrap_err(),
            Refused(vec![Over {
                family: 0,
                limit: 2,
                originated: 0,
                in_flight: 1,
                adds: 3
            }])
        );
    }

    /// A prefix a batch names twice: after its first entry is applied and the
    /// route withdrawn, the second will add it again, so it keeps its place;
    /// after the last, it has none.
    #[test]
    fn a_repeated_prefix_keeps_its_place_until_its_last_entry() {
        let (mut state, limit) = state(2, &[]);
        let claim = limit.claim(index(&[key(1), key(2), key(1)]));
        claim.judge(&state.rib, 0..3);
        claim.admit(&state.rib).unwrap();
        assert_eq!(slots(&claim), 2, "two distinct prefixes");
        apply_claimed(Some(&claim), &mut state, 1, |s| originate(s, 1));
        assert_eq!(slots(&claim), 1);
        state.withdraw_originated_route(nlri(1));
        assert_eq!(slots(&claim), 2);
        apply_claimed(Some(&claim), &mut state, 2, |s| {
            originate(s, 2);
            originate(s, 1);
        });
        assert_eq!(slots(&claim), 0);
        state.withdraw_originated_route(nlri(1));
        assert_eq!(slots(&claim), 0, "nothing of it is left to apply");
    }

    /// A prefix withdrawn while two requests that replace it are in flight gives
    /// each of them a place, so the routes and places together can pass the
    /// limit. Replacing another route adds nothing, so it is accepted even then.
    #[test]
    fn a_replacement_is_accepted_however_many_places_are_held() {
        let (mut state, limit) = state(2, &[1, 2]);
        let replacing: Vec<Claim> = (0..2)
            .map(|_| {
                let claim = limit.claim(index(&[key(1)]));
                claim.judge(&state.rib, 0..1);
                claim.admit(&state.rib).unwrap();
                claim
            })
            .collect();
        state.withdraw_originated_route(nlri(1));
        let held: usize = replacing.iter().map(slots).sum();
        assert_eq!((state.rib.originated_routes.len(), held), (1, 2));

        assert!(limit.claim_single(&state.rib, key(9)).is_err(), "a new one");
        assert!(limit.claim_single(&state.rib, key(2)).is_ok(), "a single");
        let batch = limit.claim(index(&[key(2), key(2)]));
        batch.judge(&state.rib, 0..2);
        assert_eq!(batch.admit(&state.rib), Ok(()), "a batch");
    }

    /// An entry that adds a route its claim holds no place for is a fault in
    /// the accounting, and a debug build says so.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "an entry added a route without a slot")]
    fn adding_a_route_without_a_place_is_caught_in_a_debug_build() {
        let (mut state, limit) = state(4, &[]);
        let claim = limit.claim_single(&state.rib, key(1)).unwrap();
        apply_claimed(claim.as_ref(), &mut state, 1, |s| {
            originate(s, 1);
            originate(s, 2);
        });
    }

    /// The threshold: at the percentage, not below it; never without a limit.
    #[test]
    fn a_family_is_near_its_limit_from_the_percentage_on() {
        let limit = OriginatedLimit::new(Some(20), Some(3), 90);
        for (v4, v6, expected) in [
            (17, 2, None),
            (
                18,
                2,
                Some("18 ipv4 routes of max_originated_routes_v4 = 20"),
            ),
            (0, 3, Some("3 ipv6 routes of max_originated_routes_v6 = 3")),
        ] {
            limit.set_originated(v4, v6);
            let said = limit.near_limit();
            match expected {
                None => assert_eq!(said, None, "{v4} {v6}"),
                Some(part) => assert!(said.unwrap().starts_with(part), "{v4} {v6}"),
            }
        }
        let full = OriginatedLimit::new(Some(20), None, 100);
        full.set_originated(19, usize::MAX);
        assert_eq!(full.near_limit(), None);
        full.set_originated(20, usize::MAX);
        assert!(full.near_limit().is_some());
        let unlimited = OriginatedLimit::unlimited();
        unlimited.set_originated(usize::MAX, usize::MAX);
        assert_eq!(unlimited.near_limit(), None);
    }

    /// Coming near the limit and refusing are logged at WARN, leaving it at
    /// INFO, and no more than once an interval however often they happen;
    /// what was refused meanwhile is in the next line.
    #[test]
    fn the_log_says_near_refused_and_no_longer_near_once_an_interval() {
        let (captured, _guard) = capture(tracing_subscriber::EnvFilter::new("ironbgpd=info"));
        let (state, limit) = state(1, &[1]);
        let t0 = Instant::now();
        limit.log_changes(t0);
        let near = captured
            .one("originated routes are near their limit; past it originations are refused");
        assert_eq!(near.field("originated"), Some("1"));
        assert_eq!(near.field("limit"), Some("1"));

        for i in 2..5 {
            limit.claim_single(&state.rib, key(i)).unwrap_err();
        }
        limit.log_changes(t0 + SUMMARY_INTERVAL / 2);
        assert!(captured.with_message(REFUSED).is_empty());
        limit.log_changes(t0 + SUMMARY_INTERVAL);
        let refused = captured.one(REFUSED);
        assert_eq!(refused.field("refused"), Some("3"));

        limit.set_originated(0, 0);
        limit.log_changes(t0 + SUMMARY_INTERVAL * 2);
        captured.one("originated routes are no longer near their limit");
        // Nothing new to say.
        let said = captured.lines().len();
        limit.log_changes(t0 + SUMMARY_INTERVAL * 3);
        assert_eq!(captured.lines().len(), said);
    }

    /// Records for each line whether the state lock, and the limit's own
    /// record of what it said, were free while it was written.
    struct LockProbe {
        state: Arc<RwLock<DaemonState>>,
        limit: Arc<OriginatedLimit>,
        free: Arc<Mutex<Vec<[bool; 2]>>>,
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LockProbe {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().target() == module_path!().trim_end_matches("::tests") {
                self.free.lock().unwrap().push([
                    self.state.try_write().is_ok(),
                    self.limit.said.try_lock().is_ok(),
                ]);
            }
        }
    }

    /// One heartbeat with a refusal and a family near its limit to log, and no
    /// outbound work: for each of the two lines, which locks were free.
    async fn locks_free_while_the_heartbeat_logs() -> Vec<[bool; 2]> {
        use tracing_subscriber::layer::SubscriberExt as _;
        crate::log_capture::guard_interest();
        // No peer, so nothing is owed to one.
        let (mut state, _receivers) = make_state(64497, &[]);
        let limit = OriginatedLimit::new(Some(1), None, 90);
        state.originated_limit = Arc::clone(&limit);
        originate(&mut state, 1);
        limit.claim_single(&state.rib, key(2)).unwrap_err();
        assert!(!state.has_outbound_work());
        let state = Arc::new(RwLock::new(state));
        let free = Arc::default();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(LockProbe {
                state: Arc::clone(&state),
                limit,
                free: Arc::clone(&free),
            }));
        crate::daemon::event_loop::on_heartbeat(&state).await;
        free.lock().unwrap().clone()
    }

    /// ADR-080, issue #623: a log reader that stalls must not hold up the
    /// daemon, so the heartbeat writes these lines with no lock held; and it
    /// writes them when no peer is owed anything, too.
    #[tokio::test(flavor = "current_thread")]
    async fn the_heartbeat_logs_the_limit_with_no_lock_held() {
        assert_eq!(locks_free_while_the_heartbeat_logs().await, [[true; 2]; 2]);
    }

    /// Negative control: logged under the state lock again, the probe says so.
    #[tokio::test(flavor = "current_thread")]
    async fn the_lock_probe_sees_a_line_logged_under_the_state_lock() {
        let _mutant = activate(Mutant::OriginatedLimitLoggedUnderTheLock);
        assert_eq!(
            locks_free_while_the_heartbeat_logs().await,
            [[false, true]; 2]
        );
    }
}
