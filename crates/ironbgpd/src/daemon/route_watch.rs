//! What each `WatchRoutes` subscriber still owes its client (#462, ADR-083).
//!
//! # State contract
//!
//! A subscriber's client holds a table: the prefixes the stream has given it
//! a route for (`CURRENT` or `ANNOUNCED`) and not withdrawn since. The daemon
//! keeps, per subscriber and family:
//!
//! - **`held`**: the prefixes the client holds, without their routes.
//! - **`pending`**: a [`DirtySet`], the outbound queue's (#281), of the
//!   prefixes whose state at the client may differ from the Loc-RIB. A prefix
//!   is in it once, however often it changes before it is sent, in the order
//!   it was first marked.
//!
//! and one invariant at every release of the state lock: **for every prefix,
//! the client's table, after the events the stream has produced, agrees with
//! the Loc-RIB; or the prefix is pending; or the snapshot walk has yet to
//! reach it.** Every Loc-RIB change marks its prefixes
//! ([`RouteWatchers::mark_v4`]) under the write lock, and every event is
//! built under a read lock from the Loc-RIB as it then is, never from a copy
//! taken when the prefix was marked. So a client that applies the events in
//! order holds the table once it has read what is pending, however fast the
//! table changed meanwhile. Nothing is dropped, and a slow client slows no
//! one but itself.
//!
//! - **Marking** `p` (`Family::mark`): if `p` has a best route, or the client
//!   holds it, it is pending. Otherwise nothing is owed (the client does not
//!   have it and the table does not either) and `p` is taken out of
//!   `pending`: a prefix that came and went while the client was behind
//!   costs nothing.
//! - **Sending** (`Family::take`): the pending prefixes in the order first
//!   marked, each as the Loc-RIB has it then: `ANNOUNCED` with its route;
//!   or `WITHDRAWN` if the client holds it; or nothing.
//! - **The snapshot** is a walk with a cursor ([`Walk`]), a chunk per read
//!   hold, as `ListRoutes` reads (ADR-033): no copy of the table. The
//!   subscription is made, and the walk's end fixed, in one hold before the
//!   walk reads anything. The walk sends, as `CURRENT`, each prefix it
//!   passes that is not pending, that is, has not changed since the
//!   subscription; a pending one is sent after `END_INITIAL` as `ANNOUNCED`
//!   or not at all. It stops at the last prefix there was at the
//!   subscription: anything after that was added since, so it is pending.
//!
//! # Memory
//!
//! Bounded by the size of the table, not by the rate of change. Per family:
//!
//! - `pending` holds only prefixes that are in the Loc-RIB or in `held`
//!   (marking drops the rest): `|pending| ≤ |Loc-RIB| + |held|`.
//! - `held` grows only when a prefix is sent as `CURRENT` or `ANNOUNCED`.
//!   The walk sends only prefixes unchanged since the subscription, so in
//!   the table at the subscription. A prefix `q` sent as `ANNOUNCED` was
//!   first marked at some time `t`, and is sent after every prefix marked
//!   before `t`; so every prefix the client then holds was unchanged since
//!   `t` or before it, and in the table at `t`, as `q` was. Then
//!   `|held| ≤ |Loc-RIB at t|`.
//!
//! So `|held|` never exceeds the largest the Loc-RIB has been since the
//! subscription, and `|pending|` twice that. The DirtySet keeps one record
//! for each pending prefix, and no stale ones.
//!
//! # What a client sees (the wire contract, ADR-083)
//!
//! - Per prefix, the events are in the order of the changes, and the last
//!   is the prefix's state now. Changes made while the client was behind
//!   arrive as one event, the latest. Between prefixes, events go in the
//!   order the prefixes were first changed since they were last sent; the
//!   two families take turns.
//! - `WITHDRAWN` is sent only for a prefix the stream gave the client. A
//!   prefix announced and withdrawn while the client was behind is not
//!   reported at all.
//! - A slow client is never disconnected for being slow.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use ironbgp_rib::{LocRib, PeerId, RouteRef, growing::GrowingMap};
use ironbgp_types::{IpAddress, Nlri};
use tokio::sync::Notify;

use super::outbound_queue::DirtySet;
use super::rib_snapshot::RibSnapshot;
use crate::proto;

/// Every `WatchRoutes` subscriber's state, for the Loc-RIB's writers to mark.
#[derive(Default)]
pub(crate) struct RouteWatchers {
    /// A subscriber that has gone (its stream dropped) is pruned at the next
    /// look.
    watches: Mutex<Vec<Weak<RouteWatch>>>,
}

