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
    /// When an UPDATE announcing each destination was last handed to each
    /// peer's session ([`sent`](Self::sent)).
    last_sent: super::state::PeerMap<Stamps<A>>,
    /// Destinations whose announcement is being held back. A map, so several
    /// selections inside one interval collapse to one release.
    pending: super::state::PeerMap<HashMap<Nlri<A>, Hold>>,
    /// The interval each peer's holds were made with.
    intervals: super::state::PeerMap<Duration>,
    /// The holds by the moment their interval ends, so that a release visits
    /// only the holds that are due, not every one still waiting (with
    /// staggered ends, a scan of all of them at each end would be quadratic
    /// in the holds).
    ///
    /// **Invariant:** `nlri` is in `releases[(end, peer)]` exactly when
    /// `pending[peer][nlri].end == end`. So the index holds one entry per
    /// held destination and no other: a hold is entered with its end when it
    /// is made, and its entry removed when it is released or cancelled
    /// ([`cancel_pending`](Self::cancel_pending), [`remove_peer`](Self::remove_peer)).
    /// A hold's end moves only in [`end_hold`](Self::end_hold), with its entry
    /// (the stamp it is measured from does not move while it waits
    /// ([`sent`](Self::sent)), and a withdrawal, which clears the stamp,
    /// cancels the hold). The first key is then the first true release, and the
    /// index cannot outgrow the holds however often a destination is cancelled
    /// and held again (#576 review: before, each such cycle left an entry
    /// behind).
    releases: BTreeMap<(MraiInstant, IpAddr), HashSet<Nlri<A>>>,
    /// Destinations newly held back, ever: read before and after a pass to
    /// count that pass's holds.
    held: u64,
    /// Destinations [`take_ready`](Self::take_ready) has looked at, ever.
    #[cfg(test)]
    visited: u64,
}

/// One held-back destination.
#[derive(Clone, Copy)]
pub(crate) struct Hold {
    /// When it was first held back in this interval.
    since: MraiInstant,
    /// When its interval ends: its key in `releases`.
    end: MraiInstant,
}

