// daemon/mrai.rs — RFC 4271 §9.2.1.1 MinRouteAdvertisementIntervalTimer.
//
// The interval is a per-peer setting (`advertisement_interval`, ADR-091):
// RFC 4271 §9.2.1.1 sets "the value of MinRouteAdvertisementIntervalTimer
// [...] on a per BGP peer basis", and §10 allows it to be configurable.

use std::collections::{BTreeMap, HashMap, HashSet, hash_map::Entry};
use std::net::IpAddr;
use std::time::Duration;

use ironbgp_rib::{AdjRibOut, Route};
use ironbgp_types::{IpAddress, Nlri};

use crate::outbound::{DecisionKind, OutboundDecision};

/// The clock MRAI stamps are read from. Tokio's, so that a test on a paused
/// runtime (`start_paused`) controls the interval along with the event loop's
/// wake-up; in the daemon it reads the same monotonic clock as
/// `std::time::Instant`.
pub(crate) type MraiInstant = tokio::time::Instant;

/// RFC 4271 §10's suggested MinRouteAdvertisementIntervalTimer for an eBGP
/// session. Not a default (the default is none, ADR-091): the setting tests
/// give a peer whose changes are to be held.
#[cfg(test)]
pub(crate) const MRAI: Duration = Duration::from_secs(30);

/// The longest `advertisement_interval` a peer may set, in seconds. The range
/// FRR accepts (`neighbor PEER advertisement-interval (0-600)`); a longer hold
/// is far more likely a unit mistake (milliseconds for seconds) than a choice.
pub(crate) const MAX_ADVERTISEMENT_INTERVAL_SECS: u16 = 600;

/// The interval a peer gets: the one it set, else none, toward every peer
/// (the owner's decision of 2026-12-14, ADR-091: FRR's default since 2015,
/// and in effect GoBGP's and BIRD's; RFC 4271 §10's 30 s and 5 s are only
/// suggested values). None toward an internal peer is also option (b) of
/// §9.2.1.1, "the procedure [...] SHOULD NOT apply to routes sent to
/// internal peers".
pub(crate) fn effective_interval(configured: Option<u16>) -> Duration {
    #[cfg(test)]
    let configured =
        configured.filter(|_| !super::mutants::active(super::mutants::Mutant::MraiIntervalIgnored));
    configured.map_or(Duration::ZERO, |secs| Duration::from_secs(u64::from(secs)))
}

/// RFC 4271 §9.2.1.1 MinRouteAdvertisementIntervalTimer state for one address
/// family, kept per peer and per destination.
///
/// > "Two UPDATE messages sent by a BGP speaker to a peer that advertise
/// > feasible routes and/or withdrawal of unfeasible routes to some common
/// > set of destinations MUST be separated by at least
/// > MinRouteAdvertisementIntervalTimer. [...] If new routes are selected
/// > multiple times while awaiting the expiration of
/// > MinRouteAdvertisementIntervalTimer, the last route selected SHALL be
/// > advertised at the end of MinRouteAdvertisementIntervalTimer."
///
/// Only peers with a non-zero interval go through [`gate`](Self::gate); a
/// peer with none keeps no stamps at all.
///
/// Withdrawals are deliberately **not** held back (the RFC 1771 §9.2.3.1
/// behaviour, which RFC 4271 dropped). Delaying a withdrawal keeps a
/// blackholed path alive at the peer; see `crates/ironbgpd/RFC.md` §9.2.1.1.
/// A withdrawal also clears the destination's stamp, so an announcement after
/// it is not held either (recorded there too).
pub(crate) struct MraiTracker<A: IpAddress> {
    /// When each destination was last announced to each peer.
    last_sent: HashMap<IpAddr, Stamps<A>>,
    /// Destinations whose announcement is being held back, and since when. A
    /// map, so several selections inside one interval collapse to one release.
    pending: HashMap<IpAddr, HashMap<Nlri<A>, MraiInstant>>,
    /// The interval each peer's holds were made with.
    intervals: HashMap<IpAddr, Duration>,
    /// The holds by the moment their interval ends, so that a release visits
    /// only the holds that are due, not every one still waiting (with
    /// staggered ends, a scan of all of them at each end would be quadratic
    /// in the holds). An entry is not removed when its hold is cancelled: at
    /// its time it is checked against `pending` and the stamp and skipped,
    /// which costs a wake-up that releases nothing. So the first key is never
    /// later than the first true release, and no release waits past its
    /// interval for the clock.
    releases: BTreeMap<(MraiInstant, IpAddr), Vec<Nlri<A>>>,
    /// Destinations newly held back, ever: read before and after a pass to
    /// count that pass's holds.
    held: u64,
    /// Destinations [`take_ready`](Self::take_ready) has looked at, ever.
    #[cfg(test)]
    visited: u64,
}