impl std::fmt::Debug for RouteWatchers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouteWatchers").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // No code under these locks can leave them inconsistent mid-way in a way
    // a later reader could not use; a panic there is a bug elsewhere.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl RouteWatchers {
    /// A new subscriber. Call it under the state lock, read or write, before
    /// the subscriber reads the table: every change after it is marked.
    pub(crate) fn subscribe(&self) -> Arc<RouteWatch> {
        self.add(RouteWatch::default())
    }

    /// As [`subscribe`](Self::subscribe), for a BMP station (ADR-121): each
    /// change has its time, and what is pending is counted in `pending`.
    pub(crate) fn subscribe_station(&self, pending: metrics::Gauge) -> Arc<RouteWatch> {
        let mut watch = RouteWatch::default();
        watch.station = Some(pending);
        self.add(watch)
    }

    fn add(&self, watch: RouteWatch) -> Arc<RouteWatch> {
        let watch = Arc::new(watch);
        let mut watches = lock(&self.watches);
        watches.retain(|w| w.strong_count() > 0);
        watches.push(Arc::downgrade(&watch));
        watch
    }

    /// The subscribers left.
    fn live(&self) -> Vec<Arc<RouteWatch>> {
        lock(&self.watches)
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    /// Reports that `nlris`' IPv4 best routes may have changed. Under the
    /// state write lock, after the change.
    pub(crate) fn mark_v4(&self, rib: &RibSnapshot, nlris: &[Nlri<Ipv4Addr>]) {
        for watch in self.live() {
            let at = watch.time();
            watch.change(|p| p.v4.mark_all(&rib.loc_rib, nlris, at));
        }
    }

    /// IPv6 counterpart of [`mark_v4`](Self::mark_v4).
    pub(crate) fn mark_v6(&self, rib: &RibSnapshot, nlris: &[Nlri<Ipv6Addr>]) {
        for watch in self.live() {
            let at = watch.time();
            watch.change(|p| p.v6.mark_all(&rib.loc_rib_v6, nlris, at));
        }
    }

    /// Prefixes pending over all subscribers.
    #[cfg(test)]
    pub(crate) fn pending(&self) -> usize {
        self.live().iter().map(|w| w.pending()).sum()
    }

    /// Prefixes held by clients, over all subscribers.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.live().iter().map(|w| w.held()).sum()
    }

    /// How many subscribers are left.
    #[cfg(test)]
    pub(crate) fn count(&self) -> usize {
        self.live().len()
    }

    /// A subscriber that has read its whole snapshot, as `WatchRoutes` makes
    /// one: for a test that looks at what a change reports.
    #[cfg(test)]
    pub(crate) fn subscribe_synced(&self, rib: &RibSnapshot) -> Arc<RouteWatch> {
        let watch = self.subscribe();
        let mut walk = Walk::new(rib);
        while watch.walk(rib, &mut walk, usize::MAX, |_| true, &mut Vec::new()) {}
        watch
    }
}

impl Drop for RouteWatchers {
    /// The daemon's state is going: wake every subscriber waiting for a
    /// change, so that it finds the state gone and ends its stream.
    fn drop(&mut self) {
        // Negative control: a subscriber waiting for a change is left waiting.
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::WatchNotWokenAtShutdown) {
            return;
        }
        for watch in self.live() {
            watch.wake.notify_one();
        }
    }
}

/// When a prefix last changed, in microseconds since the Unix epoch. 0 for a
/// subscriber that does not ask for times ([`RouteWatch::station`]).
pub(crate) type ChangedAt = u64;

fn now() -> ChangedAt {
    std::time::UNIX_EPOCH
        .elapsed()
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(0))
}