impl<A: IpAddress> MraiTracker<A> {
    pub(crate) fn new() -> Self {
        Self {
            last_sent: Default::default(),
            pending: Default::default(),
            intervals: Default::default(),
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
    /// Only a change to a route the peer has, or is about to be sent, is held.
    /// RFC 4271 §9.2.1.1 separates "two UPDATE messages sent": with no route in
    /// the Adj-RIB-Out there is nothing to restore, and the announcement goes
    /// at once whatever the stamp says. So a stamp left behind by a path that
    /// takes a route out without coming through here (a lost session, stale
    /// routes pruned, a re-evaluation walk, a route too large for an UPDATE)
    /// holds nothing back.
    ///
    /// A withdrawal is passed through immediately and cancels any pending
    /// announcement for the destination.
    /// `propagate` returns its decision and, for an announcement, the route it
    /// replaced in the Adj-RIB-Out (`None` if there was none): what a held
    /// announcement puts back. So the gate reads nothing of the Adj-RIB-Out,
    /// and looks the destination up in the stamps once, only for an
    /// announcement or a withdrawal (#509).
    pub(crate) fn gate<D: OutboundDecision<Addr = A>>(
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
                    Some(sent)
                        if now < *sent + interval && (replaced.is_some() || stamp_trusted()) =>
                    {
                        let window_end = *sent + interval;
                        restore(adj_rib_out, nlri, replaced);
                        self.hold(peer, interval, nlri, now, window_end);
                        D::no_change(nlri)
                    }
                    // Passed: stamped when its UPDATE is handed to the session
                    // ([`sent`](Self::sent)), not now. A decision may wait in
                    // the queue long after it is made.
                    Some(sent) => {
                        if stamps_at_decision() {
                            *sent = now;
                        }
                        self.cancel_pending(peer, &nlri);
                        decision
                    }
                    None => {
                        if stamps_at_decision() {
                            stamps.insert_absent(nlri, now);
                        }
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

    /// `propagate` for `nlri` toward `peer`: under the [`gate`](Self::gate)
    /// if `peer` has an interval, else at once, keeping no stamp. Every path
    /// that changes a peer's Adj-RIB-Out outside the pump decides through
    /// here or the gate (#180): a change, a lost session's replacements, the
    /// Graceful Restart paths and a walk's visits, so each is held like any
    /// other. What it announces is stamped when its UPDATE goes
    /// ([`sent`](Self::sent)).
    pub(crate) fn decide<D: OutboundDecision<Addr = A>>(
        &mut self,
        peer: IpAddr,
        interval: Duration,
        nlri: Nlri<A>,
        now: MraiInstant,
        adj_rib_out: &mut AdjRibOut<A>,
        propagate: impl FnOnce(&mut AdjRibOut<A>) -> (D, Option<Route<A>>),
    ) -> D {
        #[cfg(test)]
        let interval = if super::mutants::active(super::mutants::Mutant::MraiOnChangesOnly) {
            Duration::ZERO
        } else {
            interval
        };
        if interval.is_zero() {
            propagate(adj_rib_out).0
        } else {
            self.gate(peer, interval, nlri, now, adj_rib_out, propagate)
        }
    }

    /// Holds `nlri` back for `peer` until `window_end`.
    fn hold(
        &mut self,
        peer: IpAddr,
        interval: Duration,
        nlri: Nlri<A>,
        now: MraiInstant,
        window_end: MraiInstant,
    ) {
        match self.pending.entry(peer).or_default().entry(nlri) {
            Entry::Vacant(e) => {
                e.insert(Hold {
                    since: now,
                    end: window_end,
                });
                self.held += 1;
                self.releases
                    .entry((window_end, peer))
                    .or_default()
                    .insert(nlri);
            }
            // Held already: the same stamp, so the same end, unless the hold
            // was ended early and is about to be released.
            Entry::Occupied(e) => debug_assert!(e.get().end <= window_end),
        }
        self.intervals.insert(peer, interval);
    }

    /// The gate as it was before #509 (`Mutant::MraiReadsFirst`), and for
    /// `Mutant::MraiHoldsWithdrawals`: the stamp and a copy of the
    /// Adj-RIB-Out's route read ahead of every diff.
    #[cfg(test)]
    fn gate_reading_first<D: OutboundDecision<Addr = A>>(
        &mut self,
        peer: IpAddr,
        interval: Duration,
        nlri: Nlri<A>,
        now: MraiInstant,
        adj_rib_out: &mut AdjRibOut<A>,
        propagate: impl FnOnce(&mut AdjRibOut<A>) -> (D, Option<Route<A>>),
    ) -> D {
        // Only a destination inside its interval can be held back, so only
        // it needs a snapshot of what the peer currently holds.
        let window_end = self.window_end(peer, &nlri, interval, now);
        let sent = window_end.map(|_| {
            gate_costs::read();
            adj_rib_out.get(&nlri)
        });
        let (decision, _) = propagate(adj_rib_out);
        match decision.kind() {
            DecisionKind::Announce => {
                if let (Some(Some(route)), Some(window_end)) = (sent, window_end) {
                    // eBGP Adj-RIB-Out: `insert` always accepts, and its
                    // confed-segment strip is idempotent on a stored route.
                    let _ = adj_rib_out.insert(route);
                    match self.pending.entry(peer).or_default().entry(nlri) {
                        Entry::Vacant(e) => {
                            e.insert(Hold {
                                since: now,
                                end: window_end,
                            });
                            self.held += 1;
                            self.releases
                                .entry((window_end, peer))
                                .or_default()
                                .insert(nlri);
                        }
                        // Held already: the same stamp, so the same end.
                        Entry::Occupied(e) => debug_assert_eq!(e.get().end, window_end),
                    }
                    self.intervals.insert(peer, interval);
                    D::no_change(nlri)
                } else {
                    self.last_sent.entry(peer).or_default().insert(nlri, now);
                    self.cancel_pending(peer, &nlri);
                    decision
                }
            }
            #[cfg(test)]
            DecisionKind::Withdraw
                if super::mutants::active(super::mutants::Mutant::MraiHoldsWithdrawals)
                    && window_end.is_some() =>
            {
                if let (Some(Some(route)), Some(window_end)) = (sent, window_end) {
                    let _ = adj_rib_out.insert(route);
                    if let Entry::Vacant(e) = self.pending.entry(peer).or_default().entry(nlri) {
                        e.insert(Hold {
                            since: now,
                            end: window_end,
                        });
                        self.releases
                            .entry((window_end, peer))
                            .or_default()
                            .insert(nlri);
                    }
                    self.intervals.insert(peer, interval);
                }
                D::no_change(nlri)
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

    /// An UPDATE announcing `nlri` was handed to `peer`'s session at `now`:
    /// the moment §9.2.1.1's interval is measured from ("Two UPDATE messages
    /// sent"), recorded only for a peer with an `interval`.
    ///
    /// Not while a change to `nlri` is held: the UPDATE then repeats the route
    /// the peer holds (a ROUTE-REFRESH, RFC 2918 §4), and neither the stamp
    /// nor the hold moves. "The last route selected SHALL be advertised at the
    /// end of MinRouteAdvertisementIntervalTimer": were each repeat to start
    /// the interval again, a peer that asks more often than its interval would
    /// never be sent the change.
    pub(crate) fn sent(
        &mut self,
        peer: IpAddr,
        interval: Duration,
        nlri: Nlri<A>,
        now: MraiInstant,
    ) {
        if interval.is_zero() || stamps_at_decision() {
            return;
        }
        let held = self.is_pending(peer, &nlri);
        if held && !resend_restarts_interval() {
            return;
        }
        let stamps = self.last_sent.entry(peer).or_default();
        match stamps.get_mut(&nlri) {
            Some(at) => *at = now,
            // Just looked for: stored without looking again.
            None => stamps.insert_absent(nlri, now),
        }
        #[cfg(test)]
        if held {
            // `Mutant::MraiResendRestartsInterval`: the hold's end moves too.
            self.end_hold(peer, &nlri, now + interval);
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

    /// Drops `peer`'s hold of `nlri`, if any, and its index entry.
    fn cancel_pending(&mut self, peer: IpAddr, nlri: &Nlri<A>) {
        let Some(hold) = self.pending.get_mut(&peer).and_then(|p| p.remove(nlri)) else {
            return;
        };
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::MraiIndexLeaks) {
            return;
        }
        self.unindex(hold.end, peer, nlri);
    }

    /// Ends `peer`'s hold of `nlri`, if any, at `now`: the route the peer was
    /// to keep meanwhile will not be sent (it does not fit an UPDATE), so there
    /// is nothing to wait for. The caller wakes the event loop, which releases
    /// it as any other.
    pub(crate) fn end_hold(&mut self, peer: IpAddr, nlri: &Nlri<A>, now: MraiInstant) {
        let Some(hold) = self.pending.get_mut(&peer).and_then(|p| p.get_mut(nlri)) else {
            return;
        };
        let was = std::mem::replace(&mut hold.end, now);
        self.unindex(was, peer, nlri);
        self.releases.entry((now, peer)).or_default().insert(*nlri);
    }

    /// Removes `nlri`'s entry under `(end, peer)`, and the key if it empties.
    fn unindex(&mut self, end: MraiInstant, peer: IpAddr, nlri: &Nlri<A>) {
        if let std::collections::btree_map::Entry::Occupied(mut e) =
            self.releases.entry((end, peer))
        {
            e.get_mut().remove(nlri);
            if e.get().is_empty() {
                e.remove();
            }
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
        let mut held_for: super::state::PeerMap<Vec<Duration>> = Default::default();
        while let Some(entry) = self.releases.first_entry() {
            if entry.key().0 > now {
                break;
            }
            let ((end, peer), nlris) = entry.remove_entry();
            let Some(pending) = self.pending.get_mut(&peer) else {
                continue;
            };
            for nlri in nlris {
                #[cfg(test)]
                {
                    self.visited += 1;
                }
                // By the invariant every entry is a live hold ending now;
                // one that is not (only with the leak mutant on) is dropped.
                match pending.get(&nlri) {
                    Some(hold) if hold.end == end => {
                        held_for
                            .entry(peer)
                            .or_default()
                            .push(now.saturating_duration_since(hold.since));
                        pending.remove(&nlri);
                        ready.insert(nlri);
                    }
                    _ => {}
                }
            }
            if pending.is_empty() {
                self.pending.remove(&peer);
            }
        }
        for (peer, held_for) in held_for {
            crate::metrics::on_mrai_released(peer, &held_for);
        }
        let ready: Vec<Nlri<A>> = ready.into_iter().collect();
        // In tests, one order in every run: `system_model_tests` repeats a
        // failure exactly.
        #[cfg(test)]
        let ready = {
            let mut ready = ready;
            ready.sort_unstable();
            ready
        };
        ready
    }

    /// The first moment a held-back destination may be released, if any is
    /// held (see `releases`).
    pub(crate) fn next_release(&self) -> Option<MraiInstant> {
        self.releases.keys().next().map(|(at, _)| *at)
    }

    /// Entries in the release index.
    #[cfg(test)]
    pub(crate) fn release_entries(&self) -> usize {
        self.releases.values().map(HashSet::len).sum()
    }

    /// Held-back destinations, over every peer.
    #[cfg(test)]
    pub(crate) fn pending_count(&self) -> usize {
        self.pending.values().map(HashMap::len).sum()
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
        if let Some(pending) = self.pending.get(&peer) {
            let holds: Vec<_> = pending.iter().map(|(n, h)| (*n, h.end)).collect();
            for (nlri, end) in holds {
                self.unindex(end, peer, &nlri);
            }
        }
        (self.last_sent.remove(&peer), self.pending.remove(&peer))
    }

    /// Marks `nlri` as held back for `peer` without going through
    /// [`gate`](Self::gate).
    #[cfg(test)]
    pub(crate) fn defer(&mut self, peer: IpAddr, nlri: Nlri<A>) {
        let now = MraiInstant::now();
        // As a peer set to RFC 4271 §10's suggested 30 s, unless the test
        // gated it with another; due now if nothing was sent.
        let interval = *self.intervals.entry(peer).or_insert(MRAI);
        let end = self
            .last_sent
            .get(&peer)
            .and_then(|m| m.get(&nlri))
            .map_or(now, |t| *t + interval);
        self.cancel_pending(peer, &nlri);
        self.pending
            .entry(peer)
            .or_default()
            .insert(nlri, Hold { since: now, end });
        self.releases.entry((end, peer)).or_default().insert(nlri);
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
        // Each hold's end moves with the stamp, and its index entry with it.
        let interval = self.intervals.get(&peer).copied().unwrap_or(MRAI);
        let holds: Vec<_> = self
            .pending
            .get(&peer)
            .map(|p| p.iter().map(|(n, h)| (*n, h.end)).collect())
            .unwrap_or_default();
        for (nlri, end) in holds {
            self.unindex(end, peer, &nlri);
            let end = at + interval;
            if let Some(h) = self.pending.get_mut(&peer).and_then(|p| p.get_mut(&nlri)) {
                h.end = end;
            }
            self.releases.entry((end, peer)).or_default().insert(nlri);
        }
    }
}

/// `Mutant::MraiStampsAtDecision` (test builds only): the stamp is taken
/// when the gate passes an announcement, as before the Codex review of #180,
/// not when its UPDATE goes. Also under `MraiTrustsStamp` and
/// `MraiOnChangesOnly`, which put back the code before #673 and #180, when
/// stamps were taken so.
fn stamps_at_decision() -> bool {
    #[cfg(test)]
    return [
        super::mutants::Mutant::MraiStampsAtDecision,
        super::mutants::Mutant::MraiTrustsStamp,
        super::mutants::Mutant::MraiOnChangesOnly,
    ]
    .into_iter()
    .any(super::mutants::active);
    #[cfg(not(test))]
    false
}

/// `Mutant::MraiResendRestartsInterval` (test builds only): a repeat of the
/// route the peer holds starts the interval again, and moves the end of a
/// hold waiting for it.
fn resend_restarts_interval() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::MraiResendRestartsInterval);
    #[cfg(not(test))]
    false
}

/// `Mutant::MraiTrustsStamp` (test builds only): a stamp alone holds an
/// announcement back, as before #673.
fn stamp_trusted() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::MraiTrustsStamp);
    #[cfg(not(test))]
    false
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
    #[cfg(test)]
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