impl<A: IpAddress> MraiTracker<A> {
    pub(crate) fn new() -> Self {
        Self {
            last_sent: HashMap::new(),
            pending: HashMap::new(),
            intervals: HashMap::new(),
            releases: BTreeMap::new(),
            held: 0,
            #[cfg(test)]
            visited: 0,
        }
    }

    /// Runs `propagate` (one destination's Adj-RIB-Out diff for `peer`) under
    /// the MRAI gate, `interval` being `peer`'s (non-zero).
    ///
    /// An announcement inside the interval is held back: the Adj-RIB-Out is
    /// restored to the route the peer actually has, the destination is marked
    /// pending, and `NoChange` is returned. Restoring is what makes the later
    /// release work: [`take_ready`](Self::take_ready) re-propagates the
    /// destination, and the diff against the restored entry yields the
    /// announcement. Committing the held-back route instead would make that
    /// diff `NoChange` and strand the peer on a stale path.
    ///
    /// A withdrawal is passed through immediately and cancels any pending
    /// announcement for the destination.
    ///
    /// `propagate` returns its decision and, for an announcement, the route it
    /// replaced in the Adj-RIB-Out (`None` if there was none): what a held
    /// announcement puts back. So the gate reads nothing of the Adj-RIB-Out,
    /// and looks the destination up in the stamps once, only for an
    /// announcement or a withdrawal (#509).
    pub(crate) fn gate<D: OutboundDecision>(
        &mut self,
        peer: IpAddr,
        interval: Duration,
        nlri: Nlri<A>,
        now: MraiInstant,
        adj_rib_out: &mut AdjRibOut<A>,
        propagate: impl FnOnce(&mut AdjRibOut<A>) -> (D, Option<Route<A>>),
    ) -> D {
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::MraiReadsFirst)
            || super::mutants::active(super::mutants::Mutant::MraiHoldsWithdrawals)
        {
            return self.gate_reading_first(peer, interval, nlri, now, adj_rib_out, propagate);
        }
        let (decision, replaced) = propagate(adj_rib_out);
        match decision.kind() {
            DecisionKind::Announce => {
                let stamps = self.last_sent.entry(peer).or_default();
                match stamps.get_mut(&nlri) {
                    Some(sent) if now < *sent + interval => {
                        let window_end = *sent + interval;
                        restore(adj_rib_out, nlri, replaced);
                        self.hold(peer, interval, nlri, now, window_end);
                        D::NO_CHANGE
                    }
                    Some(sent) => {
                        *sent = now;
                        self.cancel_pending(peer, &nlri);
                        decision
                    }
                    None => {
                        // Just looked for: stored without looking again.
                        stamps.insert_absent(nlri, now);
                        self.cancel_pending(peer, &nlri);
                        decision
                    }
                }
            }
            DecisionKind::Withdraw => {
                self.cancel_pending(peer, &nlri);
                if let Some(m) = self.last_sent.get_mut(&peer) {
                    m.remove(&nlri);
                }
                decision
            }
            DecisionKind::NoChange => decision,
        }
    }

    /// Marks `nlri` held back for `peer` until `window_end`.
    fn hold(
        &mut self,
        peer: IpAddr,
        interval: Duration,
        nlri: Nlri<A>,
        now: MraiInstant,
        window_end: MraiInstant,
    ) {
        if let Entry::Vacant(e) = self.pending.entry(peer).or_default().entry(nlri) {
            e.insert(now);
            self.held += 1;
            // Its end stays put while it is held: the stamp moves only when
            // an announcement goes or a withdrawal clears it, and either
            // cancels the hold.
            self.releases
                .entry((window_end, peer))
                .or_default()
                .push(nlri);
        }
        self.intervals.insert(peer, interval);
    }

    /// The gate as it was before #509 (`Mutant::MraiReadsFirst`), and for
    /// `Mutant::MraiHoldsWithdrawals`: the stamp and a copy of the
    /// Adj-RIB-Out's route read ahead of every diff.
    #[cfg(test)]
    fn gate_reading_first<D: OutboundDecision>(
        &mut self,
        peer: IpAddr,
        interval: Duration,
        nlri: Nlri<A>,
        now: MraiInstant,
        adj_rib_out: &mut AdjRibOut<A>,
        propagate: impl FnOnce(&mut AdjRibOut<A>) -> (D, Option<Route<A>>),
    ) -> D {
        let window_end = self.window_end(peer, &nlri, interval, now);
        let sent = window_end.map(|_| {
            gate_costs::read();
            adj_rib_out.get(&nlri)
        });
        let (decision, _) = propagate(adj_rib_out);
        match decision.kind() {
            DecisionKind::Announce => {
                if let (Some(sent), Some(window_end)) = (sent, window_end) {
                    restore(adj_rib_out, nlri, sent);
                    self.hold(peer, interval, nlri, now, window_end);
                    D::NO_CHANGE
                } else {
                    self.last_sent.entry(peer).or_default().insert(nlri, now);
                    self.cancel_pending(peer, &nlri);
                    decision
                }
            }
            DecisionKind::Withdraw
                if super::mutants::active(super::mutants::Mutant::MraiHoldsWithdrawals)
                    && window_end.is_some() =>
            {
                if let (Some(Some(route)), Some(window_end)) = (sent, window_end) {
                    let _ = adj_rib_out.insert(route);
                    self.pending
                        .entry(peer)
                        .or_default()
                        .entry(nlri)
                        .or_insert(now);
                    self.intervals.insert(peer, interval);
                    self.releases
                        .entry((window_end, peer))
                        .or_default()
                        .push(nlri);
                }
                D::NO_CHANGE
            }
            DecisionKind::Withdraw => {
                self.cancel_pending(peer, &nlri);
                if let Some(m) = self.last_sent.get_mut(&peer) {
                    m.remove(&nlri);
                }
                decision
            }
            DecisionKind::NoChange => decision,
        }
    }

    /// When `nlri`'s interval toward `peer` ends, if it has not yet.
    #[cfg(test)]
    fn window_end(
        &self,
        peer: IpAddr,
        nlri: &Nlri<A>,
        interval: Duration,
        now: MraiInstant,
    ) -> Option<MraiInstant> {
        let sent = *self.last_sent.get(&peer)?.get(nlri)?;
        let end = sent + interval;
        (now < end).then_some(end)
    }

    /// Whether an announcement of `nlri` to `peer` is held back, waiting for
    /// its interval to end.
    pub(crate) fn is_pending(&self, peer: IpAddr, nlri: &Nlri<A>) -> bool {
        self.pending
            .get(&peer)
            .is_some_and(|p| p.contains_key(nlri))
    }

    fn cancel_pending(&mut self, peer: IpAddr, nlri: &Nlri<A>) {
        if let Some(p) = self.pending.get_mut(&peer)
            && !p.is_empty()
        {
            p.remove(nlri);
        }
    }

    /// Destinations newly held back since the tracker was made.
    pub(crate) fn held(&self) -> u64 {
        self.held
    }

    /// Removes and returns every pending destination whose interval has
    /// elapsed for its peer, deduplicated across peers, and records how long
    /// each was held (`ironbgpd_bgp_mrai_hold_seconds`).
    ///
    /// Readiness is per (peer, destination): a destination announced recently
    /// stays pending even if other destinations for the same peer are ready.
    /// A destination still inside its interval for some other peer is safe
    /// to re-propagate anyway — the gate holds it back again for that peer.
    ///
    /// Visits only the `releases` entries that are due: the cost is the holds
    /// released (and cancelled ones reaching their time), not the holds still
    /// waiting.
    pub(crate) fn take_ready(&mut self, now: MraiInstant) -> Vec<Nlri<A>> {
        let mut ready = HashSet::new();
        let mut held_for: HashMap<IpAddr, Vec<Duration>> = HashMap::new();
        let mut later = Vec::new();
        while let Some(entry) = self.releases.first_entry() {
            if entry.key().0 > now {
                break;
            }
            let ((_, peer), nlris) = entry.remove_entry();
            let Some(pending) = self.pending.get_mut(&peer) else {
                continue;
            };
            let last_sent = self.last_sent.get(&peer);
            let interval = self.intervals.get(&peer).copied().unwrap_or_default();
            for nlri in nlris {
                #[cfg(test)]
                {
                    self.visited += 1;
                }
                // Cancelled since.
                let Some(&since) = pending.get(&nlri) else {
                    continue;
                };
                // Not yet due: cancelled and held again for a later end. Kept
                // at that end (a second entry for it at most, which finds the
                // hold gone and is skipped).
                let end = last_sent.and_then(|m| m.get(&nlri)).map(|t| *t + interval);
                if let Some(end) = end.filter(|end| now < *end) {
                    later.push((end, peer, nlri));
                    continue;
                }
                pending.remove(&nlri);
                ready.insert(nlri);
                held_for
                    .entry(peer)
                    .or_default()
                    .push(now.saturating_duration_since(since));
            }
            if pending.is_empty() {
                self.pending.remove(&peer);
            }
        }
        for (end, peer, nlri) in later {
            self.releases.entry((end, peer)).or_default().push(nlri);
        }
        for (peer, held_for) in held_for {
            crate::metrics::on_mrai_released(peer, &held_for);
        }
        ready.into_iter().collect()
    }

    /// The first moment a held-back destination may be released, if any is
    /// held. Never later than the true moment (see `releases`).
    pub(crate) fn next_release(&self) -> Option<MraiInstant> {
        self.releases.keys().next().map(|(at, _)| *at)
    }

    /// Entries in the release index, cancelled ones included.
    #[cfg(test)]
    pub(crate) fn release_entries(&self) -> usize {
        self.releases.values().map(Vec::len).sum()
    }

    /// Destinations [`take_ready`](Self::take_ready) has looked at, ever.
    #[cfg(test)]
    pub(crate) fn visited(&self) -> u64 {
        self.visited
    }

    /// `true` if any peer has a held-back destination.
    #[cfg(test)]
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.values().any(|s| !s.is_empty())
    }

    /// Takes all state for `peer` out (session down / peer removed), for the
    /// caller to free: a stamp for every destination announced to the peer,
    /// as many as the table, which is freed off the lock
    /// ([`retire_off_lock`](super::peering::retire_off_lock)).
    #[must_use = "the peer's stamps, to free off the lock"]
    pub(crate) fn remove_peer(&mut self, peer: IpAddr) -> impl Sized + use<A> {
        self.intervals.remove(&peer);
        self.releases.retain(|(_, p), _| *p != peer);
        (self.last_sent.remove(&peer), self.pending.remove(&peer))
    }

    /// Marks `nlri` as held back for `peer` without going through
    /// [`gate`](Self::gate).
    #[cfg(test)]
    pub(crate) fn defer(&mut self, peer: IpAddr, nlri: Nlri<A>) {
        let now = MraiInstant::now();
        self.pending.entry(peer).or_default().insert(nlri, now);
        self.releases.entry((now, peer)).or_default().push(nlri);
        // As a peer set to RFC 4271 §10's suggested 30 s, unless the test
        // gated it with another.
        self.intervals.entry(peer).or_insert(MRAI);
    }

    /// Sets the last-sent stamp of `nlri` for `peer`.
    #[cfg(test)]
    pub(crate) fn set_last_sent(&mut self, peer: IpAddr, nlri: Nlri<A>, at: MraiInstant) {
        self.last_sent.entry(peer).or_default().insert(nlri, at);
    }

    /// Forgets every last-sent stamp, so the next announcement of any
    /// destination to any peer is outside its interval.
    #[cfg(test)]
    pub(crate) fn clear_last_sent(&mut self) {
        self.last_sent.clear();
    }

    /// Moves every last-sent stamp for `peer` to `at` — lets tests expire the
    /// interval without sleeping.
    #[cfg(test)]
    pub(crate) fn backdate_peer(&mut self, peer: IpAddr, at: MraiInstant) {
        if let Some(m) = self.last_sent.get_mut(&peer) {
            for (_, t) in m.iter_mut() {
                *t = at;
            }
        }
        if let Some(pending) = self.pending.get(&peer) {
            let held: Vec<_> = pending.keys().copied().collect();
            self.releases.entry((at, peer)).or_default().extend(held);
        }
    }
}