/// Where a subscriber's changes go: `WatchRoutes` makes events of them, BMP
/// Route Monitoring messages. What a subscriber is owed does not depend on it.
/// Called under the state read lock.
pub(crate) trait Changes<A: IpAddress> {
    /// The walk reached `nlri`, unchanged since the subscription.
    fn current(&mut self, peer: PeerId, nlri: Nlri<A>, route: RouteRef<'_, A>);
    /// `nlri` changed, last at `at`, and has this best route now.
    fn announced(&mut self, peer: PeerId, nlri: Nlri<A>, route: RouteRef<'_, A>, at: ChangedAt);
    /// `nlri`, which the subscriber was given, has no route since `at`.
    fn withdrawn(&mut self, nlri: Nlri<A>, at: ChangedAt);
}

fn event(
    kind: proto::RouteEventType,
    route: Option<proto::Route>,
    withdrawn_prefix: Option<String>,
) -> proto::RouteEvent {
    proto::RouteEvent {
        r#type: kind as i32,
        route,
        withdrawn_prefix,
        daemon_instance_id: String::new(),
    }
}

impl<A: WatchedFamily> Changes<A> for Vec<proto::RouteEvent> {
    fn current(&mut self, peer: PeerId, nlri: Nlri<A>, route: RouteRef<'_, A>) {
        let route = A::to_proto(peer, nlri, route);
        self.push(event(proto::RouteEventType::Current, Some(route), None));
    }

    fn announced(&mut self, peer: PeerId, nlri: Nlri<A>, route: RouteRef<'_, A>, _: ChangedAt) {
        let route = A::to_proto(peer, nlri, route);
        self.push(event(proto::RouteEventType::Announced, Some(route), None));
    }

    fn withdrawn(&mut self, nlri: Nlri<A>, _: ChangedAt) {
        let prefix = Some(nlri.to_string());
        self.push(event(proto::RouteEventType::Withdrawn, None, prefix));
    }
}

/// A family as the management API shows it.
pub(crate) trait WatchedFamily: IpAddress {
    fn to_proto(peer: PeerId, nlri: Nlri<Self>, route: RouteRef<'_, Self>) -> proto::Route;
}

impl WatchedFamily for Ipv4Addr {
    fn to_proto(peer: PeerId, nlri: Nlri<Self>, route: RouteRef<'_, Self>) -> proto::Route {
        crate::grpc::route_to_proto(peer, nlri, route)
    }
}

impl WatchedFamily for Ipv6Addr {
    fn to_proto(peer: PeerId, nlri: Nlri<Self>, route: RouteRef<'_, Self>) -> proto::Route {
        crate::grpc::route_v6_to_proto(peer, nlri, route)
    }
}

/// One subscriber's state. See the module documentation.
#[derive(Default)]
pub(crate) struct RouteWatch {
    inner: Mutex<Pending>,
    /// Woken when a prefix is marked, and when the daemon's state goes.
    wake: Notify,
    /// The gauge of a BMP station's pending prefixes; `None` for a
    /// `WatchRoutes` client.
    station: Option<metrics::Gauge>,
}

#[derive(Default)]
struct Pending {
    v4: Family<Ipv4Addr>,
    v6: Family<Ipv6Addr>,
    /// Which family a turn starts with: the one not served first last time.
    v6_first: bool,
}

impl Pending {
    fn len(&self) -> usize {
        self.v4.pending.len() + self.v6.pending.len()
    }
}

impl RouteWatch {
    /// The time to give changes made now.
    fn time(&self) -> Option<ChangedAt> {
        self.station.is_some().then(now)
    }

    #[allow(clippy::cast_precision_loss)]
    fn count(&self, before: usize, after: usize) {
        match &self.station {
            None => crate::metrics::add_watch_routes_pending(before, after),
            // By the difference, which may be negative: changes are counted
            // off the lock, so in any order.
            Some(gauge) => gauge.increment(after as f64 - before as f64),
        }
    }

    /// Whether every prefix first marked before `walk` ended has been taken,
    /// for IPv4 and IPv6: with the walk's own, all there was at the
    /// subscription. Changes made since the walk's end don't delay it, so it
    /// becomes true however fast the table changes (ADR-121, decision 6).
    pub(crate) fn dump_taken(&self, walk: &Walk) -> (bool, bool) {
        let p = lock(&self.inner);
        (p.v4.is_past(walk.marked_v4), p.v6.is_past(walk.marked_v6))
    }

    /// Runs `f`, keeps the pending gauge in step, and wakes the stream if
    /// anything is pending.
    fn change<T>(&self, f: impl FnOnce(&mut Pending) -> T) -> T {
        let mut p = lock(&self.inner);
        let before = p.len();
        let out = f(&mut p);
        let after = p.len();
        // What an emptied set left is freed off the locks (`DirtySet::release`).
        let spare = (p.v4.pending.take_spare(), p.v6.pending.take_spare());
        drop(p);
        if !spare.0.is_empty() || !spare.1.is_empty() {
            super::peering::retire_off_lock(spare);
        }
        self.count(before, after);
        if after > 0 {
            self.wake.notify_one();
        }
        out
    }

    /// Waits until a prefix may be pending, or the daemon's state is gone. A
    /// mark made since the last [`take`](Self::take) found nothing has left
    /// a permit, so it is not missed.
    pub(crate) async fn changed(&self) {
        self.wake.notified().await;
    }

    /// Up to `limit` pending prefixes as events, from the Loc-RIB as it is
    /// now. Call it under the state read lock. Empty if nothing is pending.
    pub(crate) fn take(&self, rib: &RibSnapshot, limit: usize) -> Vec<proto::RouteEvent> {
        let mut out = Vec::new();
        self.take_into(rib, limit, &mut out);
        out
    }

    /// [`take`](Self::take), into any [`Changes`].
    pub(crate) fn take_into(
        &self,
        rib: &RibSnapshot,
        limit: usize,
        out: &mut (impl Changes<Ipv4Addr> + Changes<Ipv6Addr>),
    ) {
        self.change(|p| {
            let v6_first = p.v6_first;
            p.v6_first = !v6_first;
            if v6_first {
                let left = limit - p.v6.take(&rib.loc_rib_v6, limit, out);
                p.v4.take(&rib.loc_rib, left, out);
            } else {
                let left = limit - p.v4.take(&rib.loc_rib, limit, out);
                p.v6.take(&rib.loc_rib_v6, left, out);
            }
        });
    }

    /// The next chunk of the snapshot, at most `limit` prefixes read, each
    /// `keep` accepts the best route's peer of as `CURRENT`. Call it under
    /// the state read lock. Returns whether the walk has more to read.
    pub(crate) fn walk(
        &self,
        rib: &RibSnapshot,
        walk: &mut Walk,
        limit: usize,
        keep: impl Fn(PeerId) -> bool,
        out: &mut (impl Changes<Ipv4Addr> + Changes<Ipv6Addr>),
    ) -> bool {
        let mut p = lock(&self.inner);
        if walk.v4_done {
            let (read, after) = p.v6.walk(
                &rib.loc_rib_v6,
                walk.after_v6,
                walk.end_v6,
                limit,
                &keep,
                out,
            );
            walk.after_v6 = after;
            if read < limit {
                walk.marked_v6 = Some(p.v6.pending.next_seq());
            }
            return read == limit;
        }
        let (read, after) =
            p.v4.walk(&rib.loc_rib, walk.after_v4, walk.end_v4, limit, &keep, out);
        walk.after_v4 = after;
        // IPv6 starts in the next hold.
        walk.v4_done = read < limit;
        if walk.v4_done {
            walk.marked_v4 = Some(p.v4.pending.next_seq());
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn pending(&self) -> usize {
        lock(&self.inner).len()
    }

    /// Everything pending, as events.
    #[cfg(test)]
    pub(crate) fn drain(&self, rib: &RibSnapshot) -> Vec<proto::RouteEvent> {
        let mut out = Vec::new();
        while self.pending() > 0 {
            out.extend(self.take(rib, usize::MAX));
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        let p = lock(&self.inner);
        p.v4.held.len() + p.v6.held.len()
    }
}

impl Drop for RouteWatch {
    fn drop(&mut self) {
        let left = lock(&self.inner).len();
        self.count(left, 0);
    }
}

/// Where a snapshot walk is: the last prefix read in each family, and the
/// last there was when the subscriber subscribed. A prefix past that was
/// added since, so it is pending: the walk need not go there, and does not,
/// so that prefixes added ahead of it cannot keep it going.
#[derive(Debug)]
pub(crate) struct Walk {
    after_v4: Option<Nlri<Ipv4Addr>>,
    after_v6: Option<Nlri<Ipv6Addr>>,
    end_v4: Option<Nlri<Ipv4Addr>>,
    end_v6: Option<Nlri<Ipv6Addr>>,
    v4_done: bool,
    /// Once the walk of the family is over, what the next prefix marked then
    /// got as its place in the order: those before it belong to the dump.
    marked_v4: Option<u64>,
    marked_v6: Option<u64>,
}

impl Walk {
    /// A walk of the table as `rib` has it. Make it under the same hold as
    /// the subscription ([`RouteWatchers::subscribe`]).
    pub(crate) fn new(rib: &RibSnapshot) -> Self {
        Self {
            after_v4: None,
            after_v6: None,
            end_v4: rib.loc_rib.last_best_prefix(),
            end_v6: rib.loc_rib_v6.last_best_prefix(),
            v4_done: false,
            marked_v4: None,
            marked_v6: None,
        }
    }
}

/// One family's part of a subscriber's state.
struct Family<A: IpAddress> {
    pending: DirtySet<A>,
    held: GrowingMap<Nlri<A>, ()>,
}

impl<A: IpAddress> Default for Family<A> {
    fn default() -> Self {
        Self {
            pending: DirtySet::default(),
            held: GrowingMap::new(),
        }
    }
}

impl<A: IpAddress> Family<A> {
    /// Reads up to `limit` prefixes of `rib` after `after`, up to `end`:
    /// each `keep` accepts the peer of, and that has not changed since the
    /// subscription, goes to `out` as `CURRENT` and into `held`. One that has
    /// changed is pending, and is sent after the walk, as it then is. Returns
    /// how many were read (fewer than `limit` at the end) and the last.
    #[allow(clippy::too_many_arguments)]
    fn walk(
        &mut self,
        rib: &LocRib<A>,
        mut after: Option<Nlri<A>>,
        end: Option<Nlri<A>>,
        limit: usize,
        keep: &impl Fn(PeerId) -> bool,
        out: &mut impl Changes<A>,
    ) -> (usize, Option<Nlri<A>>) {
        let Some(end) = end else {
            return (0, after);
        };
        let mut read = 0;
        for nlri in rib
            .best_prefixes_after(after)
            .take_while(|n| *n <= end)
            .take(limit)
        {
            read += 1;
            after = Some(nlri);
            if self.pending.contains(&nlri) {
                // Negative control: the walk sends a changed prefix too, so
                // the client can hold more than the table ever did.
                #[cfg(test)]
                let skip = !super::mutants::active(super::mutants::Mutant::WatchWalkSendsPending);
                #[cfg(not(test))]
                let skip = true;
                if skip {
                    continue;
                }
            }
            if let (Some(peer), Some(route)) = (rib.best_peer(&nlri), rib.best(&nlri))
                && keep(peer)
            {
                out.current(peer, nlri, route);
                self.held.insert(nlri, ());
            }
        }
        (read, after)
    }

    fn mark_all(&mut self, rib: &LocRib<A>, nlris: &[Nlri<A>], at: Option<ChangedAt>) {
        for &nlri in nlris {
            self.mark(rib, nlri);
            if let Some(at) = at {
                self.pending.set_time(&nlri, at);
            }
        }
    }

    /// Whether nothing pending was first marked before `end`, the place the
    /// next mark would have had when the walk ended.
    fn is_past(&self, end: Option<u64>) -> bool {
        end.is_some_and(|end| self.pending.peek_oldest_seq().is_none_or(|seq| seq >= end))
    }

    fn mark(&mut self, rib: &LocRib<A>, nlri: Nlri<A>) {
        let held = self.held.contains_key(&nlri);
        if held || rib.best(&nlri).is_some() {
            self.pending.mark(nlri, held);
        } else {
            // Negative control: what came and went unseen is kept, to be
            // dropped only when its turn comes.
            #[cfg(test)]
            if super::mutants::active(super::mutants::Mutant::WatchKeepsUnseen) {
                self.pending.mark(nlri, false);
                return;
            }
            self.pending.remove(&nlri);
        }
    }

    /// Sends up to `limit` pending prefixes into `out`. Returns how many
    /// prefixes it handled.
    fn take(&mut self, rib: &LocRib<A>, limit: usize, out: &mut impl Changes<A>) -> usize {
        let batch: Vec<(Nlri<A>, ChangedAt)> = self
            .pending
            .pending_before(None)
            .take(limit)
            .map(|(nlri, entry)| (nlri, entry.time))
            .collect();
        for &(nlri, at) in &batch {
            self.pending.remove(&nlri);
            // Negative control: the pending prefixes are dropped unsent.
            #[cfg(test)]
            if super::mutants::active(super::mutants::Mutant::WatchSkipsReplay) {
                continue;
            }
            match rib.best(&nlri) {
                Some(route) => {
                    let peer = rib
                        .best_peer(&nlri)
                        .unwrap_or_else(|| PeerId::from(Ipv4Addr::UNSPECIFIED));
                    out.announced(peer, nlri, route, at);
                    self.held.insert(nlri, ());
                }
                None => {
                    if self.held.remove(&nlri).is_some() {
                        out.withdrawn(nlri, at);
                    }
                }
            }
        }
        batch.len()
    }
}
