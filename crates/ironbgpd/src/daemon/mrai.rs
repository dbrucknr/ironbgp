// daemon/mrai.rs — RFC 4271 §9.2.1.1 MinRouteAdvertisementIntervalTimer.
//
// The interval is a per-peer setting (`advertisement_interval`, ADR-091):
// RFC 4271 §9.2.1.1 sets "the value of MinRouteAdvertisementIntervalTimer
// [...] on a per BGP peer basis", and §10 allows it to be configurable.

use std::collections::{BTreeMap, HashMap, HashSet, hash_map::Entry};
use std::net::IpAddr;
use std::time::Duration;

use ironbgp_rib::AdjRibOut;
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
    last_sent: super::state::PeerMap<ironbgp_rib::growing::GrowingMap<Nlri<A>, MraiInstant>>,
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
    /// A hold's end never moves while it is held (the stamp it is measured
    /// from moves only when an announcement goes or a withdrawal clears it,
    /// and either cancels the hold). The first key is then the first true
    /// release, and the index cannot outgrow the holds however often a
    /// destination is cancelled and held again (#576 review: before, each
    /// such cycle left an entry behind).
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
    /// A withdrawal is passed through immediately and cancels any pending
    /// announcement for the destination.
    pub(crate) fn gate<D: OutboundDecision>(
        &mut self,
        peer: IpAddr,
        interval: Duration,
        nlri: Nlri<A>,
        now: MraiInstant,
        adj_rib_out: &mut AdjRibOut<A>,
        propagate: impl FnOnce(&mut AdjRibOut<A>) -> D,
    ) -> D {
        // Only a destination inside its interval can be held back, so only
        // it needs a snapshot of what the peer currently holds.
        let window_end = self.window_end(peer, &nlri, interval, now);
        let sent = window_end.map(|_| adj_rib_out.get(&nlri));
        let decision = propagate(adj_rib_out);
        match decision.kind() {
            DecisionKind::Announce => {
                if let (Some(sent), Some(window_end)) = (sent, window_end) {
                    match sent {
                        // eBGP Adj-RIB-Out: `insert` always accepts, and its
                        // confed-segment strip is idempotent on a stored route.
                        Some(route) => {
                            let _ = adj_rib_out.insert(route);
                        }
                        None => {
                            let _ = adj_rib_out.withdraw(&nlri);
                        }
                    }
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
                    D::NO_CHANGE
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
        ready.into_iter().collect()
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