/// Puts back what the peer has for `nlri`, `sent`, after the gate held an
/// announcement that replaced it.
fn restore<A: IpAddress>(adj_rib_out: &mut AdjRibOut<A>, nlri: Nlri<A>, sent: Option<Route<A>>) {
    match sent {
        // eBGP Adj-RIB-Out: `insert` always accepts, and its confed-segment
        // strip is idempotent on a stored route.
        Some(route) => {
            let _ = adj_rib_out.insert(route);
        }
        None => {
            let _ = adj_rib_out.withdraw(&nlri);
        }
    }
}

/// One peer's MRAI stamps: when each destination was last announced to it.
/// A [`GrowingMap`](ironbgp_rib::growing::GrowingMap) whose every search for
/// a destination is counted in test builds ([`gate_costs`]).
pub(crate) struct Stamps<A: IpAddress>(ironbgp_rib::growing::GrowingMap<Nlri<A>, MraiInstant>);

impl<A: IpAddress> Default for Stamps<A> {
    fn default() -> Self {
        Self(ironbgp_rib::growing::GrowingMap::new())
    }
}

impl<A: IpAddress> Stamps<A> {
    fn get(&self, nlri: &Nlri<A>) -> Option<&MraiInstant> {
        gate_costs::probe();
        self.0.get(nlri)
    }

    fn get_mut(&mut self, nlri: &Nlri<A>) -> Option<&mut MraiInstant> {
        gate_costs::probe();
        self.0.get_mut(nlri)
    }

    /// Searches before it stores. Only the old gate and the tests need it.
    #[cfg(test)]
    fn insert(&mut self, nlri: Nlri<A>, at: MraiInstant) {
        gate_costs::probe();
        self.0.insert(nlri, at);
    }

    /// Stores without searching: `nlri` was just searched for, and is not
    /// held.
    fn insert_absent(&mut self, nlri: Nlri<A>, at: MraiInstant) {
        self.0.insert_absent(nlri, at);
    }

    fn remove(&mut self, nlri: &Nlri<A>) {
        gate_costs::probe();
        self.0.remove(nlri);
    }

    #[cfg(test)]
    fn iter_mut(&mut self) -> impl Iterator<Item = (&Nlri<A>, &mut MraiInstant)> {
        self.0.iter_mut()
    }
}

/// What the MRAI gate costs, counted on this thread for the counted-cost test
/// (`mrai_gate_cost_tests`): searches for a destination in a peer's stamps
/// (every one [`Stamps`] makes), and copies of a route read out of the
/// Adj-RIB-Out. Nothing outside test builds.
pub(crate) mod gate_costs {
    #[cfg(test)]
    thread_local! {
        static COUNTS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    }

    pub(super) fn probe() {
        #[cfg(test)]
        COUNTS.with(|c| c.set((c.get().0 + 1, c.get().1)));
    }

    #[cfg(test)]
    pub(super) fn read() {
        COUNTS.with(|c| c.set((c.get().0, c.get().1 + 1)));
    }

    /// The `(stamp lookups, Adj-RIB-Out reads)` since the last call.
    #[cfg(test)]
    pub(crate) fn take() -> (usize, usize) {
        COUNTS.with(|c| c.replace((0, 0)))
    }
}
